#!/usr/bin/env node
'use strict';

// Read historical token balances before any swap harness replaces the ledgers.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {prestate, archivePrestate, archiveSha256} = require('./grid_v2.cjs');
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
  'function factory() view returns (address)',
  'function getPair(address,address) view returns (address)',
  'function getReserves() view returns (uint112,uint112,uint32)',
  'function price0CumulativeLast() view returns (uint256)',
  'function price1CumulativeLast() view returns (uint256)',
]);
const samples = {
  'base-aerodrome-v2': ['aerodrome-v2-volatile', '0xcdac0d6c6c59727a65f871236188350531885c43'],
  'optimism-velodrome-v2': ['velodrome-v2-volatile', '0xf4f2657ae744354baca871e56775e5083f7276ab'],
};
const pairs = {
  'ethereum-uniswap-v2': ['uniswap-v2', '0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc'],
  'ethereum-uniswap-v2-dai-weth': ['uniswap-v2', '0xa478c2975ab1ea89e8196811f51a7b7ade33eb11'],
  'bsc-pancake-v2': ['pancake-v2', '0x16b9a82891338f9ba80e2d6970fdda79d1eb0dae'],
};

const factoryHashes = {
  'uniswap-v2': '3abc53f12a9cb8ae37ebfada9efc261c1ab4c2759d161e341a49bf67df3f8321',
  'pancake-v2': '74aa65f879c1865d63680e869d990a43a151431b52836929dd0d166e4f056f7f',
};

async function pairFactory(p, code, view) {
  const {factory} = p.v2;
  const factoryHash = code.get(factory);
  assert.equal(factoryHash, factoryHashes[p.protocol]);
  let factorySource;
  if (p.protocol === 'uniswap-v2') {
    assert.equal(p.chain_key, 'evm:1');
    // Neither Ethereum prestate captured slot 5. Bind the pair to the factory
    // via the core 1.0.1 creation hash pinned in reference/v2-complete.
    const salt = ethers.utils.solidityKeccak256(['address', 'address'], [p.token0, p.token1]);
    const init = '0x96e8ac4277198ff8b6f785478aa9a39f403cb768dd02cbee326c3e7da348845f';
    assert.equal(ethers.utils.getCreate2Address(factory, salt, init).toLowerCase(), p.pool_id);
    factorySource = 'CREATE2';
  } else {
    assert.equal(p.chain_key, 'evm:56');
    assert.equal((await view(p.pool_id, 'factory')).toLowerCase(), factory);
    factorySource = 'PAIR_GETTER';
  }
  return {factoryHash, factorySource};
}

async function pairState(p, block, code, slots, view, values) {
  const {factory, code_sha256} = p.v2;
  const {factoryHash, factorySource} = await pairFactory(p, code, view);
  const [r0, r1, timestamp] = await view(p.pool_id, 'getReserves');
  assert.deepEqual([r0.toString(), r1.toString()], [p.reserve0, p.reserve1]);
  // Both pinned pair runtimes guard swap using the non-public unlocked slot.
  const lock = p.pool_id + ':' + word(12);
  assert.equal(slots.get(lock), word(1), 'missing proof or locked pair');
  return {
    factory, factory_source: factorySource, code_sha256, reserve0: p.reserve0, reserve1: p.reserve1,
    lock_storage: {[lock]: slots.get(lock)},
    swap: {
      raw_balance0: values[0], raw_balance1: values[1], block_timestamp_last: timestamp,
      price0_cumulative_last: (await view(p.pool_id, 'price0CumulativeLast')).toString(),
      price1_cumulative_last: (await view(p.pool_id, 'price1CumulativeLast')).toString(),
      unlocked: true, factory_code_sha256: factoryHash, bank_block_number: block.number_or_slot,
      bank_block_hash: block.hash, bank_unix_timestamp: block.timestamp_ms / 1000,
    },
  };
}

async function balances(directory, id, parser) {
  const reportBytes = fs.readFileSync(path.join(directory, id, 'report.json'));
  const report = JSON.parse(reportBytes);
  assert.equal(report.id, id);
  const d = await prestate(id, report);
  const {pools, reference: {block}} = report.parser_baseline.body;
  assert.equal(pools.length, 1);
  const [p] = pools;
  assert.deepEqual([p.protocol, p.pool_id], samples[id] ?? pairs[id]);
  assert.equal(report.profile, p.protocol);
  assert.equal(p.chain_key, 'evm:' + d.chain_id);
  assert.equal(block.chain_key, p.chain_key);
  assert.equal(block.hash, report.fixed_H.hash);
  assert.equal(block.number_or_slot, report.fixed_H.height);
  assert.equal(block.parent_hash, d.block.parentHash);
  assert.equal(block.timestamp_ms, Number(BigInt(d.block.timestamp)) * 1000);
  if (parser) await parser.prepare(d, p);

  return withArchiveView(d, p, parser, async (view, code, slots, traces, executed) => {
    assert.equal(code.get(p.pool_id), (pairs[id] ? p.v2 : p.stable).code_sha256);
    if (samples[id]) assert.equal(code.get(p.stable.implementation), p.stable.implementation_code_sha256);
    const values = [];
    for (const key of ['token0', 'token1']) {
      const token = (await view(p.pool_id, key)).toLowerCase();
      assert.equal(token, p[key]);
      if (samples[id]) assert(executed.has(p.stable.implementation), 'missing pool implementation');
      values.push((await view(token, 'balanceOf', p.pool_id)).toString());
    }
    return {
      archive_id: id, block_hash: block.hash, state_root: d.block.stateRoot, pool: p.pool_id,
      token0: p.token0, token1: p.token1, raw_balance0: values[0], raw_balance1: values[1],
      archive_sha256: archiveSha256(id), report_sha256: sha(reportBytes), traces,
      ...(pairs[id] ? await pairState(p, block, code, slots, view, values) : {}),
      ...(parser ? await parser.fields(d, p, view) : {}),
    };
  });
}

async function archiveFactory(id, parser) {
  const d = await archivePrestate(id);
  const [protocol, pool_id] = pairs[id];
  const factories = d.deployments.filter(a => sha(ethers.utils.arrayify(a.code)) === factoryHashes[protocol]);
  assert.equal(factories.length, 1, 'ambiguous factory runtime');
  const factory = factories[0].address.toLowerCase();
  const pair = d.deployments.find(a => a.address.toLowerCase() === pool_id);
  // Both pinned V2 pairs store the ordered token addresses in slots 6 and 7.
  // Derive the storage keys before loading the VM, then cross-check both getters.
  const token = index => ethers.utils.hexZeroPad(
    pair.proof.storageProof.find(slot => BigInt(slot.key) === index).value, 20).toLowerCase();
  const token0 = token(6n), token1 = token(7n);
  const p = {protocol, pool_id, chain_key: 'evm:' + d.chain_id, token0, token1, v2: {factory}};
  await parser.prepare(d, p);
  return withArchiveView(d, p, parser, async (view, code, slots, traces) => {
    assert.equal((await view(pool_id, 'token0')).toLowerCase(), token0);
    assert.equal((await view(pool_id, 'token1')).toLowerCase(), token1);
    const {factorySource} = await pairFactory(p, code, view);
    return {
      archive_id: id, archive_sha256: archiveSha256(id), block_hash: d.expected_block_hash,
      state_root: d.block.stateRoot, pool: pool_id, token0, token1, factory, factory_source: factorySource,
      traces, ...await parser.fields(d, p, view),
    };
  });
}

async function withArchiveView(d, p, parser, inspect) {
  const chainId = Number(d.chain_id);
  const raw = ganache.provider({
    wallet: {totalAccounts: 0}, logging: {quiet: true}, miner: {timestampIncrement: 0},
    chain: {chainId, networkId: chainId, hardfork: 'shanghai', time: new Date(Number(BigInt(d.block.timestamp)) * 1000)},
  });
  const rpc = (method, ...params) => raw.request({method, params});
  const code = new Map(), slots = new Map(), traces = [];
  const reads = new Set(), executed = new Set(), targets = new Set();
  async function view(to, name, ...args) {
    reads.clear();
    executed.clear();
    targets.clear();
    const data = iface.encodeFunctionData(name, args);
    // Match the sender used by OP Stack and native Pancake pair reads.
    const sender = parser && name === 'balanceOf' && p.protocol !== 'uniswap-v2'
      ? {from: p.pool_id} : {};
    const result = await rpc('eth_call', {...sender, to, data, gas: '0xb71b00'}, 'latest');
    assert(ethers.utils.isHexString(result, name === 'getReserves' ? 96 : 32), name);
    assert(executed.has(to), 'missing execution trace ' + to);
    for (const addr of targets) assert(executed.has(addr), 'missing call code ' + addr);
    for (const addr of executed) assert(code.has(addr), 'unproven runtime ' + addr);
    for (const key of reads) assert(slots.has(key), 'unproven SLOAD ' + key);
    if (name === 'balanceOf') assert(reads.size > 0, 'missing balance storage reads');
    traces.push({
      ...sender, to, data, result,
      code_sha256: Object.fromEntries([...executed].map(addr => [addr, code.get(addr)])),
      storage: Object.fromEntries([...reads].map(key => [key, slots.get(key)])),
    });
    const decoded = iface.decodeFunctionResult(name, result);
    return name === 'getReserves' ? decoded : decoded[0];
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
    raw.on('ganache:vm:tx:step', ({data}) => {
      executed.add(address(data.codeAddress));
      const op = data.opcode.name;
      if (op === 'SLOAD') reads.add(address(data.address) + ':' + word(data.stack.at(-1)));
      // A call to an absent implementation can succeed with empty return data
      // without generating any steps in the callee.
      if (['CALL', 'CALLCODE', 'DELEGATECALL', 'STATICCALL'].includes(op))
        targets.add('0x' + word(data.stack.at(-2)).slice(-40));
    });
    return await inspect(view, code, slots, traces, executed);
  } finally {
    await raw.disconnect();
  }
}

async function main(args) {
  const pairMode = args[0] === '--pairs';
  if (pairMode) args.shift();
  assert.equal(args.length, 2, 'usage: node grid_v2_balances.cjs [--pairs] ARCHIVE_REPORT_ROOT NEW_OUT');
  const [directory, output] = args;
  const rows = [];
  for (const id of Object.keys(pairMode ? pairs : samples)) rows.push(await balances(directory, id));
  fs.writeFileSync(output, JSON.stringify({rows}) + '\n', {flag: 'wx'});
}

module.exports = {balances, archiveFactory, pairIds: Object.keys(pairs)};

if (require.main === module) main(process.argv.slice(2)).catch(err => {
  console.error(err.stack.slice(0, 1000));
  process.exitCode = 1;
});
