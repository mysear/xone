import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {verifyDirectV2Wallet} from '../src/evm-wallet.js';
import {parseQuoteResponse} from '../src/model.js';
import {keccak256} from '../src/keccak.js';
import {directV2Codes} from './direct-v2-codes.js';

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
    const meta=chain.pools[0].execution.directV2Router;
    const f=p.fundingObservation,b=q.snapshotRef.block;
    const anchor={number:hex(b.number_or_slot),timestamp:hex(b.timestamp_ms/1000),hash:b.hash,
      parentHash:b.parent_hash,stateRoot:'0x'+word(7),gasLimit:hex(30000000),baseFeePerGas:hex(f.base_fee_per_gas)};
    const head={...anchor,number:hex(BigInt(anchor.number)+1n),timestamp:hex(BigInt(anchor.timestamp)+2n),
      hash:'0x'+word(119),parentHash:b.hash};
    const payload=p.unsignedTransaction.slice(2),len=word(payload.length/2);
    const feeCalls=new Map([
      [selector('getL1Fee(bytes)')+word(32)+len+payload.padEnd(Math.ceil(payload.length/64)*64,'0'),1001],
      [selector('getL1FeeUpperBound(uint256)')+len,2003],
      [selector('getOperatorFee(uint256)')+word(fees.gas_limit),307]
    ]);
    async function run(fault){
      const simulated=[],oracleCalls=[];
      let injected=false;
      const change=(when,bad,original)=>{
        if(when!==fault) return original;
        injected=true;
        return bad;
      };
      const provider={async request({method,params}){
        const [arg,tag]=params;
        if(method==='eth_chainId') return hex(chainId);
        if(method==='eth_getBlockByNumber'){
          if(arg==='0x0') return {number:arg,hash:change('genesis','0x'+word(42),meta.genesisHash)};
          if(arg===anchor.number) return anchor;
          if(arg==='latest') return head;
          if(arg===head.number) return change('reorg',{...head,hash:'0x'+word(42)},head);
        }
        if(method==='eth_getTransactionCount' && tag==='pending') return hex(f.pending_nonce);
        assert.equal(tag.requireCanonical,true);
        const latest=tag.blockHash===head.hash;
        if(!latest && tag.blockHash!==anchor.hash){
          if(fault==='ignoredHash' && method==='eth_call') return change(fault,'0x');
          throw Object.assign(new Error('unknown block'),{code:-32000});
        }
        if(method==='eth_getTransactionCount') return hex(f.pending_nonce);
        if(method==='eth_getBalance') return hex(f.native_balance);
        if(method==='eth_getCode'){
          if(arg===fields.caller) return '0x';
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
            if(arg.data==='0xdd62ed3e'+word(fields.caller)+word(p.executor.target))
              return '0x'+word(latest?change('revoked',0,f.allowance):f.allowance);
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
      const review=verifyDirectV2Wallet(provider,p,q,fields,chain,fees,()=>true);
      if(fault){
        await assert.rejects(review);
        assert(injected,fault);
      }else{
        assert.equal((await review).hash,head.hash);
        assert.deepEqual(simulated,[anchor.hash,head.hash]);
        const calls=p.opFees?[...feeCalls.keys()]:[];
        assert.deepEqual(oracleCalls,[...calls,...calls]);
      }
    }
    await run();
    for(const fault of ['genesis','reorg','ignoredHash','executor','revoked','revert']) await run(fault);
    if(p.opFees) for(const fault of ['upper','operator','estimate']) await run(fault);
  });
}
