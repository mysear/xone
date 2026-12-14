import assert from 'node:assert/strict';
import test from 'node:test';
import {approvalOpCharges} from '../src/direct-v2-op-fees.js';
import {v3WireHash} from '../src/keccak.js';
import {opDeposit} from './direct-v2-deposit.js';

const hex=n=>'0x'+n.toString(16);
// Fee kernel only. This synthetic sequence compresses to six literal runs
// of 32 bytes plus six control bytes, independently of the wallet fixtures.
const wire='0x'+Buffer.from(Array.from({length:192},(_,i)=>i+2)).toString('hex');
const l1=1968662400123n;
function inclusion(id,params){
  const block={number:'0x100',hash:'0x'+'ab'.repeat(32),timestamp:hex(id==='0xa'?1783526402:1770000000)};
  const receipt={blockNumber:block.number,blockHash:block.hash,type:'0x2',transactionIndex:'0x1',
    transactionHash:v3WireHash(wire),gasUsed:hex(50000),l1Fee:hex(l1),l1GasUsed:hex(1968),
    l1GasPrice:hex(1000000000),l1BlobBaseFee:'0x1',l1BaseFeeScalar:hex(1000000),
    l1BlobBaseFeeScalar:hex(1000000),...params};
  const deposit=opDeposit(block,receipt);
  block.transactions=[deposit.hash,receipt.transactionHash];
  return {receipt,deposit,check:(row=receipt,tx=wire,first=deposit)=>approvalOpCharges(id,block,first,tx,row)};
}

for(const id of ['0x2105','0xa']){
  test('approval prices the included envelope and operator fee on '+id,()=>{
    const operator=15000307n;
    const {check,receipt,deposit}=inclusion(id,{operatorFeeScalar:'0x3',operatorFeeConstant:hex(307),
      operatorFee:hex(operator)});
    assert.deepEqual(check(),{l1,operator,attributesTransactionHash:deposit.hash});
    for(const key of ['l1Fee','l1GasUsed','l1GasPrice','l1BlobBaseFee','l1BaseFeeScalar','l1BlobBaseFeeScalar',
      'operatorFeeScalar','operatorFeeConstant']){
      const copy={...receipt};
      delete copy[key];
      assert.throws(()=>check(copy),key);
    }
    for(const change of [{type:'0x1'},{transactionIndex:'0x0'},{operatorFee:'0x0'},{l1Fee:hex(l1+1n)},
      {l1GasUsed:hex(1969)},{operatorFeeScalar:'0x0',operatorFeeConstant:'0x0',operatorFee:'0x0'}])
      assert.throws(()=>check({...receipt,...change}));
    assert.throws(()=>check(receipt,wire+'00'));
    assert.throws(()=>check(receipt,wire,null));
    assert.throws(()=>check(receipt,wire,{...deposit,sourceHash:'0x'+'00'.repeat(32)}));
  });

  test('approval accepts omitted operator fields only with proven zeros on '+id,()=>{
    const {check,receipt}=inclusion(id,{});
    assert.equal(check().operator,0n);
    assert.equal(check({...receipt,operatorFeeScalar:'0x0',operatorFeeConstant:'0x0'}).operator,0n);
    assert.throws(()=>check({...receipt,operatorFee:'0x1'}));
    const paid=inclusion(id,{operatorFeeScalar:'0x1',operatorFeeConstant:'0x0'});
    assert.throws(()=>paid.check(receipt));
  });
}
