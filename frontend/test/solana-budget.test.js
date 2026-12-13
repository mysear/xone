import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {hash} from './build-fixture.js';
import {solanaPreparationMatches,solanaPriorityText,parseQuoteResponse,quoteFeeRows,quoteFeesMatch} from '../src/model.js';

const digest=bytes=>createHash('sha256').update(bytes).digest('hex');
const caller='1'.repeat(31)+'2';
const blockKey=i=>'1'.repeat(31)+'23456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'[i];
const budget='ComputeBudget111111111111111111111111111111';
function seal(p) {
  delete p.preparationHash;
  p.preparationHash=hash(p);
  return p;
}

// Independent byte vector. The swap instruction is a stand-in; only the
// budget prefix and single-signer legacy encoding are exercised here.
function sample(priced) {
  const prefix=priced?[
    Buffer.from('02400d0300','hex'), // 200000 CU
    Buffer.from('030600000000000000','hex'), // 6 micro-lamports per CU
  ]:[];
  const message=Buffer.concat([
    Buffer.from(priced?[1,0,2,3]:[1,0,1,2]),
    Buffer.alloc(31),Buffer.from([1]),Buffer.alloc(31),Buffer.from([2]),
    Buffer.from(priced?'0306466fe5211732ffecadba72c39be7bc8ce5bbc5f7126b2c439b3a40000000':'','hex'),
    Buffer.alloc(32),Buffer.from([prefix.length+1]),
    ...prefix.map(data=>Buffer.concat([Buffer.from([2,0,data.length]),data])),
    Buffer.from([1,1,0,1,4]),
  ]);
  const fields=priced?{computeUnitLimit:200000,computeUnitPriceMicroLamports:'6',priorityFeeLamports:'2'}:{};
  const feeLamports=priced?'5002':'5000';
  const anchor={slot:5,parentSlot:3,blockhash:blockKey(1),previousBlockhash:blockKey(0),timestampMs:5000};
  const quote={chainKey:'solana:localnet',quoteId:'id',kind:'EXACT_IN',planHash:'plan',quoteViewId:'view',
    snapshotRef:{block:{chain_key:'solana:localnet',number_or_slot:5,hash:anchor.blockhash,
      parent_hash:anchor.previousBlockhash,timestamp_ms:5000}},routes:[{path:{edges:[{protocol:'raydium-cpmm-creator'}]}}],
    searchPolicyLimits:priced?{solanaComputeUnitPriceMicroLamports:'6'}:{}};
  const prepared=seal({...fields,feeLamports,ready:true,quoteId:quote.quoteId,quoteKind:quote.kind,
    planHash:quote.planHash,quoteViewId:quote.quoteViewId,snapshotRef:quote.snapshotRef,
    observedSlot:5,finalizedBlocks:{relationship:'SAME_SLOT',quote:anchor,accounts:{...anchor}},
    requiredSigners:[caller],recentBlockhash:'1'.repeat(32),
    instructions:[...prefix.map(data=>({programId:budget,accounts:[],dataBase64:data.toString('base64')})),
      {programId:'1'.repeat(31)+'3',accounts:[{pubkey:caller,isSigner:true,isWritable:true}],dataBase64:'BA=='}],
    costs:{...fields,accountObservedSlot:5,messageSha256:digest(message),networkFeeNative:feeLamports},
    messageBase64:message.toString('base64'),
    unsignedTransaction:Buffer.concat([Buffer.from([1]),Buffer.alloc(64),message]).toString('base64')});
  return {prepared,quote};
}

test('Solana fee includes rounded priority once and preserves legacy zero-price messages',async()=>{
  const {prepared,quote}=sample(true),legacy=sample(false);
  assert.equal(await solanaPreparationMatches(prepared,quote,caller),true);
  assert.equal(await solanaPreparationMatches(legacy.prepared,legacy.quote,caller),true);
  assert.equal(await solanaPreparationMatches(legacy.prepared,quote,caller),false);
  assert.equal(await solanaPreparationMatches(prepared,legacy.quote,caller),false);
  assert.equal(solanaPriorityText(legacy.prepared),'');
  const rows=quoteFeeRows({costs:{nativeUnit:'LAMPORTS',networkFeeNative:'5002',sourceEvidence:{feeBank:prepared}}});
  assert.ok(rows.some(([,text])=>text==='5002 lamports'));
  assert.ok(rows.some(([,text])=>text?.includes('其中优先费 2 lamports')));
});

test('Solana preparation rejects rehashed priority, instruction and packet mismatches',async()=>{
  const {prepared,quote}=sample(true);
  for (const change of [
    p=>p.computeUnitLimit=400000,
    p=>p.computeUnitPriceMicroLamports='06',
    p=>p.priorityFeeLamports='1',
    p=>p.costs.priorityFeeLamports='1',
    p=>delete p.finalizedBlocks,
    p=>p.finalizedBlocks.accounts.parentSlot--,
    p=>p.finalizedBlocks.relationship='DIRECT_PARENT',
    p=>p.finalizedBlocks.intermediates=[],
    p=>p.observedSlot++,
    p=>p.costs.accountObservedSlot++,
    p=>p.costs.networkFeeNative=p.feeLamports='1',
    p=>p.costs.messageSha256='0'.repeat(64),
    p=>p.instructions.reverse(),
    p=>p.instructions[1].dataBase64='AwAAAAAAAAAA',
    p=>p.instructions.push(p.instructions[1]),
    p=>p.instructions[1].accounts=p.instructions[2].accounts,
    p=>p.instructions[2].programId=budget,
    p=>p.unsignedTransaction=p.unsignedTransaction.slice(0,-4),
    p=>p.requiredSigners=['1'.repeat(32)],
    p=>{
      const wire=Buffer.from(p.unsignedTransaction,'base64');
      wire[wire.length-13]^=1;
      p.unsignedTransaction=wire.toString('base64');
      p.messageBase64=wire.subarray(65).toString('base64');
      p.costs.messageSha256=digest(wire.subarray(65));
    },
  ]) {
    const p=structuredClone(prepared);
    change(p);
    assert.equal(await solanaPreparationMatches(seal(p),quote,caller),false,String(change));
  }
  prepared.preparationHash='0'.repeat(64);
  assert.equal(await solanaPreparationMatches(prepared,quote,caller),false);
});

test('unpriced Solana quote may omit a fee but a disclosed priority charge needs a matching fee bank',()=>{
  const {quote}=sample(true);
  const fields={kind:quote.kind};
  Object.assign(quote,{netBuyAmountEstimate:null,feeAdjustedAmount:null,unavailableReason:'AUTHORIZED_TOKEN_PRICE_UNAVAILABLE'});
  assert.equal(quoteFeesMatch(fields,quote),true);
  quote.costs={networkFeeNative:'5002',sourceEvidence:{feeAtoms:'5002'}};
  assert.equal(quoteFeesMatch(fields,quote),false);
  const bank={networkFeeLamports:'5002',computeUnitLimit:200000,computeUnitPriceMicroLamports:'6',priorityFeeLamports:'2'};
  quote.costs.sourceEvidence.feeBank=bank;
  assert.equal(quoteFeesMatch(fields,quote),true);
  for (const key of Object.keys(bank)) {
    for (const value of [undefined,typeof bank[key]==='string'?'0':400000]) {
      quote.costs.sourceEvidence.feeBank={...bank,[key]:value};
      assert.equal(quoteFeesMatch(fields,quote),false,key);
    }
  }
});

function lineage(links) {
  const {prepared,quote}=sample(false);
  const blocks=prepared.finalizedBlocks;
  const descendants=Array.from({length:links},(_,i)=>({
    slot:7+2*i,parentSlot:5+2*i,blockhash:blockKey(i+2),previousBlockhash:blockKey(i+1),
    timestampMs:i%2?4000:5000
  }));
  blocks.relationship=links===1?'DIRECT_PARENT':'VERIFIED_ANCESTRY';
  blocks.accounts=descendants.pop();
  if(links>1)blocks.intermediates=descendants;
  prepared.costs.accountObservedSlot=prepared.observedSlot=blocks.accounts.slot;
  return {prepared:seal(prepared),quote};
}

test('Solana prepared accounts follow parent hashes across skipped slots and at most 32 links',async()=>{
  for(const links of [1,2,3,32,33]){
    const {prepared,quote}=lineage(links);
    assert.equal(await solanaPreparationMatches(prepared,quote,caller),links<=32);
  }
  for(const change of [
    b=>b.relationship='SAME_SOURCE_FINALIZED',
    b=>b.relationship='DIRECT_PARENT',
    b=>b.quote.timestampMs+=1000,
    b=>b.quote.previousBlockhash=blockKey(8),
    b=>b.accounts.parentSlot--,
    b=>b.accounts.previousBlockhash=blockKey(9),
    b=>b.accounts.blockhash=b.quote.previousBlockhash,
    b=>b.accounts.blockhash=b.quote.blockhash,
    b=>b.accounts.blockhash='1'.repeat(32),
    b=>b.intermediates.reverse(),
    b=>b.intermediates.shift(),
    b=>b.intermediates[0].parentSlot=4,
    b=>b.intermediates[0].timestampMs++,
    b=>b.intermediates[1].previousBlockhash=blockKey(9),
    b=>delete b.intermediates[1].blockhash,
    b=>delete b.intermediates,
  ]){
    const {prepared,quote}=lineage(3);
    change(prepared.finalizedBlocks);
    assert(!await solanaPreparationMatches(seal(prepared),quote,caller),String(change));
  }
});

const fixtures=process.env.XONE_LINEAGE_FIXTURE_DIR;
if(fixtures)for(const name of ['same','direct','multi']){
  test('Solana HTTP finalized block lineage '+name,async()=>{
    const {quote,prepared,caller}=parseQuoteResponse(await readFile(join(fixtures,name+'.json'),'utf8'));
    assert(await solanaPreparationMatches(prepared,quote,caller));
    prepared.finalizedBlocks.accounts.previousBlockhash=blockKey(9);
    assert(!await solanaPreparationMatches(seal(prepared),quote,caller));
  });
}

const directory=process.env.XONE_PRIORITY_GRID_DIR;
if (directory) for (const route of ['two-hop','split','single']) for (const mode of ['exact-in','exact-out']) {
  test('Solana RPC priority capture '+route+' '+mode,async()=>{
    const raw=await readFile(join(directory,route+'-'+mode+'.json'),'utf8');
    const {quote,prepared,caller}=parseQuoteResponse(raw);
    assert.ok(BigInt(prepared.priorityFeeLamports)>0n);
    assert.equal(await solanaPreparationMatches(prepared,quote,caller),true);
    const {sellToken,buyToken}=quote.costs.sourceEvidence;
    const fields={kind:quote.kind,sellToken,buyToken};
    assert.equal(quoteFeesMatch(fields,quote),true);
    const changed=structuredClone(quote);
    changed.costs.sourceEvidence.feeBank.networkFeeLamports='0';
    assert.equal(quoteFeesMatch(fields,changed),false);
    delete changed.costs.sourceEvidence.feeBank;
    assert.equal(quoteFeesMatch(fields,changed),false);
    prepared.instructions.splice(1,1);
    assert.equal(await solanaPreparationMatches(seal(prepared),quote,caller),false);
  });
}
