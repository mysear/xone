import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {createRequire} from 'node:module';
import {verifyDirectV2Wallet,signDirectV2Wallet} from '../src/evm-wallet.js';
import {parseQuoteResponse} from '../src/model.js';
import {keccak256} from '../src/keccak.js';
import {baseTokens,directV2Codes} from './direct-v2-codes.js';
import {fundingBlock} from './direct-v2-proof.js';
import {withAllowance} from './direct-v2-funding.js';

const dir=process.env.XONE_DIRECT_V2_FIXTURE_DIR;
const hex=n=>'0x'+BigInt(n).toString(16);
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const selector=name=>keccak256('0x'+Buffer.from(name).toString('hex')).slice(0,10);
const oracle='0x420000000000000000000000000000000000000f';

for(const chainId of [56,10,8453]){
  test('DirectV2 wallet verifies the anchor and a separate fresh head '+chainId,
    {skip:!dir && 'set XONE_DIRECT_V2_FIXTURE_DIR to the Rust export'},async t=>{
    const {options,ready:p,fields,q,fees,now}=parseQuoteResponse(
      await readFile(join(dir,chainId+'-forward-EXACT_OUT.json'),'utf8'));
    t.mock.method(Date,'now',()=>now);
    const [chain]=options.chains,code=directV2Codes(chain);
    const base=chainId===8453;
    const {usdc,implementation}=baseTokens;
    const meta=chain.pools[0].execution.directV2Router;
    const original=fundingBlock(p,q,chain,{code}),anchor=original.header;
    const f=p.fundingObservation;
    const payload=p.unsignedTransaction.slice(2),len=word(payload.length/2);
    const feeCalls=new Map([
      [selector('getL1Fee(bytes)')+word(32)+len+payload.padEnd(Math.ceil(payload.length/64)*64,'0'),1001],
      [selector('getL1FeeUpperBound(uint256)')+len,2003],
      [selector('getOperatorFee(uint256)')+word(fees.gas_limit),307]
    ]);
    async function run(fault,wire,unlimitedAt,reviewChain=chain){
      const [prepared,catalog]=unlimitedAt
        ?withAllowance(p,chain,fault?'DECREMENT':'PRESERVE_MAX'):[p,chain];
      const simulated=[],oracleCalls=[];
      const proofs=[],logicReads=[];
      let connects=0,prompts=0,priorReads=0,successorReads=0;
      let injected=false;
      // Use valid proofs under independently sealed headers. A mismatch with
      // an RPC read must be detected even if both values cover the swap.
      const overrides={
        changedPointer:{pointerValue:BigInt(implementation)+1n},
        highPointer:{pointerValue:BigInt(implementation)+(1n<<255n)},
        changedCode:{logicCode:'0x6008'},
        nativeProof:{native:BigInt(f.native_balance)+1n},
        nonceProof:{nonce:BigInt(f.pending_nonce)+1n},
        balanceProof:{amount:BigInt(f.token_balance)+1n},
        allowanceProof:{allowance:BigInt(f.allowance)+1n}
      };
      const max={allowance:(1n<<256n)-1n};
      const first=fundingBlock(p,q,chain,{code,parent:anchor,
        ...(unlimitedAt==='before'?max:overrides[fault])});
      const head=first.header;
      const nextState=fundingBlock(p,q,chain,{code,parent:head,
        ...(unlimitedAt==='after'?max:fault==='duringSign'?overrides.changedPointer:
          fault==='fundingDuringSign'?overrides.allowanceProof:{})});
      const successor=nextState.header;
      const views=new Map([[anchor.hash,original],[head.hash,first],[successor.hash,nextState]]);
      const change=(when,bad,original)=>{
        if(when!==fault) return original;
        injected=true;
        return bad;
      };
      const provider={async request({method,params=[]}){
        const arg=params[0],tag=params.at(-1);
        if(method==='eth_requestAccounts') connects++;
        if(method==='eth_accounts'||method==='eth_requestAccounts') return [p.caller];
        if(method==='eth_signTransaction'){
          assert.deepEqual(arg,p.transaction);
          prompts++;
          return wire;
        }
        if(method==='eth_chainId') return hex(chainId);
        if(method==='eth_getBlockByNumber'){
          if(arg==='0x0') return {number:arg,hash:change('genesis','0x'+word(42),meta.genesisHash)};
          if(arg===anchor.number) return prompts?change('anchorRoot',{...anchor,stateRoot:head.stateRoot},anchor):
            change('anchorHeader',{...anchor,gasLimit:hex(BigInt(anchor.gasLimit)+1n)},anchor);
          if(prompts){
            if(arg==='latest'||arg===successor.number){
              const next=change('wrongParent',{...successor,parentHash:'0x'+word(42)},successor);
              if(arg==='latest') return change('rollback',anchor,next);
              successorReads++;
              return change('newHeadReorg',{...next,hash:'0x'+word(43)},next);
            }
            if(arg===head.number){
              priorReads++;
              return change('displaced',{...head,hash:'0x'+word(42)},change('priorRoot',{...head,stateRoot:successor.stateRoot},head));
            }
          }
          const observed=change('headHeader',{...head,gasLimit:hex(BigInt(head.gasLimit)+1n)},head);
          if(arg==='latest') return observed;
          if(arg===head.number) return change('reorg',{...head,hash:'0x'+word(42)},observed);
        }
        if(method==='eth_getTransactionCount' && tag==='pending') return hex(f.pending_nonce);
        assert.equal(tag.requireCanonical,true);
        const latest=tag.blockHash===head.hash || tag.blockHash===successor.hash;
        if(!latest && tag.blockHash!==anchor.hash){
          if(fault==='ignoredHash' && method==='eth_call') return change(fault,'0x');
          if(method==='eth_getProof' && fault===({[usdc]:'ignoredProxy',[implementation]:'ignoredLogic',
            [fields.caller]:'ignoredCaller',[fields.sellToken]:'ignoredFunding'})[arg])
            return change(fault,views.get(anchor.hash).proof(arg,params[1]));
          if(method==='eth_getCode' && arg===implementation && fault==='ignoredCode')
            return change(fault,code[arg]);
          throw Object.assign(new Error('unknown block'),{code:-32000});
        }
        if(method==='eth_getProof'){
          proofs.push([tag.blockHash,arg]);
          const proof=views.get(tag.blockHash).proof(arg,params[1]);
          if(latest && (overrides[fault] || prompts && ['duringSign','fundingDuringSign'].includes(fault)))injected=true;
          if(arg===fields.caller && !latest)return change('missingCaller',null,proof);
          if(arg===fields.sellToken){
            if(!latest)return change('missingSlot',{...proof,storageProof:proof.storageProof.slice(1)},proof);
            if(fault==='staleFunding')return change(fault,original.proof(arg,params[1]));
          }
          if(!latest && arg===usdc)return change('missingProxy',null,proof);
          if(latest && arg===implementation)
            return change('staleLogic',views.get(anchor.hash).proof(arg,params[1]),proof);
          return proof;
        }
        if(method==='eth_getTransactionCount') return hex(f.pending_nonce);
        if(method==='eth_getBalance') return hex(f.native_balance);
        if(method==='eth_getCode'){
          if(arg===fields.caller) return '0x';
          if(arg===implementation){
            logicReads.push(tag.blockHash);
            return change('logicRuntime','0x6008',code[arg]);
          }
          if(latest && arg===p.executor.target) return change('executor','0x6008',code[arg]);
          return code[arg];
        }
        if(method==='eth_call'){
          if(arg.to===p.executor.target){
            assert.deepEqual(arg,p.transaction);
            simulated.push(tag.blockHash);
            return latest?change('revert','0x01','0x'):'0x';
          }
          if(arg.to===p.poolId && arg.data==='0xc45a0155') return '0x'+word(meta.factory);
          if(arg.to===fields.sellToken){
            if(arg.data==='0x70a08231'+word(fields.caller)) return '0x'+word(f.token_balance);
            if(arg.data==='0xdd62ed3e'+word(fields.caller)+word(p.executor.target)){
              if(latest && unlimitedAt===(prompts?'after':'before')){
                injected=true;
                return '0x'+'f'.repeat(64);
              }
              return '0x'+word(latest?change('revoked',0,f.allowance):f.allowance);
            }
          }
          if(arg.to===oracle && feeCalls.has(arg.data)){
            oracleCalls.push(arg.data);
            let amount=feeCalls.get(arg.data);
            if(latest && amount===2003) amount=change('upper',2004,amount);
            if(latest && amount===307) amount=change('operator',308,amount);
            if(!latest && amount===1001) amount=change('estimate',999,amount);
            return '0x'+word(amount);
          }
        }
        assert.fail('Unexpected RPC method or parameters '+method);
      }};
      function checkProofs(){
        const hashes=base?simulated:[];
        assert.deepEqual(logicReads,hashes);
        const addresses=[fields.caller,fields.sellToken,...(base?[usdc,implementation]:[])];
        assert.deepEqual(proofs.sort(),simulated.flatMap(h=>addresses.map(a=>[h,a])).sort());
      }
      if(wire){
        const signed=signDirectV2Wallet(provider,prepared,q,fields,catalog,fees,()=>true);
        if(fault){
          await assert.rejects(signed);
          assert(injected,fault);
        }else{
          assert((await signed).signedTransaction===wire);
          assert.deepEqual(simulated,[anchor.hash,head.hash,anchor.hash,successor.hash]);
          checkProofs();
          assert(priorReads>0);
          assert(successorReads>=1);
        }
        if(unlimitedAt)assert(injected);
        assert.equal(prompts,fault && unlimitedAt==='before'?0:1);
        assert.equal(connects,1);
        return;
      }
      const review=verifyDirectV2Wallet(provider,p,q,fields,reviewChain,fees,()=>true);
      if(reviewChain!==chain){
        await assert.rejects(review);
        assert.equal(prompts,0);
        return;
      }
      if(fault){
        await assert.rejects(review);
        assert(injected,fault);
      }else{
        assert.equal((await review).hash,head.hash);
        assert.deepEqual(simulated,[anchor.hash,head.hash]);
        checkProofs();
        const calls=p.opFees?[...feeCalls.keys()]:[];
        assert.deepEqual(oracleCalls,[...calls,...calls]);
      }
    }
    await run();
    const missingLayout=structuredClone(chain);
    delete missingLayout.pools[0].execution.directV2Router.tokenStorageLayouts;
    await run('missingLayout',null,null,missingLayout);
    for(const fault of ['genesis','reorg','ignoredHash','executor','revoked','revert','anchorHeader','headHeader',
      'nativeProof','nonceProof','balanceProof','allowanceProof','ignoredCaller','ignoredFunding',
      'missingCaller','missingSlot','staleFunding']) await run(fault);
    if(p.opFees) for(const fault of ['upper','operator','estimate']) await run(fault);
    if(base)for(const fault of ['changedPointer','highPointer','changedCode','ignoredProxy','ignoredLogic',
      'ignoredCode','missingProxy','staleLogic','logicRuntime'])await run(fault);
    if(p.caller!=='0x0000000000000000000000000000000000000033'){
      const {ethers}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
      const wallet=new ethers.Wallet(ethers.utils.id('xone-direct-v2-local-fixture-only'));
      assert(wallet.address.toLowerCase()===p.caller);
      const {type,chainId,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,to,value,data,accessList}=
        ethers.utils.parseTransaction(p.unsignedTransaction);
      const wire=await wallet.signTransaction({type,chainId,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,to,value,data,accessList});
      for(const fault of [null,'rollback','displaced','wrongParent','newHeadReorg','anchorRoot','priorRoot',
        'fundingDuringSign']) await run(fault,wire);
      if(base)await run('duringSign',wire);
      if(base)for(const phase of ['before','after']){
        await run('wrongMaxMode',wire,phase);
        await run(null,wire,phase);
      }
    }
  });
}
