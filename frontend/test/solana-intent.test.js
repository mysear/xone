import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import path from 'node:path';
import {hash} from './build-fixture.js';
import {decodeSolanaIntent,encodeSolanaIntent,pinSolanaTerminal,solanaIntentMatches,
  decodeSolanaIntents,encodeSolanaIntents,solanaIntentLimit,
  receiptUpdateMatches,solanaReplayMatches,solanaReceiptSource,parseQuoteResponse,
  solanaIntermediatePlan,solanaPreparationMatches} from '../src/model.js';

const router='http://localhost:9876', key=n=>'1'.repeat(31)+n;
const identity={signature:'1'.repeat(64),chainKey:'solana:localnet',quoteId:'quote-local',
  caller:key(2),recipient:key(3),sellToken:key(4),buyToken:key(5),
  evidenceHash:hash('evidence'),transactionSha256:hash('wire'),preparationHash:hash('preparation')};
const replayBinding=hash('replay');
const intent={...identity,replayBinding};
const plan=[{address:key(6),mint:key(7),created:false},{address:key(8),mint:key(9),created:true}];
const pending={...identity,state:'SUBMITTED',signed:true,sendAttempted:true,productionReady:false,
  createdAtMs:100,updatedAtMs:100,feePreflight:{minimumSendContextSlot:7,signedSimulation:{bindingHash:replayBinding}}};
const rows=plan.map(({address,mint,created})=>({address,mint,rentDepositNative:created?'3':'0',
  creditedTokenAmount:'5'}));
const settlement={verified:true,transactionSha256:identity.transactionSha256,actualInput:'2',actualOutput:'4',
  minBuyAmount:'4',maxSellAmount:'5',feeLamports:'5000',actualPersistentRentLamports:'3',intermediateAccounts:rows};
const final={...pending,state:'FINALIZED',settlement,slot:8,confirmationStatus:'finalized'};
const witness={primaryFingerprint:hash('primary'),witnessFingerprint:hash('secondary'),
  slot:8,observationHash:hash('observation')};
const limits={quote:{kind:'EXACT_OUT'},preparation:{quoteKind:'EXACT_OUT',requiredInput:'5',
  quotedInput:'2',minBuyAmount:'4',quotedOutput:'10971'}};
const restore=async(input=limits)=>decodeSolanaIntent(router,await encodeSolanaIntent(router,intent,plan,input));

test('session contains only public signature and commitments, legacy is a valid signature only',async()=>{
  const raw=await encodeSolanaIntent(router,{...intent,signedTransaction:'never-save',token:'secret'},plan,limits);
  const body=JSON.parse(raw);
  assert.deepEqual(Object.keys(body).sort(),['accountHash','checksum','creationMask','exactIn','intentHash',
    'limitsHash','signature','terminalHash','version','witnessHash']);
  for (const value of [router,'never-save','secret',intent.quoteId,identity.caller,identity.recipient,
    plan[0].address,plan[1].mint,replayBinding]) assert(!raw.includes(value));
  assert.equal((await decodeSolanaIntent(router,raw)).intent.signature,identity.signature);
  await assert.rejects(decodeSolanaIntent(router+'2',raw));
  for (const patch of [{signature:'1'.repeat(63)+'2'},{version:2},{creationMask:'10'},
    {accountHash:hash('other')},{intentHash:hash('other')},{checksum:hash('other')},
    {terminalHash:hash('other')},{token:'secret'}])
    await assert.rejects(decodeSolanaIntent(router,JSON.stringify({...body,...patch})));
  for (const malformed of [raw.slice(0,-1),'null','','ui-test','1'.repeat(65),'x'.repeat(1025)])
    await assert.rejects(decodeSolanaIntent(router,malformed));
  const old=await decodeSolanaIntent(router,identity.signature);
  assert(await solanaIntentMatches(old,final));
  assert.equal(await pinSolanaTerminal(router,old,final),null);
  await assert.rejects(encodeSolanaIntent(router,{...intent,replayBinding:null},plan,limits));
  await assert.rejects(encodeSolanaIntent(router,intent,[...plan].reverse(),limits));
});

test('multiple Solana intents keep only validated wires and preserve independent terminal pins',async()=>{
  const older=await restore();
  const signature='1'.repeat(63)+'2';
  const newer=await decodeSolanaIntent(router,await encodeSolanaIntent(router,{...intent,signature},plan,limits));
  const legacy=await decodeSolanaIntent(router,'1'.repeat(63)+'3');
  for(const local of [older,legacy]){
    assert.equal(await encodeSolanaIntents(router,[local]),local.raw);
    assert.deepEqual(await decodeSolanaIntents(router,local.raw),[local]);
  }
  const live={...newer,intent:{...intent,signature},observed:pending,signedTransaction:'never-save'};
  const wire=await encodeSolanaIntents(router,[live,older,legacy]);
  const body={version:1,records:[newer.raw,older.raw,legacy.raw]};
  assert.deepEqual(JSON.parse(wire),{...body,checksum:hash(['xone-solana-session',router,body])});
  const locals=await decodeSolanaIntents(router,wire);
  assert.deepEqual(locals,[newer,older,legacy]);
  Object.assign(locals[1],await pinSolanaTerminal(router,locals[1],final));
  const [first,second,last]=await decodeSolanaIntents(router,await encodeSolanaIntents(router,locals));
  assert.deepEqual(first,newer);
  assert.deepEqual(last,legacy);
  assert(await solanaIntentMatches(second,final));
  assert(!await solanaIntentMatches(second,pending));
  assert(await solanaIntentMatches(first,{...pending,signature}));
});

test('twenty v4 intents fit with full fingerprints and terminal or expiry pins',async()=>{
  const rows=await Promise.all(Array.from('23456789ABCDEFGHJKLM',async(c,i)=>{
    const body={version:4,blocksHash:hash('blocks'),anchorHash:hash('anchor'),primaryFingerprint:hash('source'),
      reviewHash:hash('review'),signature:'3'+'1'.repeat(86)+c,intentHash:hash(c),exactIn:false,
      limitsHash:hash('limits'),accountHash:hash('accounts'),creationMask:'1010101',
      terminalHash:i%2?hash('terminal'):null,witnessHash:i%2?hash('witness'):null,
      ...i%2?{}:{expiryHash:hash('expiry')}};
    const raw=JSON.stringify({...body,checksum:hash(['xone-solana-session',router,body])});
    assert(raw.length<=1024);
    return decodeSolanaIntent(router,raw);
  }));
  assert.equal(rows.length,20);
  assert.deepEqual(await decodeSolanaIntents(router,await encodeSolanaIntents(router,rows)),rows);
});

test('Solana session fails as a whole on reordered, corrupt, duplicate or excess records',async()=>{
  assert.equal(solanaIntentLimit,20);
  const local=await restore();
  const legacy=await Promise.all(Array.from('23456789ABCDEFGHJKLM',c=>decodeSolanaIntent(router,'1'.repeat(63)+c)));
  const full=[local,...legacy.slice(1)];
  const raw=await encodeSolanaIntents(router,full);
  assert.deepEqual(await decodeSolanaIntents(router,raw),full);
  const {records,checksum}=JSON.parse(raw);
  const seal=rows=>JSON.stringify({version:1,records:rows,checksum:hash(['xone-solana-session',router,{version:1,records:rows}])});
  for(const bad of [raw.slice(0,-1),raw+' ',raw.repeat(100),
    JSON.stringify({version:1,records:[...records].reverse(),checksum}),
    JSON.stringify({version:1,records:records.slice(1),checksum}),
    JSON.stringify({version:1,records,checksum,signedTransaction:'unexpected'}),
    seal([]),seal([local.raw]),seal([local.raw,identity.signature]),seal([...records,legacy[0].raw]),
    seal([local.raw,raw]),seal([local.raw,'broken']),seal([local.raw,legacy[0].raw,null])])
    await assert.rejects(decodeSolanaIntents(router,bad));
  await assert.rejects(decodeSolanaIntents(router+'2',raw));
  const oldOnly=await encodeSolanaIntents(router,legacy);
  await assert.rejects(decodeSolanaIntents(router+'2',oldOnly));
  for(const invalid of [[],[...legacy,local],[local,local],[{...local,intent:legacy[0].intent}],
    [local,{...legacy[0],raw:'malformed'}]])
    await assert.rejects(encodeSolanaIntents(router,invalid));
  await assert.rejects(encodeSolanaIntents(router+'2',[local,legacy[0]]));
});

test('restored intent checks the original replay and intermediate identity and rent after pending',async()=>{
  const local=await restore();
  assert(await solanaIntentMatches(local,pending));
  assert.equal(await pinSolanaTerminal(router,local,pending),null);
  assert(await solanaIntentMatches(local,final));
  for (const k of Object.keys(identity).filter(k=>k!=='signature'))
    assert(!await solanaIntentMatches(local,{...pending,[k]:hash('other')}));
  assert(!await solanaIntentMatches(local,{...pending,feePreflight:null}));
  assert(!await solanaIntentMatches(local,{...pending,feePreflight:{signedSimulation:{bindingHash:hash('other')}}}));
  for (const intermediateAccounts of [[rows[0]],[{...rows[0],mint:key(8)},rows[1]],
    [{...rows[0],address:key(5)},rows[1]],
    [{...rows[0],rentDepositNative:'3'},{...rows[1],rentDepositNative:'0'}]])
    assert(!await solanaIntentMatches(local,{...final,settlement:{...settlement,intermediateAccounts}}));
  const direct=await decodeSolanaIntent(router,await encodeSolanaIntent(router,intent,[],limits));
  assert(!await solanaIntentMatches(direct,final));
  const other={...final,signature:'1'.repeat(63)+'2'};
  assert(await solanaIntentMatches(local,other));
  assert.equal(await pinSolanaTerminal(router,local,other),null);
});

test('a single-source observation must agree with its transaction and limits before first pin',async()=>{
  const local=await restore();
  const confirmed={...final,state:'CONFIRMED',confirmationStatus:'confirmed'};
  assert(await solanaIntentMatches(local,confirmed));
  assert.equal(await pinSolanaTerminal(router,local,confirmed),null);
  for (const bad of [{...confirmed,confirmationStatus:'finalized'},{...final,slot:6},
    {...final,confirmationStatus:'confirmed'},{...final,slot:null},{...final,error:{code:'FAIL'}},
    {...final,feePreflight:{...pending.feePreflight,minimumSendContextSlot:null}},
    ...[{transactionSha256:hash('wrong')},{transactionSha256:null},{actualInput:'0'},
      {actualInput:'6'},{actualOutput:'3'},{maxSellAmount:null},{minBuyAmount:'-1'}]
      .map(patch=>({...final,settlement:{...settlement,...patch}}))]) {
    assert(!await solanaIntentMatches(local,bad));
    if (bad.state==='FINALIZED') await assert.rejects(pinSolanaTerminal(router,local,bad));
  }
});

test('the first settlement must use locally committed limits and the ExactIn payment',async()=>{
  const exactIn=await restore({quote:{kind:'EXACT_IN',minBuyAmount:'4'},
    preparation:{quoteKind:'EXACT_IN',requiredInput:'5',quotedInput:'2'}});
  const exactOut=await restore();
  const update=patch=>({...final,settlement:{...settlement,...patch}});
  assert(await solanaIntentMatches(exactIn,final));
  assert(!await solanaIntentMatches(exactIn,update({actualInput:'1'})));
  assert(await solanaIntentMatches(exactOut,update({actualInput:'1',actualOutput:'10971'})));
  for (const local of [exactIn,exactOut]) {
    assert(!await solanaIntentMatches(local,update({maxSellAmount:'6',actualInput:'6'})));
    assert(!await solanaIntentMatches(local,update({minBuyAmount:'1',actualOutput:'1'})));
  }
  const fallback=await restore({quote:limits.quote,preparation:{...limits.preparation,minBuyAmount:undefined,quotedOutput:'4'}});
  assert(await solanaIntentMatches(fallback,final));
});

test('restored terminal settlement cannot change, regress or lose a witness',async()=>{
  const local=await restore();
  const settled=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,local,final)).raw);
  await assert.rejects(pinSolanaTerminal(router+'2',local,final));
  assert(!await solanaIntentMatches(settled,pending));
  for (const patch of [{actualOutput:'3'},{actualInput:'3'},{feeLamports:'4000'},
    {intermediateAccounts:[{...rows[0],creditedTokenAmount:'4'},rows[1]]}])
    assert(!await solanaIntentMatches(settled,{...final,settlement:{...settlement,...patch}}));
  const observed={...final,witness,updatedAtMs:102};
  assert(await solanaIntentMatches(settled,observed));
  const pinned=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,settled,observed)).raw);
  assert(await solanaIntentMatches(pinned,observed));
  assert.equal(await pinSolanaTerminal(router,pinned,observed),null);
  assert(!await solanaIntentMatches(pinned,final));
  assert(!await solanaIntentMatches(pinned,{...observed,witness:{...witness,observationHash:hash('other')}}));
});

test('a finalized block witness is bounded and cannot be replaced or downgraded',async()=>{
  const local=await restore();
  const block={blockhash:key(2),previousBlockhash:key(3),parentSlot:5,
    signatureIndex:1,signatureCount:2,signaturesHash:hash('ordered')};
  const record=b=>({...final,witness:{...witness,block:b}});
  for (const patch of [{blockhash:key(1)},{previousBlockhash:key(2)},{previousBlockhash:'0'},
    {parentSlot:8},{parentSlot:-1},{signatureIndex:2},{signatureIndex:0.5},{signatureIndex:-1},
    {signatureCount:65537},{signatureCount:0},{signaturesHash:'invalid'},{extra:true}])
    assert(!await solanaIntentMatches(local,record({...block,...patch})));
  assert(!await solanaIntentMatches(local,record(null)));
  const pinned=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,local,record(block))).raw);
  assert(await solanaIntentMatches(pinned,record(block)));
  assert(!await solanaIntentMatches(pinned,record({...block,parentSlot:6})));
  assert(!await solanaIntentMatches(pinned,{...final,witness}));
});

test('a pinned dual-source observation upgrades once with the same endpoints and linked digest',async()=>{
  const old={...final,witness};
  const local=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,await restore(),old)).raw);
  const block={blockhash:key(2),previousBlockhash:key(3),parentSlot:5,
    signatureIndex:1,signatureCount:2,signaturesHash:hash('ordered')};
  const upgrade=(w,b)=>({...final,legacyObservationHash:w.observationHash,
    witness:{...w,block:b,observationHash:hash(['xone-solana-receipt-witness/2',w.observationHash,b])}});
  const next=upgrade(witness,block);
  assert(receiptUpdateMatches(old,next));
  assert(await solanaIntentMatches(local,next));
  for(const patch of [{primaryFingerprint:hash('other')},{witnessFingerprint:hash('other')},
    {observationHash:hash('other')}]){
    const changed=upgrade({...witness,...patch},block);
    assert(!receiptUpdateMatches(old,changed));
    assert(!await solanaIntentMatches(local,changed));
  }
  assert(!await solanaIntentMatches(local,{...next,witness:{...next.witness,block:{...block,parentSlot:4}}}));
  assert(!await solanaIntentMatches(local,{...next,legacyObservationHash:null}));
  const sealed=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,local,next)).raw);
  assert(!receiptUpdateMatches(next,old));
  assert(!await solanaIntentMatches(sealed,old));
  assert(!await solanaIntentMatches(sealed,upgrade(witness,{...block,parentSlot:4})));
  assert.equal(await pinSolanaTerminal(router,sealed,next),null);
});

test('pre-send block review binds the prepared source and the first observed pair across reloads',async()=>{
  const anchor={slot:5,parentSlot:3,blockhash:key(2),previousBlockhash:key(3),timestampMs:1000};
  const quote={...limits.quote,chainKey:identity.chainKey,snapshotRef:{block:{chain_key:identity.chainKey,
    number_or_slot:5,hash:key(2),parent_hash:key(3),timestamp_ms:1000}}};
  const preparation={...limits.preparation,ready:true,observedSlot:5,costs:{accountObservedSlot:5},
    finalizedBlocks:{relationship:'SAME_SLOT',quote:anchor,accounts:anchor},
    rpcSourceSelection:{selectedSourceFingerprint:witness.primaryFingerprint,
      policy:'ONE_ENDPOINT_PER_ATTEMPT',configuredSources:2}};
  const local=await restore({quote,preparation});
  const review={accountBlock:{slot:5,blockhash:key(2)},blocksHash:hash(preparation.finalizedBlocks),primaryFingerprint:witness.primaryFingerprint,
    witnessFingerprint:witness.witnessFingerprint};
  const checked={...pending,feePreflight:{...pending.feePreflight,finalizedBlockReview:review}};
  const {anchorHash,checksum,...v2}=local.commitment;
  v2.version=2;
  v2.blocksHash=review.blocksHash;
  const old=await decodeSolanaIntent(router,JSON.stringify({...v2,checksum:hash(['xone-solana-session',router,v2])}));
  const previous=structuredClone(checked);
  delete previous.feePreflight.finalizedBlockReview.accountBlock;
  assert(await solanaIntentMatches(old,previous));
  assert(!await solanaIntentMatches(local,previous));
  const change=fields=>({...checked,feePreflight:{...checked.feePreflight,finalizedBlockReview:{...review,...fields}}});
  assert(await solanaIntentMatches(local,checked));
  assert.match(solanaReceiptSource(checked),/提交前区块复核（双源 RPC）/);
  assert(!await solanaIntentMatches(local,pending));
  for (const patch of [{blocksHash:hash('fork')},{primaryFingerprint:hash('other')},{witnessFingerprint:null},
    {witnessFingerprint:review.primaryFingerprint},{extra:true}])
    assert(!await solanaIntentMatches(local,change(patch)));
  const pinned=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,local,checked)).raw);
  assert(!await solanaIntentMatches(pinned,change({witnessFingerprint:hash('replacement')})));
  assert(!await solanaIntentMatches(pinned,{...final,feePreflight:checked.feePreflight,witness}));
  assert.equal(await pinSolanaTerminal(router,pinned,checked),null);
  const {timestampMs,...first}=anchor;
  const block={blockhash:key(4),previousBlockhash:first.blockhash,parentSlot:5,signatureIndex:0,
    signatureCount:1,signaturesHash:hash('order'),ancestry:[first]};
  const terminal={...final,feePreflight:checked.feePreflight,legacyObservationHash:witness.observationHash,
    witness:{...witness,block,observationHash:hash(['xone-solana-receipt-witness/2',witness.observationHash,block])}};
  assert(await solanaIntentMatches(pinned,terminal));
  assert.match(solanaReceiptSource(terminal),/回溯 1 条父链接至账户槽 5/);
  const saved=await pinSolanaTerminal(router,pinned,terminal);
  assert(saved.raw.length<=1024);
  assert(await solanaIntentMatches(await decodeSolanaIntent(router,saved.raw),terminal));
  for(const change of [b=>delete b.ancestry,b=>b.ancestry[0].parentSlot--,
    b=>b.ancestry[0].blockhash=key(8),b=>b.ancestry[0].previousBlockhash=b.blockhash,
    b=>b.ancestry[0].slot++,b=>b.ancestry.push(b.ancestry[0]),b=>b.parentSlot--]){
    const bad=structuredClone(terminal);
    change(bad.witness.block);
    bad.witness.observationHash=hash(['xone-solana-receipt-witness/2',witness.observationHash,bad.witness.block]);
    assert(!await solanaIntentMatches(pinned,bad),String(change));
  }
});

test('settlement ancestry counts actual links across skipped slots',()=>{
  const digits='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
  const id=i=>'1'.repeat(30)+digits[5+Math.floor(i/58)]+digits[i%58];
  for(const count of [1,2,160,161]){
    const ancestry=Array.from({length:count},(_,i)=>({slot:10+2*i,parentSlot:8+2*i,
      blockhash:id(i+1),previousBlockhash:id(i)}));
    const slot=10+2*count;
    const block={blockhash:id(count+1),previousBlockhash:id(count),parentSlot:slot-2,ancestry,
      signatureIndex:0,signatureCount:1,signaturesHash:hash('order')};
    const feePreflight={...pending.feePreflight,finalizedBlockReview:{
      accountBlock:{slot:10,blockhash:id(1)},blocksHash:hash('blocks'),
      primaryFingerprint:witness.primaryFingerprint,witnessFingerprint:witness.witnessFingerprint}};
    const next={...final,slot,feePreflight,legacyObservationHash:witness.observationHash,
      witness:{...witness,slot,block,observationHash:hash(['xone-solana-receipt-witness/2',witness.observationHash,block])}};
    assert.equal(receiptUpdateMatches(intent,next),count<=160);
  }
});

test('Solana checks both validity observations and remembers a local dispatch skip across reload',async()=>{
  const anchor={slot:5,parentSlot:3,blockhash:key(2),previousBlockhash:key(3),timestampMs:1000};
  const quote={...limits.quote,chainKey:identity.chainKey,snapshotRef:{block:{chain_key:identity.chainKey,
    number_or_slot:5,hash:key(2),parent_hash:key(3),timestamp_ms:1000}}};
  const preparation={...limits.preparation,ready:true,observedSlot:5,costs:{accountObservedSlot:5,feeObservedSlot:6},
    finalizedBlocks:{relationship:'SAME_SLOT',quote:anchor,accounts:anchor},recentBlockhash:key(4),lastValidBlockHeight:80};
  const local=await restore({quote,preparation});
  assert.equal(local.commitment.version,4);
  const a={authority:'CONFIRMED_RPC_OBSERVATION',recentBlockhash:key(4),minimumContextSlot:6,observedSlot:7,
    blockHeight:77,lastValidBlockHeight:80};
  const b={...a,minimumContextSlot:10,observedSlot:11,blockHeight:80};
  const fee={...pending.feePreflight,modelVersion:'xone-solana-fee-preflight/2',
    finalizedBlockReview:{accountBlock:{slot:5,blockhash:key(2)},blocksHash:hash(preparation.finalizedBlocks),
      primaryFingerprint:witness.primaryFingerprint,witnessFingerprint:null},
    preparationMinimumContextSlot:6,feeObservedSlot:8,accountObservedSlot:9,simulationObservedSlot:10,
    blockhashValidity:a,finalBlockhashValidity:b,minimumSendContextSlot:11};
  const submitted={...pending,feePreflight:fee};
  assert(await solanaIntentMatches(local,submitted));
  for(const bad of [
    {preparationMinimumContextSlot:5},{feeObservedSlot:6},{accountObservedSlot:7},{simulationObservedSlot:8},
    {minimumSendContextSlot:10},{blockhashValidity:{...a,authority:'other'}},{finalBlockhashValidity:null},
    ...[{observedSlot:9},{minimumContextSlot:9},{recentBlockhash:key(5)},{lastValidBlockHeight:81},
      {blockHeight:76},{blockHeight:81},{blockHeight:1.5},{extra:true}].map(change=>({finalBlockhashValidity:{...b,...change}}))
  ]) assert(!receiptUpdateMatches(intent,{...pending,feePreflight:{...fee,...bad}}));
  for(const patch of [{recentBlockhash:key(5)},{lastValidBlockHeight:81}])
    assert(!await solanaIntentMatches(local,{...pending,feePreflight:{...fee,
      blockhashValidity:{...a,...patch},finalBlockhashValidity:{...b,...patch}}}));
  const reason='QUOTE_STATE_CHANGED';
  const skipped={...submitted,state:'UNKNOWN',sendAttempted:false,localSendSkipped:reason,
    error:{code:'TRANSACTION_LOCAL_SEND_SKIPPED',reason}};
  assert.match(solanaReceiptSource(skipped),/本 Router 未发送.*其他渠道仍可能广播/);
  assert(await solanaIntentMatches(local,skipped));
  for(const patch of [{state:'SUBMITTED'},{sendAttempted:true},{slot:12},{error:null},
    {localSendSkipped:'OTHER'},{localSendSkipped:'QUOTE_EXPIRED'},{error:{...skipped.error,extra:true}}])
    assert(!receiptUpdateMatches(intent,{...skipped,...patch}));
  const pinned=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,local,skipped)).raw);
  const later={...final,slot:12,feePreflight:fee,sendAttempted:false,localSendSkipped:reason};
  assert(await solanaIntentMatches(pinned,later));
  assert(!await solanaIntentMatches(pinned,submitted));
  assert(!receiptUpdateMatches(skipped,submitted));
  assert(!await solanaIntentMatches(pinned,{...later,localSendSkipped:'QUOTE_EXPIRED'}));
  assert(!await solanaIntentMatches(pinned,{...later,feePreflight:{...fee,feeObservedSlot:7}}));
});

const presend=process.env.XONE_PRESEND_FIXTURE_DIR;
if(presend)for(const protocol of ['raydium-cpmm-creator','raydium-clmm-static','orca-whirlpools-static'])
  for(const direction of ['forward','reverse'])for(const kind of ['exact-in','exact-out']){
    const name=[protocol,direction,kind].join('-');
    test('Rust pre-send block review '+name,async()=>{
      const {quote,prepared,receipt}=parseQuoteResponse(await readFile(path.join(presend,name+'.json'),'utf8'));
      assert(await solanaPreparationMatches(prepared,quote,receipt.caller));
      const {finalizedBlockReview:review,signedSimulation}=receipt.feePreflight;
      assert.equal(review.blocksHash,hash(prepared.finalizedBlocks));
      const {timestampMs,...anchor}=prepared.finalizedBlocks.accounts;
      assert.deepEqual(review.accountBlock,{slot:anchor.slot,blockhash:anchor.blockhash});
      assert.deepEqual(receipt.witness.block.ancestry[0],anchor);
      assert.equal(review.primaryFingerprint,prepared.rpcSourceSelection.selectedSourceFingerprint);
      assert.equal(review.witnessFingerprint,receipt.witness.witnessFingerprint);
      const signed={...quote.executionBinding,chainKey:quote.chainKey,quoteId:quote.quoteId,
        signature:receipt.signature,transactionSha256:receipt.transactionSha256,
        preparationHash:prepared.preparationHash,evidenceHash:receipt.evidenceHash,replayBinding:signedSimulation.bindingHash};
      const raw=await encodeSolanaIntent(router,signed,solanaIntermediatePlan(prepared),{quote,preparation:prepared});
      const local=await decodeSolanaIntent(router,raw);
      assert.equal(local.commitment.version,4);
      const fee=receipt.feePreflight;
      assert.equal(fee.modelVersion,'xone-solana-fee-preflight/2');
      assert.equal(fee.finalBlockhashValidity.minimumContextSlot,fee.simulationObservedSlot);
      assert.equal(fee.finalBlockhashValidity.observedSlot,fee.minimumSendContextSlot);
      assert.equal(fee.finalBlockhashValidity.recentBlockhash,prepared.recentBlockhash);
      assert.equal(fee.finalBlockhashValidity.lastValidBlockHeight,prepared.lastValidBlockHeight);
      assert(await solanaReplayMatches(receipt,signed.replayBinding));
      assert(await solanaIntentMatches(local,receipt));
      const pinned=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,local,receipt)).raw);
      assert(pinned.raw.length<=1024);
      const legacy=structuredClone(receipt);
      delete legacy.feePreflight.finalBlockhashValidity;
      legacy.feePreflight.modelVersion='xone-solana-fee-preflight/1';
      assert(await solanaReplayMatches(legacy));
      assert(!await solanaIntentMatches(local,legacy));
      assert(await solanaIntentMatches(pinned,receipt));
      for(const mutate of [b=>delete b.ancestry,b=>b.ancestry[0].slot++,b=>b.parentSlot--,
        b=>b.ancestry[0].previousBlockhash=b.blockhash,b=>b.ancestry.reverse().push(b.ancestry[0])]){
        const altered=structuredClone(receipt);
        mutate(altered.witness.block);
        altered.witness.observationHash=hash(['xone-solana-receipt-witness/2',altered.legacyObservationHash,altered.witness.block]);
        assert(!await solanaIntentMatches(local,altered),String(mutate));
      }
      const fork=structuredClone(prepared.finalizedBlocks);
      fork.accounts.blockhash=key(9);
      const changed=structuredClone(receipt);
      changed.feePreflight.finalizedBlockReview.blocksHash=hash(fork);
      assert(!await solanaIntentMatches(local,changed));
      const switched=structuredClone(receipt);
      switched.witness.witnessFingerprint=hash('replacement');
      assert(!await solanaReplayMatches(switched));
      switched.feePreflight.finalizedBlockReview.witnessFingerprint=switched.witness.witnessFingerprint;
      assert(!await solanaIntentMatches(pinned,switched));
    });
  }

const fixtures=process.env.XONE_WITNESS_FIXTURE_DIR;
if(fixtures) for(const outcome of ['success','failure']){
  test('Rust dual-source block upgrade: '+outcome,async()=>{
    const {before,after}=JSON.parse(await readFile(path.join(fixtures,outcome+'.json'),'utf8'));
    assert.equal(before.state,outcome==='success'?'FINALIZED':'FAILED');
    assert.equal(before.witness.block,undefined);
    assert.equal(after.legacyObservationHash,before.witness.observationHash);
    assert(receiptUpdateMatches(before,after));
    assert(await solanaReplayMatches(before));
    assert(await solanaReplayMatches(after));
    assert(!receiptUpdateMatches(after,before));
    const {block}=after.witness;
    assert.equal(after.witness.observationHash,hash(['xone-solana-receipt-witness/2',after.legacyObservationHash,block]));
    assert(!await solanaReplayMatches({...after,witness:{...after.witness,
      block:{...block,signaturesHash:hash('tampered')}}}));
    assert(!receiptUpdateMatches(before,{...after,witness:{...after.witness,witnessFingerprint:hash('other')}}));
  });
}

test('a failed swap needs fee evidence and cannot become a successful swap after reload',async()=>{
  const local=await restore();
  const detail={InstructionError:[0,{Custom:17}]};
  const {chainKey,preparationHash,signature,transactionSha256}=identity;
  const failureFee={chainKey,preparationHash,signature,transactionSha256,slot:8,
    modelVersion:'xone-solana-failed-fee/1',scope:'FAILED_PREPARED_RECENT_BLOCKHASH_INSTRUCTION',
    sourceAuthority:'RPC_TRANSACTION_RECEIPT',transactionResultHash:hash('tx'),metaProjectionHash:hash('meta'),
    nativeUnit:'LAMPORTS',onchainError:detail,observedNativeRollbackMatched:true,observedTokenRollbackMatched:true,
    retainedRentDepositNative:'0',settlementApplied:false,netBuyAmountEstimate:null,netSellAmountEstimate:null,
    quoteRankingApplied:false,historicalBankVerified:false,independentProductionVerification:false,
    networkFeeNative:'5000',payerNativeBefore:'7000',payerNativeAfter:'2000',payerLamportDelta:'-5000'};
  const failed={...pending,state:'FAILED',confirmationStatus:'finalized',slot:8,settlement:null,
    error:{code:'ONCHAIN_TRANSACTION_FAILED',detail},failureFee};
  const invalid={InstructionError:[0,{Custom:-1}]};
  for (const patch of [{failureFee:null},{failureFee:{...failureFee,payerNativeAfter:'1999'}},
    {failureFee:{...failureFee,transactionSha256:hash('wrong')}},{confirmationStatus:'confirmed'},
    {error:{...failed.error,detail:invalid},failureFee:{...failureFee,onchainError:invalid}}])
    await assert.rejects(pinSolanaTerminal(router,local,{...failed,...patch}));
  const failure=await decodeSolanaIntent(router,(await pinSolanaTerminal(router,local,failed)).raw);
  assert(await solanaIntentMatches(failure,failed));
  assert(!await solanaIntentMatches(failure,{...failed,error:'other'}));
  assert(!await solanaIntentMatches(failure,final));
});
