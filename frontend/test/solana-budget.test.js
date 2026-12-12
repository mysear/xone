import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {hash} from './build-fixture.js';
import {solanaPreparationMatches,solanaPriorityText,parseQuoteResponse,quoteFeeRows,quoteFeesMatch} from '../src/model.js';

const digest=bytes=>createHash('sha256').update(bytes).digest('hex');
const caller='1'.repeat(31)+'2';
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
  const quote={chainKey:'solana:localnet',quoteId:'id',kind:'EXACT_IN',planHash:'plan',quoteViewId:'view',
    snapshotRef:{slot:5},routes:[{path:{edges:[{protocol:'raydium-cpmm-creator'}]}}],
    searchPolicyLimits:priced?{solanaComputeUnitPriceMicroLamports:'6'}:{}};
  const prepared=seal({...fields,feeLamports,ready:true,quoteId:quote.quoteId,quoteKind:quote.kind,
    planHash:quote.planHash,quoteViewId:quote.quoteViewId,snapshotRef:quote.snapshotRef,
    requiredSigners:[caller],recentBlockhash:'1'.repeat(32),
    instructions:[...prefix.map(data=>({programId:budget,accounts:[],dataBase64:data.toString('base64')})),
      {programId:'1'.repeat(31)+'3',accounts:[{pubkey:caller,isSigner:true,isWritable:true}],dataBase64:'BA=='}],
    costs:{...fields,messageSha256:digest(message),networkFeeNative:feeLamports},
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
