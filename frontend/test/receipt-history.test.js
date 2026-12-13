import test from 'node:test';
import assert from 'node:assert/strict';
import {trackedPageMatches,receiptUpdateMatches,solanaReceiptSource} from '../src/model.js';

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

test('a final receipt may gain matching independent RPC evidence without changing settlement',()=>{
  const p=page(),r=p.items[0].receipt,all={...request,activeOnly:false};
  const transactionSha256='a'.repeat(64);
  Object.assign(r,{state:'FINALIZED',confirmationStatus:'finalized',slot:42,transactionSha256,
    caller:'caller',preparationHash:'b'.repeat(64),evidenceHash:'c'.repeat(64),feePreflight:{minimumSendContextSlot:40},
    settlement:{verified:true,actualInput:'50',actualOutput:'10',feeLamports:'5000',transactionSha256}});
  const legacy=structuredClone(r);
  assert(trackedPageMatches(p,all));
  assert.match(solanaReceiptSource(r),/单源/);
  const witness={slot:42,primaryFingerprint:'1'.repeat(64),witnessFingerprint:'2'.repeat(64),observationHash:'3'.repeat(64)};
  Object.assign(r,{updatedAtMs:21,witness});
  assert(trackedPageMatches(p,all));
  assert.match(solanaReceiptSource(r),/双源/);
  assert(receiptUpdateMatches(legacy,r));
  assert(receiptUpdateMatches({signature:r.signature},r));
  const pending={...legacy,state:'SUBMITTED',settlement:null,slot:null,confirmationStatus:null};
  assert(receiptUpdateMatches(pending,r));
  for(const change of [
    {caller:'other'},{recipient:'other'},{sellToken:'other'},{buyToken:'other'},
    {preparationHash:'d'.repeat(64)},{evidenceHash:'e'.repeat(64)},{createdAtMs:11},
    {transactionSha256:'f'.repeat(64),settlement:{...r.settlement,transactionSha256:'f'.repeat(64)}},
    {feePreflight:{minimumSendContextSlot:41}},{updatedAtMs:19},{caller:undefined}
  ]){
    for(const prior of [pending,legacy,r])assert(!receiptUpdateMatches(prior,{...r,...change}));
  }
  assert(!receiptUpdateMatches(r,{...r,witness:null}));
  assert(!receiptUpdateMatches(r,{...r,witness:{...witness,observationHash:'d'.repeat(64)}}));
  assert(!receiptUpdateMatches(legacy,{...r,settlement:{...r.settlement,actualOutput:'11'}}));
  for(const change of [
    {state:'CONFIRMED'},{state:'FAILED',settlement:null},{confirmationStatus:'confirmed'},
    {slot:41},{slot:-1,witness:{...witness,slot:-1}},{transactionSha256:'b'.repeat(64)},
    {error:{code:'FAILED'}},{witness:[]},{witness:false},
    ...[{slot:'42'},{extra:true},{primaryFingerprint:witness.witnessFingerprint},
      {witnessFingerprint:'A'.repeat(64)},{observationHash:'a'.repeat(63)}].map(part=>({witness:{...witness,...part}}))
  ]){
    const bad=structuredClone(p);
    Object.assign(bad.items[0].receipt,change);
    assert(!trackedPageMatches(bad,all));
    assert(!receiptUpdateMatches(legacy,bad.items[0].receipt));
  }
});
