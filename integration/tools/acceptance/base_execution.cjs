#!/usr/bin/env node
'use strict';

// Use the exact BaseV3Split runtime and the two historical pool runtimes.
// Only the ERC20 ledgers are models. No keys or submitted transactions.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {withArchive, address, codeHash, word} = require('./grid_v3.cjs');
const root = path.resolve(__dirname, '../../..');
const {ethers} = require(path.join(root, 'integration/.runtime/stable-reference/node_modules/ethers'));
const solc = require(path.join(root, 'integration/.runtime/singleton-reference/node_modules/solc'));
const target = '0x0000000000000000000000000000000000002090';
const slip = '0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59';
const reserve = 1n << 160n;
const ledger = `// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;
contract Ledger {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    error Allowance();
    function transfer(address to, uint256 n) external returns (bool) {
        balanceOf[msg.sender] -= n;
        balanceOf[to] += n;
        return true;
    }
    function transferFrom(address from, address to, uint256 n) external returns (bool) {
        if (allowance[from][msg.sender] < n) revert Allowance();
        allowance[from][msg.sender] -= n;
        balanceOf[from] -= n;
        balanceOf[to] += n;
        return true;
    }
}`;

function compile(name = 'BaseV3Split', executorTarget = target, tokenSource = ledger) {
  const filename = name + '.sol';
  const content = fs.readFileSync(path.join(root, 'dex-router/evm', filename), 'utf8');
  const result = JSON.parse(solc.compile(JSON.stringify({
    language: 'Solidity', sources: {[filename]: {content}, 'Ledger.sol': {content: tokenSource}},
    settings: {viaIR: true, evmVersion: 'shanghai', optimizer: {enabled: true, runs: 200},
      outputSelection: {'*': {'*': ['abi', 'evm.deployedBytecode']}}},
  })));
  assert(!result.errors?.some(e => e.severity === 'error'), JSON.stringify(result.errors));
  const executor = result.contracts[filename][name];
  const runtime = '0x' + executor.evm.deployedBytecode.object;
  const token = '0x' + result.contracts['Ledger.sol'].Ledger.evm.deployedBytecode.object;
  return {runtime, token, abi: new ethers.utils.Interface(executor.abi),
    config: {target: executorTarget, code_sha256: codeHash(runtime)}};
}

const slot = (owner, index) => ethers.utils.solidityKeccak256(['uint256', 'uint256'], [owner, index]);
const selector = name => ethers.utils.id(name + '()').slice(0, 10);

async function verifyFeeCalls(calls) {
  if (!calls.some(call => call.oracleCalls)) return;
  const oracle = new ethers.utils.Interface([
    'function getL1Fee(bytes) view returns (uint256)',
    'function getOperatorFee(uint256) view returns (uint256)',
  ]);
  await require('./base_fee_oracle.cjs').withOracle(async read => {
    for (const {bound, unsignedTransaction, oracleCalls} of calls) {
      const {to, value, data} = bound.transaction;
      const unsigned = ethers.utils.serializeTransaction({
        type: 2, chainId: 8453, nonce: 9, gasLimit: 600000, maxFeePerGas: 7,
        maxPriorityFeePerGas: 5, to, value, data, accessList: [],
      });
      assert.equal(unsignedTransaction, unsigned, 'unsigned Base fee input');
      const l1 = oracle.encodeFunctionData('getL1Fee', [unsigned]);
      const operator = oracle.encodeFunctionData('getOperatorFee', [500000]);
      assert.deepEqual(oracleCalls, [
        {data: l1, result: await read(l1)},
        {data: operator, result: await read(operator)},
      ]);
    }
  });
}

async function run(job, compiled, exportImage) {
  const {pools, tokens, origin, recipient, calls, block} = job;
  await verifyFeeCalls(calls);
  const {abi, config, runtime, token} = compiled;
  const models = {[target]: runtime, [tokens[0]]: token, [tokens[1]]: token};
  return withArchive(job, models, async ({raw, rpc, view, reset, trace, hashes}) => {
    const set = (addr, key, n) => rpc('evm_setAccountStorageAt', addr, key, word(n));
    const allowance = slot(target, slot(origin, 1));
    for (const pool of pools) for (const asset of tokens) await set(asset, slot(pool, 0), reserve);
    // eth_call discards all writes. Observe debits at the storage instruction
    // so an executor return value cannot stand in for an ERC20 balance change.
    const writes = [];
    const archivedWrites = new Set();
    raw.on('ganache:vm:tx:step', ({data}) => {
      if (data.opcode.name !== 'SSTORE') return;
      const addr = address(data.address);
      if (tokens.includes(addr)) writes.push([addr, word(data.stack.at(-1)), BigInt(data.stack.at(-2))]);
      else if (exportImage && addr !== target) archivedWrites.add(addr + ':' + word(data.stack.at(-1)));
    });
    const rows = [];
    for (const call of calls) {
      const {exact, zero, legs, bound, budget, deadline} = call;
      const [sell, buy] = zero ? tokens : [...tokens].reverse();
      const dx = legs.reduce((n, leg) => n + BigInt(leg.sold), 0n);
      const dy = legs.reduce((n, leg) => n + BigInt(leg.bought), 0n);
      const args = [exact, zero, legs[0].pool === slip, origin, recipient,
        ...legs.map(leg => exact ? leg.bought : leg.sold), exact ? dx : dy, deadline];
      const data = abi.encodeFunctionData('execute', args);
      assert.deepEqual(bound.executor, config);
      assert.deepEqual(bound.transaction, {chain_key: 'evm:8453', from: origin, to: target, data, value: '0'});
      const swap = overrides => view(target, abi.encodeFunctionData('execute', Object.assign([...args], overrides)));
      await set(sell, slot(origin, 0), BigInt(budget));
      await set(sell, allowance, dx - 1n);
      await assert.rejects(swap({}), {data: selector('Allowance')});
      await set(sell, allowance, dx);
      const timestamp = block.timestamp_ms / 1000;
      await assert.rejects(swap({8: timestamp - 1}), {data: selector('InvalidPlan')});
      const atDeadline = await swap({8: timestamp});
      await assert.rejects(swap({3: recipient}), {data: selector('InvalidPlan')});
      await assert.rejects(swap({7: exact ? dx - 1n : dy + 1n}),
        {data: selector(exact ? 'InputLimit' : 'OutputLimit')});
      await assert.rejects(view(target, abi.encodeFunctionData('uniswapV3SwapCallback', [1, -1, '0x'])),
        {data: selector('InvalidPlan')});
      reset();
      writes.length = 0;
      archivedWrites.clear();
      const result = await view(target, bound.transaction.data);
      assert.equal(atDeadline, result, 'inclusive last execution second');
      assert.deepEqual(abi.decodeFunctionResult('execute', result).map(String), [String(dx), String(dy)]);
      const records = (asset, key) => writes.filter(([a, k]) => a === asset && k === key).map(w => w[2]);
      let spent = 0n, received = 0n;
      const payments = [], receipts = [];
      for (const {pool, sold, bought} of legs) {
        spent += BigInt(sold);
        received += BigInt(bought);
        payments.push(spent);
        receipts.push(received);
        assert.deepEqual(records(sell, slot(pool, 0)), [reserve + BigInt(sold)]);
        assert.deepEqual(records(buy, slot(pool, 0)), [reserve - BigInt(bought)]);
      }
      assert.deepEqual(records(sell, allowance), payments.map(n => dx - n));
      assert.deepEqual(records(sell, slot(origin, 0)), payments.map(n => BigInt(budget) - n));
      assert.deepEqual(records(buy, slot(recipient, 0)), receipts);
      assert.equal(writes.length, 10);
      rows.push({binding_hash: bound.binding_hash, spent: String(dx), received: String(dy),
        unspent: String(BigInt(budget) - dx), allowance_before: String(dx), allowance_after: '0',
        legs, call_data: data, call_result: result, inclusive_deadline_checked: timestamp, ...trace(),
        ...(exportImage ? {storage_writes: [...archivedWrites]} : {}),
        rejected: ['allowance', 'expired', 'caller', exact ? 'max_input' : 'min_output', 'inactive_callback']});
    }
    const result = {executor: config, compiler: solc.version(), ledger_sha256: codeHash(token), rows};
    if (exportImage) {
      result.image = {executor_runtime: runtime, ledger_runtime: token, runtime_sha256: hashes};
    }
    return result;
  });
}

async function main() {
  const compiled = compile();
  const result = process.argv[2] === '--compile' ? compiled.config
    : process.argv[2] === '--compile-with-runtime' ? {config: compiled.config, runtime: compiled.runtime}
    : await run(JSON.parse(fs.readFileSync(0, 'utf8')), compiled, process.argv[2] === '--revm-input');
  process.stdout.write(JSON.stringify(result) + '\n');
}

module.exports = {compile};
if (require.main === module) main().catch(error => {
  console.error(error.stack.slice(0, 1800), error.data || '');
  process.exitCode = 1;
});
