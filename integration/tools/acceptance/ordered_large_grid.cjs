'use strict';

// Independent ledger and ABI checks for the four local OrderedV2Split calls.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const {readFileSync} = require('node:fs');
const path = require('node:path');
const {ethers} = require('../../.runtime/stable-reference/node_modules/ethers');
const executorAbi = new ethers.utils.Interface([
  'function execute(bool,address,uint256,uint256,uint256,tuple(uint256,address[])[])',
]);
const total = 1000n * 10n ** 18n;
const budget = 2n * total;

function digest(value) {
  const json = JSON.stringify(value, (_, v) => v && typeof v === 'object' && !Array.isArray(v)
    ? Object.fromEntries(Object.keys(v).sort().map(k => [k, v[k]])) : v);
  const canonical = json.replace(/[<>&\u2028\u2029]/g, ch =>
    '\\u' + ch.charCodeAt(0).toString(16).padStart(4, '0'));
  return createHash('sha256').update(canonical).digest('hex');
}

// Router02 computes each path's amounts before swapping. The next path
// starts from the updated reserves, even when solving for exact output.
function replay(pools, legs, exactOut) {
  const reserves = pools.map(p => [BigInt(p.reserve0), BigInt(p.reserve1)]);
  const swaps = [], traces = [];
  let spent = 0n, received = 0n;
  for (const [specified, tokens] of legs) {
    const path = tokens.slice(1).map((to, j) => {
      const from = tokens[j];
      const i = pools.findIndex(p => (p.token0 === from && p.token1 === to)
        || (p.token1 === from && p.token0 === to));
      assert.ok(i >= 0);
      const side = Number(pools[i].token1 === from);
      return {i, side, from, to, poolId:pools[i].pool_id};
    });
    const amounts = Array(tokens.length);
    amounts[exactOut ? path.length : 0] = BigInt(specified);
    for (let k = 0; k < path.length; k++) {
      const j = exactOut ? path.length - k - 1 : k;
      const {i, side} = path[j];
      const x = reserves[i][side], y = reserves[i][1 - side];
      if (exactOut) {
        const q = amounts[j + 1];
        assert.ok(q > 0n && q < y);
        amounts[j] = x * q * 1000n / ((y - q) * 997n) + 1n;
      } else {
        const q = amounts[j] * 997n;
        amounts[j + 1] = y * q / (x * 1000n + q);
      }
    }
    traces.push(amounts.map(String));
    spent += amounts[0];
    received += amounts.at(-1);
    path.forEach(({i, side, ...hop}, j) => {
      reserves[i][side] += amounts[j];
      reserves[i][1 - side] -= amounts[j + 1];
      swaps.push({...hop, amountIn:String(amounts[j]), amountOut:String(amounts[j + 1]),
        reserve0:String(reserves[i][0]), reserve1:String(reserves[i][1])});
    });
  }
  return {spent:String(spent), received:String(received), swaps, traces,
    reserves:reserves.map(pair => pair.map(String))};
}

function checkRow(binding, reference, policyHash, row, index) {
  const {caller, recipient, executor, pools, tokens, block} = binding;
  const {request:r, response:q, execution_plan:p, transaction:tx} = row;
  const exactOut = index % 2 === 1;
  const kind = exactOut ? 'EXACT_OUT' : 'EXACT_IN';
  const paths = [[0, 1, 2, 3], [0, 2, 3]].map(ids =>
    (index < 2 ? ids : ids.reverse()).map(i => tokens[i]));
  const chain = block.chain_key, sell = paths[0][0], buy = paths[0].at(-1);
  assert.equal(row.http_status, 200);
  for (const [key, value] of Object.entries({kind, caller, recipient, chainKey:chain,
    sellToken:sell, buyToken:buy, slippageBps:50, verification:'FAST'})) assert.equal(r[key], value);
  assert.equal(q.kind, kind);
  assert.equal(q.chainKey, chain);
  assert.equal(q.economicPolicyHash, policyHash);
  assert.equal(p.economic_policy_hash, policyHash);
  const limits = q.searchPolicyLimits;
  assert.equal(limits.maxSplits, 2);
  assert.equal(limits.splitParts, 4);
  assert.equal(limits.maxAllocationEvaluations, 16);
  assert.equal(limits.quoteTimeoutMs, 5000);
  assert.deepEqual(q.snapshotRef, reference);
  assert.deepEqual(p.snapshot, reference);
  assert.equal(q.validity.canonicalEpoch, reference.canonical_epoch);
  const deadline = q.validity.expiresAtMs;
  assert.ok(Number.isSafeInteger(deadline) && deadline > block.timestamp_ms);
  assert.deepEqual(p.context, {caller, recipient, chain_key:chain, sell_token:sell,
    buy_token:buy, slippage_bps:50, deadline_ms:deadline});
  const search = q.quality.allocationSearch;
  assert.equal(search.gridParts, 4);
  assert.equal(search.maxEvaluations, 16);
  assert.ok(search.evaluations > 0 && search.evaluations <= search.maxEvaluations);
  assert.equal(search.selectedOutsideGrid, true);
  const a = p.allocation;
  assert.deepEqual(a.routes, q.routes);
  assert.equal(a.routes.length, 2);
  const legs = a.routes.map(route => exactOut
    ? [route.amount_out, route.tokens] : [route.amount_in, route.path.tokens]);
  assert.deepEqual(legs.map(l => l[1]).sort(), paths.slice().sort());
  const first = BigInt(legs[0][0]);
  assert.ok(first > 0n && first < total && first % (total / 4n) !== 0n);
  assert.equal(first + BigInt(legs[1][0]), total);
  const result = replay(pools, legs, exactOut);
  const {spent, received, traces, swaps} = result;
  const ids = [];
  let offset = 0;
  const settlements = a.routes.map((route, i) => {
    const amounts = traces[i], tokens = legs[i][1];
    const path = exactOut ? route : route.path;
    assert.equal(route.amount_in, amounts[0]);
    assert.equal(route.amount_out, amounts.at(-1));
    assert.equal(path.amount_in, route.amount_in);
    assert.equal(path.amount_out, route.amount_out);
    const fills = swaps.slice(offset, offset + tokens.length - 1);
    offset += fills.length;
    ids.push(fills.map(f => f.poolId));
    assert.deepEqual(path.edges, fills.map(f => ({pool_id:f.poolId, protocol:'uniswap-v2-complete',
      to:f.to, zero_for_one:f.from < f.to})));
    if (!exactOut) return {routeIndex:i, tokens, amounts, amountUnits:tokens.map(() => 'token-atom')};
    assert.equal(route.factory, executor.router.factory);
    assert.deepEqual(route.amounts, amounts);
    const hops = fills.map((f, j) => ({poolId:f.poolId, tokenIn:f.from, tokenOut:f.to,
      amountIn:f.amountIn, amountDelivered:f.amountOut, inputUnit:'token-atom', outputUnit:'token-atom',
      ...(j + 1 < fills.length ? {nextHopInput:f.amountOut, intermediateSurplus:'0'} : {})}));
    return {routeIndex:i, targetOutput:route.amount_out, outputSurplus:'0', hops};
  });
  assert.deepEqual(row.leg_pools, ids);
  assert.deepEqual(q.routeSettlements, settlements);
  const domain = exactOut ? 'exact-out-route-settlement/v1' : 'exact-in-route-settlement/v1';
  assert.equal(q.routeSettlementHash, digest([domain, q.planHash, settlements]));
  assert.match(q.requestHash, /^[0-9a-f]{64}$/);
  const steps = ids.flatMap((leg, routeIndex) => leg.map((poolId, hopIndex) => {
    const {protocol, adapter_version:adapterVersion} = pools.find(pool => pool.pool_id === poolId);
    const protocolViewId = q.protocolViewIds[protocol + '@' + adapterVersion];
    assert.match(protocolViewId, /^[0-9a-f]{64}$/);
    return {routeIndex, hopIndex, poolId, protocol, adapterVersion, protocolViewId};
  }));
  const execution = {
    version:'xone-execution-binding/1', chainKey:chain, mode:kind, planHash:p.plan_hash,
    executionSelectionHash:null, requestHash:q.requestHash, quoteViewId:q.quoteViewId,
    expiresAtMs:deadline, caller, recipient, sellToken:sell, buyToken:buy,
    consumedIn:spent, grossBuyAmount:received, minBuyAmount:p.min_buy_amount,
    maxSellAmount:exactOut ? p.max_sell_amount : null, refund:'0',
    allowedProtocols:[...new Set(steps.map(step => step.protocol))],
    touchedPoolIds:[...new Set(ids.flat())], steps, routesHash:digest(a.routes), costsHash:digest(q.costs),
  };
  assert.deepEqual(q.executionBinding, execution);
  assert.equal(q.executionBindingHash, digest(execution));
  const identity = digest({request_hash:q.requestHash, plan_hash:q.planHash, expires:deadline,
    route_settlement_hash:q.routeSettlementHash, execution_binding_hash:q.executionBindingHash});
  assert.equal(q.quoteId, (exactOut ? 'xo-' : '') + identity);
  assert.equal(q.consumedIn, spent);
  assert.equal(q.grossBuyAmount, received);
  assert.equal(q.refund, '0');
  const minimum = exactOut ? received : String(BigInt(received) * 9950n / 10000n);
  const maximum = exactOut ? String((BigInt(spent) * 10050n + 9999n) / 10000n) : spent;
  assert.equal(p.min_buy_amount, minimum);
  assert.equal(q.minBuyAmount, minimum);
  if (exactOut) {
    assert.ok(BigInt(maximum) <= budget);
    for (const v of [r.maxSellAmount, q.inputBudget, a.input_budget]) assert.equal(v, String(budget));
    for (const v of [r.buyAmount, q.buyAmount, a.target_output]) assert.equal(v, String(total));
    assert.equal(a.required_input, spent);
    assert.equal(q.requiredSellAmount, spent);
    assert.equal(q.unusedInputBudget, String(budget - BigInt(spent)));
    assert.equal(a.unused_input_budget, q.unusedInputBudget);
    assert.equal(q.maxSellAmount, maximum);
    assert.equal(p.max_sell_amount, maximum);
    assert.equal(q.outputSurplus, '0');
    assert.deepEqual(q.intermediateSurplus, {});
  } else {
    for (const v of [r.sellAmount, q.sellAmount, a.sell_amount]) assert.equal(v, String(total));
    assert.equal(a.gross_buy_amount, received);
    assert.equal(a.refund, '0');
  }
  const {plan_hash, ...commitment} = p;
  assert.equal(plan_hash, digest(commitment));
  assert.equal(q.planHash, plan_hash);
  const data = executorAbi.encodeFunctionData('execute', [exactOut, recipient, maximum,
    minimum, Math.floor(deadline / 1000), legs]);
  assert.deepEqual(tx, {chain_key:chain, from:caller, to:executor.target, value:'0', data});
  assert.equal(row.pool_state_hash, digest(referencePools(pools)));
  assert.equal(row.binding_hash, digest(['xone-ordered-v2-split/1', {kind, plan:p}, executor,
    tx, ids, row.pool_state_hash]));

  // Two full routes and all six positive, ordered four-part allocations.
  const score = quote => BigInt(exactOut ? quote.spent : quote.received);
  const better = (x, y) => exactOut ? x < y : x > y;
  const scores = [];
  for (const [i, path] of paths.entries()) {
    for (let k = 1n; k <= 4n; k++) {
      const x = total * k / 4n;
      const proposal = [[x, path]];
      if (x < total) proposal.push([total - x, paths[1 - i]]);
      scores.push(score(replay(pools, proposal, exactOut)));
    }
  }
  const gridBest = scores.reduce((x, y) => better(x, y) ? x : y);
  assert.ok(better(score(result), gridBest), 'large split failed to improve on the grid');
  return {...result, exactOut, gridBest:String(gridBest)};
}

function referencePools(pools) {
  return [...pools].sort((a, b) => a.pool_id.localeCompare(b.pool_id));
}

function verifySnapshot(binding, grid) {
  const {snapshot} = grid;
  assert.equal(binding.pools.length, 4);
  assert.equal(binding.block.chain_key, 'evm:1337');
  assert.notEqual(binding.caller, binding.recipient);
  assert.equal(snapshot.source, 'LOCAL_ORDERED_V2_SPLIT');
  assert.deepEqual(snapshot.reference, {block:binding.block, canonical_epoch:1, journal_seq:1,
    schema_version:1, adapter_set_hash:digest([binding.pools[0].adapter_version]),
    online_generation:1, scope_hash:digest(binding.pools.map(p => p.pool_id).sort()),
    writer_epoch:1, owner_service:'chain-parser-go', owner_assignment_version:1});
  assert.deepEqual(referencePools(snapshot.pools), referencePools(binding.pools));
  // Reconstruct the public economic fields independently, including overrides
  // applied for this deployment before the API computes its commitments.
  const config = path.resolve(__dirname, '../../../dex-router/config/config-test.yaml');
  const {api, routing, simulation, chains} = JSON.parse(readFileSync(config, 'utf8'));
  chains[0].key = binding.block.chain_key;
  Object.assign(routing, {split_parts:4, max_splits:2, max_allocation_evaluations:16,
    max_state_age_ms:315360000000, quote_ttl_ms:60000});
  const policy = {api:{quote_timeout_ms:5000}, routing, simulation, chains};
  const stale = digest({...policy, api:{quote_timeout_ms:api.quote_timeout_ms}});
  assert.deepEqual(grid.economic_policy, policy);
  const policyHash = digest(policy);
  assert.notEqual(policyHash, stale);
  return {policyHash, stale};
}

function verifyGrid(binding, grid) {
  const {snapshot, rows} = grid;
  assert.equal(grid.source, 'LOCAL_ORDERED_V2_SPLIT');
  assert.equal(grid.offline, true);
  assert.equal(grid.production, false);
  assert.equal(grid.parser_output, false);
  assert.equal(grid.freshness_claimed, false);
  assert.deepEqual(grid.errors, []);
  assert.equal(rows.length, 4);
  const {policyHash, stale} = verifySnapshot(binding, grid);
  const check = (row, i) => checkRow(binding, snapshot.reference, policyHash, row, i);
  const checked = rows.map(check);
  const edits = [
    r => { r.response.economicPolicyHash = r.execution_plan.economic_policy_hash = stale; },
    r => r.response.searchPolicyLimits.maxAllocationEvaluations++,
    r => r.execution_plan.context.deadline_ms++,
    r => r.request.caller = binding.recipient,
    r => r.execution_plan.context.recipient = binding.caller,
    r => r.response.routeSettlements.reverse(),
    r => r.response.executionBinding.steps.reverse(),
    r => r.response.executionBinding.touchedPoolIds.reverse(),
    r => r.response.executionBinding.steps[0].adapterVersion += '-stale',
    r => r.response.costs.gasNative = '1',
    r => r.response.executionBindingHash = '',
    r => r.transaction.data += '00',
    r => r.transaction.to = binding.executor.router.target,
    r => r.leg_pools.reverse(),
    r => r.execution_plan.min_buy_amount = '0',
    r => r.execution_plan.snapshot.canonical_epoch++,
    r => r.binding_hash = '',
  ];
  for (const [i, row] of rows.entries()) {
    for (const edit of edits) {
      const changed = structuredClone(row);
      edit(changed);
      assert.throws(() => check(changed, i), assert.AssertionError);
    }
  }
  return {rows:checked, mutations:edits.length * rows.length};
}

module.exports = {verifyGrid, verifySnapshot, digest, replay, executorAbi, total, budget};
