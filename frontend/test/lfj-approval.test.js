import test from 'node:test';
import assert from 'node:assert/strict';
import {lfjFundingApproval} from '../src/model.js';
import {reviewLfjApproval} from '../src/evm-wallet.js';
import {lfjApprovalFixture,lfjSamples} from './lfj-approval-fixture.mjs';

const skip=!process.env.XONE_LFJ_PREFLIGHT_DIR;
const review=({provider,build,quote,chain},prior)=>reviewLfjApproval(provider,build,quote,chain,()=>true,prior);
const samples=skip?[]:await lfjSamples();
for(const adapter of ['xone-lfj-single/1','xone-lfj-v3/1']){
  const rows=samples.filter(s=>s.build.executionAdapterVersion===adapter);
  test(adapter+' latest-block preflight bounds approvals to actual consumed input',{skip},async t=>{
    let now;
    t.mock.method(Date,'now',()=>now);
    const seen=new Set();
    for(const sample of rows){
      const {chain,quote}=lfjApprovalFixture(sample);
      now=quote.validity.expiresAtMs-4000;
      await assert.rejects(lfjFundingApproval(sample.shortBalance,quote,chain),{code:'LFJ_BALANCE_REQUIRED'});
      await assert.rejects(lfjFundingApproval(sample.build,quote,chain));
      for(const build of [sample.shortAllowance,sample.zeroAllowance]){
        const fixture=lfjApprovalFixture({...sample,build});
        assert(await lfjFundingApproval(build,quote,chain));
        const pkg=await review(fixture);
        const {observedAllowance,token}=build.callerApproval;
        assert.equal(pkg.amount,observedAllowance==='0'?quote.consumedIn:'0');
        assert.equal(pkg.requiredInput,quote.consumedIn);
        assert.equal(pkg.authority,'WALLET_RPC_OBSERVATION');
        assert.equal(pkg.blockHash,sample.head.hash);
        assert.deepEqual(fixture.provider.approvals,[sample.head.hash]);
        assert(!fixture.provider.calls.some(m=>/send|sign/i.test(m)));
        seen.add([token,quote.kind,pkg.action].join('/'));
      }
    }
    assert.equal(seen.size,8);
  });
  test(adapter+' rejects invalid runtime, proxy, allowance and stale observations',{skip},async t=>{
    const sample=rows[0],build=sample.zeroAllowance;
    const fixture=lfjApprovalFixture({...sample,build});
    t.mock.method(Date,'now',()=>fixture.now);
    const pkg=await review(fixture);
    const prior={hash:pkg.blockHash,number:pkg.blockNumber};
    const {head}=sample;
    fixture.provider.latest={...head,number:'0x'+(BigInt(head.number)+1n).toString(16),parentHash:head.hash,
      hash:'0x'+'34'.repeat(32)};
    assert.equal((await review(fixture,prior)).blockHash,fixture.provider.latest.hash);
    for(const changes of [{changed:true},{ignorePin:true},{pending:'0x4'},{denied:true},
      {badCode:pkg.spender},{badCode:pkg.owner},{badCode:pkg.token},{badCode:sample.implementation},
      {badProxy:'0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e'},
      ...(adapter==='xone-lfj-v3/1'?[{badProxy:'0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7'}]:[])]){
      const next=lfjApprovalFixture({...sample,build});
      Object.assign(next.provider,changes);
      await assert.rejects(review(next,prior));
    }
    for(const change of [b=>b.callerApproval.spender=pkg.owner,b=>b.transaction.data+='00',
      b=>b.binding.executor.code_sha256='a'.repeat(64),b=>b.lfjFees=sample.build.lfjFees,
      b=>b.lfjSimulation.latest.number++,b=>b.signed=true]){
      const next=lfjApprovalFixture({...sample,build:structuredClone(build)});
      change(next.build);
      await assert.rejects(review(next));
      assert.deepEqual(next.provider.calls,[]);
    }
  });
}
