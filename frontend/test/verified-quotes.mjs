// Pass one or more --shared-geth-refresh output directories from ordered_split_http.py.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {quoteVerificationMatches, quoteFeesMatch, quoteFeeRows, quoteFundingRows} from '../src/model.js';

const roots = process.argv.slice(2);
assert.ok(roots.length, 'Usage: node frontend/test/verified-quotes.mjs <dir> [<dir> ...]');
const totals = {quotes:0, shared:0, mismatchesRejected:0};

async function check(dir, kind) {
  const read = async file => JSON.parse(await readFile(join(dir, file), 'utf8'));
  const quote = await read('verified-quote.json');
  const build = await read('verified-build.json');
  const request = {kind, verification:'VERIFIED'};
  const {request: fields} = await read('unified-verification.json');
  assert.ok(quoteFeesMatch({...fields, kind}, quote), dir);
  const proof = quote.verification;
  assert.ok(quoteVerificationMatches(request, quote), dir);
  for (const field of ['quoteId','quoteViewId','planHash','snapshotRef','executionSelectionHash']) {
    assert.deepEqual(build[field], quote[field], `${dir} ${field}`);
  }
  assert.equal(build.independentExecutionVerified, true);
  assert.equal(build.quoteVerificationEvidenceId, proof.evidenceId);
  assert.equal(build.nodeSimulation.executionContextBlockHash, proof.executionContextBlockHash);
  assert.equal(build.nodeSimulation.settlement.actualInputConsumed, quote.consumedIn);
  assert.equal(build.nodeSimulation.settlement.actualBuyAmount, quote.grossBuyAmount);
  assert.equal(build.ready, false);
  assert.equal(build.requiresSignature, true);
  assert.equal(build.signed, false);
  assert.equal(build.submitted, false);
  totals.quotes++;

  function reject(change) {
    assert.equal(quoteVerificationMatches(request, {...quote, ...change}), false, dir);
    totals.mismatchesRejected++;
  }
  reject({kind:kind === 'EXACT_IN' ? 'EXACT_OUT' : 'EXACT_IN'});
  reject({planHash:'different'});
  for (const change of [{level:'INDICATIVE'}, {success:false}, {planHash:'different'},
    {executionSelectionHash:'different'}, {evidenceId:undefined}, {simulatorVersion:''},
    {executionContextBlockHash:undefined}]) {
    reject({verification:{...proof,...change}});
  }
  if (quote.executionSelectionHash) {
    const rows = [...quoteFeeRows(quote), ...quoteFundingRows(quote)];
    const costs = quote.costs;
    const row = label => rows.filter(([key]) => key === label).map(([,value]) => value);
    assert.deepEqual(row('付款人网络费（本地仿真）'), [costs.payerNetNativeDebit + ' wei']);
    assert.deepEqual(row('报价排序依据'), ['计入已折算的网络费']);
    assert.deepEqual(row('付款人预计原币支出'), [costs.nativeFunding.totalNetDebitNative + ' wei']);
    for (const change of [
      ...['kind','candidateHash','sharedBasisPlanHash','bindingHash'].map(field => ({
        sourceEvidence:{...costs.sourceEvidence,[field]:'wrong'}
      })),
      {transactionEconomics:{...costs.transactionEconomics,feePayer:'wrong'}},
      {sourceEvidence:{...costs.sourceEvidence,snapshotRef:{...quote.snapshotRef,block:{...quote.snapshotRef.block,hash:'wrong'}}}},
      {executionSelectionHash:'wrong'},
    ]) {
      const changed = {...quote, costs:{...costs,...change}};
      assert.equal(quoteFeesMatch({...fields,kind},changed),false);
      assert.equal(quoteFundingRows(changed)[0][0],'资金估算');
      totals.mismatchesRejected++;
    }
    const ranking = quote.quality.costRanking;
    const selection = ranking.executionSelection;
    assert.equal(selection.bindingHash, build.bindingHash);
    for (const field of ['selectionHash','basisPlanHash','executionBlockHash']) {
      const executionSelection = {...selection,[field]:'different'};
      reject({quality:{...quote.quality,costRanking:{...ranking,executionSelection}}});
    }
    const stripped = {executionSelectionHash:undefined, verification:{...proof,executionSelectionHash:undefined}};
    reject(stripped);
    const quality = {...quote.quality,costRanking:{...ranking,executionSelection:undefined}};
    reject({...stripped,quality});
    reject({...stripped,quality,costs:{}});
    reject({...stripped,quality,routeKind:undefined});
    reject({costs:{...quote.costs,executionSelectionHash:'different'}});
    totals.shared++;
  }
}

for (const root of roots) {
  await check(join(root, 'exact-in'), 'EXACT_IN');
  await check(join(root, 'exact-out'), 'EXACT_OUT');
}
console.log(JSON.stringify(totals));
