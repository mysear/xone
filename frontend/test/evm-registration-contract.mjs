// The test wallet's signed bytes are consumed from stdin only. In particular
// never include them in an assertion diff or print a failed response body.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {mkdirSync,readFileSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {isDeepStrictEqual} from 'node:util';
import {signEvmTransaction} from '../src/evm-wallet.js';
import {walletReads} from './evm-wallet-rpc.js';
import {
  evmRegistrationRequest,evmRegistrationPreview,evmRegistrationRequestSigned,evmRegistrationResult,evmRegistrationRecord
} from '../src/model.js';

let step='input';
try {
  const input=readFileSync(0,'utf8');
  const {quote,build,signed,checked,registered}=JSON.parse(input);
  const chain=build.transaction.chain_key;
  const base=chain==='evm:8453';
  assert(base || chain==='evm:43114');
  const {fees,transactionHash,signedTransaction}=signed;
  const args=[chain,build.quoteId,fees];
  step='fee request';
  assert(isDeepStrictEqual(evmRegistrationRequest(...args),{[base?'checkBaseFees':'checkLfjLatest']:fees}));
  step='preview';
  const preview=evmRegistrationPreview(build,...args);
  const estimate=base ? build.opFees.estimate : build.lfjFees;
  assert(preview.bindingHash===signed.bindingHash && preview.unsignedTransaction===estimate.unsignedTransaction);
  step='quoted preview';
  const bound=evmRegistrationPreview(build,...args,quote);
  assert(bound.bindingHash===preview.bindingHash && bound.unsignedTransaction===preview.unsignedTransaction);
  step='recipient mismatch';
  const changed=structuredClone(quote);
  const original=changed.executionBinding.recipient;
  assert(/^0x[0-9a-f]{40}$/i.test(original));
  changed.executionBinding.recipient='0x'+(original[2]==='a'?'b':'a')+original.slice(3);
  assert.throws(()=>evmRegistrationPreview(build,...args,changed));
  const slip=build.executionAdapterVersion==='xone-base-slipstream/1';
  if(base){
    step='Base route isolation';
    assert(bound.review.legs.length===(slip?1:2));
    const wrong=slip?'xone-base-v3-split/1':'xone-base-slipstream/1';
    assert.throws(()=>evmRegistrationPreview({...build,executionAdapterVersion:wrong},...args));
    if(slip){
      const other='0xd0b53d9277642d899df5c87a3966a349a798f224';
      const bad=structuredClone(build);
      bad.binding.pool_state_hashes={[other]:build.planHash};
      assert.throws(()=>evmRegistrationPreview(bad,...args));
      const wrongQuote=structuredClone(quote);
      const route=wrongQuote.routes[0];
      (route.path??route).edges[0].pool_id=other;
      assert.throws(()=>evmRegistrationPreview(build,...args,wrongQuote));
      assert.throws(()=>evmRegistrationPreview(build,...args,{...quote,routes:[...quote.routes,route]}));
      // Keep both the unsigned envelope and all funding fields consistent
      // while assigning an internal contract address to each user role.
      for(const address of [other,bound.review.legs[0].pool,bound.review.sellToken,bound.review.buyToken]){
        for(const role of ['caller','recipient','executor']){
          const changed=structuredClone(build),tx=changed.transaction,e=changed.opFees.estimate;
          const old=role==='executor'?tx.to:role==='caller'?tx.from:bound.review.recipient;
          if(role==='executor'){
            tx.to=changed.binding.executor.target=changed.binding.allowance.spender=changed.callerApproval.spender=address;
          }else{
            const pos=10+(role==='caller'?2:3)*64+24;
            tx.data=tx.data.slice(0,pos)+address.slice(2)+tx.data.slice(pos+40);
            if(role==='caller') tx.from=changed.binding.allowance.owner=changed.callerBalance.owner=changed.callerApproval.owner=address;
          }
          changed.binding.transaction=tx;
          e.unsignedTransaction=e.unsignedTransaction.replace(old.slice(2),address.slice(2));
          assert.throws(()=>evmRegistrationPreview(changed,...args));
        }
      }
    }
  }
  step='wallet executor runtime';
  const runtime=base ? JSON.parse(slip?process.env.XONE_BASE_SLIPSTREAM_EXECUTOR_JSON:process.env.XONE_BASE_SPLIT_EXECUTOR_JSON).runtime :
    build.executionAdapterVersion==='xone-lfj-v3/1' ? process.env.XONE_LFJ_V3_RUNTIME :
    JSON.parse(process.env.XONE_LFJ_EXECUTOR_JSON).runtime;
  assert(/^0x(?:[0-9a-fA-F]{2})+$/.test(runtime));
  assert(createHash('sha256').update(Buffer.from(runtime.slice(2),'hex')).digest('hex')===build.binding.executor.code_sha256);
  // Each independent run must consume all pinned reads before and after
  // prompting, including every nonce read and unknown-block control.
  // Concurrent reads may arrive in any order.
  function preflight(nowMs){
    const remaining=walletReads(build,runtime,nowMs,quote.executionBinding.buyToken);
    const identityReads=base?0:build.executionAdapterVersion==='xone-lfj-v3/1'?8:5;
    assert(remaining.filter(r=>r.error).length===6+2*identityReads);
    const head=remaining.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]==='latest').result;
    // Base ExactIn deliberately lacks funds at the quote block. Model a
    // later top-up for the wallet without changing any Router evidence.
    if(base && !estimate.nativeBalanceCoversEstimate)
      remaining.find(r=>r.method==='eth_getBalance' && !r.error).result='0x5f5e100';
    return {
      head,complete:()=>remaining.length===0,
      read(method,params){
        const i=remaining.findIndex(r=>r.method===method && isDeepStrictEqual(params,r.params));
        if(i<0)throw new Error('Unexpected wallet read');
        const {result,error}=remaining.splice(i,1)[0];
        return error?{error}:{result};
      }
    };
  }
  step='wallet signing';
  const quantity=value=>'0x'+BigInt(value).toString(16);
  const chainId=quantity(base?8453:43114);
  const {from,to,data}=build.transaction;
  const expected={type:'0x2',chainId,from,to,data,value:'0x0',nonce:quantity(estimate.nonce),
    gas:quantity(fees.gasLimit),maxFeePerGas:quantity(fees.maxFeePerGas),
    maxPriorityFeePerGas:quantity(fees.maxPriorityFeePerGas),accessList:[]};
  const expiresAtMs=Math.min(bound.expiresAtMs,quote.validity.expiresAtMs);
  // Leave room for real preflight watchdogs. evm-wallet.test.js also
  // replays the last millisecond with both clock and timers frozen.
  const nowMs=expiresAtMs-4000;
  const reads=preflight(nowMs),recheck=preflight(nowMs),calls=[];
  const provider={async request({method,params}){
    calls.push(method);
    if(method==='eth_accounts')return [from];
    if(method==='eth_chainId')return chainId;
    if(method!=='eth_signTransaction'){
      const {result,error}=(calls.includes('eth_signTransaction')?recheck:reads).read(method,params);
      if(error)throw error;
      return result;
    }
    assert(reads.complete() && isDeepStrictEqual(params,[expected]));
    return signedTransaction;
  }};
  // Archived quotes have historical deadlines. Replay within that window.
  const now=Date.now;
  try {
    Date.now=()=>nowMs;
    const wallet=await signEvmTransaction(provider,{result:build,preview:bound,quote,expiresAtMs,
      terms:{chainKey:chain,quoteId:build.quoteId,fees}},()=>true);
    assert(wallet.transactionHash===transactionHash && wallet.signedTransaction===signedTransaction);
    assert(wallet.blockHash===reads.head.hash && wallet.blockNumber===BigInt(reads.head.number).toString());
    assert(calls.filter(method=>method==='eth_signTransaction').length===1);
    assert(recheck.complete());
  } finally {
    Date.now=now;
  }
  for(const [persist,response] of [[false,checked],[true,registered]]){
    step='signed request';
    const body=await evmRegistrationRequestSigned(build,...args,transactionHash,signedTransaction,persist);
    const key=base?'checkBaseSigned':'checkLfjSigned';
    assert(isDeepStrictEqual(body,{[key]:{...signed,persistBinding:persist}}));
    step='verification';
    const text=evmRegistrationResult(response,build,...args,transactionHash,persist);
    assert(text.includes(persist?'已登记':'未登记') && text.includes('未广播'));
    assert(!text.includes(signedTransaction) && !preview.text.includes(signedTransaction));
    assert.throws(()=>evmRegistrationResult(response,build,...args,transactionHash,!persist));
  }
  const dir=process.env.XONE_EVM_RECONCILIATION_DIR;
  if(dir){
    step='public registration summary';
    const row=evmRegistrationRecord({result:build,preview:bound,quote,expiresAtMs,
      terms:{chainKey:chain,quoteId:build.quoteId,fees}},transactionHash);
    assert(row.transactionHash===transactionHash && row.bindingHash===signed.bindingHash && row.quoteId===quote.quoteId);
    const summary=JSON.stringify(row);
    assert(!summary.includes(signedTransaction) && !summary.includes(bound.unsignedTransaction) &&
      !summary.includes(build.transaction.data) && !summary.includes('signedTransaction'));
    mkdirSync(dir,{recursive:true});
    writeFileSync(join(dir,transactionHash+'-'+row.bindingHash+'.json'),summary,{flag:'wx'});
  }
  if(process.env.XONE_EVM_FLOW_CHECK==='1'){
    step='browser startup';
    const {checkRegistrationFlow}=await import('./evm-registration-flow.mjs');
    await checkRegistrationFlow(input,expected,preflight,stage=>{step='browser '+stage;});
    console.log('EVM registration flow passed',chain,build.quoteKind);
  }
  console.log('EVM registration contract passed',chain,build.quoteKind);
} catch {
  throw new Error('EVM registration contract failed at '+step);
}
