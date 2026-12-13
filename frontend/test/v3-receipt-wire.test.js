import assert from 'node:assert/strict';
import test from 'node:test';
import {v3ReceiptWire} from '../src/model.js';
import {keccak256,v3WireHash} from '../src/keccak.js';
import {checkedV3Wire,signV3Template,v3SwapAmounts} from '../src/evm-wallet.js';

// ethers v5 serializeTransaction and recoverAddress on the unsigned digest.
// Synthetic on-curve r=129 and s=1 exercise both RLP scalar encodings.
const recovered=[
  ['0xbf373740f551c513aedb5a043d6f822f87aa15a6','0x94c4c6643cacce57a00c394c6cf9890584dfc9c31afd7bc6aaaa969ece2db388'],
  ['0xba8096ee8012c43c6e9312daa4f06118e8dc7afc','0x473aa5426b4533ca896d12bddb43eeed432cc9877b8bb44e180e1a2165ee68ed'],
  ['0x456cae42975c392a234278c813c6b12206ed3f2c','0xed64412906432be0c9375f08336d29012a87d2b975ac4e33ba3179e7297c2462'],
  ['0x7bb13d8ef7da69859987b3c53c37a1a8df472bfe','0xb51e32409ddefbe26a6040ab547fb7ac67a75e37c23abdc76f8ba25610c1f1b1']
];
// Preserve byte-for-byte boundary cases with r=128, which is off-curve.
const vectors=[
  [false,0,'0xe8808401312d008316e360941212121212121212121212121212121212121212808083014985818001',
    '0x23dff7cbe067349a1c688282a60f2e0be3f3e260a8e813860f81e866083e2184'],
  [false,1,'0xf9060781808401312d008316e36094121212121212121212121212121212121212121280b905dc*83014986818001',
    '0x875d45493d4c6c78a73e5201b18f7b657e827610f1e053ca7efbcf63564ea3d4'],
  [true,0,'0x02ea82a4b180808401312d008316e3609412121212121212121212121212121212121212128080c080818001',
    '0x693c34387b2525fc91a1d10603bf525e5fbda8ced841cf62e7f441af6d714b58'],
  [true,1,'0x02f9060982a4b18180808401312d008316e36094121212121212121212121212121212121212121280b905dc*c001818001',
    '0x9fe886790053ad1074e5ad7c87fa2ff4ec7f34b31889e4c0e946198dc5c2cfd8']
];
for(const [typed,parity,expected,hash] of vectors){
  test('V3 receipt '+(typed?'type 2':'legacy')+' wire and hash, parity '+parity,()=>{
    const data='ab'.repeat(parity?1500:0);
    const transaction={to:'0x'+'12'.repeat(20),value:'0',data:'0x'+data};
    const transactionContext={chain_id:42161,nonce:parity?128:0,gas_price:'20000000',gas_limit:1500000};
    if(typed) transactionContext.max_priority_fee_per_gas='0';
    const v=typed?parity:2*transactionContext.chain_id+35+parity;
    const offCurve=v3ReceiptWire({transaction,transactionContext},v,128n,1n);
    assert.equal(offCurve,expected.replace('*',data));
    assert.equal(v3WireHash(offCurve),hash);
    const [from,digest]=recovered[Number(typed)*2+parity];
    transaction.from=from;
    const template={transaction,transactionContext};
    assert.throws(()=>checkedV3Wire(template,offCurve));
    const wire=v3ReceiptWire(template,v,129n,1n);
    assert.equal(checkedV3Wire(template,wire),digest);
    assert.throws(()=>checkedV3Wire(template,v3ReceiptWire(template,v,129n,2n)));
    assert.throws(()=>checkedV3Wire(template,v3ReceiptWire(template,v+(parity?-1:1),129n,1n)));
    const altered=patch=>({...template,transactionContext:{...transactionContext,...patch}});
    for(const wrong of [
      altered({chain_id:1}),altered({nonce:7}),altered({gas_limit:21000}),altered({gas_price:'20000001'}),
      altered({max_priority_fee_per_gas:'1'}),
      {...template,transaction:{...transaction,from:undefined}},
      {...template,transaction:{...transaction,from:transaction.to}},
      {...template,transaction:{...transaction,to:'0x'+'21'.repeat(20)}},
      {...template,transaction:{...transaction,data:transaction.data+'00'}}
    ])assert.throws(()=>checkedV3Wire(wrong,wire));
    for(const bad of [wire+'00',wire.slice(0,-2),v3ReceiptWire(template,v,0n,1n),
      v3ReceiptWire(template,v,1n,1n<<255n),v3ReceiptWire(template,typed?2:27,128n,1n),
      wire.slice(0,-6)+'81818101'])assert.throws(()=>checkedV3Wire(template,bad));
  });
}

test('V3 expired and cancelled templates never request a wallet account',async()=>{
  let requests=0;
  const provider={request:async()=>{requests++;throw Error('unexpected request');}};
  for(const active of [true,false]){
    const expiresAtMs=Date.now()+(active?-60000:60000);
    await assert.rejects(signV3Template(provider,{expiresAtMs},{validity:{expiresAtMs}},{},()=>active));
  }
  assert.equal(requests,0);
});

test('V3 receipt hash accepts multicalls without increasing the original wallet limit',()=>{
  const limit='0x'+'ef'.repeat(1024);
  assert.equal(keccak256(limit),'0x9d048f7454701b01751e2fd0cac58f703a81ab60ab78042663a92a2f2171de62');
  assert.throws(()=>keccak256(limit+'ef'));
  assert.equal(v3WireHash(limit+'ef'),'0x21923be56eeb3add333bc6f6e0c22deb0ed83e1d5e8a0340753fcedb01b13699');
  for(const bad of ['0x0','ff','0xgg','0x'+'00'.repeat(131073)])assert.throws(()=>v3WireHash(bad));
});

const [router,first,second,recipient]='1234'.split('').map(n=>'0x'+n.repeat(40));
const [payer,sell,buy,middle]='5678'.split('').map(n=>'0x'+n.repeat(40));
const chain={pools:[{poolId:first,token0:sell,token1:middle},{poolId:second,token0:buy,token1:middle}]};
const word=n=>BigInt.asUintN(256,BigInt(n)).toString(16).padStart(64,'0');
function transfer(address,from,to,amount){
  const topic='0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef';
  return {address,topics:[topic,'0x'+word(from),'0x'+word(to)],data:'0x'+word(amount)};
}
function swap(address,to,amount0,amount1){
  const topic='0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67';
  return {address,topics:[topic,'0x'+word(router),'0x'+word(to)],
    data:'0x'+[amount0,amount1,1n<<96n,1000000,0].map(word).join('')};
}
for(const quoteKind of ['EXACT_IN','EXACT_OUT']){
  test('V3 receipt '+quoteKind+' checks both swap callbacks and the intermediate flow',()=>{
    const fixedIn=quoteKind==='EXACT_IN';
    const template={quoteKind,transaction:{from:payer,to:router},legs:[{
      input_limit:fixedIn?'101':'105',min_output:fixedIn?'95':'97',
      hops:[{pool_id:first,zero_for_one:true},{pool_id:second,zero_for_one:false}]
    }]};
    const start=swap(first,fixedIn?router:second,101,-99),end=swap(second,recipient,-97,99);
    const amounts=logs=>v3SwapAmounts(template,recipient,logs);
    assert.deepEqual(amounts([start,end]),{spent:101n,received:97n});
    for(const logs of [
      [end,start],[start],[start,end,end],
      [start,swap(second,recipient,-97,98)],
      [swap(first,fixedIn?second:router,101,-99),end],
      [start,swap(second,router,-97,99)],
      [start,swap(second,recipient,-94,99)],
      [swap(first,fixedIn?router:second,106,-99),end]
    ]) assert.throws(()=>amounts(logs));
    const payment=transfer(sell,payer,first,101),payout=transfer(buy,second,recipient,97);
    const intermediate=transfer(middle,first,fixedIn?router:second,99);
    const events=fixedIn?[intermediate,payment,start,payout,transfer(middle,router,second,99),end]:
      [payout,intermediate,payment,start,end];
    const check=logs=>v3SwapAmounts(template,recipient,logs,chain);
    assert.deepEqual(check(events),{spent:101n,received:97n});
    for(const bad of [
      transfer(middle,first,fixedIn?second:router,99),transfer(middle,first,fixedIn?router:second,98),
      transfer(sell,first,fixedIn?router:second,99)
    ]) assert.throws(()=>check(events.map(e=>e===intermediate?bad:e)));
    assert.throws(()=>check([events[1],events[0],...events.slice(2)]));
    assert.throws(()=>check([start,...events.filter(e=>e!==start)]));
    assert.throws(()=>check(events.filter(e=>e!==payment)));
    assert.throws(()=>check([...events,payout]));
  });
}
