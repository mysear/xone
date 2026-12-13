import test from 'node:test';
import assert from 'node:assert/strict';
import {evmRegistrationRequest,evmRegistrationPreview,evmRegistrationRequestSigned,evmRegistrationResult} from '../src/model.js';
import {hashes,registrationFixture} from './evm-registration-fixture.js';
import {keccak256} from '../src/keccak.js';

for(const chain of ['evm:8453','evm:43114']){
  const base=chain==='evm:8453';
  test(chain+' checks displayed quote terms even when the supplied hashes stay unchanged',()=>{
    const {result,fees,quoteId,quote}=registrationFixture(chain);
    const args=[chain,quoteId,fees];
    assert.deepEqual(evmRegistrationPreview(result,...args,quote),evmRegistrationPreview(result,...args));
    for(const change of [q=>q.executionBinding.caller=q.executionBinding.recipient,
        q=>q.executionBinding.buyToken=q.executionBinding.sellToken,
        q=>q.executionBinding.grossBuyAmount=q.grossBuyAmount='9007199254740998',
        q=>q.executionBinding.consumedIn=q.consumedIn=q.sellAmount='9007199254740993',
        q=>q.executionBinding.costsHash=q.planHash,q=>q.executionBindingHash=q.planHash,
        q=>q.routeSettlementHash=q.planHash]){
      const bad=structuredClone(quote);
      change(bad);
      assert.throws(()=>evmRegistrationPreview(result,...args,bad));
    }
    // Keep the ABI, binding and unsigned wire consistent with each other.
    for(const [index,value] of [[base?4:3,'0x'+'7'.repeat(40)],[base?7:5,'9007199254740994'],[base?8:6,'4102444798']]){
      const bad=structuredClone(result),start=10+64*index,data=bad.transaction.data;
      bad.transaction.data=data.slice(0,start)+BigInt(value).toString(16).padStart(64,'0')+data.slice(start+64);
      if(index===(base?7:5)) bad.binding.min_output=value;
      const e=base?bad.opFees.estimate:bad.lfjFees;
      e.unsignedTransaction=e.unsignedTransaction.replace(data.slice(2),bad.transaction.data.slice(2));
      assert.doesNotThrow(()=>evmRegistrationPreview(bad,...args));
      assert.throws(()=>evmRegistrationPreview(bad,...args,quote));
    }
  });
  test(chain+' binds the review and explicit external registration to the same transaction',async()=>{
    const {result,verified,fees,quoteId,transactionHash,signedTransaction}=registrationFixture(chain);
    const args=[chain,quoteId,fees];
    assert.deepEqual(evmRegistrationRequest(...args),{[base?'checkBaseFees':'checkLfjLatest']:fees});
    const preview=evmRegistrationPreview(result,...args);
    assert.equal(preview.expiresAtMs,4102444800000);
    assert(preview.text.includes('9007199254740997'));
    assert(preview.text.includes('0x'+'6'.repeat(40)));
    for(const persist of [true,false]){
      const body=await evmRegistrationRequestSigned(result,...args,transactionHash,signedTransaction,persist);
      const terms=body[base?'checkBaseSigned':'checkLfjSigned'];
      assert.equal(terms.persistBinding,persist);
      assert.equal(terms.bindingHash,preview.bindingHash);
      assert(terms.signedTransaction===signedTransaction);
      if(!persist) delete verified.signedEnvelope.bindingPersisted;
      const text=evmRegistrationResult(verified,result,...args,transactionHash,persist);
      assert(text.includes(persist?'已登记':'未登记') && text.includes('未广播'));
      assert(!text.includes(signedTransaction));
      assert.throws(()=>evmRegistrationResult(verified,result,...args,transactionHash,!persist));
    }
  });
  test(chain+' rejects mismatched hashes before verification or registration',async()=>{
    const {result,fees,quoteId,transactionHash,signedTransaction,foreign,quote}=registrationFixture(chain);
    const otherHash=hashes[base?'evm:43114':'evm:8453'];
    const otherSignature=signedTransaction.slice(0,-2)+(signedTransaction.endsWith('23')?'24':'23');
    const stale=structuredClone(quote);
    stale.executionBinding.caller=stale.executionBinding.recipient;
    for(const persist of [false,true]){
      await assert.rejects(evmRegistrationRequestSigned(result,chain,quoteId,fees,otherHash,signedTransaction,persist));
      await assert.rejects(evmRegistrationRequestSigned(result,chain,quoteId,fees,transactionHash,otherSignature,persist));
      await assert.rejects(evmRegistrationRequestSigned(result,chain,quoteId,fees,keccak256(foreign),foreign,persist,quote),/签名人/);
      await assert.rejects(evmRegistrationRequestSigned(result,chain,quoteId,fees,transactionHash,signedTransaction,persist,stale));
    }
  });
  test(chain+' rejects foreign calls, noncanonical signatures and altered fee or identity observations',async()=>{
    const {result,verified,fees,quoteId,transactionHash,signedTransaction:wire}=registrationFixture(chain);
    const args=[chain,quoteId,fees];
    const unsigned=base?result.opFees.estimate:result.lfjFees;
    const offset=unsigned.unsignedTransaction.length;
    for(const changed of [wire.slice(0,-2),wire+'00',wire.replace('0x02','0x03'),
        wire.replace('09050783','0a050783'),wire.slice(0,offset-2)+'c1'+wire.slice(offset),
        wire.slice(0,offset)+'02'+wire.slice(offset+2),wire.slice(0,offset+4)+'00'+wire.slice(offset+6),
        wire.slice(0,-64)+'ff'.repeat(32)]){
      assert(changed!==wire);
      await assert.rejects(evmRegistrationRequestSigned(result,...args,keccak256(changed),changed,true));
    }
    for(const change of [r=>r.quoteId='a'.repeat(64),r=>r.transaction.chain_key='evm:1',
        r=>r.callerApproval.requiredInput='1',r=>r.binding.max_input='2',r=>r.submitted=true,
        r=>r.productionReady=true,r=>r.transaction.data=r.transaction.data.replace('66','77'),
        r=>(base?r.opFees.estimate:r.lfjFees).totalFee='9007199254740992']){
      const bad=structuredClone(result);
      change(bad);
      assert.throws(()=>evmRegistrationPreview(bad,...args));
    }
    for(const change of [{signatureVerified:false},{transactionHash:'0x'+'f'.repeat(64)},{templateMatched:false}]){
      const bad={...verified,signedEnvelope:{...verified.signedEnvelope,...change}};
      assert.throws(()=>evmRegistrationResult(bad,result,...args,transactionHash,true));
    }
  });
}

test('Base signed cost recomputes maximum funding, execution and Jovian operator charges',()=>{
  const {result,verified,chainKey,quoteId,fees,transactionHash}=registrationFixture();
  result.opFees.estimate.nativeBalance=verified.opFees.estimate.nativeBalance='4200013';
  const check=v=>evmRegistrationResult(v,result,chainKey,quoteId,fees,transactionHash,true);
  assert.doesNotThrow(()=>check(verified));
  for(const change of [
      f=>{f.cost.maximum_funding='4200014'; f.nativeBalanceCoversMaximum=false;},
      f=>{f.cost.execution_fee='3500001'; f.cost.operator_fee='1';},
      f=>{f.cost.operator_gas_limit_reserve='3'; f.cost.maximum_funding=f.cost.upfront_charge='4200014';
        f.cost.operator_gas_refund='1'; f.cost.total_gas_refund='700001'; f.nativeBalanceCoversMaximum=false;},
      f=>f.cost.priority_fee_to_beneficiary='2500001',f=>f.cost.execution_gas_refund='700001']){
    const bad=structuredClone(verified);
    change(bad.signedEnvelope.fees);
    assert.throws(()=>check(bad));
  }
});

test('registration accepts only canonical chain, quote and integer fees',()=>{
  const {chainKey,quoteId,fees}=registrationFixture();
  assert.throws(()=>evmRegistrationRequest('evm:1',quoteId,fees));
  assert.throws(()=>evmRegistrationRequest(chainKey,quoteId+'/',fees));
  for(const invalid of [{gasLimit:'5000001'},{gasLimit:600000},{gasLimit:'021000'},{maxFeePerGas:'1.5'},
      {maxPriorityFeePerGas:'8'},{maxFeePerGas:String(1n<<255n)}]){
    assert.throws(()=>evmRegistrationRequest(chainKey,quoteId,{...fees,...invalid}));
  }
});
