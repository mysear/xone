// Produced by xone-quote-api/tests/evm_preparation with fixed loopback RPC.
import assert from 'node:assert/strict';
import test from 'node:test';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import {hash} from './build-fixture.js';
import {encodeTransactionTemplate,evmPreparationMatches,evmRouterBindingMatches,parseQuoteResponse,
  preparedSignatureRequest,preparedSignatureMatches,v3ReceiptWire} from '../src/model.js';
import {keccak256} from '../src/keccak.js';

const directory=process.env.XONE_API_EVM_PREPARATION_DIR;
const change=n=>String(BigInt(n)+1n);
const flip=hex=>hex.slice(0,-1)+(hex.endsWith('0')?'1':'0');

async function load(tag) {
  const name=tag+'.json';
  const path=directory?resolve(directory,name):new URL('./evm-preparation/'+name,import.meta.url);
  return parseQuoteResponse(await readFile(path,'utf8'));
}

for(const tag of ['exact-in','exact-out']){
  test(tag+' prepared signature binds the wire, digest, signer and verification-only response',async()=>{
    const {prepared:p}=await load(tag);
    // The loopback fixtures use the public test address for G. For this
    // synthetic vector R=G too, so s=z+x(G), negating when normalizing s.
    assert.equal(p.transaction.from,'0x7e5f4552091a69125d5dfcb7b8c2659029395bdf');
    const n=0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;
    const r=0x79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798n;
    const s=(BigInt(keccak256(p.unsignedTransaction))+r)%n;
    const t=p.transaction;
    const template={transaction:t,transactionContext:{chain_id:t.chainId,nonce:t.nonce,gas_limit:t.gas,
      gas_price:t.maxFeePerGas,max_priority_fee_per_gas:t.maxPriorityFeePerGas}};
    const signedTransaction=v3ReceiptWire(template,s>n/2n?1n:0n,r,s>n/2n?n-s:s);
    const payload=p.unsignedTransaction.slice(p.unsignedTransaction.startsWith('0x02f9')?10:8);
    const transactionHash=keccak256(signedTransaction);
    const request=await preparedSignatureRequest(p,transactionHash,signedTransaction);
    assert(request.transactionHash===transactionHash && request.signedTransaction===signedTransaction);
    const foreign=v3ReceiptWire(template,s>n/2n?0n:1n,r,s>n/2n?n-s:s);
    await assert.rejects(preparedSignatureRequest(p,keccak256(foreign),foreign),/签名人/);
    await assert.rejects(preparedSignatureRequest(p,transactionHash,signedTransaction,true));
    await assert.rejects(preparedSignatureRequest({...p,ready:false},transactionHash,signedTransaction));
    await assert.rejects(preparedSignatureRequest(p,flip(transactionHash),signedTransaction));
    for(const wire of [signedTransaction+'00',signedTransaction.replace(payload,flip(payload)),
      signedTransaction.slice(0,-64)+'00'.repeat(32),signedTransaction.slice(0,-64)+'ff'.repeat(32)]){
      await assert.rejects(preparedSignatureRequest(p,keccak256(wire),wire));
    }
    const response={transactionHash,quoteId:p.quoteId,preparationHash:p.preparationHash,signer:p.transaction.from,
      submitted:false,productionReady:false,signatureVerified:true,templateMatched:true};
    assert(preparedSignatureMatches(p,transactionHash,response));
    for(const [key,value] of Object.entries(response)){
      assert(!preparedSignatureMatches(p,transactionHash,{...response,[key]:typeof value==='boolean'?!value:flip(value)}));
    }
    assert(!preparedSignatureMatches(p,transactionHash,{...response,signedTransaction}));
  });
}

for (const tag of ['pancake-exact-in','pancake-exact-out']) {
  test(tag+' checks the router selector and every ABI word without RPC readiness',async()=>{
    const {binding,quote,chain,request}=await load(tag);
    assert.equal(await evmRouterBindingMatches(binding,quote,request,chain),true);
    const original=binding.transaction.data;
    assert.equal(original.length,10+8*64);
    for(let i=9;i<original.length;i+=64) {
      const changed=structuredClone(binding);
      changed.transaction.data=flip(original.slice(0,i+1))+original.slice(i+1);
      changed.binding_hash=hash({...changed,binding_hash:''});
      assert.equal(await evmRouterBindingMatches(changed,quote,request,chain),false,'calldata nibble '+i);
    }
  });
}

// Recompute every public checksum after changing the preparation. The trust
// anchors are still the quote, metadata, selected caller and user's fee caps.
function rehash(p) {
  const component=p.component.preparation??p.component;
  const {binding_hash,...bound}=p.binding;
  p.callerApproval.bindingHash=component.binding_hash=p.bindingHash=p.binding.binding_hash=hash(bound);
  component.funding_observation_hash=hash(p.fundingObservation);
  delete component.preparation_hash;
  component.preparation_hash=hash(component);
  if (p.component.preparation) {
    delete p.component.exact_out_preparation_hash;
    p.component.exact_out_preparation_hash=hash(p.component);
  }
  const rpc=p.rpcPreparation;
  rpc.component=structuredClone(p.component);
  rpc.rpc_observation.captureHash=hash(p.rpcObservations);
  delete rpc.rpc_preparation_hash;
  rpc.rpc_preparation_hash=hash(rpc);
  delete p.preparationHash;
  p.preparationHash=hash(p);
}

for (const tag of ['exact-in','exact-out','blocked']) {
  test('EVM funded preparation '+tag+' independently binds fee limits and wire',async t=>{
    const source=await load(tag);
    const {quote,chain,request,fees,prepared}=source;
    const matches=p=>evmPreparationMatches(p,quote,request,chain,fees);
    assert.equal(prepared.ready,tag!=='blocked');
    assert.equal(await matches(prepared),true);
    assert.deepEqual(parseQuoteResponse(encodeTransactionTemplate(prepared)),prepared);
    assert.equal(prepared.requiredInput,quote.consumedIn);
    assert.equal(prepared.inputLimit,quote.maxSellAmount??quote.sellAmount);
    const copy=structuredClone(prepared);
    rehash(copy);
    assert.deepEqual(copy,prepared);
    let rejected=0;
    async function reject(name,mutate) {
      const p=structuredClone(prepared);
      mutate(p,p.component.preparation??p.component);
      rehash(p);
      assert.notEqual(p.preparationHash,prepared.preparationHash,name);
      assert.equal(await matches(p),false,name);
      rejected++;
    }
    await reject('quote ID',p=>p.quoteId=flip(p.quoteId));
    await reject('snapshot',p=>p.snapshotRef.block.hash=flip(p.snapshotRef.block.hash));
    await reject('pool state',p=>p.binding.pool_state_hash=flip(p.binding.pool_state_hash));
    const quoteTime=BigInt(quote.snapshotRef.block.timestamp_ms)+BigInt(quote.stateAgeMs);
    await reject('before quote',p=>p.rpcPreparation.rpc_observation.observedAtMs=String(quoteTime-1n));
    await reject('expired quote',p=>p.rpcPreparation.rpc_observation.observedAtMs=String(quote.validity.expiresAtMs));
    await reject('execution',p=>p.executionBindingHash=flip(p.executionBindingHash));
    await reject('fees',p=>p.costsHash=flip(p.costsHash));
    await reject('recipient',p=>p.executorFee.recipient=request.recipient);
    await reject('approval',p=>p.callerApproval.spender=request.recipient);
    await reject('approval scope',p=>p.callerApproval.scope='CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT');
    await reject('allowance observation',p=>p.fundingObservation.allowance=p.callerApproval.observedAllowance='1');
    await reject('invented authority',p=>p.rpcPreparation.rpc_observation.consensusVerified=true);
    await reject('caller code',p=>p.rpcObservations.find(row=>row.method==='eth_getCode' && row.params[0]===request.caller).result='0x01');
    await reject('header changed',p=>p.rpcObservations.find(row=>row.result?.hash===p.snapshotRef.block.hash).result.timestamp='0x0');
    await reject('code',p=>{const r=p.rpcObservations.find(row=>row.method==='eth_getCode' && row.params[0]===p.binding.executor.target && typeof row.result==='string');r.result=flip(r.result);});
    await reject('amount',(p,c)=>c.required_input=p.callerApproval.requiredInput=p.inputLimit=change(p.inputLimit));
    await reject('gas budget',p=>p.feeContext.max_network_fee=change(p.feeContext.max_network_fee));
    await reject('fee reserve',(p,c)=>p.maxNetworkFee=c.max_network_fee=change(p.maxNetworkFee));
    if (prepared.ready) {
      await reject('wrong unsigned wire',(p,c)=>c.unsigned_transaction=p.unsignedTransaction=flip(p.unsignedTransaction));
      await reject('extra signer',(p,c)=>p.requiredSigners=c.required_signers=[request.recipient]);
      await reject('access list',(p,c)=>p.transaction.accessList=c.rpc_transaction.accessList=[{}]);
      await reject('gas price',(p,c)=>{
        c.transaction.max_fee_per_gas=p.feeContext.max_fee_per_gas=change(fees.max_fee_per_gas);
        p.transaction.maxFeePerGas=c.rpc_transaction.maxFeePerGas='0x'+BigInt(p.feeContext.max_fee_per_gas).toString(16);
      });
      const original=prepared.transaction.data;
      for (let i=9;i<original.length;i+=64) {
        await reject('calldata nibble '+i,(p,c)=>{
          const changed=flip(original.slice(0,i+1))+original.slice(i+1);
          c.transaction.data=c.rpc_transaction.data=p.binding.transaction.data=p.transaction.data=changed;
          p.unsignedTransaction=c.unsigned_transaction=p.unsignedTransaction.replace(original.slice(2),changed.slice(2));
        });
      }
      if (tag==='exact-out') {
        assert.notEqual(quote.maxSellAmount,quote.consumedIn);
        await reject('funding only quoted input',(p,c)=>p.callerApproval.requiredInput=p.inputLimit=c.required_input=quote.consumedIn);
      }
    } else {
      assert.equal(prepared.unsignedTransaction,null);
      await reject('falsely ready',(p,c)=>{p.ready=c.ready=true;p.blockers=c.blockers=[];});
    }
    t.diagnostic(tag+' changed preparations rejected: '+rejected);
  });
}
