#!/usr/bin/env node
'use strict';

// Read historical token balances before any swap harness replaces the ledgers.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {prestate, archiveSha256} = require('./grid_v2.cjs');
const runtime = require('node:module').createRequire(
  path.resolve(__dirname, '../../.runtime/stable-reference/package.json'));
const {ethers} = runtime('ethers');
const ganache = runtime('ganache');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const address = bytes => '0x' + Buffer.from(bytes).toString('hex');
const word = n => '0x' + BigInt(n).toString(16).padStart(64, '0');
const iface = new ethers.utils.Interface([
  'function token0() view returns (address)',
  'function token1() view returns (address)',
  'function balanceOf(address) view returns (uint256)',
]);
const samples = {
  'base-aerodrome-v2': ['aerodrome-v2-volatile', '0xcdac0d6c6c59727a65f871236188350531885c43'],
  'optimism-velodrome-v2': ['velodrome-v2-volatile', '0xf4f2657ae744354baca871e56775e5083f7276ab'],
};

async function balances(directory, id) {
  const reportBytes = fs.readFileSync(path.join(directory, id, 'report.json'));
  const report = JSON.parse(reportBytes);
  assert.equal(report.id, id);
  const d = await prestate(id, report);
  const {pools, reference: {block}} = report.parser_baseline.body;
  assert.equal(pools.length, 1);
  const [p] = pools;
  assert.deepEqual([p.protocol, p.pool_id], samples[id]);
  assert.equal(report.profile, p.protocol);
  assert.equal(p.chain_key, 'evm:' + d.chain_id);
  assert.equal(block.chain_key, p.chain_key);
  assert.equal(block.hash, report.fixed_H.hash);
  assert.equal(block.number_or_slot, report.fixed_H.height);
  assert.equal(block.parent_hash, d.block.parentHash);
  assert.equal(block.timestamp_ms, Number(BigInt(d.block.timestamp)) * 1000);

  const chainId = Number(d.chain_id);
  const raw = ganache.provider({
    wallet: {totalAccounts: 0}, logging: {quiet: true}, miner: {timestampIncrement: 0},
    chain: {chainId, networkId: chainId, hardfork: 'shanghai', time: new Date(block.timestamp_ms)},
  });
  const rpc = (method, ...params) => raw.request({method, params});
  const code = new Map(), slots = new Map(), traces = [];
  const reads = new Set(), executed = new Set(), targets = new Set();
  async function view(to, name, ...args) {
    reads.clear();
    executed.clear();
    targets.clear();
    const data = iface.encodeFunctionData(name, args);
    const result = await rpc('eth_call', {to, data, gas: '0xb71b00'}, 'latest');
    assert(ethers.utils.isHexString(result, 32), name);
    assert(executed.has(to), 'missing execution trace ' + to);
    for (const addr of targets) assert(executed.has(addr), 'missing call code ' + addr);
    for (const addr of executed) assert(code.has(addr), 'unproven runtime ' + addr);
    for (const key of reads) assert(slots.has(key), 'unproven SLOAD ' + key);
    if (name === 'balanceOf') assert(reads.size > 0, 'missing balance storage reads');
    traces.push({
      to, data, result,
      code_sha256: Object.fromEntries([...executed].map(addr => [addr, code.get(addr)])),
      storage: Object.fromEntries([...reads].map(key => [key, slots.get(key)])),
    });
    return iface.decodeFunctionResult(name, result)[0];
  }

  try {
    for (const account of d.deployments) {
      if (account.code === '0x') continue;
      const addr = account.address.toLowerCase();
      assert.equal(ethers.utils.keccak256(account.code), account.proof.codeHash);
      code.set(addr, sha(ethers.utils.arrayify(account.code)));
      await rpc('evm_setAccountCode', addr, account.code);
      for (const {key, value} of account.proof.storageProof) {
        slots.set(addr + ':' + word(key), word(value));
        if (BigInt(value)) await rpc('evm_setAccountStorageAt', addr, word(key), word(value));
      }
    }
    assert.equal(code.get(p.pool_id), p.stable.code_sha256);
    assert.equal(code.get(p.stable.implementation), p.stable.implementation_code_sha256);
    raw.on('ganache:vm:tx:step', ({data}) => {
      executed.add(address(data.codeAddress));
      const op = data.opcode.name;
      if (op === 'SLOAD') reads.add(address(data.address) + ':' + word(data.stack.at(-1)));
      // A call to an absent implementation can succeed with empty return data
      // without generating any steps in the callee.
      if (['CALL', 'CALLCODE', 'DELEGATECALL', 'STATICCALL'].includes(op))
        targets.add('0x' + word(data.stack.at(-2)).slice(-40));
    });
    const values = [];
    for (const key of ['token0', 'token1']) {
      const token = (await view(p.pool_id, key)).toLowerCase();
      assert.equal(token, p[key]);
      assert(executed.has(p.stable.implementation), 'missing pool implementation');
      values.push((await view(token, 'balanceOf', p.pool_id)).toString());
    }
    return {
      archive_id: id, block_hash: block.hash, state_root: d.block.stateRoot, pool: p.pool_id,
      token0: p.token0, token1: p.token1, raw_balance0: values[0], raw_balance1: values[1],
      archive_sha256: archiveSha256(id), report_sha256: sha(reportBytes), traces,
    };
  } finally {
    await raw.disconnect();
  }
}

async function main(args) {
  assert.equal(args.length, 2, 'usage: node grid_v2_balances.cjs ARCHIVE_REPORT_ROOT NEW_OUT');
  const [directory, output] = args;
  const rows = [];
  for (const id of Object.keys(samples)) rows.push(await balances(directory, id));
  fs.writeFileSync(output, JSON.stringify({rows}) + '\n', {flag: 'wx'});
}

main(process.argv.slice(2)).catch(err => {
  console.error(err.stack.slice(0, 1000));
  process.exitCode = 1;
});
