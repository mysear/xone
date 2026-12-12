'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const {matchesRequest} = require('./plan-replay-request.cjs');

function hash(value) {
  const json = JSON.stringify(value, (_, v) => v && typeof v === 'object' && !Array.isArray(v)
    ? Object.fromEntries(Object.keys(v).sort().map(key => [key, v[key]])) : v);
  return createHash('sha256').update(json).digest('hex');
}

for (const [kind, engine, direction, version] of [
  ['EXACT_IN', 'xone-router/0.1', 'FORWARD', 36],
  ['EXACT_OUT', 'xone-router-exact-out/0.1', 'REVERSE', 61],
]) {
  test(kind + ' native replay binds historical and current requests', () => {
    const request = {kind, constraints: null, caller: 'sender'};
    const identity = {request, view_id: 'view', policy: 'policy', engine};
    const quote = {engineVersion: engine, quoteViewId: 'view', economicPolicyHash: 'policy',
      requestHash: hash(identity)};
    const valid = () => matchesRequest(hash, request, quote, engine);
    assert.ok(valid());
    const beam = direction + '_TOKEN_BEAM_V';
    quote.quality = {candidateSearch: {strategy: beam + '1'}};
    assert.ok(!valid());
    quote.requestHash = hash({...identity, candidate_search: beam + '1'});
    assert.ok(valid());
    quote.quality.candidateSearch.strategy = beam + version;
    const current = {...identity, candidate_search: beam + version, search_policy_hash: hash('limits')};
    Object.assign(quote, {searchPolicyLimits: {}, searchPolicyHash: current.search_policy_hash,
      executionBinding: {}, executionBindingHash: hash({}), requestHash: hash(current)});
    assert.ok(valid());
    assert.ok(!matchesRequest(hash, {...request, caller: 'other'}, quote, engine));
    quote.quality.costRanking = {priceBookHash: 'book', publicationRevision: 3};
    assert.ok(!valid());
    quote.requestHash = hash({...current, candidate_price_book: ['book', 3]});
    assert.ok(valid());
    delete quote.searchPolicyHash;
    quote.requestHash = hash(identity);
    assert.ok(!valid());
  });
}
