import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import path from 'node:path';
import {expiryFixture} from './expiry-fixture.js';
import {trackedPageMatches,receiptUpdateMatches,solanaReceiptSource,solanaReplayMatches,
  encodeSolanaIntent,decodeSolanaIntent,pinSolanaTerminal,solanaIntentMatches} from '../src/model.js';

const chainKey='solana:mainnet-beta';
const request={chainKey,limit:2,activeOnly:true,refresh:false};
const signature=n=>'1'.repeat(63)+n;

const validPage=r=>trackedPageMatches({chainKey:r.chainKey,items:[{receipt:r}],nextAfter:null,
  productionReady:false},{...request,chainKey:r.chainKey,activeOnly:false});

test('paired expiry binds both RPCs, validity, context and session without sealing the outcome',async()=>{
  const r=expiryFixture({...page().items[0].receipt,caller:'payer',preparationHash:'a'.repeat(64),
    transactionSha256:'b'.repeat(64),evidenceHash:'c'.repeat(64)});
  assert(validPage(r));
  assert(await solanaReplayMatches(r));
  assert.match(solanaReceiptSource(r),/主节点高度 81.*见证节点高度 83.*仍可复查/);
  const legacy=structuredClone(r);
  delete legacy.error.expiryReview;
  assert(validPage(legacy));
  assert.doesNotMatch(solanaReceiptSource(legacy),/过期复查/);
  assert(receiptUpdateMatches(legacy,r));
  assert(!receiptUpdateMatches(r,legacy));
  for(const patch of [
    {primaryFingerprint:'0'.repeat(64)},{witnessFingerprint:'1'.repeat(64)},
    {witnessFingerprint:r.error.expiryReview.primaryFingerprint},{lastValidBlockHeight:79},
    {witnessHeight:80},{primaryHeight:80},{primaryHeight:82},{primaryContextSlot:119},
    {witnessContextSlot:119},{witnessHeight:2**53},{primaryContextSlot:120.5},{extra:true}
  ]){
    const bad=structuredClone(r);
    Object.assign(bad.error.expiryReview,patch);
    assert(!validPage(bad));
    assert(!receiptUpdateMatches(legacy,bad));
    assert(!await solanaReplayMatches(bad));
    assert.doesNotMatch(solanaReceiptSource(bad),/过期复查/);
  }
  for(const patch of [{state:'UNKNOWN'},{slot:120},{confirmationStatus:'confirmed'},{witness:{}},
    {settlement:{}},{failureFee:{}},{error:{...r.error,expiryReview:null}},
    {error:{...r.error,code:'OTHER'}},{feePreflight:{...r.feePreflight,minimumSendContextSlot:121}},
    {feePreflight:{...r.feePreflight,blockhashValidity:{lastValidBlockHeight:79}}}])
    assert(!validPage({...r,...patch}));
  const router='http://localhost:9876';
  const raw=await encodeSolanaIntent(router,{...r,replayBinding:r.feePreflight.signedSimulation.bindingHash},[],
    {quote:{kind:'EXACT_IN',minBuyAmount:'970'},preparation:{quoteKind:'EXACT_IN',requiredInput:'1000',quotedInput:'1000'}});
  const pinned=await pinSolanaTerminal(router,await decodeSolanaIntent(router,raw),r);
  const local=await decodeSolanaIntent(router,pinned.raw);
  assert(await solanaIntentMatches(local,r));
  assert(!await solanaIntentMatches(local,legacy));
  const processed={...r,state:'PROCESSED',slot:123,confirmationStatus:'processed',error:null};
  for(const bad of [{...r,state:'UNKNOWN',error:null},{...processed,slot:119},{...processed,confirmationStatus:null}]){
    assert(!receiptUpdateMatches(r,bad));
    assert(!await solanaIntentMatches(local,bad));
  }
  assert(await solanaIntentMatches(local,processed));
  const second=structuredClone(r);
  second.error.expiryReview.witnessHeight++;
  assert(!await solanaIntentMatches(local,second));
  const reopened=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,local,processed)).raw);
  assert(await solanaIntentMatches(reopened,second));
  const repinned=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,reopened,second)).raw);
  assert(await solanaIntentMatches(repinned,second));
  assert(!await solanaIntentMatches(repinned,r));
  assert(!await solanaIntentMatches(repinned,legacy));
});

test('legacy receipt upgrades check the preflight fields that were originally recorded',async()=>{
  const r=expiryFixture({...page().items[0].receipt,preparationHash:'a'.repeat(64),
    transactionSha256:'b'.repeat(64),evidenceHash:'c'.repeat(64)});
  const oldFee={...r.feePreflight};
  delete oldFee.finalizedBlockReview;
  for(const feePreflight of [null,{minimumSendContextSlot:120},oldFee]){
    const upgraded={...r,feePreflight};
    const prior={...upgraded,error:{code:'SIGNATURE_NOT_OBSERVED',height:81}};
    assert(validPage(upgraded));
    assert(await solanaReplayMatches(upgraded));
    assert(receiptUpdateMatches(prior,upgraded));
    assert(!receiptUpdateMatches(upgraded,prior));
    assert.match(solanaReceiptSource(upgraded),/双源 RPC 过期复查/);
    assert.doesNotMatch(solanaReceiptSource(upgraded),/提交前区块复核/);
  }
  assert(!validPage({...r,feePreflight:{...oldFee,minimumSendContextSlot:121}}));
  assert(!validPage({...r,feePreflight:{...oldFee,blockhashValidity:{lastValidBlockHeight:79}}}));
});

const fixtureDir=process.env.XONE_EXPIRY_FIXTURE_DIR;
if(fixtureDir)test('Router expiry proof and late finalized fill round-trip through public history',async()=>{
  const load=async name=>JSON.parse(await readFile(path.join(fixtureDir,name+'.json'),'utf8'));
  const expired=await load('expired'),recovered=await load('recovered');
  assert.equal(expired.state,'EXPIRED');
  assert.equal(recovered.state,'FINALIZED');
  for(const r of [expired,recovered]){
    assert(validPage(r));
    assert(await solanaReplayMatches(r));
  }
  assert(receiptUpdateMatches(expired,recovered));
  for(const fee of [null,{...expired.feePreflight}]){
    if(fee){
      fee.modelVersion='xone-solana-fee-preflight/1';
      delete fee.finalBlockhashValidity;
      delete fee.finalizedBlockReview;
    }
    const legacy={...expired,feePreflight:fee};
    assert(validPage(legacy));
    assert(await solanaReplayMatches(legacy));
    assert.match(solanaReceiptSource(legacy),/双源 RPC 过期复查/);
  }
  assert.match(solanaReceiptSource(expired),/主节点高度 1000000000.*见证节点高度 1000000003/);
  assert.doesNotMatch(solanaReceiptSource(recovered),/过期复查/);
  const bad=structuredClone(expired);
  bad.error.expiryReview.witnessContextSlot=expired.feePreflight.minimumSendContextSlot-1;
  assert(!validPage(bad));
});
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
