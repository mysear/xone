#!/usr/bin/env node
'use strict';
// Validate the two adjacent integer points with deployed swap code. The token
// ledger models standard transfers only. No RPC, approvals or signed trades.
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const {createHash} = require('node:crypto');
const {createRequire} = require('node:module');
const {verifyHeader} = require('./r01_public_catalog_evm_commitments.cjs');
const {verifyPrestate} = require('./r01_public_catalog_proof.cjs');
const ROOT = path.resolve(__dirname, '../../..');
const runtime = createRequire(path.join(ROOT, 'integration/.runtime/stable-reference/package.json'));
const {ethers} = runtime('ethers');
const ganache = runtime('ganache');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const codeHash = hex => sha(Buffer.from(hex.slice(2), 'hex'));
const probe = '0x00000000000000000000000000000000000abcde';
const archives = {
  'ethereum-uniswap-v2': ['ethereum-uniswap-26511767', '48f6a43e8837cbb63b4a11c12164308932b7436bdd98f6680c9fbe70fa0dcdd1', 'ethereum.2nsy6ES2'],
  'ethereum-uniswap-v2-dai-weth': ['ethereum-dai-weth-26511767', '9f815ee04c6bc756dda27bb0066a0c31284adeb987b9f1cade95b816abdff160', 'ethereum-dai-weth-26511767.qh03c0j2', 'prestate-evidence-v2.json'],
  'bsc-pancake-v2': ['fixed-evm-2026-11-28', '4f19190de2bd8da36e0c1b28cfc34544ded0f86f5170a485190b0638fbe61cf4', 'bsc-v2-getter-seed.umiwliu4'],
  'base-aerodrome-v2': ['base-complete-prestate-63180533', '7cebc5ad5be98ac816a1feede42825351ce84af2e84b4b95e6fa82fbb5a39798', 'base-complete-proof-63180533.qaf1qfky'],
  'optimism-velodrome-v2': ['op-arbitrum-fixed-2026-11-28', 'd461ed5e2c3e698d247107f3814ff1a3cce562b7957cb3e428d093047ced31f3', 'anchor-iteration-ee66n2qk/optimism'],
};

const source = `
pragma solidity ^0.8.19;
interface Pair {
    function getReserves() external view returns (uint256,uint256,uint256);
    function token0() external view returns (address);
    function token1() external view returns (address);
}
contract Token {
    mapping(address=>uint256) public balanceOf;
    function seed(address pool, uint256 n) external { balanceOf[pool] = n; }
    function transfer(address to, uint256 n) external returns (bool) {
        balanceOf[msg.sender] -= n;
        balanceOf[to] += n;
        return true;
    }
}
contract Probe {
    function check(Pair pool, bool zero, uint256 dx, uint256 dy)
        external returns (bool, bytes memory, uint256) {
        (uint256 x, uint256 y,) = pool.getReserves();
        Token a = Token(pool.token0());
        Token b = Token(pool.token1());
        a.seed(address(pool), x + (zero ? dx : 0));
        b.seed(address(pool), y + (zero ? 0 : dx));
        (bool ok, bytes memory reason) = address(pool).call(abi.encodeWithSignature(
            "swap(uint256,uint256,address,bytes)", zero ? 0 : dy,
            zero ? dy : 0, address(0xbeef), bytes("")));
        return (ok, reason, (zero ? b : a).balanceOf(address(0xbeef)));
    }
}`;

function compile(extra = '') {
  const pin = require('../../config/r01-evm-helper-compiler.json');
  const file = path.join(ROOT, pin.blob.path);
  assert.equal(sha(fs.readFileSync(file)), pin.blob.sha256);
  const compiler = runtime('solc/wrapper')(require(file));
  const output = JSON.parse(compiler.compile(JSON.stringify({
    language: 'Solidity', sources: {'Probe.sol': {content: source + extra}},
    settings: {optimizer: {enabled: true, runs: 200}, evmVersion: 'paris',
      outputSelection: {'*': {'*': ['abi', 'evm.deployedBytecode']}}},
  })));
  assert.deepEqual(output.errors?.filter(e => e.severity === 'error') ?? [], []);
  return output.contracts['Probe.sol'];
}

async function archivePrestate(id) {
  const [name, digest, dir, file = 'prestate-evidence.json'] = archives[id];
  const root = 'integration/test/source/deployment-catalog';
  const archive = fs.readFileSync(path.join(ROOT, root, 'evidence', name + '.tar.gz'));
  assert.equal(sha(archive), digest, id);
  const member = [root, 'evm-continuation-v2', dir, file].join('/');
  const d = JSON.parse(execFileSync('tar', ['-xzOf', '-', member], {input: archive, maxBuffer: 8 << 20}));
  const h = verifyHeader(d.chain, d.block);
  assert.equal(h.hash, d.expected_block_hash);
  assert.equal(h.chain_id, String(d.chain_id));
  assert.deepEqual(d.missing_proofs, []);
  // Same secure trie primitive as r01_public_catalog_evm_commitments.cjs.
  await verifyPrestate({...d, chain_id: '1'}, [], {allowAbsentRPCZeroHashes: true});
  return d;
}

async function prestate(id, report) {
  const d = await archivePrestate(id);
  assert.equal(d.expected_block_hash, report.fixed_H.hash);
  assert.equal(Number(BigInt(d.block.number)), report.fixed_H.height);
  return d;
}

function candidate(row, pool, reference) {
  const {request: q, response: r} = row;
  const exactIn = q.kind === 'EXACT_IN';
  assert(exactIn || q.kind === 'EXACT_OUT');
  assert.equal(row.http_status, 200);
  assert.equal(q.kind, r.kind);
  assert.equal(q.chainKey, pool.chain_key);
  assert.equal(r.chainKey, q.chainKey);
  assert.deepEqual(r.snapshotRef, reference);
  assert.equal(r.routes.length, 1);
  const route = r.routes[0], leg = exactIn ? route.path : route;
  const zero = q.sellToken === pool.token0;
  const tokens = zero ? [pool.token0, pool.token1] : [pool.token1, pool.token0];
  assert.deepEqual([q.sellToken, q.buyToken], tokens);
  assert.deepEqual(leg.tokens, tokens);
  assert.equal(leg.edges.length, 1);
  const edge = leg.edges[0];
  assert.equal(edge.to, q.buyToken);
  assert.equal(edge.zero_for_one, zero);
  assert.equal(edge.protocol, pool.protocol);
  assert.equal(edge.pool_id, pool.pool_id);
  const dx = exactIn ? q.sellAmount : r.requiredSellAmount;
  const dy = exactIn ? r.grossBuyAmount : q.buyAmount;
  for (const n of [dx, dy]) assert.match(n, /^[1-9][0-9]*$/);
  if (exactIn) {
    assert.equal(r.sellAmount, dx);
    assert.equal(r.consumedIn, dx);
  } else {
    assert.equal(r.buyAmount, dy);
    assert.deepEqual(route.amounts, [dx, dy]);
  }
  assert.equal(r.grossBuyAmount, dy);
  for (const hop of [route, leg]) assert.deepEqual([hop.amount_in, hop.amount_out], [dx, dy]);
  return {zero, exactIn, dx: BigInt(dx), dy: BigInt(dy)};
}

function invariantError(protocol) {
  if (protocol === 'aerodrome-v2-volatile' || protocol === 'velodrome-v2-volatile')
    return ethers.utils.id('K()').slice(0, 10);
  assert(['uniswap-v2', 'pancake-v2'].includes(protocol));
  const message = protocol === 'uniswap-v2' ? 'UniswapV2: K' : 'Pancake: K';
  return '0x08c379a0' + ethers.utils.defaultAbiCoder.encode(['string'], [message]).slice(2);
}

async function verifyPool(id, directory, grid, helpers) {
  const raw = fs.readFileSync(path.join(directory, id, 'report.json'));
  const report = JSON.parse(raw);
  assert.equal(report.id, id);
  const {pools, reference} = report.parser_baseline.body;
  assert.equal(pools.length, 1);
  const p = pools[0], meta = p.v2 ?? p.stable;
  assert.equal(p.protocol, report.profile);
  assert.equal(p.token_behavior, 'standard');
  const d = await prestate(id, report);
  assert.equal(p.chain_key, 'evm:' + d.chain_id);
  const provider = ganache.provider({
    chain: {chainId: Number(d.chain_id), hardfork: 'shanghai', time: new Date(Number(BigInt(d.block.timestamp)) * 1000)},
    miner: {timestampIncrement: 0}, wallet: {totalAccounts: 0}, logging: {quiet: true},
  });
  const rpc = (method, ...params) => provider.request({method, params});
  const word = hex => ethers.utils.hexZeroPad(hex, 32);
  async function restore(address, digest) {
    const account = d.deployments.find(a => a.address.toLowerCase() === address);
    assert(account && account.code !== '0x', address);
    assert.equal(codeHash(account.code), digest);
    await rpc('evm_setAccountCode', address, account.code);
    for (const slot of account.proof.storageProof)
      await rpc('evm_setAccountStorageAt', address, word(slot.key), word(slot.value));
  }
  async function call(to, name, ...args) {
    const iface = new ethers.utils.Interface((to === probe ? helpers.Probe : helpers.Pair).abi);
    const data = iface.encodeFunctionData(name, args);
    const result = await rpc('eth_call', {to, data, gas: '0x989680'}, 'latest');
    return iface.decodeFunctionResult(name, result);
  }
  try {
    await restore(p.pool_id, meta.code_sha256);
    if (p.stable) {
      await restore(meta.implementation, meta.implementation_code_sha256);
      await restore(meta.factory, meta.factory_code_sha256);
    }
    for (const key of ['token0', 'token1']) {
      assert.equal((await call(p.pool_id, key))[0].toLowerCase(), p[key]);
      await rpc('evm_setAccountCode', p[key], '0x' + helpers.Token.evm.deployedBytecode.object);
    }
    const reserves = await call(p.pool_id, 'getReserves');
    assert.deepEqual(reserves.slice(0, 2).map(String), [p.reserve0, p.reserve1]);
    await rpc('evm_setAccountCode', probe, '0x' + helpers.Probe.evm.deployedBytecode.object);
    const rows = [], cells = new Set();
    for (const [index, row] of grid.rows.entries()) {
      const route = row.response?.routes?.[0];
      if ((route?.path ?? route)?.edges?.[0]?.pool_id !== p.pool_id) continue;
      const {zero, exactIn, dx, dy} = candidate(row, p, reference);
      cells.add([zero, exactIn].join('/'));
      // Each eth_call discards all writes, so both points start at identical H.
      const [ok, reason, delivered] = await call(probe, 'check', p.pool_id, zero, dx, dy);
      assert(ok, id + ' swap reverted: ' + reason);
      assert.equal(delivered.toString(), String(dy));
      const x = exactIn ? dx : dx - 1n, y = exactIn ? dy + 1n : dy;
      const [accepted, revert, received] = await call(probe, 'check', p.pool_id, zero, x, y);
      assert.equal(accepted, false, id + ' adjacent swap succeeded');
      assert.equal(revert, invariantError(p.protocol), id + ' unexpected revert ' + revert);
      assert(received.isZero());
      rows.push({index, archive_id: id, report_sha256: sha(raw), engine: 'ORIGINAL_V2_POOL_RUNTIME_OFFLINE_EVM',
        amount_in: String(dx), amount_out: delivered.toString(),
        proof: {archive_sha256: archives[id][1], runtime_sha256: meta.code_sha256,
          implementation_sha256: meta.implementation_code_sha256, factory_sha256: meta.factory_code_sha256,
          block_hash: d.expected_block_hash, pool: p.pool_id, helper_source_sha256: sha(source),
          token_model: 'STANDARD_TRANSFER_RESERVE_SEEDED', delivered: delivered.toString(),
          rejected: {amount_in: String(x), amount_out: String(y), revert}}});
    }
    assert.equal(rows.length, 4, id);
    assert.equal(cells.size, 4, id);
    return rows;
  } finally {
    await provider.disconnect();
  }
}

async function main([input, directory, output]) {
  const raw = fs.readFileSync(input), grid = JSON.parse(raw);
  const helpers = compile(), rows = [], errors = [];
  for (const id of Object.keys(archives)) {
    try {
      rows.push(...await verifyPool(id, directory, grid, helpers));
    } catch (err) {
      errors.push({archive_id: id, error: err.message.slice(0, 500)});
      console.error(id, err.stack.slice(0, 900));
    }
  }
  fs.writeFileSync(output, JSON.stringify({grid_sha256: sha(raw), rows, errors}) + '\n', {flag: 'wx'});
  if (errors.length) process.exitCode = 1;
}

module.exports = {prestate, archivePrestate, archiveSha256: id => archives[id][1], compile, source, invariantError, candidate};

if (require.main === module) main(process.argv.slice(2)).catch(err => {
  console.error(err.stack.slice(0, 1000));
  process.exitCode = 1;
});
