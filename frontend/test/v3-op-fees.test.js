import assert from 'node:assert/strict';
import test from 'node:test';
import {v3OpFork,v3OpReceiptFees,opReceiptCharges} from '../src/v3-op-fees.js';
import {v3ReceiptWire} from '../src/model.js';
import {checkedV3Wire} from '../src/evm-wallet.js';

const hex=n=>'0x'+BigInt(n).toString(16);
const timestamp=1750000002;
const block={hash:'0x'+'01'.repeat(32),parentHash:'0x'+'02'.repeat(32),number:'0x2',
  timestamp:hex(timestamp),baseFeePerGas:'0x2',gasLimit:hex(30000000),miner:'0x'+'88'.repeat(20)};
const template={
  transactionContext:{chain_id:10,nonce:1,gas_limit:30000,gas_price:'4',max_priority_fee_per_gas:'1'},
  transaction:{from:'0x'+'bb'.repeat(20),to:'0x'+'aa'.repeat(20),value:'0',data:'0x1234'},
  executionEnvironment:{fork:'op-isthmus',timestamp,block_number:2,block_hash:block.hash,coinbase:block.miner,
    parent_hash:block.parentHash,gas_limit:30000000,base_fee:'2'},
  preSignatureFeeReserve:{maximumExecutionFeeNative:'120000',maximumL1DataFeeNative:'100',
    maximumOperatorFeeNative:'10',maximumTotalFeeNative:'120110',sourceBalanceCoversUpperBound:true}
};
const receipt={l1Fee:hex(100),gasUsed:hex(21000),operatorFeeScalar:hex(100),operatorFeeConstant:hex(7)};

test('V3 OP historical windows exclude activation blocks and unpinned Base rules',()=>{
  assert.equal(v3OpFork(8453,1686789346),null);
  assert.equal(v3OpFork(10,1686068903),'op-regolith');
  for(const [time,name] of [[1704992401,'canyon'],[1710374401,'ecotone'],[1720627201,'fjord'],
    [1726070401,'granite'],[1736445601,'holocene'],[1746806401,'isthmus'],[1764691201,'jovian'],[1783526401,'karst']]){
    assert.equal(v3OpFork(10,time),null);
    assert.equal(v3OpFork(10,time+1),'op-'+name);
  }
  assert.equal(v3OpFork(8453,1764691200),'op-isthmus');
  assert.equal(v3OpFork(8453,1764691202),null);
  assert.equal(v3OpFork(10,1799683201),null);
  assert.equal(v3OpFork(1,timestamp),null);
});

test('V3 OP receipts use the operator rules of the execution block',()=>{
  assert.deepEqual(opReceiptCharges({l1Fee:'0x2'},'op-fjord'),{l1:2n,operator:0n});
  assert.throws(()=>opReceiptCharges(receipt,'op-holocene'));
  assert.equal(opReceiptCharges(receipt,'op-isthmus').operator,9n);
  for(const fork of ['op-jovian','op-karst']) assert.equal(opReceiptCharges(receipt,fork).operator,210000007n);
  assert.equal(opReceiptCharges({...receipt,operatorFee:'0x9'},'op-isthmus').operator,9n);
  for(const row of [{...receipt,operatorFee:'0x8'},{...receipt,operatorFeeScalar:'0x100000000'},
    {...receipt,operatorFeeConstant:'0x10000000000000000'},{l1Fee:'0x1'},{l1Fee:'0x1',operatorFeeScalar:'0x2'},
    {operatorFee:'0x0'},{l1Fee:'0x00',operatorFee:'0x0'}]) assert.throws(()=>opReceiptCharges(row,'op-isthmus'));
});

test('V3 OP fees pin H+1 and reject per-component excess or divergent block reads',()=>{
  const fees=(b,r,row=r)=>v3OpReceiptFees(template,b,r,row,63000n);
  for(const status of ['0x0','0x1']){
    assert.deepEqual(fees(block,{...receipt,status}),
      {feeWei:'63109',payerNetDebitWei:'63109',executionFeeWei:'63000',l1FeeWei:'100',operatorFeeWei:'9'});
  }
  for(const patch of [{number:'0x3'},{miner:template.transaction.from},{timestamp:hex(timestamp+1)},{hash:block.parentHash},{baseFeePerGas:'0x1'},
    {parentHash:block.hash},{gasLimit:hex(29999999)}]) assert.throws(()=>fees({...block,...patch},receipt));
  for(const patch of [{l1Fee:hex(101)},{operatorFeeConstant:hex(9)}]) assert.throws(()=>fees(block,{...receipt,...patch}));
  assert.throws(()=>fees(block,receipt,{...receipt,operatorFeeScalar:hex(101)}));
  assert.throws(()=>fees(block,receipt,{...receipt,operatorFee:'0x9'}));
  assert.throws(()=>v3OpReceiptFees(template,block,receipt,receipt,120001n));
});

test('V3 OP receipt credits overlapping beneficiary and fee vault roles only once each',()=>{
  const vault='0x42000000000000000000000000000000000000';
  for(const [from,miner,expected] of [[block.miner,block.miner,'42109'],[vault+'19',block.miner,'21109'],
    [vault+'1a',block.miner,'63009'],[vault+'1b',block.miner,'63100'],[vault+'19',vault+'19','109']]){
    const local={...template,transaction:{...template.transaction,from},
      executionEnvironment:{...template.executionEnvironment,coinbase:miner}};
    const bill=v3OpReceiptFees(local,{...block,miner},receipt,receipt,63000n);
    assert.equal(bill.feeWei,'63109');
    assert.equal(bill.payerNetDebitWei,expected);
  }
});

test('V3 OP signed envelopes cannot exceed the pre-signing byte and funding limits',()=>{
  // ethers v5 recoverAddress for the canonical type 2 payload, parity 0.
  const transaction={...template.transaction,from:'0x14dbaeefdba73f71f624c59f54fbad3148607b15'};
  const wire=v3ReceiptWire(template,0,129n,1n),bytes=(wire.length-2)/2;
  const withCap=patch=>({...template,transaction,preSignatureFeeReserve:{...template.preSignatureFeeReserve,
    maximumSignedEnvelopeBytes:bytes,...patch}});
  assert.match(checkedV3Wire(withCap({}),wire),/^0x[0-9a-f]{64}$/);
  assert.throws(()=>checkedV3Wire(withCap({maximumSignedEnvelopeBytes:bytes-1}),wire));
  assert.throws(()=>checkedV3Wire(withCap({sourceBalanceCoversUpperBound:false}),wire));
});
