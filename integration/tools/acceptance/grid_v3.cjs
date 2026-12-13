#!/usr/bin/env node
'use strict';

// No external provider. Only the two ERC20 ledgers and callback are synthetic.
// Each eth_call starts with the same historical pool, factory and LM state.
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const root = path.resolve(__dirname, '../../..');
const runtime = require('node:module').createRequire(
  path.join(root, 'integration/.runtime/stable-reference/package.json'));
const { ethers } = runtime('ethers');
const ganache = runtime('ganache');
const helper = '0x000000000000000000000000000000000000feed';
const sha = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
const codeHash = code => sha(ethers.utils.arrayify(code));
const word = n => '0x' + BigInt(n).toString(16).padStart(64, '0');
const address = bytes => '0x' + Buffer.from(bytes).toString('hex');

// Preserve the fixed single-pool harness bytecode. Addressed split replays
// measure the output at the requested recipient, separate from the payer.
function source(addressed) {
  const receiver = addressed ? 'recipient' : 'address(this)';
  return `// SPDX-License-Identifier: MIT
pragma solidity 0.8.19;
contract Ledger {
    mapping(address => int256) private delta;
    function balanceOf(address owner) public view returns(uint256) {
        return uint256(int256(1 << 160) + delta[owner]);
    }
    function transfer(address to, uint256 n) external returns(bool) {
        require(n <= 1 << 160 && balanceOf(msg.sender) >= n);
        delta[msg.sender] -= int256(n);
        delta[to] += int256(n);
        return true;
    }
}
interface Pool {
    function token0() external view returns(address);
    function token1() external view returns(address);
    function swap(address,bool,int256,uint160,bytes calldata) external returns(int256,int256);
}
contract Callback {
    address private active;
    Ledger private input;
    function pay(int256 a, int256 b) private {
        require(msg.sender == active && ((a > 0) != (b > 0)));
        require(input.transfer(active, uint256(a > 0 ? a : b)));
    }
    function uniswapV3SwapCallback(int256 a,int256 b,bytes calldata) external { pay(a,b); }
    function pancakeV3SwapCallback(int256 a,int256 b,bytes calldata) external { pay(a,b); }
    function execute(Pool pool,bool zero,int256 n${addressed ? ',address recipient' : ''}) external returns(uint256 spent,uint256 received) {
        require(active == address(0));
        active = address(pool);
        input = Ledger(zero ? pool.token0() : pool.token1());
        Ledger output = Ledger(zero ? pool.token1() : pool.token0());
        uint256 beforeIn = input.balanceOf(address(this));
        uint256 beforeOut = output.balanceOf(${receiver});
        (int256 a,int256 b) = pool.swap(${receiver}, zero, n,
            zero ? 4295128740 : 1461446703485210103287273052203988822378723970341, "");
        spent = beforeIn - input.balanceOf(address(this));
        received = output.balanceOf(${receiver}) - beforeOut;
        require(spent == uint256(zero ? a : b) && received == uint256(-(zero ? b : a)));
        require(n > 0 ? spent == uint256(n) : received == uint256(-n));
        active = address(0);
    }
}`;
}

function compile(addressed) {
  const pin = JSON.parse(fs.readFileSync(path.join(root, 'integration/config/r01-evm-helper-compiler.json')));
  const file = path.join(root, pin.blob.path);
  assert.equal(sha(fs.readFileSync(file)), pin.blob.sha256);
  const compiler = runtime('solc/wrapper')(require(file));
  const result = JSON.parse(compiler.compile(JSON.stringify({
    language: 'Solidity', sources: { 'Grid.sol': { content: source(addressed) } },
    settings: { evmVersion: 'paris', optimizer: { enabled: true, runs: 200 },
      outputSelection: { '*': { '*': ['abi', 'evm.deployedBytecode'] } } },
  })));
  assert(!result.errors?.some(e => e.severity === 'error'), JSON.stringify(result.errors));
  const { Callback, Ledger } = result.contracts['Grid.sol'];
  return { abi: new ethers.utils.Interface(Callback.abi), compiler: pin.blob.sha256,
    callback: '0x' + Callback.evm.deployedBytecode.object, ledger: '0x' + Ledger.evm.deployedBytecode.object };
}

// One provider per state root. An executor replay may combine both archives,
// but overlapping code and storage must agree before any call is accepted.
async function withArchive({ pools, accounts, block, origin }, models, run) {
  const chainId = Number(block.chain_key.split(':')[1]);
  const raw = ganache.provider({ wallet: { totalAccounts: 0 }, logging: { quiet: true },
    chain: { chainId, networkId: chainId, hardfork: 'shanghai', time: new Date(block.timestamp_ms) },
    miner: { timestampIncrement: 0 } });
  const rpc = (method, ...params) => raw.request({ method, params });
  const view = (to, data) => rpc('eth_call', { to, data, from: origin || undefined, gas: '0xb71b00' }, 'latest');
  const known = new Map(), hashes = {}, synthetic = new Set(Object.keys(models));
  const reads = new Set(), executed = new Set();
  try {
    for (const account of accounts) {
      const addr = account.address.toLowerCase();
      if (synthetic.has(addr) || account.code === '0x') continue;
      assert.equal(ethers.utils.keccak256(account.code), account.codeHash);
      if (hashes[addr]) assert.equal(hashes[addr], codeHash(account.code));
      hashes[addr] = codeHash(account.code);
      await rpc('evm_setAccountCode', addr, account.code);
      for (const [key, value] of account.storage) {
        const slot = addr + ':' + word(key);
        if (known.has(slot)) {
          assert.equal(known.get(slot), word(value));
          continue;
        }
        known.set(slot, word(value));
        if (BigInt(value)) await rpc('evm_setAccountStorageAt', addr, word(key), word(value));
      }
    }
    for (const pool of pools) assert(hashes[pool], 'V3_POOL_RUNTIME');
    for (const [target, code] of Object.entries(models)) await rpc('evm_setAccountCode', target, code);
    const latest = await rpc('eth_getBlockByNumber', 'latest', false);
    assert.equal(Number(latest.timestamp) * 1000, block.timestamp_ms);
    raw.on('ganache:vm:tx:step', ({ data }) => {
      const addr = address(data.address);
      if (synthetic.has(addr)) return;
      executed.add(address(data.codeAddress));
      if (data.opcode.name === 'SLOAD') reads.add(addr + ':' + word(data.stack.at(-1)));
    });

    // The forward archive may omit the opposite fee-growth accumulator.
    // Identify its exact slot using the deployed getters. It affects accounting
    // after the swap step only. Never substitute missing price/tick/LM state.
    const accounting = new Set();
    for (const pool of pools) for (const name of ['feeGrowthGlobal0X128()', 'feeGrowthGlobal1X128()']) {
      reads.clear();
      const result = await view(pool, ethers.utils.id(name).slice(0, 10));
      assert.equal(result.length, 66);
      assert.equal(reads.size, 1);
      const [slot] = reads;
      assert(slot.startsWith(pool + ':'));
      accounting.add(slot);
    }
    function trace() {
      assert(pools.every(pool => executed.has(pool)) && reads.size > 0, 'V3_TRACE_EMPTY');
      const defaults = [...reads].filter(key => !known.has(key));
      for (const key of defaults) assert(accounting.has(key), 'V3_UNPROVEN_STORAGE:' + key);
      const runtimes = {};
      for (const addr of executed) {
        assert(hashes[addr], 'V3_UNPROVEN_CODE:' + addr);
        runtimes[addr] = hashes[addr];
      }
      return { executed_runtime_sha256: runtimes, storage_reads: [...reads],
        zero_initialized_fee_growth: defaults };
    }
    const reset = () => { reads.clear(); executed.clear(); };
    return await run({ raw, rpc, view, trace, reset, hashes });
  } finally {
    await raw.disconnect();
  }
}

async function simulate({ pool, tokens, accounts, calls, block, origin, recipient }, harness) {
  const models = Object.fromEntries(tokens.map(token => [token, harness.ledger]));
  models[helper] = harness.callback;
  return withArchive({ pools: [pool], accounts, block, origin }, models, async ({view, trace, reset, hashes}) => {
    const rows = [];
    for (const { index, zero, specified } of calls) {
      reset();
      const args = [pool, zero, specified];
      if (recipient !== undefined) args.push(recipient);
      const data = harness.abi.encodeFunctionData('execute', args);
      const result = await view(helper, data);
      const [spent, received] = harness.abi.decodeFunctionResult('execute', result);
      rows.push({ index, amount_in: spent.toString(), amount_out: received.toString(),
        proof: { pool, origin, recipient, runtime_sha256: hashes[pool], ...trace(),
          compiler_sha256: harness.compiler, callback_sha256: codeHash(harness.callback),
          synthetic_erc20_sha256: codeHash(harness.ledger), call_data: data, call_result: result } });
    }
    return rows;
  });
}

async function main() {
  const jobs = JSON.parse(fs.readFileSync(0, 'utf8'));
  const addressed = jobs.some(job => job.recipient !== undefined);
  assert(jobs.every(job => (job.recipient !== undefined) === addressed), 'V3_MIXED_RECIPIENT_MODE');
  const harness = compile(addressed), rows = [];
  for (const job of jobs) rows.push(...await simulate(job, harness));
  process.stdout.write(JSON.stringify(rows));
}

module.exports = {withArchive, address, codeHash, word};
if (require.main === module) main().catch(error => {
  console.error(error.message, error.data || '');
  process.exitCode = 1;
});
