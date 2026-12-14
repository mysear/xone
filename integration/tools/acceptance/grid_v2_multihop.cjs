#!/usr/bin/env node
'use strict';

// Restore both deployed pairs at the same state root. Each eth_call starts from
// that state and runs both swaps, using an isolated standard-transfer ledger.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const runtime = require('node:module').createRequire(
  path.resolve(__dirname, '../../.runtime/stable-reference/package.json'));
const {ethers} = runtime('ethers');
const ganache = runtime('ganache');
const {compile, source, invariantError, prestate} = require('./grid_v2.cjs');
const {balances} = require('./grid_v2_balances.cjs');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const caller = '0x' + '11'.repeat(20), recipient = '0x' + '22'.repeat(20);
const reports = {
  'ethereum-uniswap-v2': 'b545e852ec94aeaa3e2903507280fe1f7e265e66975a3fa1962eba079061b4f7',
  'ethereum-uniswap-v2-dai-weth': 'b42e662c2a85a00cd27b5ddd9b06cdede010d296c5289004aac88e723d48e32e',
};
const fixedInputs = {
  'ethereum-uniswap-v2': 'cb97b6a903197dcb4ac6332165856d2f276572528430f4f75255336e52c1ecce',
  'ethereum-uniswap-v2-dai-weth': '90ba1de9ce4d25842d31546e21a6809b72b66b13625120de3abbae19ddb61f44',
  'bsc-pancake-v2': '2abb13b399db8837c33a6c718d7c77363398520cea85b7ec426d3b0d2f43f16a',
};

function fixedReport(directory, id) {
  const raw = fs.readFileSync(path.join(directory, id, 'report.json'));
  const report = JSON.parse(raw);
  const {reference, pools} = report.parser_baseline.body;
  assert.equal(report.id, id);
  assert.equal(canonical([reference, pools, report.quote_request, report.original_VM_recipient_delta]),
    fixedInputs[id]);
  return {report, digest: sha(raw)};
}

function pairDigest(directory, proofs) {
  // Original captures required only the two Ethereum reports. For regenerated
  // bundles authenticate the complete three-row file used by the Rust grid.
  if (proofs.every(p => p.report_sha256 === reports[p.archive_id]))
    return '0519adab043eeab79fdfa101bc1755e08ca5fba703e3c9c25af42cb40dad4ad4';
  const raw = fs.readFileSync(process.env.XONE_GRID_PAIRS || path.join(directory, '..', 'pairs.json'));
  const {rows} = JSON.parse(raw);
  assert.deepEqual(raw, Buffer.from(JSON.stringify({rows}) + '\n'));
  assert.equal(rows.length, 3);
  assert.deepEqual(rows.slice(0, 2), proofs);
  assert.equal(rows[2].archive_id, 'bsc-pancake-v2');
  assert.equal(rows[2].report_sha256, fixedReport(directory, rows[2].archive_id).digest);
  for (const row of rows) row.report_sha256 = '0'.repeat(64);
  assert.equal(sha(JSON.stringify({rows}) + '\n'),
    '1d1ff1e384b61f4a24965ff5496f877b323ce5f097bb24fa7368c8c3b7454255');
  return sha(raw);
}

function canonical(value) {
  return sha(JSON.stringify(value, (_, v) => v && typeof v === 'object' && !Array.isArray(v)
    ? Object.fromEntries(Object.keys(v).sort().map(key => [key, v[key]])) : v));
}

const harness = `
contract TwoPairs {
    error MaxSellExceeded();
    error MinBuyMissed();
    struct Limits {
        uint256 funding;
        uint256 maxSell;
        uint256 minBuy;
    }
    struct Result {
        uint256 completed;
        bytes reason;
        uint256 delivered;
        uint256 bridge;
        uint256 unspent;
        uint256[3] first;
        uint256[3] second;
    }
    function state(Pair p) private view returns (uint256[3] memory r) {
        (r[0], r[1], r[2]) = p.getReserves();
        require(Token(p.token0()).balanceOf(address(p)) == r[0]);
        require(Token(p.token1()).balanceOf(address(p)) == r[1]);
    }
    // Pool inputs were checked against storage-proven balanceOf before the
    // model ledgers replaced the original tokens. Only the caller is funded.
    function seed(Pair p) private {
        (uint256 x, uint256 y,) = p.getReserves();
        Token(p.token0()).seed(address(p), x);
        Token(p.token1()).seed(address(p), y);
    }
    function run(Pair a, Pair b, address recipient, uint256[3] calldata amounts, Limits calldata limits)
        external returns (Result memory r) {
        seed(a);
        seed(b);
        Token input = Token(a.token0());
        Token bridge = Token(a.token1());
        require(a.token1() == b.token1());
        input.seed(address(this), limits.funding);
        if (amounts[0] > limits.maxSell) revert MaxSellExceeded();
        require(input.transfer(address(a), amounts[0]));
        uint256 beforeBridge = bridge.balanceOf(address(b));
        bool ok;
        (ok, r.reason) = address(a).call(abi.encodeWithSignature(
            "swap(uint256,uint256,address,bytes)", uint256(0), amounts[1], address(b), bytes("")));
        if (!ok) return r;
        r.completed = 1;
        r.first = state(a);
        r.bridge = bridge.balanceOf(address(b)) - beforeBridge;
        require(r.bridge == amounts[1]);
        (ok, r.reason) = address(b).call(abi.encodeWithSignature(
            "swap(uint256,uint256,address,bytes)", amounts[2], uint256(0), recipient, bytes("")));
        if (!ok) return r;
        r.completed = 2;
        r.second = state(b);
        r.delivered = Token(b.token0()).balanceOf(recipient);
        if (r.delivered < limits.minBuy) revert MinBuyMissed();
        r.unspent = input.balanceOf(address(this));
        require(r.unspent + amounts[0] == limits.funding && bridge.balanceOf(address(this)) == 0);
    }
}`;

async function restore(directory) {
  const states = [], pools = [], proofs = [], parents = [];
  let snapshot;
  for (const id of Object.keys(reports)) {
    const {report, digest} = fixedReport(directory, id);
    const state = await prestate(id, report);
    const proof = await balances(directory, id);
    assert.equal(proof.report_sha256, digest);
    const body = report.parser_baseline.body;
    if (!snapshot) snapshot = structuredClone(body);
    assert.deepEqual(body.reference.block, snapshot.reference.block);
    assert.equal(state.block.stateRoot, (states[0] ?? state).block.stateRoot);
    const [pool] = body.pools;
    assert.deepEqual([proof.raw_balance0, proof.raw_balance1], [pool.reserve0, pool.reserve1]);
    pool.adapter_version = 'uniswap-v2/core-1.0.1-full-swap-1';
    pool.protocol = 'uniswap-v2-complete';
    pool.v2.swap = proof.swap;
    const parent = structuredClone(body);
    parent.source = 'local-derived-v2-swap-replay';
    Object.assign(parent.reference, {adapter_set_hash: canonical([pool.adapter_version]),
      journal_seq: 2, online_generation: 2});
    parents.push({archive_id: id, original_snapshot_ref: body.reference, snapshot: parent,
      pair_evidence: proof});
    pools.push(pool);
    states.push(state);
    proofs.push(proof);
  }
  const bundle = pairDigest(directory, proofs);
  for (const parent of parents) parent.pair_evidence_sha256 = bundle;
  assert.equal(pools[0].token1, pools[1].token1);
  snapshot.pools = [...pools].sort((a, b) => a.pool_id.localeCompare(b.pool_id));
  snapshot.source = 'local-eth-multihop-replay';
  Object.assign(snapshot.reference, {scope_hash: canonical(snapshot.pools.map(p => p.pool_id)),
    adapter_set_hash: canonical([pools[0].adapter_version]), journal_seq: 3, online_generation: 3});
  return {snapshot, pools, states, proofs, parents};
}

function amounts(first, second, exactIn, fixed) {
  const out = (x, y, dx) => 997n * dx * y / (1000n * x + 997n * dx);
  const input = (x, y, dy) => 1000n * x * dy / (997n * (y - dy)) + 1n;
  const a = BigInt(first.reserve0), b = BigInt(first.reserve1);
  const c = BigInt(second.reserve1), d = BigInt(second.reserve0);
  const mid = exactIn ? out(a, b, fixed) : input(c, d, fixed);
  return exactIn ? [fixed, mid, out(c, d, mid)] : [input(a, b, mid), mid, fixed];
}

function settlementHash(q) {
  const domain = q.kind === 'EXACT_IN' ? 'exact-in-route-settlement/v1' : 'exact-out-route-settlement/v1';
  return canonical([domain, q.planHash, q.routeSettlements]);
}

function validate(grid, {snapshot, pools, parents}, requireProtection) {
  assert.equal(grid.source, 'LOCAL_ETH_MULTIHOP_PLAN_REPLAY');
  assert.deepEqual([grid.offline, grid.production, grid.parser_output, grid.freshness_claimed],
    [true, false, false, false]);
  assert.deepEqual(grid.snapshot, snapshot);
  assert.deepEqual(grid.parents, parents);
  assert.deepEqual(grid.errors, []);
  assert.equal(grid.rows.length, 4);
  assert.equal(grid.rejections.length, 2);
  if (requireProtection || grid.protection_rows !== undefined)
    assert(Array.isArray(grid.protection_rows) && grid.protection_rows.length === 6);
  const cases = [];
  for (const [ordinal, row] of grid.rows.concat(grid.protection_rows ?? []).entries()) {
    const protectedRow = ordinal >= grid.rows.length;
    const index = protectedRow ? ordinal - grid.rows.length : ordinal;
    const stride = protectedRow ? 3 : 2;
    const direction = Math.floor(index / stride), exactIn = index % stride === 0;
    const a = pools[direction], b = pools[1 - direction];
    const fixed = (exactIn ? direction : 1 - direction) ? 10n ** 20n : 10n ** 8n;
    const vector = amounts(a, b, exactIn, fixed);
    const [sold, , bought] = vector.map(String);
    const slippageBps = protectedRow ? 37 : 0;
    const bps = BigInt(slippageBps);
    const ceiling = (vector[0] * (10000n + bps) + 9999n) / 10000n;
    const funding = !protectedRow || exactIn ? vector[0] : ceiling + (index % stride === 1 ? 1n : -1n);
    const maxSell = funding < ceiling ? funding : ceiling;
    const minBuy = exactIn ? vector[2] * (10000n - bps) / 10000n : vector[2];
    const unused = String(funding - vector[0]);
    const req = {chainKey: 'evm:1', kind: exactIn ? 'EXACT_IN' : 'EXACT_OUT',
      sellToken: a.token0, buyToken: b.token0, caller, recipient, slippageBps,
      verification: 'FAST', constraints: {maxHops: 2},
      ...(exactIn ? {sellAmount: sold} : {buyAmount: bought, maxSellAmount: String(funding)})};
    assert.deepEqual(row.request, req);
    assert.equal(row.http_status, 200);
    assert.deepEqual(row.amounts, vector.map(String));
    const {execution_plan: plan, response: q} = row;
    const {plan_hash: hash, ...commitment} = plan;
    assert.equal(canonical(commitment), hash);
    assert.equal(hash, q.planHash);
    assert.deepEqual(plan.snapshot, snapshot.reference);
    assert.deepEqual(q.snapshotRef, plan.snapshot);
    assert.deepEqual(plan.context, {chain_key: req.chainKey, sell_token: req.sellToken,
      buy_token: req.buyToken, caller, recipient, slippage_bps: slippageBps, deadline_ms: q.validity.expiresAtMs});
    assert.deepEqual([q.kind, q.chainKey, q.consumedIn, q.grossBuyAmount, q.minBuyAmount, q.refund],
      [req.kind, req.chainKey, sold, bought, String(minBuy), '0']);
    assert.equal(plan.min_buy_amount, String(minBuy));
    assert.equal(plan.economic_policy_hash, q.economicPolicyHash);
    assert.equal(q.routes.length, 1);
    assert.deepEqual(plan.allocation.routes, q.routes);
    const route = q.routes[0], leg = exactIn ? route.path : route;
    assert.deepEqual(leg.tokens, [a.token0, a.token1, b.token0]);
    assert.equal(leg.edges.length, 2);
    for (const [i, p] of [a, b].entries()) {
      const edge = leg.edges[i];
      assert.deepEqual([edge.pool_id, edge.protocol, edge.to, edge.zero_for_one],
        [p.pool_id, p.protocol, leg.tokens[i + 1], i === 0]);
    }
    for (const path of [route, leg])
      assert.deepEqual([path.amount_in, path.amount_out], [sold, bought]);
    if (exactIn) {
      assert.deepEqual([q.sellAmount, plan.allocation.sell_amount, plan.allocation.gross_buy_amount],
        [sold, sold, bought]);
      // ExactIn amount traces are skipped on the serialized allocation.
      assert.deepEqual(q.routeSettlements, [{routeIndex: 0, tokens: leg.tokens,
        amounts: row.amounts, amountUnits: Array(3).fill('token-atom')}]);
    } else {
      assert.deepEqual(leg.amounts, row.amounts);
      const hops = [a, b].map((pool, i) => ({
        poolId: pool.pool_id, tokenIn: leg.tokens[i], tokenOut: leg.tokens[i + 1],
        amountIn: row.amounts[i], amountDelivered: row.amounts[i + 1],
        inputUnit: 'token-atom', outputUnit: 'token-atom',
        ...(i === 0 ? {nextHopInput: row.amounts[1], intermediateSurplus: '0'} : {}),
      }));
      assert.deepEqual(q.routeSettlements, [{routeIndex: 0, targetOutput: bought, outputSurplus: '0', hops}]);
      assert.deepEqual([q.requiredSellAmount, q.inputBudget, q.maxSellAmount, q.buyAmount,
        plan.max_sell_amount, plan.allocation.required_input, plan.allocation.target_output],
        [sold, String(funding), String(maxSell), bought, String(maxSell), sold, bought]);
      assert.deepEqual([q.unusedInputBudget, plan.allocation.input_budget, plan.allocation.unused_input_budget],
        [unused, String(funding), unused]);
    }
    if (!protectedRow && !exactIn) {
      const rejection = grid.rejections[direction];
      assert.deepEqual(rejection.request, {...req, maxSellAmount: String(vector[0] - 1n)});
      assert.equal(rejection.http_status, 400);
      assert.deepEqual(rejection.response, {error: 'EXACT_OUT_MAX_INPUT'});
    }
    assert.equal(q.routeSettlementHash, settlementHash(q));
    cases.push({index, a, b, vector, exactIn, hash, protectedRow, limits: {funding, maxSell, minBuy}});
  }
  return cases;
}

async function replay(cases, {pools, states, snapshot}) {
  const helpers = compile(harness);
  const {block} = snapshot.reference;
  const provider = ganache.provider({
    chain: {chainId: 1, hardfork: 'shanghai', time: new Date(block.timestamp_ms)},
    miner: {timestampIncrement: 0}, wallet: {totalAccounts: 0}, logging: {quiet: true},
  });
  const rpc = (method, ...params) => provider.request({method, params});
  const word = value => ethers.utils.hexZeroPad(value, 32);
  const iface = new ethers.utils.Interface(helpers.TwoPairs.abi);
  async function run(a, b, vector, limits) {
    const data = iface.encodeFunctionData('run', [a.pool_id, b.pool_id, recipient, vector, limits]);
    const result = await rpc('eth_call', {to: caller, data, gas: '0x989680'}, 'latest');
    return iface.decodeFunctionResult('run', result)[0];
  }
  const rows = [], protectionRows = [];
  try {
    for (const [i, p] of pools.entries()) {
      const account = states[i].deployments.find(a => a.address.toLowerCase() === p.pool_id);
      assert.equal(sha(ethers.utils.arrayify(account.code)), p.v2.code_sha256);
      await rpc('evm_setAccountCode', p.pool_id, account.code);
      for (const {key, value} of account.proof.storageProof)
        await rpc('evm_setAccountStorageAt', p.pool_id, word(key), word(value));
    }
    for (const token of new Set(pools.flatMap(p => [p.token0, p.token1])))
      await rpc('evm_setAccountCode', token, '0x' + helpers.Token.evm.deployedBytecode.object);
    await rpc('evm_setAccountCode', caller, '0x' + helpers.TwoPairs.evm.deployedBytecode.object);
    for (const {index, a, b, vector, exactIn, hash, protectedRow, limits} of cases) {
      const r = await run(a, b, vector, limits);
      const [dx, mid, dy] = vector;
      const time = String(block.timestamp_ms / 1000);
      assert.equal(r.completed.toNumber(), 2);
      assert.equal(r.delivered.toBigInt(), dy);
      assert.equal(r.bridge.toBigInt(), mid);
      assert.equal(limits.funding - r.unspent.toBigInt(), dx);
      assert.deepEqual(r.first.map(String), [String(BigInt(a.reserve0) + dx), String(BigInt(a.reserve1) - mid), time]);
      assert.deepEqual(r.second.map(String), [String(BigInt(b.reserve0) - dy), String(BigInt(b.reserve1) + mid), time]);
      const rejected = [];
      for (const hop of [0, 1]) {
        const adjacent = [...vector];
        adjacent[exactIn ? hop + 1 : hop] += exactIn ? 1n : -1n;
        const bad = await run(a, b, adjacent, limits);
        assert.equal(bad.completed.toNumber(), hop);
        assert.equal(bad.reason, invariantError('uniswap-v2'));
        assert(bad.delivered.isZero());
        rejected.push({hop, amounts: adjacent.map(String), revert: bad.reason});
      }
      const row = {index, plan_hash: hash, pools: [a.pool_id, b.pool_id], amounts: vector.map(String),
        bridge_delta: String(r.bridge), recipient_delta: String(r.delivered),
        reserves_and_timestamps: [r.first.map(String), r.second.map(String)], rejected};
      if (!protectedRow) {
        rows.push(row);
        continue;
      }
      // These worse terms are favourable to the pools. Prove the exact limit
      // succeeds and only the caller's guard rejects one more atom of loss.
      const {funding, maxSell, minBuy} = limits;
      const boundary = exactIn ? [dx, mid, minBuy] : [maxSell, mid, dy];
      const atLimit = await run(a, b, boundary, limits);
      assert.equal(atLimit.completed.toNumber(), 2);
      assert.equal(atLimit.delivered.toBigInt(), minBuy);
      assert.equal(atLimit.unspent.toBigInt(), funding - maxSell);
      const worse = exactIn ? [dx, mid, minBuy - 1n] : [maxSell + 1n, mid, dy];
      // Give the probe enough funds even for a clipped budget so an
      // insufficient balance cannot masquerade as enforcement of the cap.
      const funded = {...limits, funding: worse[0] > funding ? worse[0] : funding};
      const relaxed = await run(a, b, worse, {...funded, maxSell: worse[0], minBuy: worse[2]});
      assert.equal(relaxed.completed.toNumber(), 2);
      assert.equal(relaxed.delivered.toBigInt(), worse[2]);
      const revert = ethers.utils.id(exactIn ? 'MinBuyMissed()' : 'MaxSellExceeded()').slice(0, 10);
      await assert.rejects(run(a, b, worse, funded), {data: revert});
      protectionRows.push({...row, input_budget: String(funding), max_sell_amount: String(maxSell),
        min_buy_amount: String(minBuy), caller_spent: String(funding - r.unspent.toBigInt()),
        caller_unspent: String(r.unspent), boundary_amounts: boundary.map(String),
        protection_rejected: {amounts: worse.map(String), revert}});
    }
  } finally {
    await provider.disconnect();
  }
  return {rows, ...(protectionRows.length ? {protection_rows: protectionRows} : {})};
}

async function main(args) {
  const flag = args.indexOf('--require-protection');
  if (flag !== -1) args.splice(flag, 1);
  assert.equal(args.length, 3, 'usage: node grid_v2_multihop.cjs GRID REPORT_ROOT NEW_OUT [--require-protection]');
  const [input, directory, output] = args;
  const raw = fs.readFileSync(input), grid = JSON.parse(raw);
  const inputs = await restore(directory);
  const cases = validate(grid, inputs, flag !== -1);
  function alter(index, change) {
    return g => {
      const q = g.rows[index].response;
      change(q.routeSettlements[0]);
      q.routeSettlementHash = settlementHash(q);
    };
  }
  const mutations = {
    block: g => { g.snapshot.reference.block.number_or_slot++; },
    balance: g => { g.snapshot.pools[0].v2.swap.raw_balance1 = '1'; },
    bridge: g => { g.rows[1].amounts[1] = '1'; },
    duplicate: g => { g.rows[0] = g.rows[2]; },
    order: g => { g.rows[3].response.routes[0].edges.reverse(); },
    budget: g => { g.rejections[0].request.maxSellAmount = g.rows[1].request.maxSellAmount; },
    recipient: g => { g.rows[0].execution_plan.context.recipient = caller; },
    exact_in_token: alter(0, s => { s.tokens[1] = s.tokens[0]; }),
    exact_in_amount: alter(2, s => { s.amounts[1] = '1'; }),
    exact_in_hash: g => { g.rows[0].response.routeSettlementHash = '0'.repeat(64); },
    exact_out_token: alter(1, s => { s.hops[1].tokenIn = s.hops[1].tokenOut; }),
    exact_out_amount: alter(3, s => { s.hops[0].amountDelivered = '1'; }),
    exact_out_hash: g => { g.rows[3].response.routeSettlementHash = '0'.repeat(64); },
  };
  if (grid.protection_rows) Object.assign(mutations, {
    protection_missing: g => { delete g.protection_rows; },
    protection_duplicate: g => { g.protection_rows[2] = g.protection_rows[1]; },
    protection_bps: g => { g.protection_rows[3].request.slippageBps = 0; },
    protection_floor: g => { g.protection_rows[0].response.minBuyAmount = g.rows[0].response.grossBuyAmount; },
    protection_ceiling: g => { g.protection_rows[1].response.maxSellAmount = g.protection_rows[1].request.maxSellAmount; },
    protection_clip: g => { g.protection_rows[5].response.maxSellAmount = g.protection_rows[4].response.maxSellAmount; },
    protection_unused: g => { g.protection_rows[4].response.unusedInputBudget = '0'; },
    protection_refund: g => { g.protection_rows[2].response.refund = g.protection_rows[2].response.unusedInputBudget; },
  });
  for (const mutate of Object.values(mutations)) {
    const altered = structuredClone(grid);
    mutate(altered);
    assert.throws(() => validate(altered, inputs, !!grid.protection_rows), assert.AssertionError);
  }
  const replayed = await replay(cases, inputs);
  const result = {grid_sha256: sha(raw), engine: 'ORIGINAL_UNISWAP_V2_TWO_PAIR_OFFLINE_EVM',
    block: inputs.snapshot.reference.block, state_root: inputs.proofs[0].state_root,
    helper_source_sha256: sha(source + harness), token_model: 'STANDARD_TRANSFER_PROVEN_POOL_BALANCES',
    simulated_caller_funding: true, transactions_submitted: false, negative_checks: Object.keys(mutations),
    archives: inputs.proofs.map(p => ({id: p.archive_id, archive_sha256: p.archive_sha256,
      report_sha256: p.report_sha256, evidence_sha256: canonical(p)})), ...replayed};
  fs.writeFileSync(output, JSON.stringify(result) + '\n', {flag: 'wx'});
  console.log('Verified ' + cases.length + ' plans, ' + cases.length * 2 + ' quoted swaps, ' +
    cases.length * 2 + ' adjacent rejections, ' + (result.protection_rows?.length ?? 0) +
    ' protection boundaries and ' + result.negative_checks.length + ' isolated mutations.');
}

main(process.argv.slice(2)).catch(err => {
  console.error(err.stack.slice(0, 1800));
  process.exitCode = 1;
});
