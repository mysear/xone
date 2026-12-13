import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {pancakeReceiptText,pancakeReceiptRequest,pancakeVerifiedTerms} from '../src/model.js';

const hash='0x'+'12'.repeat(32);
const success={
  chainKey:'evm:56',transactionHash:hash,status:'SUCCESS',authority:'NODE_OBSERVATION',
  independentExecutionVerified:false,productionReady:false,
  swap:{
    kind:'EXACT_IN',payer:'0x'+'33'.padStart(40,'0'),recipient:'0x'+'34'.padStart(40,'0'),
    sellToken:'0x254dffcd3277c0b1660f6d42efbb754edababc2b',buyToken:'0x5b1869d9a4c187f2eaa108f3062412ecf0526b24',
    pool:'0x09e5bb45850ceb9a86cb85a1eccce6c36a697f31',feeTier:'3000',inputLimit:'10000',outputLimit:'9919',
    nonce:'1',deadline:'1797102975',gasLimit:'500000',maxFeePerGas:'3000000000',maxPriorityFeePerGas:'1000000000'
  },
  receipt:{blockHash:'0x'+'34'.repeat(32),blockNumber:'100',gasUsed:'165117',effectiveGasPrice:'1000000007',
    networkFee:String(165117n*1000000007n),spent:'10000',received:'9969'}
};
test('Pancake hash, observed and pending states do not imply settlement',async()=>{
  assert.deepEqual(pancakeReceiptRequest(hash),{transactionHash:hash});
  for (const invalid of ['0x'+'0'.repeat(64),'0x'+'A'.repeat(64),hash+'0','',null])
    assert.throws(()=>pancakeReceiptRequest(invalid));
  for (const status of ['PENDING','NOT_OBSERVED']){
    const row={...success,status,swap:status==='PENDING'?success.swap:null,receipt:null};
    assert.doesNotMatch(await pancakeReceiptText(row,hash),/网络费|按事件核对/);
    await assert.rejects(pancakeReceiptText({...row,receipt:success.receipt},hash));
  }
});
for(const kind of ['in','out']) test('Pancake signed '+kind+' compares against local reviewed limits',async()=>{
  const {quote,chain,binding}=JSON.parse(await readFile(new URL('./evm-preparation/pancake-exact-'+kind+'.json',import.meta.url)));
  const terms=pancakeVerifiedTerms(quote,{transaction:{from:binding.transaction.from,nonce:'0x1',gas:'0x7a120',
    maxFeePerGas:'0xb2d05e00',maxPriorityFeePerGas:'0x3b9aca00'},inputLimit:binding.required_input},chain);
  const row=structuredClone(success);
  if(kind==='out'){
    Object.assign(row.swap,{kind:'EXACT_OUT',inputLimit:'10083',outputLimit:'10000'});
    Object.assign(row.receipt,{spent:'10032',received:'10000'});
  }
  assert.deepEqual(terms,row.swap);
  const message=await pancakeReceiptText(row,hash,terms);
  assert.match(message,/按事件核对/);
  assert.match(message,/未验证最终性/);
  await assert.rejects(pancakeReceiptText(row,hash,{...terms,nonce:'2'}));
  for(const [spent,received] of [['10084','10000'],['9999','10001'],['10000','9918'],['0','10000']])
    await assert.rejects(pancakeReceiptText({...row,receipt:{...row.receipt,spent,received}},hash));
});
test('Pancake rejects crossed identities, overclaims, malformed amounts and inconsistent fees',async()=>{
  for(const change of [{chainKey:'evm:1'},{productionReady:true},{independentExecutionVerified:true},
    {authority:'VERIFIED'},{status:'REVERTED'},{transactionHash:success.receipt.blockHash},{finalized:true}])
    await assert.rejects(pancakeReceiptText({...success,...change},hash));
  for(const change of [{feeTier:'500'},{pool:success.swap.recipient},{gasLimit:'100000'},{nonce:'01'},
    {maxPriorityFeePerGas:'3000000001'},{buyToken:success.swap.sellToken},{payer:null}])
    await assert.rejects(pancakeReceiptText({...success,swap:{...success.swap,...change}},hash));
  for(const change of [{networkFee:'1'},{gasUsed:165117},{spent:'010000'},{received:'-1'},
    {received:String(1n<<256n)},{blockNumber:'0x64'},{blockHash:hash.slice(0,-2)}])
    await assert.rejects(pancakeReceiptText({...success,receipt:{...success.receipt,...change}},hash));
  const reverted={...success,status:'REVERTED',receipt:{...success.receipt,spent:'0',received:'0'}};
  assert.match(await pancakeReceiptText(reverted,hash),/兑换已回滚[\s\S]*网络费/);
});

test('Pancake rejects genesis, impossible gas and amount bounds even with recomputed fees',async()=>{
  const {receipt,swap}=success;
  for(const change of [{blockNumber:'0'},{effectiveGasPrice:'999999999'},{effectiveGasPrice:'3000000001'},
    {gasUsed:'21000'},{received:String(1n<<255n)}]){
    const r={...receipt,...change};
    r.networkFee=String(BigInt(r.gasUsed)*BigInt(r.effectiveGasPrice));
    await assert.rejects(pancakeReceiptText({...success,receipt:r},hash));
  }
  const atTip={...receipt,effectiveGasPrice:swap.maxPriorityFeePerGas};
  atTip.networkFee=String(BigInt(atTip.gasUsed)*BigInt(atTip.effectiveGasPrice));
  assert.match(await pancakeReceiptText({...success,receipt:atTip},hash),/执行成功/);
  for(const change of [{nonce:String((1n<<64n)-1n)},{gasLimit:'21000'},
    {maxFeePerGas:String(1n<<255n)},{inputLimit:String(1n<<255n)},{outputLimit:String(1n<<255n)},
    {payer:swap.sellToken},{recipient:swap.pool}]){
    await assert.rejects(pancakeReceiptText({...success,status:'PENDING',swap:{...swap,...change},receipt:null},hash));
  }
});
