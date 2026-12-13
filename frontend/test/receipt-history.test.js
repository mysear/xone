import test from 'node:test';
import assert from 'node:assert/strict';
import {trackedPageMatches} from '../src/model.js';

const chainKey='solana:mainnet-beta';
const request={chainKey,limit:2,activeOnly:true,refresh:false};
const signature=n=>'1'.repeat(63)+n;
function page(){
  const items=[2,3].map(n=>({receipt:{
    signature:signature(n),chainKey,signed:true,sendAttempted:true,productionReady:false,
    quoteId:'quote'+n,recipient:'recipient',sellToken:'sell',buyToken:'buy',
    createdAtMs:10,updatedAtMs:20,state:'EXPIRED'
  }}));
  return {chainKey,productionReady:false,items,nextAfter:signature(3)};
}

test('journal pages require ascending 64-byte signatures and an exclusive cursor',()=>{
  const p=page();
  assert(trackedPageMatches(p,request));
  assert(trackedPageMatches({...p,items:[],nextAfter:null},request));
  assert(!trackedPageMatches(p,{...request,after:signature(2)}));
  assert(!trackedPageMatches(p,{...request,limit:1}));
  assert(!trackedPageMatches({...p,nextAfter:signature(4)},request));
  assert(!trackedPageMatches({...p,items:p.items.slice(1)},request));
  assert(!trackedPageMatches({...p,items:[p.items[1],p.items[1]]},request));
  assert(!trackedPageMatches({...p,items:[...p.items].reverse(),nextAfter:null},request));
  for(const invalid of ['1'.repeat(63),'1'.repeat(65),signature('0'),'z'.repeat(88)]){
    const bad=page();
    bad.items[1].receipt.signature=invalid;
    assert(!trackedPageMatches({...bad,nextAfter:null},request));
  }
});

test('journal rows stay bound to the requested chain and public receipt shape',()=>{
  assert(!trackedPageMatches({...page(),chainKey:'solana:devnet'},request));
  for(const change of [
    {chainKey:'solana:devnet'},{state:'invalid'},{state:'constructor'},
    {signed:false},{sendAttempted:false},{productionReady:true},{updatedAtMs:9},
    {signedTransaction:'unexpected'},{preparation:{}},{quoteId:null},{recipient:''}
  ]){
    const p=page();
    Object.assign(p.items[0].receipt,change);
    assert(!trackedPageMatches(p,request));
  }
});

test('refresh can finalize a row and retain an expired snapshot beside an error',()=>{
  const p=page();
  p.items[0].error='RECEIPT_STALE_RPC';
  const r=p.items[1].receipt;
  r.state='FINALIZED';
  r.settlement={verified:true,actualInput:'50',actualOutput:'10',feeLamports:'5000'};
  const refresh={...request,refresh:true};
  assert(trackedPageMatches(p,refresh));
  assert(!trackedPageMatches(p,{...request,activeOnly:false}));
  delete p.items[0].error;
  assert(!trackedPageMatches(p,request));
  assert(trackedPageMatches(p,{...request,activeOnly:false}));
  r.settlement.actualInput=50;
  assert(!trackedPageMatches(p,refresh));
});
