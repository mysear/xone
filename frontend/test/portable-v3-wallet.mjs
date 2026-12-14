// Only an in-process Ganache test ledger may sign or mine here. The two
// read-only adapters share that ledger. The finalized tag is controlled.
import assert from 'node:assert/strict';
import {mkdir,readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {createRequire} from 'node:module';
import {reviewV3Approval,reviewV3QuoteApproval,reviewV3Receipt,reviewV3Witness,signV3Template,verifyV3WalletTemplate} from '../src/evm-wallet.js';
import {reviewApprovalReceipt,reviewApprovalWitness,validateApprovalPackage} from '../src/evm-approval-receipt.js';
import {v3BroadcastAllowed} from '../src/v3-policy.js';
import {encodeTransactionTemplate,v3BuildMatches} from '../src/model.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {hash} from './build-fixture.js';
import {canonicalGanacheBlock} from './ganache-receipts.mjs';

const {utils}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const current=()=>true;
const hex=n=>'0x'+BigInt(n).toString(16);
const proofChains=new Set([1,31337]);
function proofChainId(quote){
  const id=Number(quote.chainKey.slice(4));
  assert(proofChains.has(id) && quote.chainKey==='evm:'+id);
  return id;
}
const pinned=new Set(['eth_getBalance','eth_getCode','eth_getTransactionCount','eth_call']);
const usdc='0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48';
const weth='0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2';
const logic='0x43506849d7c04f9138d1a2050bbf3a0c054402dd';
const pointer='0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';

// Exercise only the deployment policy. Keep the default module unapproved
// and never pass its in-memory test replacement to the wallet.
async function checkPolicy(build,quote,chain){
  assert.equal(v3BroadcastAllowed(build,quote,chain),false);
  const file=new URL('../src/v3-policy.js',import.meta.url);
  const approved=[{chainKey:quote.chainKey,target:build.executor.target,codeSha256:build.executor.code_sha256}];
  const source=(await readFile(file,'utf8')).replace('const approved=[];','const approved='+JSON.stringify(approved)+';')
    .replace("'./model.js?v=v3-chain-scope'",JSON.stringify(new URL('./model.js?v=v3-chain-scope',file).href));
  const {v3BroadcastAllowed:allowed}=await import('data:text/javascript;base64,'+Buffer.from(source).toString('base64'));
  assert.equal(allowed(build,quote,chain),true);
  if(!proofChains.has(build.transactionContext.chain_id))return;
  const misplacedDai='5ce810033426a017721777f241665c27bdd4663ca8a1c27558b4b372a1731f4e';
  for(const token of [quote.executionBinding.sellToken,quote.executionBinding.buyToken]){
    for(const field of ['dependency','executor','pool','unknown','misplaced']){
      const [template,view]=structuredClone([build,chain]);
      const pool=view.pools.find(p=>p.poolId===template.legs[0].hops[0].pool_id);
      assert([pool.token0,pool.token1].includes(token));
      const pin=field==='misplaced'?misplacedDai:'1'.repeat(64);
      const all=field==='misplaced'||field==='unknown';
      if(all||field==='dependency')template.codeDependencies[token]=pin;
      if(all||field==='executor')template.executor.token_code_sha256[token]=pin;
      if(all||field==='pool')pool.execution.v3LocalBuild[token===pool.token0?'token0CodeSha256':'token1CodeSha256']=pin;
      assert.equal(allowed(template,quote,view),false,field);
    }
  }
}

// No template, execution trace or simulated allowance exists on this ledger.
// Translate EIP-1898 pins to the height of the actual Ganache quote block.
export async function checkUnapprovedV3Quote({g,quote,chain,spender,observedAllowance='0'}){
  const rpc=(method,...params)=>g.request({method,params});
  assert.match(await rpc('web3_clientVersion'),/^Ganache\//i);
  const id=proofChainId(quote);
  assert.equal(await rpc('eth_chainId'),hex(id));
  const {caller,sellToken,buyToken,recipient}=quote.executionBinding,anchor=quote.snapshotRef.block;
  const limit=quote.kind==='EXACT_IN'?quote.sellAmount:quote.maxSellAmount;
  assert(BigInt(observedAllowance)>=0n && BigInt(observedAllowance)<BigInt(limit));
  const reset=observedAllowance!=='0',amount=reset?'0':limit;
  const data=new utils.Interface(['function approve(address,uint256) returns (bool)'])
    .encodeFunctionData('approve',[spender,amount]);
  const proofs=new Set();
  let calls=0;
  const wallet={async request({method,params=[]}){
    if(method==='eth_requestAccounts')return rpc('eth_accounts');
    if(['eth_accounts','eth_chainId','eth_getBlockByNumber'].includes(method) ||
      (method==='eth_getTransactionCount' && params[1]==='pending'))return rpc(method,...params);
    assert(pinned.has(method)||method==='eth_getProof');
    const ref=params.at(-1);
    assert.equal(ref.requireCanonical,true);
    if(ref.blockHash!==anchor.hash){
      assert.equal(await rpc('eth_getBlockByHash',ref.blockHash,false),null);
      throw Object.assign(new Error('unknown block'),{code:-32000});
    }
    const tag=hex(anchor.number_or_slot);
    assert.equal((await rpc('eth_getBlockByNumber',tag,false)).hash,anchor.hash);
    if(method==='eth_getProof')proofs.add(params[0]);
    if(method==='eth_call'){
      if(params[0].to===sellToken){
        if(params[0].data===data)calls++;
      }else{
        assert.equal(buyToken,usdc);
        assert.equal(params[0].to,buyToken);
        assert.equal(params[0].data,'0x70a08231'+recipient.slice(2).padStart(64,'0'));
      }
    }
    return rpc(method,...params.slice(0,-1),tag);
  }};
  const approval=await reviewV3QuoteApproval(wallet,quote,chain,current);
  assert.deepEqual(validateApprovalPackage(approval),approval);
  assert.equal(approval.action,reset?'RESET':'APPROVE');
  assert.equal(approval.requiredInput,limit);
  assert.equal(approval.amount,amount);
  assert.equal(approval.observedAllowance,observedAllowance);
  assert.equal(approval.blockHash,anchor.hash);
  assert.deepEqual(approval.transaction,{chainId:hex(id),from:caller,to:sellToken,value:'0x0',data});
  assert.deepEqual(await reviewV3QuoteApproval(wallet,quote,chain,current,
    {number:approval.blockNumber,hash:approval.blockHash}),approval);
  assert.equal(calls,2);
  if([sellToken,buyToken].includes(usdc))assert(proofs.has(logic));
  for(const account of [caller,spender,sellToken,buyToken,
    ...quote.executionBinding.touchedPoolIds])assert(proofs.has(account));
  return approval;
}

function ledgerViews(rpc,id,from,to,quote,grantToken){
  const block=(tag,full=false)=>rpc('eth_getBlockByNumber',tag,full);
  // Derive keys independently of the wallet. Each of ApprovedToken, FiatToken
  // and WETH9 stores its allowance mapping immediately after its balances.
  const slot=(address,base)=>utils.keccak256(utils.defaultAbiCoder.encode(['address','uint256'],[address,base]));
  const {sellToken,buyToken,recipient}=quote?.executionBinding??{sellToken:grantToken};
  const base=token=>token===usdc?9:token===weth?3:0;
  const balances=quote?new Map([[sellToken,slot(from,base(sellToken))],
    [buyToken,slot(recipient,base(buyToken))]]):null;
  const allowanceKey=slot(to,slot(from,base(sellToken)+1));
  const allowanceCall=new utils.Interface(['function allowance(address,address) view returns (uint256)'])
    .encodeFunctionData('allowance',[from,to]);
  function node({onSign,preflight=false,wrongFee=false,wrongRoot=false,alternate,credit=0n,alterFull,inspectProof,
    offsetToken,inspectAllowance}={}){
    const original=hash=>alternate?.header.hash===hash?alternate.original:hash;
    return {async request({method,params=[]}){
      const [arg,tag]=params;
      if(method==='eth_requestAccounts'||method==='eth_accounts') return rpc('eth_accounts');
      if(method==='eth_signTransaction'){
        assert(onSign);
        onSign();
        return rpc(method,arg);
      }
      if(method==='eth_getBlockByNumber'){
        const header=await block(arg==='finalized'?'latest':arg,tag);
        if(wrongRoot && arg===hex(quote.snapshotRef.block.number_or_slot))
          return {...header,stateRoot:header.parentHash};
        if(alternate?.original===header.hash) return {...alternate.header};
        return header;
      }
      if(method==='eth_getBlockByHash'){
        assert(proofChains.has(id));
        assert.equal(tag,true);
        const full=await rpc(method,original(arg),true);
        if(alternate?.original===full.hash){
          for(const tx of full.transactions) tx.blockHash=arg;
          Object.assign(full,alternate.header,{transactions:full.transactions});
        }
        alterFull?.(full);
        return full;
      }
      if(method==='eth_getBlockReceipts'){
        assert(proofChains.has(id));
        const header=await rpc('eth_getBlockByHash',original(arg),false);
        assert.equal(header.hash,original(arg));
        return Promise.all(header.transactions.map(hash=>this.request({method:'eth_getTransactionReceipt',params:[hash]})));
      }
      if(pinned.has(method) || method==='eth_getProof'){
        if(method==='eth_getTransactionCount' && tag==='pending') return rpc(method,...params);
        const ref=params.at(-1);
        assert.equal(ref.requireCanonical,true);
        const key=original(ref.blockHash);
        const header=await rpc('eth_getBlockByHash',key,false);
        if(!header) throw Object.assign(new Error('unknown block'),{code:-32000});
        assert.equal((await block(header.number)).hash,key);
        if(method==='eth_getProof'){
          assert(proofChains.has(id));
          let keys=[];
          if(arg===logic)assert([sellToken,buyToken].includes(usdc));
          else if(arg===usdc && tag[0]===pointer)keys=[pointer];
          else if(grantToken){
            assert.equal(arg,grantToken);
            if(tag.length)keys=[allowanceKey];
          }else if(arg===sellToken)keys=[balances.get(arg),allowanceKey];
          else if(arg===buyToken && (!preflight || buyToken===usdc))keys=[balances.get(arg)];
          assert.deepEqual(tag,keys);
          const proof=await rpc(method,arg,tag,header.number);
          assert.equal(proof.storageProof.length,tag.length);
          for(const [i,k] of tag.entries())assert.equal(BigInt(proof.storageProof[i].key),BigInt(k));
          inspectProof?.(proof,arg,ref.blockHash);
          return proof;
        }
        if(inspectAllowance && method==='eth_call' && arg.to===sellToken && arg.data===allowanceCall){
          const value=await rpc(method,arg,header.number);
          return inspectAllowance(value,ref.blockHash);
        }
        if(offsetToken && method==='eth_call' && arg.to===offsetToken && arg.data.startsWith('0x70a08231'))
          return utils.hexZeroPad(hex(BigInt(await rpc(method,arg,header.number))+1n),32);
        if(alternate?.original===header.hash && method==='eth_getBalance' && arg===from)
          return hex(BigInt(await rpc(method,arg,header.number))+credit);
        return rpc(method,arg,header.number);
      }
      assert(['eth_chainId','eth_getTransactionReceipt','eth_getTransactionByHash'].includes(method));
      const result=await rpc(method,...params);
      if(alternate && result?.blockHash===alternate.original){
        result.blockHash=alternate.header.hash;
        for(const log of result.logs??[])log.blockHash=result.blockHash;
      }
      if(wrongFee && method==='eth_getTransactionReceipt')
        return {...result,effectiveGasPrice:hex(BigInt(result.effectiveGasPrice)+1n)};
      return result;
    }};
  }
  return {node,block,slot,balances,allowanceKey,allowanceCall};
}

async function grantLedger(g,owner,id){
  assert.equal(typeof g.getOptions,'function');
  const rpc=(method,...params)=>g.request({method,params});
  assert.match(await rpc('web3_clientVersion'),/^Ganache\//i);
  assert.equal(await rpc('eth_chainId'),hex(id));
  assert.equal((await rpc('eth_accounts'))[0],owner);
  return rpc;
}

// The isolated wallet selects its own gas and nonce for the exact exported
// call. Keep the signed transaction in Ganache, never in the report.
export async function mineV3Grant({g,approval,quote,chain}){
  const {owner,spender,token,amount,transaction,observedAllowance}=validateApprovalPackage(approval);
  const reset=approval.action==='RESET';
  assert.equal(approval.quoteId,quote.quoteId);
  assert.equal(approval.quoteBlockHash,quote.snapshotRef.block.hash);
  const id=proofChainId(quote);
  assert.equal(approval.chainKey,quote.chainKey);
  const rpc=await grantLedger(g,owner,id);
  const {node,block,allowanceKey}=ledgerViews(rpc,id,owner,spender,null,token);
  assert.equal((await block('latest')).hash,approval.blockHash);
  const allowance=async()=>{
    const word=await rpc('eth_getStorageAt',token,allowanceKey,'latest');
    return word==='0x'?'0':String(BigInt(word));
  };
  assert.equal(await allowance(),observedAllowance);
  const balance=async()=>BigInt(await rpc('eth_getBalance',owner,'latest'));
  const count=async()=>BigInt(await rpc('eth_getTransactionCount',owner,'latest'));
  const nonce=await count(),before=await balance();
  const hash=await rpc('eth_sendTransaction',{...transaction,type:'0x2',nonce:hex(nonce),
    gas:hex(100000),maxFeePerGas:hex(2000000000),maxPriorityFeePerGas:hex(1000000000)});
  const receipt=await rpc('eth_getTransactionReceipt',hash);
  assert.equal(receipt.status,'0x1');
  const feeWei=String(BigInt(receipt.gasUsed)*BigInt(receipt.effectiveGasPrice));
  assert.equal(before-await balance(),BigInt(feeWei));
  assert.equal(await count(),nonce+1n);
  assert.equal(await allowance(),amount);
  const one=await reviewApprovalReceipt(node(),approval,hash,current);
  assert.equal(one.status,'SUCCESS');
  assert.equal(one.feeWei,feeWei);
  assert.equal(one.blockAllowance,amount);
  assert.equal(one.currentAllowance,amount);
  const {blockHash,blockNumber}=one;
  assert.equal(blockHash,receipt.blockHash);
  assert.equal(BigInt(blockNumber),BigInt(approval.blockNumber)+1n);
  const both=await reviewApprovalWitness(node(),node(),approval,hash,current,null,true);
  assert.deepEqual(both,{...one,witness:true,coverage:'COVERED',checkpoint:{number:blockNumber,hash:blockHash}});
  // Rechecking the previous download against the new head must never
  // reproduce its terms. Only the orchestrator's fresh quote may proceed.
  const wallet=ledgerViews(rpc,id,owner,spender,quote).node({preflight:true});
  const rechecked=await reviewV3QuoteApproval(wallet,quote,chain,current,
    {number:approval.blockNumber,hash:approval.blockHash});
  if(reset){
    assert.equal(rechecked.action,'APPROVE');
    assert.equal(rechecked.amount,approval.requiredInput);
    assert.equal(rechecked.observedAllowance,'0');
    assert.equal(rechecked.blockHash,blockHash);
    assert.notEqual(rechecked.preparationHash,approval.preparationHash);
    assert.notEqual(rechecked.transaction.data,transaction.data);
  }else assert.equal(rechecked,null);
  return {hash,blockHash,blockNumber,nonce:String(nonce),feeWei};
}

export async function settleGrantedV3({g,build,quote,chain,mine}){
  const {from,to}=build.transaction;
  const id=proofChainId(quote);
  const rpc=await grantLedger(g,from,id);
  assert(await v3BuildMatches(build,quote,from,chain));
  const {node,block}=ledgerViews(rpc,id,from,to,quote);
  assert.equal((await block('latest')).hash,quote.snapshotRef.block.hash);
  assert.equal(await reviewV3QuoteApproval(node({preflight:true}),quote,chain,current),null);
  let prompts=0;
  const wallet=node({preflight:true,onSign:()=>assert.equal(++prompts,1)});
  const {signedTransaction,transactionHash}=await signV3Template(wallet,build,quote,chain,current);
  assert.equal(prompts,1);
  assert.equal(utils.keccak256(signedTransaction),transactionHash);
  assert.equal(await mine(signedTransaction,false),transactionHash);
  const one=await reviewV3Receipt(node(),build,quote,chain,transactionHash,current);
  assert.equal(one.status,'SUCCESS');
  assert.equal(one.spent,quote.consumedIn);
  assert.equal(one.received,quote.grossBuyAmount);
  assert.equal(one.allowanceBefore,build.approvalForMaximumInput.requiredInput);
  assert.equal(one.allowanceAfter,String(BigInt(one.allowanceBefore)-BigInt(one.spent)));
  assert.equal(one.unusedInput,one.allowanceAfter);
  const both=await reviewV3Witness(node(),node(),build,quote,chain,transactionHash,current);
  assert.deepEqual(both,{...one,coverage:'COVERED',prior:null,ancestry:{source:'RPC',links:0},
    checkpoint:{number:one.blockNumber,hash:one.blockHash}});
  // Even a correct swap receipt cannot replace authentication of the proxy
  // before execution and its delegate after execution on the witness node.
  const {sellToken,buyToken}=quote.executionBinding;
  if([sellToken,buyToken].includes(usdc)){
    for(const [target,at] of [[usdc,quote.snapshotRef.block.hash],[logic,one.blockHash]]){
      let changed=false;
      const witness=node({inspectProof:(proof,address,hash)=>{
        if(address!==target || hash!==at)return;
        if(address===usdc){
          const [row]=proof.storageProof;
          if(!row || BigInt(row.key)!==BigInt(pointer))return;
          row.value='0x1';
        }else proof.codeHash=transactionHash;
        changed=true;
      }});
      await assert.rejects(reviewV3Witness(node(),witness,build,quote,chain,transactionHash,current));
      assert(changed);
    }
  }
  return one;
}

export async function checkPortableV3Wallet({g,build,quote,chain,mine,balances:readBalances}){
  const rpc=(method,...params)=>g.request({method,params});
  const {from,to}=build.transaction;
  const {chain_id:id}=build.transactionContext;
  const prove=proofChains.has(id);
  assert(prove || [137,43114].includes(id));
  assert.equal(quote.chainKey,'evm:'+id);
  assert.equal(typeof g.getOptions,'function');
  assert.match(await rpc('web3_clientVersion'),/^Ganache\//i);
  assert.equal(await rpc('eth_chainId'),hex(id));
  assert(await v3BuildMatches(build,quote,from,chain));
  await checkPolicy(build,quote,chain);
  const reject=async mutate=>{
    const {buildHash,...body}=structuredClone(build);
    mutate(body);
    assert.equal(await v3BuildMatches({...body,buildHash:hash(body)},quote,from,chain),false);
  };
  await reject(b=>{b.transactionContext.chain_id=id===1?137:1;});
  await reject(b=>{b.simulatorVersion=prove?'provided-local-state/polygon-v3-local-shanghai-subset-v1':
    'provided-local-state/uniswap-v3-swap-router-v4';});
  await reject(b=>{b.transaction.to=from;});
  if(!prove){
    await reject(b=>{b.executionEnvironment.fork='cancun';});
    await reject(b=>{b.executionEnvironment.parent_beacon_block_root=b.sourceAnchor.state_root;});
    await reject(b=>{b.executionEnvironment.block_number++;});
    await reject(b=>{b.executionEnvironment.block_hash=b.sourceAnchor.genesis_hash;});
    await reject(b=>{b.sourceAnchor.block_hash=b.sourceAnchor.parent_hash;});
    const view=structuredClone(chain);
    for(const pool of view.pools) delete pool.execution.localSimulationModel;
    assert.equal(await v3BuildMatches(build,quote,from,view),false);
  }
  const {sellToken,buyToken,recipient}=quote.executionBinding;
  const {node,block,slot,balances,allowanceKey,allowanceCall}=ledgerViews(rpc,id,from,to,quote);
  const sign=wallet=>signV3Template(wallet,build,quote,chain,current);
  const addresses=new Set([from,to,build.executor.factory,...Object.keys(build.codeDependencies)]);
  const head=await block('latest');
  async function checkApproval(action,quoteOnly){
    const limit=BigInt(build.approvalForMaximumInput.requiredInput);
    const observed=action==='RESET'?limit-1n:0n;
    const amount=action==='RESET'?0n:limit;
    const snap=await rpc('evm_snapshot');
    try{
      // Change only the live allowance. The build and historical approval
      // stay untouched, including the payer's swap nonce.
      if(action!=='SUFFICIENT')
        await rpc('evm_setAccountStorageAt',sellToken,allowanceKey,utils.hexZeroPad(hex(observed),32));
      let live=await block('latest');
      const reads=[],proofs=new Set();
      const peer=node({preflight:true,inspectProof:(_,address,hash)=>{
        assert.equal(hash,live.hash);
        proofs.add(address);
      }});
      const provider={async request({method,params=[]}){
        const row={method,params};
        reads.push(row);
        if(method==='eth_call')assert.equal(params[0].to,sellToken);
        try{
          row.result=await peer.request({method,params});
          return row.result;
        }catch(error){
          assert.equal(error.code,-32000);
          row.error={code:error.code,message:error.message};
          throw error;
        }
      }};
      // Only the test oracle sees the independently built swap. The quote
      // path must derive the exact same spender, limit and route on its own.
      const review=(wallet,before)=>quoteOnly?reviewV3QuoteApproval(wallet,quote,chain,current,before):
        reviewV3Approval(wallet,build,quote,chain,current,before);
      const approval=await review(provider);
      assert.deepEqual(proofs,addresses);
      if(action==='SUFFICIENT')assert.equal(approval,null);
      else{
        assert.deepEqual(validateApprovalPackage(approval),approval);
        assert.equal(approval.action,action);
        if(quoteOnly)assert.notEqual(approval.preparationHash,build.buildHash);
        else assert.equal(approval.preparationHash,build.buildHash);
        assert.equal(approval.bindingHash,build.bindingHash);
        assert.equal(approval.executionAdapterVersion,build.executionAdapterVersion);
        assert.equal(approval.observedAllowance,String(observed));
        assert.equal(approval.requiredInput,String(limit));
        assert.equal(approval.amount,String(amount));
        assert.equal(approval.blockHash,live.hash);
        const abi=new utils.Interface(['function approve(address,uint256) returns (bool)']);
        const data=abi.encodeFunctionData('approve',[to,amount]);
        assert.deepEqual(approval.transaction,{from,to:sellToken,value:'0x0',data,chainId:hex(id)});
        const before={number:approval.blockNumber,hash:approval.blockHash};
        assert.deepEqual(await review(provider,before),approval);
        assert.equal(reads.filter(r=>r.result && r.method==='eth_call' && r.params[0].data===data).length,2);
        await assert.rejects(review(peer,{...before,hash:head.hash}));
        const faults=['allowance','simulation'];
        if(quoteOnly && action==='APPROVE')faults.push('pending','proof');
        for(const fault of faults){
          let changed=false;
          await assert.rejects(review({async request(req){
            const result=await peer.request(req);
            if(fault==='pending' && req.method==='eth_getTransactionCount' && req.params[1]==='pending'){
              changed=true;
              return hex(BigInt(result)+1n);
            }
            if(fault==='proof' && req.method==='eth_getProof' && req.params[0]===sellToken){
              changed=true;
              result.storageProof[1].key=balances.get(sellToken);
            }
            if((fault==='simulation'||fault==='allowance') && req.method==='eth_call' &&
                req.params[0].data===(fault==='simulation'?data:allowanceCall)){
              changed=true;
              return utils.hexZeroPad(hex(fault==='simulation'?0n:observed+1n),32);
            }
            return result;
          }}));
          assert(changed);
        }
      }
      const fixtures=process.env.XONE_V3_APPROVAL_FIXTURES;
      // Keep the existing Ethereum paths and record each chain only once.
      if(fixtures && sellToken<buyToken && build.transactionContext.max_priority_fee_per_gas===undefined){
        const dir=id===1?fixtures:join(fixtures,String(id));
        await mkdir(dir,{recursive:true});
        const record=(name,result)=>writeFile(join(dir,(quoteOnly?'QUOTE-':'')+quote.kind+'-'+name+'.json'),
          encodeTransactionTemplate({quote,...(quoteOnly?{}:{build}),chain,reads,approval:result}),{flag:'wx'});
        await record(action,approval);
        if(quote.kind==='EXACT_OUT' && action==='RESET'){
          // Another transaction has satisfied the limit. Prove the new state
          // at a child of the reviewed head, keeping the original swap nonce.
          await rpc('evm_setAccountStorageAt',sellToken,allowanceKey,utils.hexZeroPad(hex(limit),32));
          live=await block('latest');
          assert.equal(live.parentHash,approval.blockHash);
          assert.equal(BigInt(live.number),BigInt(approval.blockNumber)+1n);
          reads.length=0;
          proofs.clear();
          const next=await review(provider,{number:approval.blockNumber,hash:approval.blockHash});
          assert.equal(next,null);
          assert.deepEqual(proofs,addresses);
          await record('CHANGED',next);
        }
      }
    }finally{
      assert(await rpc('evm_revert',snap));
      assert.equal((await block('latest')).hash,head.hash);
    }
  }
  let prompts=0;
  const proofReads=[new Set(),new Set()];
  const wallet=node({preflight:true,onSign:()=>assert.equal(++prompts,1),inspectProof:(proof,address,hash)=>{
    assert.equal(hash,head.hash);
    proofReads[prompts].add(address);
  }});
  if(prove){
    for(const mutate of [
      q=>{q.validity.expiresAtMs=Date.now()-1000;},
      q=>{q.executionBinding.caller=to;},
      q=>{q.planHash='0'.repeat(64);},
      q=>{q.routes[0].amount_in=String(BigInt(q.routes[0].amount_in)+1n);},
      q=>{q.maxSellAmount=String(BigInt(q.maxSellAmount??q.sellAmount)+1n);}
    ]){
      const altered=structuredClone(quote);
      mutate(altered);
      let contacted=false;
      await assert.rejects(reviewV3QuoteApproval({async request(){contacted=true;}},altered,chain,current));
      assert.equal(contacted,false,'invalid quotes must be rejected before connecting the wallet');
    }
    for(const action of ['SUFFICIENT','RESET','APPROVE']){
      await checkApproval(action,true);
      await checkApproval(action,false);
    }
    const checked=await verifyV3WalletTemplate(wallet,build,quote,chain,current);
    assert.equal(checked.hash,head.hash);
    assert.deepEqual(proofReads[0],addresses);
    proofReads[0].clear();
    // Keep balance and allowance above the required limit. Only an exact
    // proof check can reject these altered reads before prompting the user.
    for(const fault of ['payer','pool','balance','allowance','ignoredPin','header','reread','afterSign']){
      let signed=0,changed=false,proofSeen=false;
      const peer=node({preflight:true,onSign:()=>assert.equal(++signed,1),inspectProof:(proof,address)=>{
        proofSeen=true;
        if(fault==='payer' && address===from){
          proof.balance=hex(BigInt(proof.balance)+1n);
          changed=true;
        }
        if(fault==='pool' && address===quote.executionBinding.touchedPoolIds[0]){
          proof.codeHash=head.stateRoot;
          changed=true;
        }
        if(address===sellToken && (fault==='balance'||fault==='allowance'||(fault==='afterSign' && signed))){
          const row=proof.storageProof[fault==='balance'?0:1];
          row.value=hex(BigInt(row.value)+1n);
          changed=true;
        }
      }});
      await assert.rejects(sign({async request(req){
        const {method,params}=req;
        if(fault==='ignoredPin' && method==='eth_getProof' && params[0]===sellToken &&
            params.at(-1).blockHash!==head.hash){
          changed=true;
          return rpc(method,sellToken,params[1],head.number);
        }
        const value=await peer.request(req);
        if(method==='eth_getBlockByNumber' && value.hash===head.hash &&
            (fault==='header'||(fault==='reread' && proofSeen && params[0]===head.number))){
          changed=true;
          return {...value,transactionsRoot:head.stateRoot};
        }
        return value;
      }}));
      assert(changed,fault);
      assert.equal(signed,fault==='afterSign'?1:0,fault);
    }
  }else{
    await assert.rejects(sign(node({wrongRoot:true,onSign:()=>prompts++})));
    assert.equal(prompts,0);
  }
  const {signedTransaction,transactionHash}=await sign(wallet);
  assert.equal(prompts,1);
  for(const reads of proofReads)assert.deepEqual(reads,prove?addresses:new Set());
  assert.equal(utils.keccak256(signedTransaction),transactionHash);
  assert.equal(utils.parseTransaction(signedTransaction).chainId,id);
  const single=w=>reviewV3Receipt(w,build,quote,chain,transactionHash,current);
  const pairedReview=(a,b,point=null)=>reviewV3Witness(a,b,build,quote,chain,transactionHash,current,null,point);
  async function checkMissing(){
    const absent={status:'PENDING',hash:transactionHash,observation:'UNKNOWN'};
    const paired={coverage:null,checkpoint:null,prior:null};
    assert.deepEqual(await single(node()),absent);
    assert.deepEqual(await pairedReview(node(),node()),{...absent,...paired});
    const snap=await rpc('evm_snapshot');
    try{
      // Spend this nonce on a transfer in a disposable branch. The signed
      // swap never enters the VM until this branch has been discarded.
      const other=await rpc('eth_sendTransaction',{from,to:from,value:'0x0',gas:'0x5208',nonce:hex(build.transactionContext.nonce)});
      assert.notEqual(other,transactionHash);
      const included=await block('latest');
      assert.equal(included.parentHash,head.hash);
      assert.deepEqual(included.transactions,[other]);
      const consumed={...absent,observation:'NONCE_CONSUMED'};
      const replaced={...consumed,replacement:{transactionHash:other,
        blockNumber:String(BigInt(included.number)),blockHash:included.hash}};
      assert.deepEqual(await single(node()),replaced);
      const reads=[new Set(),new Set()];
      const tracked=i=>node({inspectProof:(_,address,hash)=>{
        assert.equal(address,from);
        reads[i].add(hash);
      }});
      assert.deepEqual(await pairedReview(tracked(0),tracked(1)),{...replaced,...paired});
      for(const seen of reads)assert.deepEqual(seen,new Set([head.hash,included.hash]));
      // The RPC sender projections are not part of either trie. If a peer
      // reports no matching sender, do not infer a replacement from nonce
      // alone. Two peers must agree on whether a candidate was found.
      const noCandidate=()=>{
        const peer=node({alterFull:full=>{full.transactions[0].from=to;}});
        return {async request(req){
          const value=await peer.request(req);
          if(req.method==='eth_getBlockReceipts')value[0].from=to;
          return value;
        }};
      };
      assert.deepEqual(await single(noCandidate()),consumed);
      assert.deepEqual(await pairedReview(noCandidate(),noCandidate()),{...consumed,...paired});
      await assert.rejects(pairedReview(node(),noCandidate()));
      for(const fault of ['nonce','parentProof','signature','receipt','reread']){
        let changed=false;
        const peer=node({inspectProof:(proof,_,at)=>{
          if(fault==='nonce' && at===included.hash){
            proof.nonce=hex(BigInt(proof.nonce)+1n);
            changed=true;
          }
          if(fault==='parentProof' && at===head.hash){
            proof.accountProof=[];
            changed=true;
          }
        },alterFull:full=>{
          if(fault!=='signature')return;
          full.transactions[0].s=hex(BigInt(full.transactions[0].s)^1n);
          changed=true;
        }});
        const bad={async request(req){
          const value=await peer.request(req);
          if(fault==='receipt' && req.method==='eth_getBlockReceipts'){
            changed=true;
            value[0].status='0x0';
          }
          if(fault==='reread' && req.method==='eth_getBlockByNumber' && req.params[0]===included.number){
            changed=true;
            return {...value,transactionsRoot:head.stateRoot};
          }
          return value;
        }};
        await assert.rejects(fault==='nonce'?single(bad):pairedReview(node(),bad));
        assert(changed,fault);
      }
      // Exercise the search boundary once. More distant nonce consumption
      // stays inconclusive rather than naming a transaction beyond the cap.
      if(quote.kind==='EXACT_IN' && sellToken<buyToken){
        for(let i=0;i<15;i++)await rpc('evm_mine');
        assert.deepEqual(await single(node()),replaced);
        await rpc('evm_mine');
        assert.deepEqual(await single(node()),consumed);
      }
    }finally{
      assert(await rpc('evm_revert',snap));
    }
    assert.equal((await block('latest')).hash,head.hash);
    assert.deepEqual(await single(node()),absent);
  }
  if(prove)await checkMissing();
  async function replayHeader(original,receipt,signedHex=signedTransaction){
    const fullBlock=await rpc('eth_getBlockByHash',original.hash,true);
    return canonicalGanacheBlock({chainId:hex(id),block:original,fullBlock,rows:[receipt],index:0,signedHex}).block;
  }
  // Sign the same swap with the same nonce in a disposable branch. The
  // original build and signature never change, even after observing a fill.
  const replacements=[];
  async function checkRepriced(reverted){
    const snapshot=await rpc('evm_snapshot'),miner=await rpc('eth_coinbase');
    const c=build.transactionContext,typed=c.max_priority_fee_per_gas!==undefined;
    const beneficiary=sellToken<buyToken;
    try{
      if(beneficiary)assert(await rpc('miner_setEtherbase',from));
      const before=await readBalances();
      const price=typed?{type:'0x2',maxFeePerGas:hex(4000000000),maxPriorityFeePerGas:hex(3000000000),accessList:[]}:
        {type:'0x0',gasPrice:hex(50000000000)};
      const raw=await rpc('eth_signTransaction',{from,to,data:build.transaction.data,value:'0x0',chainId:hex(id),
        gas:hex(c.gas_limit),nonce:hex(c.nonce),...price});
      const hash=utils.keccak256(raw);
      assert.equal(utils.parseTransaction(raw).chainId,id);
      assert.notEqual(hash,transactionHash);
      assert.equal(await rpc('eth_sendRawTransaction',raw),hash);
      const receipt=await rpc('eth_getTransactionReceipt',hash),after=await readBalances();
      assert.equal(receipt.status,reverted?'0x0':'0x1');
      const original=await block(receipt.blockNumber);
      let header=original;
      if(reverted){
        await assert.rejects(single(node()),/交易、回执或区块头与收录区块不一致/);
        header=await replayHeader(original,receipt,raw);
        assert.notEqual(header.hash,original.hash);
      }
      const peer=()=>node({alternate:reverted?{original:original.hash,header}:undefined});
      const result=await single(peer()),r=result.replacementReceipt;
      assert.equal(result.status,'PENDING');
      assert.equal(result.hash,transactionHash);
      assert.equal(result.observation,'NONCE_CONSUMED');
      assert.deepEqual(result.replacement,{transactionHash:hash,blockHash:header.hash,blockNumber:String(BigInt(header.number))});
      assert.equal(r.hash,hash);
      assert.equal(r.blockHash,header.hash);
      assert.equal(r.status,reverted?'REVERTED':'SUCCESS');
      const used=BigInt(receipt.gasUsed),base=BigInt(header.baseFeePerGas),effective=BigInt(receipt.effectiveGasPrice);
      assert.equal(effective,typed?base+BigInt(price.maxPriorityFeePerGas):BigInt(price.gasPrice));
      assert.equal(r.feeWei,String(used*effective));
      assert.equal(r.originalGasBudgetWei,String(BigInt(c.gas_limit)*BigInt(c.gas_price)));
      for(const field of typed?['maxFeePerGas','maxPriorityFeePerGas']:['gasPrice'])
        assert.equal(r[field],String(BigInt(price[field])));
      assert.equal(r.payerNetDebitWei,beneficiary?String(used*base):undefined);
      assert.equal(r.payerNetDebitWei??r.feeWei,String(before[3]-after[3]));
      assert.equal(r.spent,String(before[0]-after[0]));
      assert.equal(r.received,String(after[1]-before[1]));
      assert.equal(r.allowanceBefore,String(before[2]));
      assert.equal(r.allowanceAfter,String(after[2]));
      assert.equal(r.spent,reverted?'0':quote.consumedIn);
      assert.equal(r.received,reverted?'0':quote.grossBuyAmount);
      assert.equal(r.inputLimit,build.approvalForMaximumInput.requiredInput);
      assert.equal(r.unusedInput,String(BigInt(r.inputLimit)-BigInt(r.spent)));
      const expectedWitness=(end,links)=>({coverage:'COVERED',
        checkpoint:{number:String(BigInt(end.number)),hash:end.hash},ancestry:{source:'RPC',links}});
      const expectedPair=witness=>({...result,coverage:null,checkpoint:null,prior:null,replacementReceipt:{...r,...witness}});
      assert(!Object.hasOwn(r,'coverage') && !Object.hasOwn(r,'checkpoint') && !Object.hasOwn(r,'ancestry'));
      const both=await pairedReview(peer(),peer());
      assert.deepEqual(both,expectedPair(expectedWitness(header,0)));
      const {coverage,checkpoint,ancestry}=both.replacementReceipt;
      const point={blockNumber:r.blockNumber,blockHash:r.blockHash};
      await assert.rejects(pairedReview(peer(),peer(),{...point,blockHash:header.parentHash}));
      await assert.rejects(reviewV3Receipt(peer(),build,quote,chain,hash,current));
      // Both fixtures deploy the same contracts. Matching addresses cannot
      // make a receipt from the other signing domain a valid witness.
      const otherChain=peer();
      await assert.rejects(pairedReview(peer(),{async request(req){
        return req.method==='eth_chainId'?hex(id===1?31337:1):otherChain.request(req);
      }}));
      let reads=0;
      const bad=peer();
      await assert.rejects(pairedReview(peer(),{async request(req){
        const value=await bad.request(req);
        if(req.method==='eth_getTransactionReceipt' && req.params[0]===hash && ++reads===2)
          return {...value,effectiveGasPrice:hex(effective+1n)};
        return value;
      }}));
      assert.equal(reads,2);
      if(process.env.XONE_V3_REPRICE_BROWSER==='1' && beneficiary && quote.kind==='EXACT_IN'){
        const {reviewRepricedBrowser}=await import('./v3-repriced-browser.mjs');
        await reviewRepricedBrowser({build,quote,chain,transactionHash,node:peer,result});
        console.log('V3 repriced browser verified',price.type,r.status,quote.chainKey);
      }
      replacements.push({kind:quote.kind,sellToken,buyToken,transactionHash,type:price.type,beneficiary,
        ganacheBlockHash:original.hash,baseFeePerGas:String(base),gasUsed:String(used),effectiveGasPrice:String(effective),
        before:before.map(String),after:after.map(String),result,witness:{coverage,checkpoint,ancestry}});
      if(!reverted && beneficiary && quote.kind==='EXACT_IN'){
        // Once the replacement falls outside automatic discovery, the saved
        // block can locate it but cannot stand in for its signature or receipt.
        for(let i=1;i<=17;i++)await rpc('evm_mine',Number(BigInt(header.timestamp))+i);
        const end=await block('latest');
        const missing=await pairedReview(peer(),peer());
        assert.equal(missing.observation,'NONCE_CONSUMED');
        assert.equal(missing.replacement,undefined);
        assert.equal(missing.replacementReceipt,undefined);
        assert.deepEqual(await pairedReview(peer(),peer(),point),expectedPair(expectedWitness(end,17)));
      }
    }finally{
      if(beneficiary)assert(await rpc('miner_setEtherbase',miner));
      assert(await rpc('evm_revert',snapshot));
    }
  }
  // Give the payer the actual priority fee in an isolated mining branch.
  // A forged balance adjustment would disagree with the account trie.
  async function asMiner(reverted){
    const snap=await rpc('evm_snapshot'),miner=await rpc('eth_coinbase');
    try{
      assert(await rpc('miner_setEtherbase',from));
      assert.equal(await rpc('eth_sendRawTransaction',signedTransaction),transactionHash);
      const receipt=await rpc('eth_getTransactionReceipt',transactionHash);
      assert.equal(receipt.status,reverted?'0x0':'0x1');
      const original=await block(receipt.blockNumber);
      assert.equal(original.miner,from);
      const header=await replayHeader(original,receipt);
      const result=await single(node({alternate:{original:original.hash,header}}));
      assert.equal(result.blockHash,header.hash);
      return result;
    }finally{
      assert(await rpc('miner_setEtherbase',miner));
      assert(await rpc('evm_revert',snap));
    }
  }
  async function settle(reverted){
    if(prove)await checkRepriced(reverted);
    const beneficiary=prove?await asMiner(reverted):null;
    assert.equal(await mine(signedTransaction,reverted),transactionHash);
    const receipt=await rpc('eth_getTransactionReceipt',transactionHash);
    assert.equal(receipt.status,reverted?'0x0':'0x1');
    const original=await block(receipt.blockNumber);
    let mined=original;
    if(prove && reverted){
      // Ganache commits a noncanonical zero status. Reject that exact block
      // before replaying the same EVM outcome under a canonical receipt root.
      await assert.rejects(single(node()),/交易、回执或区块头与收录区块不一致/);
      await assert.rejects(reviewV3Witness(node(),node(),build,quote,chain,transactionHash,current));
      mined=await replayHeader(original,receipt);
      assert.notEqual(mined.hash,original.hash);
    }
    const ledger=options=>node({alternate:mined===original?undefined:{original:original.hash,header:mined},...options});
    const paired=w=>reviewV3Witness(ledger(),w,build,quote,chain,transactionHash,current);
    const observed=[new Set(),new Set(),new Set()];
    const calls=[new Set(),new Set(),new Set()];
    const allowanceAt=hash=>reverted?0n:1000000000n-(hash===mined.parentHash?0n:BigInt(quote.consumedIn));
    const tracked=i=>ledger({inspectAllowance:(value,hash)=>{
      assert.equal(BigInt(value),allowanceAt(hash));
      calls[i].add(hash);
      return value;
    },inspectProof:(proof,address,hash)=>{
      if(address===buyToken || address===sellToken){
        const atParent=hash===mined.parentHash;
        const value=address===buyToken ? (atParent || reverted?0n:BigInt(quote.grossBuyAmount)) :
          1000000000n-(atParent || reverted?0n:BigInt(quote.consumedIn));
        assert.equal(BigInt(proof.storageProof[0].value),value);
        if(address===sellToken)assert.equal(BigInt(proof.storageProof[1].value),allowanceAt(hash));
      }
      observed[i].add(hash+address);
    }});
    const one=await single(tracked(0));
    const both=await reviewV3Witness(tracked(1),tracked(2),build,quote,chain,transactionHash,current);
    const expected=new Set(prove?[mined.parentHash,mined.hash].flatMap(h=>Array.from(addresses,a=>h+a)):[]);
    for(const reads of observed)assert.deepEqual(reads,expected);
    for(const reads of calls)assert.deepEqual(reads,new Set(prove?[mined.parentHash,mined.hash]:[]));
    if(prove){
      assert.equal(one.allowanceBefore,String(allowanceAt(mined.parentHash)));
      assert.equal(one.allowanceAfter,String(allowanceAt(mined.hash)));
    }
    assert.deepEqual(both,{...one,coverage:'COVERED',prior:null,...(prove?{ancestry:{source:'RPC',links:0}}:{}),
      checkpoint:{number:String(BigInt(receipt.blockNumber)),hash:mined.hash}});
    if(prove && !reverted){
      const snap=await rpc('evm_snapshot');
      try{
        for(let i=1;i<=3;i++)await rpc('evm_mine',Number(BigInt(mined.timestamp))+i);
        const end=await block('latest');
        assert.deepEqual(await paired(ledger()),{...both,ancestry:{source:'RPC',links:3},
          checkpoint:{number:String(BigInt(end.number)),hash:end.hash}});
        // Both peers advertise the same finalized hash and tampered interior
        // header. Their agreement cannot substitute for the hash and links.
        for(const field of ['parentHash','stateRoot']){
          let changed=false;
          const middle=hex(BigInt(mined.number)+2n);
          const forged=()=>{
            const p=ledger();
            return {async request(req){
              const value=await p.request(req);
              if(req.method!=='eth_getBlockByNumber'||req.params[0]!==middle)return value;
              changed=true;
              return {...value,[field]:head.hash};
            }};
          };
          await assert.rejects(pairedReview(forged(),forged()));
          assert(changed,field);
        }
      }finally{
        assert(await rpc('evm_revert',snap));
      }
    }
    assert.equal(one.status,reverted?'REVERTED':'SUCCESS');
    assert.equal(one.spent,reverted?'0':quote.consumedIn);
    assert.equal(one.received,reverted?'0':quote.grossBuyAmount);
    assert.equal(one.unusedInput,String(BigInt(build.approvalForMaximumInput.requiredInput)-BigInt(one.spent)));
    assert.equal(one.feeWei,String(BigInt(receipt.effectiveGasPrice)*BigInt(receipt.gasUsed)));
    // Controlled alternate observation for a payer that receives the tip.
    // Keep the real mined results separate from this accounting check.
    const net=BigInt(mined.baseFeePerGas)*BigInt(receipt.gasUsed);
    const credit=BigInt(one.feeWei)-net;
    assert(credit>0n);
    function alternateHeader(changes){
      const header={...mined,...changes};
      if(prove)header.hash=evmHeaderHash(hex(id),header);
      return {original:original.hash,header};
    }
    const alternate=alternateHeader({miner:from});
    const aliased=beneficiary??await single(node({alternate,credit}));
    assert.deepEqual(aliased,{...one,blockHash:beneficiary?.blockHash??alternate.header.hash,payerNetDebitWei:String(net)});
    await assert.rejects(single(node({alternate})));
    if(prove){
      await assert.rejects(single(node({alternate,credit})));
      for(const [at,change] of [
        [mined.parentHash,row=>{row.key=slot(from,slot(to,1));}],
        [mined.hash,row=>{row.value=hex(BigInt(row.value)+1n);}],
        [mined.parentHash,row=>{row.proof=[];}]
      ]){
        let touched=false;
        const bad=ledger({inspectProof:(proof,token,hash)=>{
          if(token!==sellToken || hash!==at)return;
          change(proof.storageProof[1]);
          touched=true;
        }});
        await assert.rejects(paired(bad));
        assert(touched);
      }
      // Both providers agree on the same false absolute amount. The delta
      // is unchanged, including on rollback, so proof verification is essential.
      const shifted=value=>utils.hexZeroPad(hex(BigInt(value)+1n),32);
      await assert.rejects(single(ledger({inspectAllowance:shifted})));
      const peer=()=>ledger({inspectAllowance:shifted,inspectProof:(proof,token)=>{
        if(token!==sellToken)return;
        const row=proof.storageProof[1];
        row.value=hex(BigInt(row.value)+1n);
      }});
      await assert.rejects(reviewV3Witness(peer(),peer(),build,quote,chain,transactionHash,current));
      for(const [token,hash,change] of [
        [sellToken,mined.parentHash,row=>{row.key=slot(recipient,0);}],
        [buyToken,mined.parentHash,row=>{row.proof=[];}],
        [sellToken,mined.hash,row=>{row.value=hex(BigInt(row.value)+1n);}],
        [buyToken,mined.hash,row=>{row.proof[0]=utils.keccak256(row.proof[0]);}]
      ]){
        let touched=false;
        const bad=ledger({inspectProof:(proof,address,at)=>{
          if(address!==token || at!==hash)return;
          change(proof.storageProof[0]);
          touched=true;
        }});
        await assert.rejects(token===sellToken?single(bad):paired(bad));
        assert(touched);
      }
      // Identical offsets at both heights preserve the transfer delta. A
      // matching forged proof value must still fail against the trie path.
      for(const token of balances.keys()){
        await assert.rejects(single(ledger({offsetToken:token})));
        let touched=false;
        const peer=()=>ledger({offsetToken:token,inspectProof:(proof,address)=>{
          if(address!==token)return;
          const row=proof.storageProof[0];
          row.value=hex(BigInt(row.value)+1n);
          touched=true;
        }});
        await assert.rejects(reviewV3Witness(peer(),peer(),build,quote,chain,transactionHash,current));
        assert(touched);
      }
      for(const [target,hash,field] of [[from,mined.parentHash,'nonce'],[from,mined.hash,'balance'],
        [to,mined.hash,'codeHash'],[build.executor.factory,mined.parentHash,'accountProof'],
        [quote.executionBinding.sellToken,mined.hash,'codeHash']]){
        let touched=false;
        const tampered=ledger({inspectProof:(proof,address,at)=>{
          if(target!==address || hash!==at)return;
          touched=true;
          if(field==='accountProof')proof.accountProof=[];
          else if(field==='codeHash')proof.codeHash=utils.keccak256('0x');
          else proof[field]=hex(BigInt(proof[field])+1n);
        }});
        await assert.rejects(target===from?single(tampered):paired(tampered));
        assert(touched);
      }
      // Both peers agree on a self-consistent header. Only reconstruction
      // from the actual transaction or receipt can refute each wrong root.
      for(const key of ['transactionsRoot','receiptsRoot']){
        const bad=alternateHeader({[key]:mined.stateRoot});
        const peer=()=>node({alternate:bad});
        await assert.rejects(single(peer()));
        await assert.rejects(reviewV3Witness(peer(),peer(),build,quote,chain,transactionHash,current));
      }
      // Only the witness supplies different signed bytes under the same hash.
      let changed=false;
      await assert.rejects(paired(ledger({alterFull:full=>{
        changed=true;
        full.transactions[0].input+='00';
      }})));
      assert(changed);
      // A parent with a changed root cannot match the stored parent hash.
      // The execution header must also survive a second canonical read.
      for(const parent of [true,false]){
        const peer=ledger();
        let reads=0;
        await assert.rejects(single({async request(req){
          const value=await peer.request(req);
          if(req.method==='eth_getBlockByNumber' && value.hash===(parent?mined.parentHash:mined.hash)){
            if(++reads>1 || parent)return {...value,receiptsRoot:mined.stateRoot};
          }
          return value;
        }}));
        assert(reads>=(parent?1:2));
      }
    }
    await assert.rejects(paired(ledger({wrongFee:true})));
    if(!prove) await assert.rejects(paired(node({wrongRoot:true})));
    return mined===original?both:{...both,ganacheBlockHash:original.hash,canonicalReceiptReplay:true};
  }

  // Alter only the synthetic token's allowance mapping. The sender nonce
  // remains unchanged, so both branches consume the same signed bytes.
  if(prove){
    // ApprovedToken decrements even a maximum allowance. Isolate this
    // branch from both the unmodified successful run and the zero rollback.
    const maximum=(1n<<256n)-1n,snapshot=await rpc('evm_snapshot');
    try{
      await rpc('evm_setAccountStorageAt',sellToken,allowanceKey,hex(maximum));
      assert.equal(await rpc('eth_sendRawTransaction',signedTransaction),transactionHash);
      const high=await single(node());
      assert.equal(high.status,'SUCCESS');
      assert.equal(high.allowanceBefore,String(maximum));
      assert.equal(high.allowanceAfter,String(maximum-BigInt(quote.consumedIn)));
    }finally{
      assert(await rpc('evm_revert',snapshot));
    }
  }
  const snap=await rpc('evm_snapshot');
  let reverted;
  try{
    assert(BigInt(await rpc('eth_getStorageAt',sellToken,allowanceKey,'latest'))>=BigInt(build.approvalForMaximumInput.requiredInput));
    await rpc('evm_setAccountStorageAt',sellToken,allowanceKey,utils.hexZeroPad('0x00',32));
    reverted=await settle(true);
  }finally{
    assert(await rpc('evm_revert',snap));
  }
  const success=await settle(false);
  assert.notEqual(success.blockHash,reverted.blockHash);
  return {success,reverted,replacements};
}
