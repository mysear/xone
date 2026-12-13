'use strict';

// The VM uses synthetic block numbers. Map the quoted hash to a single
// immutable VM block per observation, never to a moving latest state.
const assert = require('node:assert/strict');
const http = require('node:http');
const {createHash} = require('node:crypto');
const {execFile} = require('node:child_process');
const {once} = require('node:events');
const {promisify} = require('node:util');
const {ethers} = require('node:module').createRequire(
  require('node:path').resolve(__dirname, '../../.runtime/stable-reference/package.json'))('ethers');
const quantity = n => '0x' + BigInt(n).toString(16);
const fees = {gas_limit: '2000000', max_fee_per_gas: '100000000000',
  max_priority_fee_per_gas: '1000000000', max_network_fee: '200000000000000000'};

const oracleAddress = '0x420000000000000000000000000000000000000f';
// Both archived USDC proxies use this slot but different implementations.
const implementationSlot = '0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
const sha = data => createHash('sha256').update(data).digest('hex');
const canonicalHash = obj => sha(JSON.stringify(obj, (_, value) =>
  value && typeof value === 'object' && !Array.isArray(value)
    ? Object.fromEntries(Object.keys(value).sort().map(k => [k, value[k]])) : value));

// Use ethers to construct the three calls separately from Rust. Jovian's
// upper bound and operator charge can also be recomputed from the fixed
// L1Block inputs used by installOracle, independent of the RPC responses.
async function opEstimate(oracle, rpc, block, wire) {
  assert.equal(oracle.address, oracleAddress);
  const length = ethers.utils.arrayify(wire).length;
  const abi = new ethers.utils.Interface(['function getL1Fee(bytes)',
    'function getL1FeeUpperBound(uint256)', 'function getOperatorFee(uint256)']);
  const calls = {
    dataFee: abi.encodeFunctionData('getL1Fee', [wire]),
    upperBound: abi.encodeFunctionData('getL1FeeUpperBound', [length]),
    operator: abi.encodeFunctionData('getOperatorFee', [fees.gas_limit]),
  };
  const size = BigInt(length) + 68n;
  const regression = (size + size / 255n + 16n) * 836500n - 42585600n;
  const upper = (regression > 100000000n ? regression : 100000000n) * 16000000001n / 1000000000000n;
  const operator = BigInt(fees.gas_limit) * 100n + 17n;
  const execution = BigInt(fees.gas_limit) * BigInt(fees.max_fee_per_gas);
  const estimate = BigInt(await rpc('eth_call', {to: oracle.address, data: calls.dataFee}, block));
  assert(estimate > 0n && estimate <= upper);
  const total = execution + upper + operator;
  return {calls, total, expected: {execution_reserve: String(execution), l1_data_fee: String(estimate),
    l1_fee_upper_bound: String(upper), operator_fee: String(operator), total_reserve: String(total),
    oracle_code_sha256: oracle.code_sha256}};
}

async function prepareSwap({binary, input, executor, executorHash, poolCodes, rpc, p, binding, reference,
  expectedFunding, dx, tokenHashes, oracle, capture, sell, preserve, proxy}) {
  const {transaction: tx, index} = binding;
  const genesis = await rpc('eth_getBlockByNumber', '0x0', false);
  const pinned = await rpc('eth_getBlockByNumber', 'latest', false);
  const h = reference.block;
  const header = {...pinned, hash: h.hash, number: quantity(h.number_or_slot), parentHash: h.parent_hash};
  assert.equal(BigInt(header.timestamp) * 1000n, BigInt(h.timestamp_ms));
  const config = {genesis_hash: genesis.hash, executor: {target: executor, chain_key: p.chain_key, code_sha256: executorHash},
    pool_code_sha256: poolCodes,
    token_code_sha256: tokenHashes,
    factory_code_sha256: (p.stable ?? p.v2.swap).factory_code_sha256};
  assert.deepEqual(Object.keys(tokenHashes).sort(), [p.token0, p.token1].sort());
  for (const address of [p.token0, p.token1]) {
    const actual = await rpc('eth_getCode', address, pinned.number);
    assert.notEqual(actual, '0x');
    assert.equal(sha(ethers.utils.arrayify(actual)), tokenHashes[address]);
  }
  if (preserve) config.max_allowance_code_sha256 = {[sell]: tokenHashes[sell]};
  const policy = {token: sell, code_sha256: tokenHashes[sell], mode: preserve ? 'PRESERVE_MAX' : 'DECREMENT'};
  const nonce = await rpc('eth_getTransactionCount', tx.from, 'pending');
  const chainId = Number(p.chain_key.slice(4));
  assert.equal(Boolean(proxy), chainId === 8453 || chainId === 10);
  if (proxy) {
    assert(Object.hasOwn(tokenHashes, proxy.usdc));
    const code = await rpc('eth_getCode', proxy.implementation, pinned.number);
    assert.equal(sha(ethers.utils.arrayify(code)), proxy.codeHash);
  }
  const unsigned = {type: 2, chainId, nonce, to: tx.to, value: 0, data: tx.data, accessList: [],
    maxFeePerGas: quantity(fees.max_fee_per_gas), maxPriorityFeePerGas: quantity(fees.max_priority_fee_per_gas),
    gasLimit: quantity(fees.gas_limit)};
  const wire = ethers.utils.serializeTransaction(unsigned);
  assert.equal(Boolean(oracle), chainId !== 56);
  const op = oracle ? await opEstimate(oracle, rpc, pinned.number, wire) : null;
  if (op) config.op_oracle_code_sha256 = oracle.code_sha256;
  let mode, counts, touched, simulations, pendingReads, codeReads, unexpected, oracleReads, oracleControls;
  let proxyControls, proxyReads;
  async function read(method, params) {
    const [arg, pin] = params;
    const count = counts[method] = (counts[method] ?? 0) + 1;
    if (method === 'eth_chainId') return rpc(method);
    if (method === 'eth_getBlockByNumber') {
      assert.equal(pin, false);
      if (arg === '0x0') return genesis;
      assert.equal(arg, header.number);
      if (mode === 'reorg' && count >= 3) {
        touched = true;
        return {...header, hash: pinned.hash};
      }
      return header;
    }
    if (method === 'eth_getTransactionCount' && pin === 'pending') {
      assert.equal(arg, tx.from);
      pendingReads++;
      if (mode === 'nonce' || (mode === 'nonceChanged' && pendingReads === 2)) {
        touched = true;
        return quantity(BigInt(nonce) + 1n);
      }
      return rpc(method, ...params);
    }
    assert(['eth_getCode', 'eth_getStorageAt', 'eth_getBalance', 'eth_getTransactionCount', 'eth_call'].includes(method));
    const anchor = params.at(-1);
    assert.equal(anchor.requireCanonical, true);
    if (proxy && ((method === 'eth_getStorageAt' && arg === proxy.usdc) ||
      (method === 'eth_getCode' && arg === proxy.implementation))) {
      const field = arg === proxy.usdc ? 'proxyPointer' : 'implementationCode';
      if (arg === proxy.usdc) assert.equal(pin, implementationSlot);
      if (anchor.blockHash !== header.hash) {
        proxyControls.add(field);
        if (mode === field + 'IgnoredHash') {
          touched = true;
          return rpc(method, ...params.slice(0, -1), pinned.number);
        }
      } else {
        assert(proxyControls.has(field));
        proxyReads.add(field);
      }
    }
    if (arg === oracleAddress || arg.to === oracleAddress) assert(op, 'unexpected BSC oracle request');
    if (method === 'eth_call' && arg.to === oracleAddress) {
      const name = Object.keys(op.calls).find(key => op.calls[key] === arg.data);
      assert(name, 'wrong oracle input');
      if (anchor.blockHash !== header.hash) {
        oracleControls.add(name);
        if (mode === 'oracleIgnoredHash') {
          touched = true;
          return ethers.constants.HashZero;
        }
      } else {
        assert(oracleControls.has(name));
        oracleReads.add(name);
      }
    }
    if (anchor.blockHash !== header.hash) {
      if (mode === 'ignoredHash') {
        touched = true;
        return '0x0';
      }
      return null;
    }
    const value = await rpc(method, ...params.slice(0, -1), pinned.number);
    if (proxy && method === 'eth_getStorageAt' && arg === proxy.usdc) {
      assert.equal(value, ethers.utils.hexZeroPad(proxy.implementation, 32));
      if (mode === 'proxyPointer' || mode === 'proxyPadding') {
        touched = true;
        return mode === 'proxyPointer' ? ethers.constants.HashZero : '0x01' + value.slice(4);
      }
    }
    if (method === 'eth_call' && arg.to === oracleAddress) {
      if (mode === 'malformedFee' && arg.data === op.calls.dataFee) {
        touched = true;
        return '0x01';
      }
      if (mode === 'lowBound' && arg.data === op.calls.upperBound) {
        touched = true;
        return ethers.constants.HashZero;
      }
    }
    if (method === 'eth_getCode') {
      codeReads.add(arg);
      if ((mode === 'executorCode' && arg === executor) || (mode === 'poolCode' && arg === p.pool_id)
        || (mode === 'oracleCode' && arg === oracleAddress)
        || (mode === 'implementationCode' && arg === proxy?.implementation)) {
        touched = true;
        return '0x00';
      }
    }
    if (method === 'eth_getBalance' && (mode === 'opNative' || mode === 'atLimit')) {
      touched = true;
      return quantity(op.total - (mode === 'opNative' ? 1n : 0n));
    }
    if (method === 'eth_getBalance' && mode === 'native') {
      touched = true;
      return '0x0';
    }
    if (method === 'eth_call' && mode === 'token' && arg.data ===
      '0x70a08231' + tx.from.slice(2).padStart(64, '0')) {
      touched = true;
      return '0x' + '0'.repeat(64);
    }
    if (method === 'eth_call' && arg.to === executor) {
      assert.equal(arg.data, tx.data);
      assert.equal(arg.from, tx.from);
      assert.equal(value, '0x');
      simulations++;
      if (mode === 'simulation') {
        touched = true;
        return '0x01';
      }
    }
    return value;
  }
  const server = http.createServer(async (req, res) => {
    try {
      assert.equal(req.method, 'POST');
      let body = '';
      for await (const chunk of req) body += chunk;
      const {jsonrpc, id, method, params} = JSON.parse(body);
      assert.equal(jsonrpc, '2.0');
      const result = await read(method, params);
      const reply = result === null ? {error: {code: -32000, message: 'unknown block'}} : {result};
      res.writeHead(200, {'content-type': 'application/json'});
      res.end(JSON.stringify({jsonrpc, id, ...reply}));
    } catch (e) {
      unexpected = e;
      res.writeHead(500).end();
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = 'http://127.0.0.1:' + server.address().port;
  async function observe(test, blocker, permissions = config) {
    mode = test;
    touched = false;
    counts = {};
    simulations = 0;
    pendingReads = 0;
    codeReads = new Set();
    oracleReads = new Set();
    oracleControls = new Set();
    proxyControls = new Set();
    proxyReads = new Set();
    const budget = op ? op.total - (test === 'opBudget' ? 1n : 0n) : BigInt(fees.max_network_fee);
    const request = {...fees, max_network_fee: String(budget)};
    const override = capture ? ['--replay-caller', tx.from] : [];
    const run = promisify(execFile)(binary, [input, String(index), url, ...override], {timeout: 20000});
    run.child.stdin.end(JSON.stringify({config: permissions, fees: request}));
    const {stdout} = await run;
    if (unexpected) throw unexpected;
    const report = JSON.parse(stdout);
    assert.equal(report.scope, 'HISTORICAL_DIRECT_V2_LOOPBACK');
    assert.equal(report.op_fee_estimate_only, Boolean(op));
    assert(!report.submitted && !report.signed && !report.op_l1_fee_verified);
    if (test === 'opBudget') assert.equal(oracleReads.size, 3);
    else if (test !== 'valid' && permissions === config) assert(touched, test + ' fault not exercised: ' + report.error);
    if (!blocker && test !== 'valid' && test !== 'atLimit') {
      assert.equal(report.ok, false, test);
      assert(!report.preparation && report.error);
      return report.error;
    }
    assert.equal(report.ok, true, test + ': ' + report.error);
    if (proxy) assert.deepEqual(proxyReads, new Set(['proxyPointer', 'implementationCode']));
    const {result, observations} = report.preparation;
    if (capture) assert.equal(report.original_plan_hash, binding.original_plan_hash);
    assert.equal(result.binding_hash, binding.binding_hash);
    assert.equal(result.plan_hash, binding.plan_hash);
    assert.equal(result.required_input, String(dx));
    assert(!result.submitted && !result.signed && !result.independent_production_verification);
    assert.equal(result.ready, !blocker);
    assert.deepEqual(result.allowance_policy, policy);
    const {preparation_hash, ...commitment} = result;
    assert.equal(preparation_hash, canonicalHash(commitment));
    const {funding} = report.preparation;
    if (test === 'valid') {
      assert.equal(funding.token_balance, String(expectedFunding.payer));
      assert.equal(funding.allowance, String(expectedFunding.allowance));
    }
    if (op && (!blocker || test === 'opNative')) {
      assert.deepEqual(oracleReads, new Set(Object.keys(op.calls)));
      assert(codeReads.has(oracle.address));
      assert.equal(result.max_network_fee, String(op.total));
      assert.equal(report.preparation.fees.max_network_fee, String(budget));
      assert.deepEqual(result.op_fees, {...op.expected, fee_context_hash: canonicalHash(report.preparation.fees)});
      if (test === 'opNative') {
        const expected = sha(ethers.utils.arrayify(op.calls.dataFee));
        assert.equal(observations.filter(o => o.params[0]?.data_sha256 === expected).length, 2);
        assert(!stdout.includes(wire.slice(2)));
      }
    } else {
      assert(!Object.hasOwn(result, 'op_fees'));
      assert.equal(oracleReads.size, 0);
    }
    if (blocker) {
      assert.deepEqual(result.blockers, [blocker]);
      assert.equal(simulations, 0);
      for (const key of ['transaction', 'rpc_transaction', 'unsigned_transaction']) assert.equal(result[key], null);
      if (test === 'valid') return {blocker, pinned_vm_block: pinned.hash, token_balance: funding.token_balance,
        allowance: funding.allowance, required_input: result.required_input, ready: result.ready,
        simulations, unsigned_transaction: result.unsigned_transaction, preparation_hash,
        allowance_policy: result.allowance_policy};
      return blocker;
    }
    assert.equal(simulations, 1);
    for (const target of [tx.to, p.pool_id, p.token0, p.token1, (p.stable ?? p.v2).factory]) assert(codeReads.has(target));
    assert(counts.eth_getBlockByNumber >= 4 && counts.eth_chainId >= 2);
    assert(observations.filter(o => o.method === 'eth_getTransactionCount' && o.params[1] === 'pending').length >= 2);
    assert.equal(result.unsigned_transaction, wire);
    const {gasLimit, ...rest} = unsigned;
    assert.deepEqual(result.rpc_transaction, {...rest, type: '0x2', chainId: quantity(chainId), gas: gasLimit,
      from: tx.from, value: '0x0'});
    if (capture && test === 'valid') capture({preparation: report.preparation, unsigned});
    return {transaction: result.rpc_transaction, preparation_hash, allowance_policy: result.allowance_policy,
      pinned_vm_block: pinned.hash, reads: counts, simulations, op_fees: result.op_fees};
  }
  try {
    if (expectedFunding.blocker) return await observe('valid', expectedFunding.blocker);
    const rejected = {};
    rejected.allowancePin = await observe('allowancePin', null,
      {...config, max_allowance_code_sha256: {[sell]: executorHash}});
    assert.equal(rejected.allowancePin, 'EVM_RPC_ALLOWANCE_POLICY');
    assert.equal(simulations, 0);
    const absent = '0x00000000000000000000000000000000000bad00';
    assert.equal(await rpc('eth_getCode', absent, pinned.number), '0x');
    for (const [test, pins] of Object.entries({unknownPool: {[absent]: poolCodes[p.pool_id]},
      wrongPoolDigest: {[p.pool_id]: executorHash}})) {
      rejected[test] = await observe(test, null, {...config, pool_code_sha256: pins});
      assert.equal(rejected[test], 'EVM_RPC_POOL_NOT_ADMITTED');
      assert.deepEqual(counts, {});
    }
    rejected.executorAddress = await observe('executorAddress', null,
      {...config, executor: {...config.executor, target: absent}});
    assert.equal(rejected.executorAddress, 'EVM_RPC_CODE_CHANGED');
    assert(codeReads.has(absent) && !codeReads.has(executor) && simulations === 0);
    const faults = {executorCode: 'EVM_RPC_CODE_CHANGED', poolCode: 'EVM_RPC_CODE_CHANGED', reorg: 'EVM_RPC_BLOCK_CHANGED',
      ignoredHash: 'EVM_RPC_HASH_SELECTOR_IGNORED', nonce: 'EVM_RPC_PENDING_TRANSACTIONS',
      nonceChanged: 'PREPARATION_EVM_NONCE_CHANGED', simulation: 'EVM_DIRECT_V2_RETURN'};
    if (proxy) Object.assign(faults, {
      proxyPointer: 'EVM_RPC_CONTRACT_IDENTITY', proxyPadding: 'EVM_RPC_CONTRACT_IDENTITY',
      implementationCode: 'EVM_RPC_CODE_CHANGED', proxyPointerIgnoredHash: 'EVM_RPC_HASH_SELECTOR_IGNORED',
      implementationCodeIgnoredHash: 'EVM_RPC_HASH_SELECTOR_IGNORED'
    });
    if (op) {
      rejected.noOraclePin = await observe('noOraclePin', null, {...config, op_oracle_code_sha256: undefined});
      assert.equal(rejected.noOraclePin, 'EVM_RPC_CONFIG');
      assert.deepEqual(counts, {});
      Object.assign(faults, {oracleCode: 'EVM_RPC_CODE_CHANGED', malformedFee: 'EVM_RPC_DATA',
        oracleIgnoredHash: 'EVM_RPC_HASH_SELECTOR_IGNORED', lowBound: 'EVM_RPC_L1_FEE_BOUND',
        opBudget: 'PREPARATION_EVM_FEE_BUDGET'});
    }
    for (const [test, expected] of Object.entries(faults)) {
      rejected[test] = await observe(test);
      assert.equal(rejected[test], expected, test);
    }
    const native = await observe('native', 'INSUFFICIENT_EVM_FEE_BALANCE');
    const token = await observe('token', 'INSUFFICIENT_EVM_TOKEN_BALANCE');
    let opChecks;
    if (op) {
      const underfunded = await observe('opNative', 'INSUFFICIENT_EVM_FEE_BALANCE');
      const limit = await observe('atLimit');
      opChecks = {source_sha256: oracle.source_sha256, underfunded, wire_redacted: true,
        equal_balance_accepted: limit.op_fees.total_reserve, budget: String(op.total)};
    }
    return {...await observe('valid'), rejected, native, token, op_checks: opChecks};
  } finally {
    server.close();
    server.closeAllConnections();
  }
}

module.exports = {prepareSwap, canonicalHash};
