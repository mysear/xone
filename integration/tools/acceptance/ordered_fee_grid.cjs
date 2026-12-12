'use strict';

// Independently reprice every complete proposal on the local execution bank.
// The synthetic conversion is in counter-token atoms per wei, not a market feed.
const assert = require('node:assert/strict');
const {ethers} = require('../../.runtime/stable-reference/node_modules/ethers');
const {verifySnapshot, digest, replay, executorAbi, total, budget} = require('./ordered_large_grid.cjs');

const routerAbi = new ethers.utils.Interface([
  'function swapExactTokensForTokens(uint256,uint256,address[],address,uint256)',
  'function swapTokensForExactTokens(uint256,uint256,address[],address,uint256)',
]);
const scenarios = [['low', '1'], ['high', '1000000'], ['unknown', null]];

function inspect(binding, reference, policy, candidate) {
  const {caller, recipient, executor, pools, tokens, block} = binding;
  const {case:index, plan, transaction, receipt, rate} = candidate;
  const out = index % 2 === 1;
  const paths = [[0, 1, 2, 3], [0, 2, 3]].map(ids =>
    (index < 2 ? ids : ids.reverse()).map(i => tokens[i]));
  const deadline = block.timestamp_ms + 60000;
  assert.deepEqual(plan.context, {caller, recipient, chain_key:block.chain_key,
    sell_token:paths[0][0], buy_token:paths[0].at(-1), slippage_bps:50, deadline_ms:deadline});
  assert.deepEqual(plan.snapshot, reference);
  assert.equal(plan.economic_policy_hash, policy);
  const {plan_hash, ...commitment} = plan;
  assert.equal(plan_hash, digest(commitment));
  const a = plan.allocation;
  const legs = a.routes.map(r => out ? [r.amount_out, r.tokens] : [r.amount_in, r.path.tokens]);
  const single = legs.length === 1;
  if (single) assert.ok(paths.some(path => digest(path) === digest(legs[0][1])));
  else assert.deepEqual(legs.map(l => l[1]).sort(), paths.sort());
  assert.ok(legs.every(([amount]) => BigInt(amount) > 0n));
  assert.equal(legs.reduce((n, [amount]) => n + BigInt(amount), 0n), total);

  const {spent, received, reserves, traces, swaps} = replay(pools, legs, out);
  const minimum = out ? received : String(BigInt(received) * 9950n / 10000n);
  const maximum = out ? String((BigInt(spent) * 10050n + 9999n) / 10000n) : spent;
  assert.equal(plan.min_buy_amount, minimum);
  if (out) {
    assert.ok(BigInt(maximum) <= budget);
    assert.equal(plan.max_sell_amount, maximum);
    assert.equal(a.input_budget, String(budget));
    assert.equal(a.target_output, received);
    assert.equal(a.required_input, spent);
    assert.equal(a.unused_input_budget, String(budget - BigInt(spent)));
  } else {
    assert.equal(a.sell_amount, spent);
    assert.equal(a.gross_buy_amount, received);
    assert.equal(a.refund, '0');
  }
  let offset = 0;
  for (const [i, route] of a.routes.entries()) {
    const path = out ? route : route.path;
    const fills = swaps.slice(offset, offset + path.tokens.length - 1);
    offset += fills.length;
    assert.equal(route.amount_in, traces[i][0]);
    assert.equal(route.amount_out, traces[i].at(-1));
    assert.equal(path.amount_in, route.amount_in);
    assert.equal(path.amount_out, route.amount_out);
    assert.deepEqual(path.edges, fills.map(f => ({pool_id:f.poolId, protocol:'uniswap-v2-complete',
      to:f.to, zero_for_one:f.from < f.to})));
    if (out) {
      assert.deepEqual(path.amounts, traces[i]);
      assert.equal(path.factory, executor.router.factory);
    }
  }
  const seconds = Math.floor(deadline / 1000);
  const data = single
    ? routerAbi.encodeFunctionData(out ? 'swapTokensForExactTokens' : 'swapExactTokensForTokens',
      [out ? received : spent, out ? maximum : minimum, legs[0][1], recipient, seconds])
    : executorAbi.encodeFunctionData('execute', [out, recipient, maximum, minimum, seconds, legs]);
  assert.deepEqual(transaction, {chain_key:block.chain_key, from:caller,
    to:single ? executor.router.target : executor.target, value:'0', data});
  assert.equal(receipt.spent, spent);
  assert.equal(receipt.received, received);
  assert.deepEqual(receipt.reserves, reserves);
  assert.deepEqual(receipt.swaps, swaps.map(({poolId, from, amountIn, amountOut, reserve0, reserve1}) => ({
    poolId, reserve0, reserve1, amounts:pools.find(p => p.pool_id === poolId).token0 === from
      ? [amountIn,'0','0',amountOut] : ['0',amountIn,amountOut,'0'],
  })));
  assert.match(receipt.tx, /^0x[0-9a-f]{64}$/);
  assert.equal(receipt.effectiveGasPrice, '1000000000');
  assert.match(receipt.gasUsed, /^[1-9][0-9]*$/);
  const wei = BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice);
  assert.equal(receipt.nativeCost, String(wei));
  const raw = BigInt(out ? spent : received);
  const cost = rate === null ? null : wei * BigInt(rate);
  const objective = cost === null ? raw : out ? raw + cost : raw - cost;
  return {id:candidate.id, single, raw, cost, objective, pools:swaps.map(s => s.poolId)};
}

function compare(row, proposals) {
  const {case:index, scenario, rate, ranking:r} = row;
  const out = index % 2 === 1, priced = rate !== null;
  const better = (a, b) => out ? a < b : a > b;
  const best = xs => xs.reduce((a, b) => better(b.objective, a.objective) ? b : a);
  const singles = proposals.filter(p => p.single);
  assert.equal(new Set(singles.map(p => p.pools.join(','))).size, 2);
  const single = best(singles);
  const split = best(proposals.filter(p => !p.single));
  const selected = proposals.find(p => p.id === row.selected);
  assert.ok(selected);
  assert.equal(selected.objective, best(proposals).objective);
  assert.equal(selected.single, scenario === 'high');
  assert.ok(proposals.some(p => !p.single && better(p.raw, single.raw)));
  assert.ok(scenario === 'high' ? better(single.objective, split.objective)
    : better(split.objective, single.objective));
  assert.equal(row.evaluations, 16);
  assert.equal(row.budget_exhausted, true);
  assert.equal(proposals.length, row.evaluations);
  assert.equal(r.scope, 'EVALUATED_COMPLETE_ALLOCATIONS_ON_AND_OFF_ORDERED_GRID');
  assert.equal(r.evaluated_candidates, proposals.length);
  assert.equal(r.priced_candidates, priced ? proposals.length : 0);
  assert.equal(r.unavailable_candidates, priced ? 0 : proposals.length);
  assert.equal(r.execution_rejected_candidates, 0);
  assert.equal(r.interrupted_candidates, 0);
  assert.equal(r.cost_adjustment_applied, priced);
  assert.equal(r.objective, priced
    ? (out ? 'MINIMUM_INPUT_PLUS_CANDIDATE_COST' : 'MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST')
    : (out ? 'MINIMUM_REQUIRED_SELL_AMOUNT' : 'MAXIMUM_GROSS_BUY_AMOUNT'));
  assert.equal(r.signed_objective_token_units, priced ? String(selected.objective) : null);
  assert.equal(r.selected_cost_token_units, priced ? String(selected.cost) : null);
  assert.deepEqual(r.best_single_route, priced ? {
    signed_objective_token_units:String(single.objective), cost_token_units:String(single.cost),
    pools:single.pools, selected_improvement_token_units:String(out
      ? single.objective - selected.objective : selected.objective - single.objective),
  } : undefined);
  return {case:index, scenario, rate, selected:selected.id, single:selected.single,
    raw:String(selected.raw), cost:r.selected_cost_token_units, objective:r.objective,
    score:String(selected.objective), bestSingle:String(single.objective), bestSplit:String(split.objective)};
}

function verifyFees(binding, grid, candidates) {
  const {policyHash} = verifySnapshot(binding, grid);
  assert.equal(grid.offline, true);
  assert.equal(grid.production, false);
  assert.equal(grid.freshness_claimed, false);
  assert.equal(grid.parser_output, false);
  assert.equal(grid.rows.length, 4 * scenarios.length);
  let id = 0, mutations = 0;
  const receipts = new Map();
  const transactions = new Map();
  const check = c => {
    const result = inspect(binding, grid.snapshot.reference, policyHash, c);
    const key = digest(c.transaction);
    if (transactions.has(c.receipt.tx)) {
      assert.equal(transactions.get(c.receipt.tx), key, 'receipt hash reused for another transaction');
    }
    if (receipts.has(key)) assert.deepEqual(c.receipt, receipts.get(key));
    transactions.set(c.receipt.tx, key);
    receipts.set(key, c.receipt);
    return result;
  };
  const comparisons = grid.rows.map((row, i) => {
    const [scenario, rate] = scenarios[i % scenarios.length];
    assert.equal(row.case, Math.floor(i / scenarios.length));
    assert.equal(row.scenario, scenario);
    assert.equal(row.rate, rate);
    const group = candidates.filter(c => c.case === row.case && c.scenario === scenario);
    const proposals = group.map(c => {
      assert.equal(c.id, id++);
      assert.equal(c.rate, rate);
      return check(c);
    });
    const summary = compare(row, proposals);
    const selected = group.find(c => c.id === row.selected);
    const other = group.find(c => c.transaction.to !== selected.transaction.to);
    const reused = structuredClone(selected);
    reused.receipt.tx = other.receipt.tx;
    assert.throws(() => check(reused), /receipt hash reused for another transaction/);
    mutations++;
    for (const edit of [
      c => c.receipt.nativeCost = '0',
      c => c.receipt.gasUsed = '1',
      c => c.receipt.effectiveGasPrice = '0',
      c => c.receipt.spent = '0',
      c => c.receipt.swaps.reverse(),
      c => c.transaction.data += '00',
    ]) {
      const changed = structuredClone(selected);
      edit(changed);
      assert.throws(() => check(changed), assert.AssertionError);
      mutations++;
    }
    for (const edit of [
      r => r.selected = proposals.find(p => p.single !== summary.single).id,
      r => r.ranking.signed_objective_token_units = '0',
      r => r.ranking.selected_cost_token_units = '0',
      r => r.budget_exhausted = false,
    ]) {
      const changed = structuredClone(row);
      edit(changed);
      assert.throws(() => compare(changed, proposals), assert.AssertionError);
      mutations++;
    }
    return summary;
  });
  assert.equal(id, candidates.length);
  return {mutations, comparisons};
}

module.exports = {verifyFees};
