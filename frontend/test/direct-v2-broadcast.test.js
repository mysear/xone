import test from 'node:test';
import assert from 'node:assert/strict';
import {broadcastDirectV2Wallet} from '../src/evm-wallet.js';
import {submitOnce,readBroadcasts} from '../src/direct-v2-broadcast.js';

const tx={chainId:'0x38',from:'0x'+'1'.repeat(40),nonce:'0x2'};
const hash='0x'+'b'.repeat(64);
const archive={preparation:{transaction:tx},transactionHash:hash,block:2n**63n};
const check=()=>true;
const prepare=send=>async()=>({archive,recheck:check,send});
const history=()=>readBroadcasts(check);

function browser(t){
  const rows=new Map(),locks=new Set();
  const storage={
    get length(){return rows.size;},
    key:i=>Array.from(rows.keys())[i],
    getItem:key=>rows.get(key)??null,
    removeItem:key=>rows.delete(key),
    setItem:(key,value)=>rows.set(key,value)
  };
  for(const [key,value] of Object.entries({localStorage:storage,navigator:{locks:{
    async request(key,options,action){
      assert.equal(options.ifAvailable,true);
      if(locks.has(key)) return action(null);
      locks.add(key);
      try{return await action({name:key});}
      finally{locks.delete(key);}
    }
  }}})){
    const previous=Object.getOwnPropertyDescriptor(globalThis,key);
    Object.defineProperty(globalThis,key,{value,configurable:true});
    t.after(()=>{
      if(previous) Object.defineProperty(globalThis,key,previous);
      else delete globalThis[key];
    });
  }
  return {rows,storage};
}

test('DirectV2 consent and deployment gates precede all wallet requests',async t=>{
  const {rows}=browser(t);
  let requests=0;
  for(const consent of [false,1,true]){
    await assert.rejects(broadcastDirectV2Wallet({request(){requests++;}},{transaction:tx},
      {validity:{expiresAtMs:Date.now()+60000}},{},{},{},check,consent));
  }
  assert.equal(requests,0);
  assert.equal(rows.size,0);
});

test('DirectV2 locks before signing and persists a read-only intent before sending',async t=>{
  const {rows}=browser(t);
  let prepared=0,atSend;
  const run=()=>submitOnce(tx,check,async()=>{
    prepared++;
    return prepare(async()=>{
      atSend=await history();
      return hash;
    })();
  });
  const first=run();
  await assert.rejects(run(),/nonce/);
  const result=await first;
  assert.equal(result.status,'SUBMITTED');
  assert.deepEqual(atSend,[{...result,status:'UNKNOWN'}]);
  assert.deepEqual(await history(),[result]);
  await assert.rejects(run(),/nonce/);
  const [[key,value]]=rows;
  assert.equal(key,'xone:direct-v2:broadcast:v1:evm:56:'+tx.from+':2');
  rows.set(key,value.replace(hash,'0x'+'a'.repeat(64)));
  assert.deepEqual(await history(),[]);
  await assert.rejects(run(),/nonce/);
  assert.equal(prepared,1);
});

for(const [name,reply] of [
  ['mismatched hash',()=> '0x'+'f'.repeat(64)],
  ['rejection',()=>{throw new Error('private provider details');}],
  ['timeout',()=>new Promise(()=>{})]
]){
  test('DirectV2 keeps the original hash and never resends after '+name,async t=>{
    const {rows}=browser(t);
    let calls=0;
    const run=()=>submitOnce(tx,check,prepare(()=>{calls++;return reply();}),5);
    const result=await run();
    assert.equal(result.status,'UNKNOWN');
    assert.equal(result.transactionHash,hash);
    assert.deepEqual(await history(),[result]);
    assert.doesNotMatch([...rows.values()][0],/private provider details/);
    await assert.rejects(run(),/nonce/);
    assert.equal(calls,1);
  });
}

test('DirectV2 releases an expired reservation before send for a new quote at the same nonce',async t=>{
  const {rows}=browser(t);
  let sends=0;
  const expire=()=>{if(rows.size) throw new Error('expired');};
  await assert.rejects(submitOnce(tx,expire,prepare(()=>{sends++;return hash;})),/expired/);
  assert.equal(sends,0);
  assert.equal(rows.size,0);
  const transactionHash='0x'+'c'.repeat(64);
  const next=await submitOnce(tx,check,async()=>({
    archive:{...archive,transactionHash},recheck:check,send(){sends++;return transactionHash;}
  }));
  assert.equal(sends,1);
  assert.equal(next.status,'SUBMITTED');
  assert.deepEqual(await history(),[next]);
});

test('DirectV2 preserves a changed reservation on final check failure',async t=>{
  const {rows}=browser(t);
  let sends=0;
  const changed=()=>{
    if(!rows.size) return;
    rows.set(rows.keys().next().value,'replacement');
    throw new Error('changed');
  };
  const sign=prepare(()=>{sends++;return hash;});
  await assert.rejects(submitOnce(tx,changed,sign),/changed/);
  assert.deepEqual([...rows.values()],['replacement']);
  await assert.rejects(submitOnce(tx,check,sign),/nonce/);
  assert.equal(sends,0);
});

test('DirectV2 fails closed on account changes, quota failure and missing readback',async t=>{
  const {storage}=browser(t);
  let calls=0;
  const send=()=>{calls++;return hash;};
  await assert.rejects(submitOnce(tx,check,async()=>({archive,send,recheck(){throw new Error('changed');}})),/changed/);
  storage.setItem=()=>{throw new Error('quota');};
  await assert.rejects(submitOnce(tx,check,prepare(send)),/quota/);
  storage.setItem=()=>{};
  await assert.rejects(submitOnce(tx,check,prepare(send)),/保存/);
  assert.equal(calls,0);
});
