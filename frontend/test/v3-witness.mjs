import assert from 'node:assert/strict';
import {readFile,writeFile} from 'node:fs/promises';
import path from 'node:path';
import {parseQuoteResponse} from '../src/model.js';
import {reviewV3Witness} from '../src/evm-wallet.js';
import {replayNode} from './v3-witness-rpc.mjs';

const dir=path.resolve(process.argv[2]);
const load=name=>readFile(path.join(dir,name+'.json'),'utf8');
const {rows}=JSON.parse(await load('report'));
const {fixture}=JSON.parse(await load('bundle'));
const {chains}=parseQuoteResponse(await load('quote-options'));
const results=[];
assert.equal(rows.length,4);
for(const {build:{prefix,wallet}} of rows){
  const template=parseQuoteResponse(await load(prefix+'-build'));
  const quote=parseQuoteResponse(await load(prefix+'-quote'));
  const chain=chains.find(c=>c.chainKey===quote.chainKey);
  const {success,reverted}=JSON.parse(await load(prefix+'-receipts'));
  const hash=success.hash;
  assert.equal(hash,reverted.hash);
  const original=wallet.multiSuccess.result,second=wallet.multiReverted.result;
  const previous={blockNumber:original.blockNumber,blockHash:original.blockHash};
  const node=(sample=success,options)=>replayNode(sample,fixture,options);
  const run=(a,b,prior=null,current=()=>true)=>
    reviewV3Witness(a,b,template,quote,chain,hash,current,prior);
  const checkpoint=b=>({number:String(BigInt(b.number)),hash:b.hash});
  const a=node(),b=node();
  assert.deepEqual(await run(a,b,previous),{...original,prior:'UNCHANGED',
    coverage:'COVERED',checkpoint:checkpoint(a.head)});
  for(const peer of [a,b]){
    assert(peer.calls.filter(([m,x])=>m==='eth_getBlockByNumber' && x==='finalized').length>=2);
    for(const method of ['eth_getBlockReceipts','eth_call','eth_getBalance','eth_getCode','eth_getTransactionByHash'])
      assert(peer.calls.some(([m])=>m===method),method);
    assert.deepEqual(peer.unexpected,[]);
  }
  const lag=node(success,{lag:true});
  assert.deepEqual(await run(node(),lag),{...original,prior:null,
    coverage:'NOT_COVERED',checkpoint:checkpoint(lag.parent)});
  const moved=node(reverted);
  assert.deepEqual(await run(moved,node(reverted),previous),{...second,prior:'ORPHANED',
    coverage:'COVERED',checkpoint:checkpoint(moved.head)});
  const absent=(sample=success,observation='UNKNOWN',mutate)=>node(sample,{pending:true,observation,mutate});
  const pending={status:'PENDING',hash,prior:null,coverage:null,checkpoint:null};
  const observations=['UNKNOWN','SEEN_PENDING','NONCE_CONSUMED'];
  for(const observation of observations){
    const peers=[absent(success,observation),absent(success,observation)];
    assert.deepEqual(await run(...peers),{...pending,observation});
    for(const peer of peers){
      assert.deepEqual(peer.unexpected,[]);
      for(const method of ['eth_getTransactionByHash','eth_getTransactionReceipt','eth_getTransactionCount'])
        assert(peer.calls.filter(([m])=>m===method).length>=2,method);
      assert(peer.calls.some(([m,arg])=>m==='eth_getBlockByNumber' && arg===peer.parent.number));
    }
    assert.deepEqual(await run(absent(reverted,observation),absent(reverted,observation),previous),
      {...pending,observation,prior:'ORPHANED'});
  }
  const rejected=[];
  async function reject(name,...args){
    await assert.rejects(run(...args));
    for(const n of args.slice(0,2))assert.deepEqual(n.unexpected,[]);
    rejected.push(name);
  }
  await reject('sameProvider',a,a);
  await reject('pendingMismatch',node(),absent(success));
  await reject('pendingVisibility',absent(),absent(success,'SEEN_PENDING'));
  await reject('pendingConsumption',absent(),absent(success,'NONCE_CONSUMED'));
  await reject('differentConsumedNonces',absent(success,'NONCE_CONSUMED'),
    absent(success,'NONCE_CONSUMED',(m,arg,n)=>m==='eth_getTransactionCount'?'0x'+(BigInt(n)+1n).toString(16):n));
  await reject('pendingHeads',absent(),absent(reverted));
  const ignoresPin=absent(),request=ignoresPin.request;
  ignoresPin.request=payload=>payload.method==='eth_getTransactionCount'
    ?'0x'+BigInt(template.transactionContext.nonce).toString(16):request(payload);
  await reject('unreliablePendingNonce',absent(),ignoresPin);
  await reject('canonicalDisappearance',absent(success),absent(success),previous);
  await reject('conflictingInclusion',node(),node(reverted));
  await reject('cancelled',node(),node(),null,()=>false);
  const badHash='0x'+'ab'.repeat(32);
  const tx=success.records.find(r=>r.method==='eth_getTransactionByHash' && r.params[0]===hash).result;
  const receipt=success.records.find(r=>r.method==='eth_getTransactionReceipt' && r.params[0]===hash).result;
  // Give both providers the same bad response. Agreement alone cannot
  // establish that the observed transaction matches the signed template.
  for(const [name,method,change,at=1] of [
    ['pendingHash','eth_getTransactionByHash',r=>({...r,hash:badHash})],
    ['pendingSender','eth_getTransactionByHash',r=>({...r,from:tx.to})],
    ['pendingSignature','eth_getTransactionByHash',r=>({...r,r:'0x1'})],
    ['pendingInput','eth_getTransactionByHash',r=>({...r,input:'0x'})],
    ['pendingNonce','eth_getTransactionByHash',r=>({...r,nonce:'0x'+(BigInt(tx.nonce)+1n).toString(16)})],
    ['pendingMined','eth_getTransactionByHash',()=>tx],
    ['pendingPartial','eth_getTransactionByHash',r=>({...r,transactionIndex:'0x0'})],
    ['pendingSpent','eth_getTransactionCount',n=>'0x'+(BigInt(n)+1n).toString(16)],
    ['pendingVanished','eth_getTransactionByHash',()=>null,2],
    ['pendingIncluded','eth_getTransactionReceipt',()=>receipt,2],
    ['pendingHeadMoved','eth_getBlockByNumber',r=>({...r,hash:badHash}),2],
    ['pendingInBlock','eth_getBlockByNumber',r=>({...r,transactions:[hash]})]
  ]){
    let changed=false;
    function invalid(){
      let calls=0;
      return absent(success,'SEEN_PENDING',(m,arg,r)=>{
        if(m!==method || (m==='eth_getBlockByNumber' && arg!=='latest') || ++calls<at)return r;
        changed=true;
        return change(r);
      });
    }
    await reject(name,invalid(),invalid());
    assert(changed,name);
  }
  for(const [name,method,arg,change,at=1] of [
    ['chain','eth_chainId',undefined,()=>'0x1'],
    ['invalidReceipt','eth_getTransactionReceipt',hash,r=>({...r,gasUsed:'0x1'})],
    ['missingTag','eth_getBlockByNumber','finalized',()=>null],
    ['wrongTag','eth_getBlockByNumber','finalized',r=>({...r,hash:badHash})],
    ['tagTimestamp','eth_getBlockByNumber','finalized',
      r=>({...r,timestamp:'0x'+(BigInt(r.timestamp)+1n).toString(16)})],
    ['canonicalStateRoot','eth_getBlockByNumber',a.head.number,r=>({...r,stateRoot:badHash}),3],
    ['aheadOfLatest','eth_getBlockByNumber','latest',()=>a.parent],
    ['tagRegression','eth_getBlockByNumber','finalized',()=>a.parent,2],
    ['inclusionReorg','eth_getBlockByNumber',a.head.number,r=>({...r,hash:badHash}),2]
  ]){
    let changes=0,calls=0;
    const peer=node(success,{mutate(m,x,r){
      if(m!==method || x!==arg || ++calls!==at)return r;
      const next=change(r);
      if(JSON.stringify(next)!==JSON.stringify(r))changes++;
      return next;
    }});
    await reject(name,node(),peer);
    assert.equal(changes,1,name);
  }
  results.push({prefix,covered:true,lagged:true,reIncluded:true,disappeared:true,pending:true,observations,rejected});
}
const report={passed:true,syntheticFinalized:true,results};
await writeFile(path.join(dir,'v3-witness.json'),JSON.stringify(report,null,2)+'\n');
console.log(JSON.stringify(report));
