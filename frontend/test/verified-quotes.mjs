// Pass one or more --shared-geth-refresh output directories from ordered_split_http.py.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {quoteVerificationMatches} from '../src/model.js';

const roots = process.argv.slice(2);
assert.ok(roots.length, 'Usage: node frontend/test/verified-quotes.mjs <dir> [<dir> ...]');
const totals = {quotes:0, shared:0, mismatchesRejected:0};

async function check(dir, kind) {
  const read = async file => JSON.parse(await readFile(join(dir, file), 'utf8'));
  const quote = await read('verified-quote.json');
  const build = await read('verified-build.json');
  const request = {kind, verification:'VERIFIED'};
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
