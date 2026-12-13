// The test wallet's signed bytes are consumed from stdin only. In particular
// never include them in an assertion diff or print a failed response body.
import assert from 'node:assert/strict';
import {mkdirSync,readFileSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {isDeepStrictEqual} from 'node:util';
import {signEvmTransaction} from '../src/evm-wallet.js';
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
  step='wallet signing';
  const quantity=value=>'0x'+BigInt(value).toString(16);
  const chainId=quantity(base?8453:43114);
  const {from,to,data}=build.transaction;
  const expected={type:'0x2',chainId,from,to,data,value:'0x0',nonce:quantity(estimate.nonce),
    gas:quantity(fees.gasLimit),maxFeePerGas:quantity(fees.maxFeePerGas),
    maxPriorityFeePerGas:quantity(fees.maxPriorityFeePerGas),accessList:[]};
  const calls=[];
  const provider={async request({method,params}){
    calls.push(method);
    if(method==='eth_accounts')return [from];
    if(method==='eth_chainId')return chainId;
    assert(method==='eth_signTransaction' && isDeepStrictEqual(params,[expected]));
    return signedTransaction;
  }};
  const expiresAtMs=Math.min(bound.expiresAtMs,quote.validity.expiresAtMs);
  // Archived quotes have historical deadlines. Replay within that window.
  const now=Date.now;
  try {
    Date.now=()=>expiresAtMs-1;
    const wallet=await signEvmTransaction(provider,{result:build,preview:bound,quote,expiresAtMs,
      terms:{chainKey:chain,quoteId:build.quoteId,fees}},()=>true);
    assert(wallet.transactionHash===transactionHash && wallet.signedTransaction===signedTransaction);
    assert(calls.filter(method=>method==='eth_signTransaction').length===1);
  } finally {
    Date.now=now;
  }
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
    await checkRegistrationFlow(input,expected,stage=>{step='browser '+stage;});
    console.log('EVM registration flow passed',chain,build.quoteKind);
  }
  console.log('EVM registration contract passed',chain,build.quoteKind);
} catch {
  throw new Error('EVM registration contract failed at '+step);
}
