// Offline reconciliation of one volatile token1 -> token0 leg per pinned
// block. The caller authenticates the block, transaction and receipt roots.
// Getter responses are archived RPC observations, not storage proofs.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createRequire} from 'node:module';

const runtime=createRequire(new URL('../../.runtime/stable-reference/package.json',import.meta.url));
const {utils}=runtime('ethers');
const weth='0x4200000000000000000000000000000000000006';
// Deployments, swap identities and end reserves match catalog_runtime_native_test.go.
// Counterparties are the local transfer endpoints in the archived multi-hop receipts.
const samples={
  base:{
    txIndex:7,logIndex:17,transactionHash:'0x2b7712ae49e8a005af9a40317c4b9efee68632fb0ec207ac6c0f6e22def6fb4d',
    pool:'0xcdac0d6c6c59727a65f871236188350531885c43',
    factory:'0x420dd381b31aef6683db6b902084cb0ffece40da',
    implementation:'0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7',
    hashes:['286e41d55e4b2dfea60a0917e82134b7c2922c11a17bd93fa43943c26ef0f7a5',
      '103dcf0119df9222aef2686cc14b8377beb9593cd36d0c1f21bc823293044935',
      '20f608a4646c1646912f6051cf6622a6f4cad87bad987324d755f105799788df'],
    token0:weth,token1:'0x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
    reserve0:193653115921722515089n,reserve1:322729444864n,
    payer:'0xe3157fc487c8d17bc4e7dc09c8186df657f682e7',
    sender:'0xcf77a3ba9a5ca399b7c97c74d54e5b1beb874e43',
    recipient:'0x01784ef301d79e4b2df3a21ad9a536d4cf09a5ce',
    feeRecipient:'0x0cff5f2f4171db0b187ad99f05dcca08b0eebdd6'
  },
  optimism:{
    txIndex:76,logIndex:318,transactionHash:'0xb70383dcf288cedb1fb2860cc1333fd0a3f3a26965a1acfcde018be90993a200',
    pool:'0xf4f2657ae744354baca871e56775e5083f7276ab',
    factory:'0xf1046053aa5682b4f9a81b5481394da16be5ff5a',
    implementation:'0x95885af5492195f0754be71ad1545fe81364e531',
    hashes:['0d8ec699b570e458378e593547d814ae86037f5f895b09963c778325b8b607cc',
      'c8271e0cebe020b6892186a40b8a948058aff8232f2f077a3e6528efaec2d292',
      'da15bb43edf6258b3b5e6a1a2ff807736b79e213901e9b76bb4851d5fa6835b3'],
    token0:'0x0b2c639c533813f4aa9d7837caf62653d097ff85',token1:weth,
    reserve0:1098355558n,reserve1:658614120610115120n,
    payer:'0xe64246c0e8108c8416289e5318a393f17ac10ac5',
    sender:'0xe64246c0e8108c8416289e5318a393f17ac10ac5',
    recipient:'0x4dbb2d7785654074c53c5a915126d3378446bd61',
    feeRecipient:'0x9a31922b6e38f911aa91fadab5ddca9e01af1a7a'
  }
};
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const data=(...words)=>'0x'+words.map(word).join('');
const quantity=n=>'0x'+n.toString(16);
const transfer='Transfer(address,address,uint256)';
const feeSelector=pool=>'0xcc56b2c5'+word(pool)+word(0);

function deployment(s,state){
  const {pool,factory,implementation,token0,token1,reserve0,reserve1}=s;
  for(const [i,address] of [pool,factory,implementation].entries()){
    const bytes=utils.arrayify(state['eth_getCode:'+address]);
    assert.equal(createHash('sha256').update(bytes).digest('hex'),s.hashes[i]);
  }
  const call=(address,selector)=>state['eth_call:'+address+':'+selector];
  assert.equal(call(pool,'0xc45a0155'),data(factory));
  assert.equal(call(factory,'0xb187bd26'),data(0));
  assert.equal(call(factory,feeSelector(pool)),data(30));
  const units=t=>t===weth?10n**18n:10n**6n;
  assert.equal(call(pool,'0x392f37e9'),data(units(token0),units(token1),reserve0,reserve1,0,token0,token1));
}

export function verifyHistoricalSwap(network,archive,prefix){
  const s=samples[network];
  deployment(s,archive[prefix+'state']);
  const {pool,txIndex,transactionHash,logIndex,token0,token1,reserve0,reserve1,payer,sender,recipient,feeRecipient}=s;
  const rows=archive[prefix+'receipts'],row=rows[txIndex];
  assert.equal(row.status,'0x1');
  assert.equal(row.transactionHash,transactionHash);
  assert.equal(row.transactionIndex,quantity(txIndex));
  const touches=log=>log.address===pool || ([token0,token1].includes(log.address) &&
    log.topics[0]===utils.id(transfer) && log.topics.slice(1).includes(data(pool)));
  const logs=rows.flatMap(r=>r.logs.filter(touches));
  assert.equal(logs.length,6);
  const offset=row.logs.indexOf(logs[0]);
  function event(i,address,signature,accounts,...values){
    const log=logs[i];
    assert(log===row.logs[offset+i] && log.removed===false);
    assert.equal(log.transactionHash,transactionHash);
    assert.equal(log.transactionIndex,row.transactionIndex);
    assert.equal(log.logIndex,quantity(logIndex-5+i));
    assert.equal(log.address,address);
    assert.deepEqual(log.topics,[utils.id(signature),...accounts.map(a=>data(a))]);
    assert.equal(log.data,data(...values));
  }
  const input=BigInt(logs[0].data),output=BigInt(logs[1].data);
  assert(input>0n && output>0n && input<1n<<256n && output<1n<<256n);
  const fee=input*30n/10000n,net=input-fee;
  event(0,token1,transfer,[payer,pool],input);
  event(1,token0,transfer,[pool,recipient],output);
  event(2,token1,transfer,[pool,feeRecipient],fee);
  event(3,pool,'Fees(address,uint256,uint256)',[sender],0,fee);
  event(4,pool,'Sync(uint256,uint256)',[],reserve0,reserve1);
  event(5,pool,'Swap(address,address,uint256,uint256,uint256,uint256)',[sender,recipient],0,input,output,0);

  // Fees leave the pool before Sync. These are inferred pre-swap reserves,
  // not independent parent-state observations or a quote for the whole route.
  const beforeIn=reserve1-net,beforeOut=reserve0+output;
  assert(beforeIn>0n && beforeOut<1n<<256n);
  const prior=beforeIn*beforeOut;
  const maximum=net*beforeOut/(beforeIn+net);
  assert.equal(output,maximum);
  assert(reserve1*reserve0>=prior && reserve1*(reserve0-1n)<prior);
  return {txIndex,transactionHash,logIndex,pool,sender,payer,recipient,feeRecipient,
    sellToken:token1,buyToken:token0,amountIn:String(input),amountOut:String(output),
    poolFee:String(fee),feeBps:30,inferredReserveIn:String(beforeIn),inferredReserveOut:String(beforeOut),
    postReserveIn:String(reserve1),postReserveOut:String(reserve0),maximumOut:String(maximum),
    scope:'HISTORICAL_POOL_LEG_ONLY'};
}

export function verifyHistoricalSwapNegatives(network,archive,prefix){
  const s=samples[network],rows=archive[prefix+'receipts'],row=rows[s.txIndex];
  const start=row.logs.findIndex(log=>log.logIndex===quantity(s.logIndex-5));
  let rejected=0;
  function reject(edit){
    const state={...archive[prefix+'state']},copy=rows.slice();
    const logs=structuredClone(row.logs);
    copy[s.txIndex]={...row,logs};
    edit(state,logs.slice(start,start+6),logs);
    assert.throws(()=>verifyHistoricalSwap(network,{[prefix+'state']:state,[prefix+'receipts']:copy},prefix));
    rejected++;
  }
  for(const address of [s.pool,s.factory,s.implementation])reject(state=>{state['eth_getCode:'+address]='0x00';});
  reject(state=>{state['eth_call:'+s.factory+':'+feeSelector(s.pool)]=data(31);});
  reject(state=>{state['eth_call:'+s.pool+':0xc45a0155']=data(s.pool);});
  reject(state=>{state['eth_call:'+s.factory+':0xb187bd26']=data(1);});
  reject(state=>{state['eth_call:'+s.pool+':0x392f37e9']=data(0);});
  for(let i=0;i<6;i++)reject((_,leg)=>{leg[i].data=data(0);});
  reject((_,leg)=>{leg[2].topics[2]=data(s.sender);});
  reject((_,leg)=>{leg[1].topics[2]=leg[5].topics[2]=data(s.payer);});
  reject((_,leg,logs)=>{logs.push(leg[0]);});
  reject((_,leg,logs)=>{logs.splice(start,2,leg[1],leg[0]);});
  // Keep the two output amounts mutually consistent but violate the invariant.
  reject((_,leg)=>{
    const output=BigInt(leg[1].data)+1n;
    leg[1].data=data(output);
    leg[5].data=data(0,BigInt(leg[0].data),output,0);
  });
  return rejected;
}
