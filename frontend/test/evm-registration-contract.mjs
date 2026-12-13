// The test wallet's signed bytes are consumed from stdin only. In particular
// never include them in an assertion diff or print a failed response body.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {isDeepStrictEqual} from 'node:util';
import {
  evmRegistrationRequest,evmRegistrationPreview,evmRegistrationRequestSigned,evmRegistrationResult
} from '../src/model.js';

let step='input';
try {
  const {quote,build,signed,checked,registered}=JSON.parse(readFileSync(0,'utf8'));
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
  for(const [persist,response] of [[false,checked],[true,registered]]){
    step='signed request';
    const body=evmRegistrationRequestSigned(build,...args,transactionHash,signedTransaction,persist);
    const key=base?'checkBaseSigned':'checkLfjSigned';
    assert(isDeepStrictEqual(body,{[key]:{...signed,persistBinding:persist}}));
    step='verification';
    const text=evmRegistrationResult(response,build,...args,transactionHash,persist);
    assert(text.includes(persist?'已登记':'未登记') && text.includes('未广播'));
    assert(!text.includes(signedTransaction) && !preview.text.includes(signedTransaction));
    assert.throws(()=>evmRegistrationResult(response,build,...args,transactionHash,!persist));
  }
  console.log('EVM registration contract passed',chain,build.quoteKind);
} catch {
  throw new Error('EVM registration contract failed at '+step);
}
