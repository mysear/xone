import assert from 'node:assert/strict';
import test from 'node:test';
import {fastLzLen,fjordDataFee,directOpCharges,historicalOpCharges,verifyDirectOpAttributes} from '../src/direct-v2-op-fees.js';
import {v3WireHash} from '../src/keccak.js';
import {opDeposit} from './direct-v2-deposit.js';

const hex=n=>'0x'+n.toString(16);
// Synthetic literal sequence for the byte-cost kernel, without wallet data.
const literals=Uint8Array.from({length:192},(_,i)=>i+2);
const wire='0x'+Buffer.from(literals).toString('hex');
const rates={l1GasPrice:hex(1000000000),l1BlobBaseFee:'0x1',l1BaseFeeScalar:hex(1000000),
  l1BlobBaseFeeScalar:hex(1000000)};
const location={blockHash:'0x'+'ab'.repeat(32),blockNumber:'0x32',transactionIndex:'0x1',transactionHash:'0x'+'cd'.repeat(32)};
function inclusion(time,fields){
  const block={hash:location.blockHash,number:location.blockNumber,timestamp:hex(time)};
  const deposit=opDeposit(block,fields);
  block.transactions=[deposit.hash,location.transactionHash];
  return [block,deposit];
}

test('FastLZ reference runs and literal boundaries',()=>{
  // op-core/fees/fastlz_test.go, TestFlzCompressLen
  for(const byte of [0,1]) assert.equal(fastLzLen(new Uint8Array(1000).fill(byte)),21);
  for(const [count,length] of [[0,0],[13,14],[32,33],[33,35],[192,198]]){
    assert.equal(fastLzLen(literals.slice(0,count)),length);
  }
});

test('Fjord uses the signed length without oracle padding and rounds gas separately',()=>{
  // Six literal runs give 198 compressed bytes, scaled DA 123041400.
  assert.deepEqual(fjordDataFee(wire,rates),{l1:1968662400123n,l1GasUsed:1968n});
  assert.deepEqual(fjordDataFee('0x02'+'00'.repeat(511),rates),{l1:1600000000100n,l1GasUsed:1600n});
  for(const invalid of ['0x01aa','0x020','0x02zz','0x02'+'00'.repeat(512)]){
    assert.throws(()=>fjordDataFee(invalid,rates));
  }
});

test('DirectV2 Jovian and OP Karst require complete independently priced receipt fields',()=>{
  const r={...rates,l1Fee:hex(1968662400123n),l1GasUsed:hex(1968),gasUsed:hex(100000),
    operatorFeeScalar:'0x3',operatorFeeConstant:hex(307),operatorFee:hex(30000307)};
  const charges=(time,receipt=r,id='0xa')=>{
    const [block,deposit]=inclusion(time,r);
    const {attributesTransactionHash,...cost}=directOpCharges(id,hex(time),wire,{...location,...receipt},undefined,block,deposit);
    assert.equal(attributesTransactionHash,deposit.hash);
    return cost;
  };
  const expected={l1:1968662400123n,operator:30000307n};
  for(const id of ['0xa','0x2105']){
    assert.throws(()=>charges(1764691201,r,id));
    assert.deepEqual(charges(1764691202,r,id),expected);
  }
  assert.deepEqual(charges(1783526402),expected);
  for(const t of [1764691200,1783526401,1799683201]) assert.throws(()=>charges(t));
  for(const field of Object.keys(r)){
    const copy={...r};
    delete copy[field];
    if(field==='operatorFee') assert.deepEqual(charges(1770000000,copy),expected);
    else assert.throws(()=>charges(1770000000,copy));
  }
  for(const change of [{l1FeeScalar:'0x1'},{l1GasPrice:'0x01'},{l1GasUsed:hex(1967)},
    {l1BaseFeeScalar:hex(2**32)},{operatorFeeConstant:hex(2n**64n)},{operatorFee:'0x1'}]){
    assert.throws(()=>charges(1770000000,{...r,...change}));
  }
});

test('DirectV2 omitted zero operator parameters require a pinned zero oracle observation',()=>{
  const r={...rates,l1Fee:hex(1968662400123n),l1GasUsed:hex(1968),gasUsed:hex(100000)};
  const charges=(receipt,oracle)=>directOpCharges('0x2105',hex(1770000000),wire,{...location,...receipt},oracle,...inclusion(1770000000,r));
  for(const receipt of [r,{...r,operatorFee:'0x0'}]){
    assert.equal(charges(receipt,0n).operator,0n);
    for(const invalid of [undefined,null,0,'0x0',1n]) assert.throws(()=>charges(receipt,invalid));
  }
  for(const field of [{operatorFee:'0x1'},{operatorFeeScalar:'0x0'},{operatorFeeConstant:'0x0'}]){
    assert.throws(()=>charges({...r,...field},0n));
  }
});

test('Historical OP prices longer envelopes only with a matching hash and proven zero operator parameters',()=>{
  const long='0x02'+'00'.repeat(1100);
  const r={...location,...rates,type:'0x2',transactionHash:v3WireHash(long),
    l1Fee:hex(1600000000100n),l1GasUsed:hex(1600),gasUsed:hex(100000)};
  const check=(receipt=r,wire=long)=>{
    const [block,deposit]=inclusion(1770000000,receipt);
    block.transactions[1]=receipt.transactionHash;
    return historicalOpCharges('0xa',block,deposit,wire,receipt);
  };
  assert.equal(check().l1,1600000000100n);
  assert.equal(check({...r,operatorFeeScalar:'0x0',operatorFeeConstant:'0x0'}).operator,0n);
  for(const patch of [{type:'0x1'},{transactionHash:location.transactionHash},{l1Fee:'0x1'},
    {l1GasUsed:'0x1'},{operatorFee:'0x1'},{operatorFeeScalar:'0x0'},
    {operatorFeeScalar:'0x0',operatorFeeConstant:'0x1',operatorFee:'0x1'}]){
    assert.throws(()=>check({...r,...patch}));
  }
  assert.throws(()=>check(r,'0x02'+'00'.repeat(131072)));
  const [block,deposit]=inclusion(1770000000,r);
  block.transactions[1]=r.transactionHash;
  assert.throws(()=>directOpCharges('0xa',block.timestamp,long,r,0n,block,deposit));
});

test('DirectV2 checks the first deposit identity, source, wire and inclusion independently of fee totals',()=>{
  const receipt={...location,...rates,operatorFeeScalar:'0x1',operatorFeeConstant:'0x2',daFootprintGasScalar:hex(400)};
  const [block,deposit]=inclusion(1770000000,receipt);
  const check=(tx=deposit,b=block,r=receipt)=>verifyDirectOpAttributes('0x2105',b,tx,r);
  assert.equal(check(),'op-jovian');
  assert.equal(check({...deposit,mint:null,isSystemTx:false}),'op-jovian');
  assert.throws(()=>check(null));
  for(const change of [
    {hash:location.transactionHash},{sourceHash:location.blockHash},{blockHash:location.transactionHash},
    {blockNumber:'0x31'},{transactionIndex:'0x1'},{blockTimestamp:hex(1770000001)},
    {type:'0x2'},{to:deposit.from},{from:deposit.to},{gas:'0xf4241'},{value:'0x1'},{mint:'0x1'},
    {isSystemTx:true},{isSystemTx:null},{input:deposit.input.slice(0,-2)},
    {input:'0x098999be'+deposit.input.slice(10)},{input:deposit.input.slice(0,-2)+'ff'}
  ]) assert.throws(()=>check({...deposit,...change}));
  // A fake hash copied to both RPC objects cannot replace the original wire.
  assert.throws(()=>check({...deposit,hash:block.hash},{...block,transactions:[block.hash,location.transactionHash]}));
  const badSource=opDeposit(block,receipt,block.hash);
  assert.notEqual(badSource.hash,deposit.hash);
  assert.throws(()=>check(badSource,{...block,transactions:[badSource.hash,location.transactionHash]}));
  assert.throws(()=>check(deposit,{...block,timestamp:hex(1769999987)}));
  for(const key of [...Object.keys(rates),'operatorFeeScalar','operatorFeeConstant','daFootprintGasScalar']){
    assert.throws(()=>check(deposit,block,{...receipt,[key]:hex(BigInt(receipt[key])+1n)}));
  }
  for(const change of [{transactionIndex:'0x0'},{transactionIndex:'0x2'},{blockHash:deposit.hash},
    {blockNumber:'0x33'},{transactionHash:block.hash}]){
    assert.throws(()=>check(deposit,block,{...receipt,...change}));
  }
  assert.throws(()=>check(deposit,block,{...location,...rates}));
});
