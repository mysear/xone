import assert from 'node:assert/strict';
import test from 'node:test';
import {baseFundingApproval,encodeTransactionTemplate,parseQuoteResponse} from '../src/model.js';
import {reviewBaseApproval} from '../src/evm-wallet.js';
import {validateApprovalPackage,reviewApprovalReceipt,reviewApprovalWitness} from '../src/evm-approval-receipt.js';

const skip=!process.env.XONE_BASE_APPROVAL_DIR;
const current=()=>true;
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const review=({provider,build,quote,chain},prior)=>reviewBaseApproval(provider,build,quote,chain,current,prior);

for(const slip of [true,false])for(const exactOut of [true,false])for(const reverse of [true,false]){
  const name=['Base',slip?'Slipstream':'V3 split',exactOut?'ExactOut':'ExactIn',reverse?'USDC':'WETH'].join(' ');
  test(name+' binds a reset or capped approval to the funding build and verifies its receipt',{skip},async t=>{
    const {baseApprovalFixture}=await import('./base-approval-fixture.mjs');
    const {ledger}=await import('./evm-approval-receipt-fixture.mjs');
    let clock;
    t.mock.method(Date,'now',()=>clock);
    for(const allowance of ['0','1','sufficient']){
      const fixture=await baseApprovalFixture({slip,exactOut,reverse,allowance});
      const {build,quote,chain,provider,runtime,request}=fixture;
      clock=fixture.now;
      assert.equal(build.executionAdapterVersion,slip?'xone-base-slipstream/1':'xone-base-v3-split/1');
      assert.equal(await baseFundingApproval(build,quote,chain),allowance!=='sufficient');
      if(allowance==='sufficient'){
        assert.equal(await review(fixture),null);
        assert.deepEqual(provider.calls,[]);
        continue;
      }
      const required=exactOut?quote.maxSellAmount:quote.consumedIn;
      const amount=allowance==='0'?required:'0';
      const approval=await review(fixture);
      const prior={number:approval.blockNumber,hash:approval.blockHash};
      assert.deepEqual(await review(fixture,prior),approval);
      const pkg=validateApprovalPackage(parseQuoteResponse(encodeTransactionTemplate(approval)));
      assert.equal(pkg.observedAllowance,allowance);
      assert.equal(pkg.requiredInput,required);
      assert.equal(pkg.action,allowance==='0'?'APPROVE':'RESET');
      assert.equal(pkg.amount,amount);
      assert.equal(pkg.bindingHash,build.bindingHash);
      assert.equal(pkg.preparationHash,build.buildHash);
      assert.deepEqual(pkg.transaction,{chainId:'0x2105',from:request.caller,to:request.sellToken,
        value:'0x0',data:'0x095ea7b3'+word(build.transaction.to)+word(amount)});
      assert(provider.calls.includes('eth_getProof'));
      assert(!provider.calls.some(method=>/sign|send/i.test(method)));
      const a=ledger(pkg,'',runtime),b=ledger(pkg,'',runtime);
      const single=await reviewApprovalReceipt(a,pkg,a.hash,current);
      const dual=await reviewApprovalWitness(a,b,pkg,a.hash,current,null,true);
      for(const result of [single,dual])assert.equal(result.currentAllowance,amount);
      const forged=ledger(pkg,'','0x6000');
      await assert.rejects(reviewApprovalReceipt(forged,pkg,forged.hash,current));
      provider.changed=true;
      await assert.rejects(review(fixture,prior));
    }
  });
}

for(const slip of [true,false]){
  test('Base '+(slip?'Slipstream':'V3 split')+' rechecks proved allowance on each new head before download',{skip},async t=>{
    const {baseApprovalFixture}=await import('./base-approval-fixture.mjs');
    const fixture=await baseApprovalFixture({slip,reverse:slip,exactOut:slip,allowance:slip?'0':'1'});
    const {provider,now}=fixture;
    t.mock.method(Date,'now',()=>now);
    const first=await review(fixture);
    const next=provider.advance();
    const refreshed=await review(fixture,{number:first.blockNumber,hash:first.blockHash});
    const pkg=validateApprovalPackage(parseQuoteResponse(encodeTransactionTemplate(refreshed)));
    assert.deepEqual(pkg,{...first,blockNumber:String(BigInt(first.blockNumber)+1n),blockHash:next.hash});
    assert.deepEqual(provider.fundingProofs.slice(-2),[first.blockHash,next.hash]);
    assert.deepEqual(provider.approvalCalls,[first.blockHash,next.hash]);

    // Both eth_call and the new storage proof reflect the changed allowance.
    const changed=provider.advance(slip?'1':'0');
    await assert.rejects(review(fixture,{number:pkg.blockNumber,hash:pkg.blockHash}));
    assert.deepEqual(provider.fundingProofs.slice(-2),[first.blockHash,changed.hash]);
    assert.deepEqual(provider.approvalCalls,[first.blockHash,next.hash]);
  });
}

test('Base rejects inconsistent funding, asset code, balance and executor identity',{skip},async t=>{
  const {baseApprovalFixture}=await import('./base-approval-fixture.mjs');
  const {baseTokens}=await import('./direct-v2-codes.js');
  const fixture=await baseApprovalFixture({reverse:true,exactOut:true});
  const {quote,chain,build,provider,now}=fixture;
  t.mock.method(Date,'now',()=>now);
  for(const change of [
    b=>b.callerApproval.spender=b.transaction.from,
    b=>b.callerBalance.observedBalance='0',
    b=>b.binding.max_input=quote.consumedIn,
    b=>b.transaction.data+='00',
    b=>b.ready=true
  ]){
    const copy=structuredClone(build);
    change(copy);
    await assert.rejects(baseFundingApproval(copy,quote,chain));
  }
  await assert.rejects(baseFundingApproval(build,{...quote,quoteId:'other'},chain));
  await assert.rejects(baseFundingApproval(build,quote,{...chain,chainKey:'evm:10'}));
  for(const address of [baseTokens.weth,baseTokens.usdc,baseTokens.implementation,build.transaction.to]){
    provider.badCode=address;
    await assert.rejects(review(fixture));
  }
  provider.badCode=null;
  provider.empty=true;
  await assert.rejects(review(fixture));
});
