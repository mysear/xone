import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {parseQuoteResponse,v3QuoteApprovalDigest} from '../src/model.js';
import {reviewEvmApproval} from '../src/evm-approval.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {routerApprovalState} from './router02-approval-state.mjs';
import {hash} from './build-fixture.js';

const word=n=>BigInt(n).toString(16).padStart(64,'0');
const hex=n=>'0x'+BigInt(n).toString(16);
const data=await readFile(new URL('./evm-preparation/blocked.json',import.meta.url),'utf8');

test('V3 quote-only approval commits the confirmed nonce even above Number precision',async()=>{
  const quote={quoteId:'xo-'+'a'.repeat(64),executionBindingHash:'b'.repeat(64)};
  const binding='c'.repeat(64),nonce=1n<<53n;
  const digest=await v3QuoteApprovalDigest(quote,binding,nonce);
  assert.equal(digest,hash(['v3-quote-approval/1',quote.quoteId,quote.executionBindingHash,binding,String(nonce)]));
  assert.notEqual(await v3QuoteApprovalDigest(quote,binding,nonce+1n),digest);
});

const recordings=process.env.XONE_V3_APPROVAL_FIXTURES;
if(recordings)test('V3 quote-only grant and reset bind the observed account proof nonce',async()=>{
  for(const mode of ['EXACT_IN','EXACT_OUT'])for(const action of ['APPROVE','RESET']){
    const file=join(recordings,'QUOTE-'+mode+'-'+action+'.json');
    const {quote,reads,approval}=parseQuoteResponse(await readFile(file,'utf8'));
    const proof=reads.find(r=>r.method==='eth_getProof' && r.params[0]===approval.owner &&
      r.params[2].blockHash===approval.blockHash && r.result);
    const nonce=BigInt(proof.result.nonce);
    assert.equal(await v3QuoteApprovalDigest(quote,approval.bindingHash,nonce),approval.preparationHash);
    assert.notEqual(await v3QuoteApprovalDigest(quote,approval.bindingHash,nonce+1n),approval.preparationHash);
  }
});

const states=new WeakMap();
function build(t,existing='0'){
  const {quote,request:fields,chain,fees,prepared:p}=parseQuoteResponse(data);
  t.mock.method(Date,'now',()=>quote.validity.expiresAtMs-3000);
  if(existing!=='0'){
    p.fundingObservation.allowance=p.callerApproval.observedAllowance=existing;
    p.rpcObservations.find(row=>row.method==='eth_call' && row.params[0].data.startsWith('0xdd62ed3e'))
      .result='0x'+word(existing);
  }
  states.set(p,routerApprovalState(quote,p,chain));
  return {quote,fields,chain,fees,prepared:p};
}

function wallet({prepared:p},fault,before){
  const {caller,sell_token,spender,pending_nonce,native_balance,token_balance,allowance}=p.fundingObservation;
  const origin=p.rpcObservations.find(r=>r.method==='eth_getBlockByNumber').result;
  const {anchor,head:first,proof}=states.get(p);
  const replacement={...first,hash:'0x'+'b'.repeat(64)};
  const head=before?{...first,parentHash:fault==='parent'?replacement.hash:first.hash,
    number:hex(BigInt(first.number)+1n),timestamp:hex(BigInt(first.timestamp)+1n)}:{...first};
  if(before)head.hash=evmHeaderHash('0x7a69',head);
  if(fault==='headRoot')head.stateRoot=anchor.stateRoot;
  const calls=[],simulations=[],proofs=[];
  let latest=0;
  return {calls,simulations,proofs,async request({method,params}){
    calls.push(method);
    const arg=params[0],pin=params.at(-1);
    if(method==='eth_chainId')return hex(p.feeContext.chain_id);
    if(method==='eth_requestAccounts')return [caller];
    if(method==='eth_accounts')return fault==='account'?[spender]:[caller];
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0')return origin;
      if(arg===anchor.number)return anchor;
      if(arg===head.number)return head;
      if(arg===first.number)return fault==='replacement'?replacement:first;
      if(arg==='latest')return fault==='reorg' && ++latest>1?anchor:head;
    }
    if(method==='eth_getTransactionCount' && pin==='pending')return hex(pending_nonce);
    assert.equal(pin.requireCanonical,true);
    const current=pin.blockHash===head.hash;
    if(!current && pin.blockHash!==anchor.hash){
      if(fault==='pin')return '0x0';
      if(method==='eth_getProof' && fault==='proofPin')return {};
      throw Object.assign(new Error('unknown block'),{code:-32000});
    }
    if(method==='eth_getProof'){
      const source=current?head:anchor;
      proofs.push([source.number,arg]);
      const row=proof(current && fault==='staleProof'?anchor:source,arg,params[1]);
      if(fault==='payerProof' && !current && arg===caller)row.accountProof[0]='0x80';
      if(fault==='spenderProof' && current && arg===spender)row.codeHash='0x'+word(1);
      if(fault==='factoryProof' && current && arg===p.binding.executor.factory)row.balance='0x1';
      if(fault==='pairProof' && current && arg===p.binding.touched_pool_ids[0])row.accountProof.pop();
      if(fault==='balanceProof' && current && arg===sell_token)row.storageProof[0].value='0x1';
      if(fault==='allowanceProof' && !current && arg===sell_token)row.storageProof[1].key='0x'+word(2);
      return row;
    }
    if(method==='eth_getCode'){
      if(arg===caller)return '0x';
      if(current && fault==='spender' && arg===spender)return '0x00';
      return p.rpcObservations.find(r=>r.method===method && r.params[0]===arg &&
        r.params[1].blockHash===anchor.hash).result;
    }
    if(method==='eth_getBalance')return hex(native_balance);
    if(method==='eth_getTransactionCount')return hex(pending_nonce);
    assert.equal(method,'eth_call');
    assert.equal(arg.from,caller);
    if(arg.to===spender){
      assert.equal(arg.data,'0xc45a0155');
      return '0x'+word(fault==='factory'?caller:p.binding.executor.factory);
    }
    assert.equal(arg.to,sell_token);
    if(arg.data==='0x70a08231'+word(caller))return '0x'+word(current && fault==='balance'?0:token_balance);
    if(arg.data==='0xdd62ed3e'+word(caller)+word(spender))return '0x'+word(current && fault==='allowance'?1:allowance);
    assert(current);
    simulations.push(arg);
    if(typeof fault==='function')fault();
    return fault==='empty'?'0x':'0x'+word(fault==='false'?0:1);
  }};
}

for(const existing of ['0','7']){
  test('approval exports only the next call for an allowance of '+existing,async t=>{
    const input=build(t,existing),provider=wallet(input),p=input.prepared;
    const report=await reviewEvmApproval(provider,input,()=>true);
    const {token,owner,spender}=p.callerApproval;
    const amount=existing==='0'?input.quote.sellAmount:'0';
    const tx={from:owner,to:token,value:'0x0',data:'0x095ea7b3'+word(spender)+word(amount)};
    assert.equal(report.action,existing==='0'?'APPROVE':'RESET');
    assert.equal(report.amount,amount);
    assert.deepEqual(provider.simulations,[tx]);
    const {anchor,head}=states.get(p);
    const addresses=[owner,spender,p.binding.executor.factory,...p.binding.touched_pool_ids,token,input.fields.buyToken];
    for(const {number} of [anchor,head]){
      assert.deepEqual(provider.proofs.filter(([n])=>n===number).map(([,a])=>a).sort(),addresses.sort());
    }
    assert.deepEqual(report.transaction,{...tx,chainId:hex(p.feeContext.chain_id)});
    assert.equal(provider.calls.some(m=>/sign|send/i.test(m)),false);
    assert(!report.signed && !report.submitted);
  });
}

test('download requires the original reviewed head to remain canonical after an advance',async t=>{
  const input=build(t);
  const first=await reviewEvmApproval(wallet(input),input,()=>true);
  const before={number:first.blockNumber,hash:first.blockHash};
  const repeat=fault=>reviewEvmApproval(wallet(input,fault,before),input,()=>true,before);
  const next=await repeat();
  assert.equal(BigInt(next.blockNumber),BigInt(first.blockNumber)+1n);
  assert.deepEqual(next.transaction,first.transaction);
  await assert.rejects(repeat('parent'));
  await assert.rejects(repeat('replacement'));
});

test('Router02 approval requires authentic account and token proofs before simulation',async t=>{
  const input=build(t);
  for(const fault of ['proofPin','headRoot','factory','payerProof','spenderProof','factoryProof','pairProof',
    'balanceProof','allowanceProof','staleProof']){
    const provider=wallet(input,fault);
    await assert.rejects(reviewEvmApproval(provider,input,()=>true),undefined,fault);
    assert.equal(provider.simulations.length,0,fault);
  }
});

test('approval rejects changed funding, code, headers, identity, simulation and ignored hash pins',async t=>{
  const input=build(t);
  for(const fault of ['balance','allowance','spender','reorg','account','false','empty','pin']){
    await assert.rejects(reviewEvmApproval(wallet(input,fault),input,()=>true),undefined,fault);
  }
  const provider=wallet(input,()=>{input.prepared.callerApproval.spender=input.fields.caller;});
  await assert.rejects(reviewEvmApproval(provider,input,()=>true));
  assert.equal(provider.simulations.length,1);
});

test('approval requires a checked, current preparation before wallet access',async t=>{
  const input=build(t),provider=wallet(input);
  for(const change of [p=>p.ready=true,p=>p.blockers.push('INSUFFICIENT_EVM_TOKEN_BALANCE'),
    p=>p.callerApproval.requiredInput=String((1n<<256n)-1n),p=>p.callerApproval.spender=p.callerApproval.token]){
    const altered=structuredClone(input);
    change(altered.prepared);
    await assert.rejects(reviewEvmApproval(provider,altered,()=>true));
  }
  await assert.rejects(reviewEvmApproval(provider,input,()=>false));
  t.mock.method(Date,'now',()=>input.quote.validity.expiresAtMs);
  await assert.rejects(reviewEvmApproval(provider,input,()=>true));
  assert.deepEqual(provider.calls,[]);
});
