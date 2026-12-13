import assert from 'node:assert/strict';
import test from 'node:test';
import {fastLzLen,fjordDataFee,directOpCharges} from '../src/direct-v2-op-fees.js';

const hex=n=>'0x'+n.toString(16);
// Synthetic literal sequence for the byte-cost kernel, without wallet data.
const literals=Uint8Array.from({length:192},(_,i)=>i+2);
const wire='0x'+Buffer.from(literals).toString('hex');
const rates={l1GasPrice:hex(1000000000),l1BlobBaseFee:'0x1',l1BaseFeeScalar:hex(1000000),
  l1BlobBaseFeeScalar:hex(1000000)};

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
  const charges=(time,receipt=r,id='0xa')=>directOpCharges(id,hex(time),wire,receipt);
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
  const charges=(receipt,oracle)=>directOpCharges('0x2105',hex(1770000000),wire,receipt,oracle);
  for(const receipt of [r,{...r,operatorFee:'0x0'}]){
    assert.equal(charges(receipt,0n).operator,0n);
    for(const invalid of [undefined,null,0,'0x0',1n]) assert.throws(()=>charges(receipt,invalid));
  }
  for(const field of [{operatorFee:'0x1'},{operatorFeeScalar:'0x0'},{operatorFeeConstant:'0x0'}]){
    assert.throws(()=>charges({...r,...field},0n));
  }
});
