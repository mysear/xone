'use strict';

// The VM uses synthetic block numbers. Map the quoted hash to a single
// immutable VM block per observation, never to a moving latest state.
const assert = require('node:assert/strict');
const http = require('node:http');
const {execFile} = require('node:child_process');
const {once} = require('node:events');
const {promisify} = require('node:util');
const {ethers} = require('node:module').createRequire(
  require('node:path').resolve(__dirname, '../../.runtime/stable-reference/package.json'))('ethers');
const quantity = n => '0x' + BigInt(n).toString(16);
const fees = {gas_limit: '2000000', max_fee_per_gas: '100000000000',
  max_priority_fee_per_gas: '1000000000', max_network_fee: '200000000000000000'};

async function prepareSwap({binary, input, executor, executorHash, poolCodes, rpc, p, binding, reference, approved, dx, tokenHash}) {
  const {transaction: tx, index} = binding;
  const genesis = await rpc('eth_getBlockByNumber', '0x0', false);
  const pinned = await rpc('eth_getBlockByNumber', 'latest', false);
  const h = reference.block;
  const header = {...pinned, hash: h.hash, number: quantity(h.number_or_slot), parentHash: h.parent_hash};
  assert.equal(BigInt(header.timestamp) * 1000n, BigInt(h.timestamp_ms));
  const config = {genesis_hash: genesis.hash, executor: {target: executor, chain_key: p.chain_key, code_sha256: executorHash},
    pool_code_sha256: poolCodes,
    token_code_sha256: {[p.token0]: tokenHash, [p.token1]: tokenHash},
    factory_code_sha256: (p.stable ?? p.v2.swap).factory_code_sha256};
  const nonce = await rpc('eth_getTransactionCount', tx.from, 'pending');
  let mode, counts, touched, simulations, pendingReads, codeReads, unexpected;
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
    if (anchor.blockHash !== header.hash) {
      if (mode === 'ignoredHash') {
        touched = true;
        return '0x0';
      }
      return null;
    }
    const value = await rpc(method, ...params.slice(0, -1), pinned.number);
    if (method === 'eth_getCode') {
      codeReads.add(arg);
      if ((mode === 'executorCode' && arg === executor) || (mode === 'poolCode' && arg === p.pool_id)) {
        touched = true;
        return '0x00';
      }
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
    const run = promisify(execFile)(binary, [input, String(index), url], {timeout: 20000});
    run.child.stdin.end(JSON.stringify({config: permissions, fees}));
    const {stdout} = await run;
    if (unexpected) throw unexpected;
    const report = JSON.parse(stdout);
    assert.equal(report.scope, 'HISTORICAL_DIRECT_V2_LOOPBACK');
    assert(!report.submitted && !report.signed && !report.op_l1_fee_verified);
    if (test !== 'valid' && permissions === config) assert(touched, test + ' fault not exercised: ' + report.error);
    if (!blocker && test !== 'valid') {
      assert.equal(report.ok, false, test);
      assert(!report.preparation && report.error);
      return report.error;
    }
    assert.equal(report.ok, true, test + ': ' + report.error);
    const {result, observations} = report.preparation;
    assert.equal(result.binding_hash, binding.binding_hash);
    assert.equal(result.plan_hash, binding.plan_hash);
    assert.equal(result.required_input, String(dx));
    assert(!result.submitted && !result.signed && !result.independent_production_verification);
    assert.equal(result.ready, !blocker);
    if (blocker) {
      assert.deepEqual(result.blockers, [blocker]);
      assert.equal(simulations, 0);
      for (const key of ['transaction', 'rpc_transaction', 'unsigned_transaction']) assert.equal(result[key], null);
      return blocker;
    }
    assert.equal(simulations, 1);
    for (const target of [tx.to, p.pool_id, p.token0, p.token1, (p.stable ?? p.v2).factory]) assert(codeReads.has(target));
    assert(counts.eth_getBlockByNumber >= 4 && counts.eth_chainId >= 2);
    assert(observations.filter(o => o.method === 'eth_getTransactionCount' && o.params[1] === 'pending').length >= 2);
    const chainId = Number(p.chain_key.slice(4));
    const unsigned = {type: 2, chainId, nonce, to: tx.to, value: 0, data: tx.data, accessList: [],
      maxFeePerGas: quantity(fees.max_fee_per_gas), maxPriorityFeePerGas: quantity(fees.max_priority_fee_per_gas),
      gasLimit: quantity(fees.gas_limit)};
    assert.equal(result.unsigned_transaction, ethers.utils.serializeTransaction(unsigned));
    const {gasLimit, ...rest} = unsigned;
    assert.deepEqual(result.rpc_transaction, {...rest, type: '0x2', chainId: quantity(chainId), gas: gasLimit,
      from: tx.from, value: '0x0'});
    return {transaction: result.rpc_transaction, preparation_hash: result.preparation_hash,
      pinned_vm_block: pinned.hash, reads: counts, simulations};
  }
  try {
    if (!approved) return await observe('valid', 'EVM_APPROVAL_REQUIRED');
    const rejected = {};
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
    for (const [test, expected] of Object.entries(faults)) {
      rejected[test] = await observe(test);
      assert.equal(rejected[test], expected, test);
    }
    const native = await observe('native', 'INSUFFICIENT_EVM_FEE_BALANCE');
    const token = await observe('token', 'INSUFFICIENT_EVM_TOKEN_BALANCE');
    return {...await observe('valid'), rejected, native, token};
  } finally {
    server.close();
    server.closeAllConnections();
  }
}

module.exports = {prepareSwap};
