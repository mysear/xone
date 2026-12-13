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
  const absent=sample=>node(sample,{pending:true});
  const pending={status:'PENDING',hash,prior:null,coverage:null,checkpoint:null};
  assert.deepEqual(await run(absent(success),absent(success)),pending);
  assert.deepEqual(await run(absent(reverted),absent(reverted),previous),{...pending,prior:'ORPHANED'});
  const rejected=[];
  async function reject(name,...args){
    await assert.rejects(run(...args));
    for(const n of args.slice(0,2))assert.deepEqual(n.unexpected,[]);
    rejected.push(name);
  }
  await reject('sameProvider',a,a);
  await reject('pendingMismatch',node(),absent(success));
  await reject('canonicalDisappearance',absent(success),absent(success),previous);
  await reject('conflictingInclusion',node(),node(reverted));
  await reject('cancelled',node(),node(),null,()=>false);
  const badHash='0x'+'ab'.repeat(32);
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
  results.push({prefix,covered:true,lagged:true,reIncluded:true,disappeared:true,pending:true,rejected});
}
const report={passed:true,syntheticFinalized:true,results};
await writeFile(path.join(dir,'v3-witness.json'),JSON.stringify(report,null,2)+'\n');
console.log(JSON.stringify(report));
