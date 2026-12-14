import assert from 'node:assert/strict';
import test from 'node:test';
import {lfjApprovalReceiptText} from '../src/model.js';
import {lfjApprovalReceiptRequest,reviewApprovalReceipt,validateApprovalPackage} from '../src/evm-approval-receipt.js';
import {receiptSamples} from './lfj-approval-receipt-fixture.mjs';

const skip=!process.env.XONE_LFJ_APPROVAL_RECEIPT_DIR;
test('LFJ tracks signed pending approvals and same-nonce fee changes without conflating receipts',{skip},async()=>{
  const rows=await receiptSamples(true);
  for(const {pkg,id,mode,request,response} of rows){
    const original=rows.find(r=>r.id===id && r.mode==='pending').response;
    assert.deepEqual(lfjApprovalReceiptRequest(pkg,request.transactionHash,request),request);
    const text=lfjApprovalReceiptText(response,request,original);
    assert(text.includes(request.transactionHash));
    assert.throws(()=>lfjApprovalReceiptText(response,{...request,checkPending:false}));
    if(mode==='unseen'){
      assert(text.includes('NOT_OBSERVED'));
      assert.throws(()=>lfjApprovalReceiptText({...response,pending:original.pending},request,original));
      continue;
    }
    const terms=response.pending??response.settlement;
    assert(text.includes('nonce '+terms.nonce) && text.includes('最高单价 '+terms.maxFeePerGas));
    if(response.pending){
      assert(text.includes('PENDING') && !text.includes('SUCCESS'));
      assert.throws(()=>lfjApprovalReceiptText(response,{...request,checkFinality:true}));
    }
    if(mode.startsWith('replaced')){
      assert(text.includes('费率已变化'));
      assert.throws(()=>lfjApprovalReceiptText(response,request,{...original,pending:{...original.pending,
        maxFeePerGas:terms.maxFeePerGas,maxPriorityFeePerGas:terms.maxPriorityFeePerGas}}));
    }
    for(const mutation of [{nonce:'9'},{gasLimit:'20000'},{maxPriorityFeePerGas:'99999999999999999999'},
      {maxFeePerGas:'-1'},{signedTransaction:'0x02'}]){
      const changed=structuredClone(response);
      Object.assign(changed.pending??changed.settlement,mutation);
      assert.throws(()=>lfjApprovalReceiptText(changed,request,original));
    }
  }
});
test('LFJ approval receipts bind both Coreth routes to browser downloads and requested evidence',{skip},async()=>{
  const rows=await receiptSamples();
  const coverage=new Set();
  for(const {pkg,route,mode,request,response} of rows){
    assert.deepEqual(lfjApprovalReceiptRequest(pkg,request.transactionHash,request),request);
    assert.equal(pkg.authority,'WALLET_RPC_OBSERVATION');
    const text=lfjApprovalReceiptText(response,request);
    assert(text.includes(response.transactionHash));
    assert(text.includes({approve:'SUCCESS',reset:'SUCCESS',absent:'NOT_OBSERVED',revert:'REVERTED'}[mode]));
    coverage.add([route,mode,pkg.token].join('/'));
    if(mode==='absent'){
      assert.throws(()=>lfjApprovalReceiptText(response,{...request,checkTokenProof:true}));
      continue;
    }
    assert(text.includes('网络费 '+response.settlement.fee+' wei'));
    assert(text.includes('收录块末额度 '+response.settlement.allowanceAfter));
    assert(text.includes(response.receiptCommitment.anchorHash));
    for(const change of [
      r=>r.owner=pkg.token,r=>r.transactionHash=r.blockHash,r=>r.finalized=true,r=>r.broadcast=true,
      r=>r.settlement.fee='1',r=>r.settlement.nonce='-1',r=>r.status='PENDING',
      r=>delete r.witness,r=>delete r.finality,r=>delete r.tokenProof,r=>r.finality.commonNumber='0x0',
      r=>r.receiptCommitment.windowEnd='0x0',r=>r.tokenProof.anchorHash=request.transactionHash,
      r=>r.tokenProof.spender=pkg.owner,r=>r.tokenProof.allowanceAfter='-1'
    ]){
      const bad=structuredClone(response);
      change(bad);
      assert.throws(()=>lfjApprovalReceiptText(bad,request));
    }
  }
  assert.equal(coverage.size,16);
});

test('LFJ original package excludes mixed chains, altered approvals and browser-local receipt reads',{skip},async()=>{
  const {pkg,request}= (await receiptSamples())[0];
  for(const mutation of [
    p=>p.transaction.chainId='0x1',p=>p.signed=true,p=>p.authority='VERIFIED',
    p=>p.executionAdapterVersion='xone-lfj-single/1',p=>p.transaction.data+='00',
    p=>p.amount='0',p=>p.chainKey='evm:1',p=>p.extra=true
  ]){
    const changed=structuredClone(pkg);
    mutation(changed);
    assert.throws(()=>validateApprovalPackage(changed));
  }
  let calls=0;
  await assert.rejects(reviewApprovalReceipt({request:()=>{calls++;}},pkg,request.transactionHash,()=>true));
  assert.equal(calls,0);
});
