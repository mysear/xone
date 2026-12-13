#!/usr/bin/env node
'use strict';

// Use the exact BaseV3Split or BaseSlipstream runtime and archived pools.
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
  const sources = {[filename]: {content}, 'Ledger.sol': {content: tokenSource}};
  if (name === 'BaseSlipstream') {
    sources['BaseV3Split.sol'] = {content: fs.readFileSync(path.join(root, 'dex-router/evm/BaseV3Split.sol'), 'utf8')};
  }
  const result = JSON.parse(solc.compile(JSON.stringify({
    language: 'Solidity', sources,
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
  const single = job.slipstreamOnly === true;
  if (single) assert.deepEqual(pools, [slip]);
  const method = single ? 'executeSlipstream' : 'execute';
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
    const reverts = [];
    const archivedWrites = new Map();
    raw.on('ganache:vm:tx:step', ({data}) => {
      if (single && data.opcode.name === 'REVERT') reverts.push(address(data.address));
      if (data.opcode.name !== 'SSTORE') return;
      const addr = address(data.address);
      if (tokens.includes(addr)) writes.push([addr, word(data.stack.at(-1)), BigInt(data.stack.at(-2))]);
      else if (exportImage && addr !== target) {
        // A slot can be written repeatedly, including a temporary swap lock.
        archivedWrites.set(addr + ':' + word(data.stack.at(-1)), String(BigInt(data.stack.at(-2))));
      }
    });
    const rows = [];
    for (const call of calls) {
      const {exact, zero, legs, bound, budget, deadline} = call;
      const [sell, buy] = zero ? tokens : [...tokens].reverse();
      const dx = legs.reduce((n, leg) => n + BigInt(leg.sold), 0n);
      const dy = legs.reduce((n, leg) => n + BigInt(leg.bought), 0n);
      assert.equal(legs.length, single ? 1 : 2);
      const approved = single ? BigInt(bound.max_input) : dx;
      const minimum = single ? BigInt(bound.min_output) : dy;
      if (single) {
        assert.equal(legs[0].pool, slip);
        assert.equal(bound.exact_out, exact);
        assert(dx <= approved && approved <= BigInt(budget) && minimum > 0n && minimum <= dy);
        assert.deepEqual(bound.allowance, {token: sell, owner: origin, spender: target, amount: String(approved)});
      }
      const args = [exact, zero, ...(single ? [] : [legs[0].pool === slip]), origin, recipient,
        ...legs.map(leg => exact ? leg.bought : leg.sold), exact ? approved : minimum, deadline];
      const data = abi.encodeFunctionData(method, args);
      assert.deepEqual(bound.executor, config);
      assert.deepEqual(bound.transaction, {chain_key: 'evm:8453', from: origin, to: target, data, value: '0'});
      const swap = overrides => view(target, abi.encodeFunctionData(method, Object.assign([...args], overrides)));
      const records = (asset, key) => writes.filter(([a, k]) => a === asset && k === key).map(w => w[2]);
      // eth_call discards even successful writes. Capture attempted transfers
      // and the actual REVERT path, not a claim about persisted chain state.
      const simulated = [];
      const rejectSwap = async (overrides, error) => {
        writes.length = reverts.length = 0;
        await assert.rejects(swap(overrides), {data: selector(error)});
        if (!single) return;
        assert.equal(reverts.at(-1), target);
        if (error === 'Allowance') assert(reverts.includes(sell));
        if (error === 'InputLimit') assert(reverts.filter(a => a === target).length >= 2);
        assert.deepEqual(records(buy, slot(slip, 0)), [reserve - dy]);
        assert.deepEqual(records(buy, slot(recipient, 0)), [dy]);
        // OutputLimit is checked after payment. Insufficient allowance and
        // InputLimit both fail before the payer ledger can be debited.
        const paid = error === 'OutputLimit';
        assert.deepEqual(records(sell, allowance), paid ? [approved - dx] : []);
        assert.deepEqual(records(sell, slot(origin, 0)), paid ? [BigInt(budget) - dx] : []);
        assert.deepEqual(records(sell, slot(slip, 0)), paid ? [reserve + dx] : []);
        assert.equal(writes.length, paid ? 5 : 2);
        simulated.push({error, selector: selector(error), token_writes: writes.length, revert_path: [...reverts]});
      };
      await set(sell, slot(origin, 0), BigInt(budget));
      await set(sell, allowance, dx - 1n);
      await rejectSwap({}, 'Allowance');
      await set(sell, allowance, approved);
      const timestamp = block.timestamp_ms / 1000;
      await assert.rejects(swap({[args.length - 1]: timestamp - 1}), {data: selector('InvalidPlan')});
      const atDeadline = await swap({[args.length - 1]: timestamp});
      await assert.rejects(swap({[single ? 2 : 3]: recipient}), {data: selector('InvalidPlan')});
      await rejectSwap({[args.length - 2]: exact ? dx - 1n : dy + 1n}, exact ? 'InputLimit' : 'OutputLimit');
      await assert.rejects(view(target, abi.encodeFunctionData('uniswapV3SwapCallback', [1, -1, '0x'])),
        {data: selector('InvalidPlan')});
      reset();
      writes.length = reverts.length = 0;
      archivedWrites.clear();
      const result = await view(target, bound.transaction.data);
      // A caught revert would invalidate a last-write trace for the reverted frame.
      if (single && exportImage) assert.equal(reverts.length, 0);
      assert.equal(atDeadline, result, 'inclusive last execution second');
      assert.deepEqual(abi.decodeFunctionResult(method, result).map(String), [String(dx), String(dy)]);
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
      assert.deepEqual(records(sell, allowance), payments.map(n => approved - n));
      assert.deepEqual(records(sell, slot(origin, 0)), payments.map(n => BigInt(budget) - n));
      assert.deepEqual(records(buy, slot(recipient, 0)), receipts);
      assert.equal(writes.length, 5 * legs.length);
      rows.push({binding_hash: bound.binding_hash, spent: String(dx), received: String(dy),
        unspent: String(BigInt(budget) - dx), allowance_before: String(approved), allowance_after: String(approved - dx),
        legs, call_data: data, call_result: result, inclusive_deadline_checked: timestamp, ...trace(),
        ...(single ? {simulated_reverts: simulated} : {}),
        ...(exportImage ? {storage_writes: [...archivedWrites.keys()]} : {}),
        ...(exportImage && single ? {pool_storage_final: Object.fromEntries(archivedWrites)} : {}),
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
  const mode = process.argv[2];
  const job = ['--compile', '--compile-with-runtime', '--compile-slipstream-with-runtime'].includes(mode)
    ? null : JSON.parse(fs.readFileSync(0, 'utf8'));
  const compiled = mode === '--compile-slipstream-with-runtime' || job?.slipstreamOnly === true
    ? compile('BaseSlipstream') : compile();
  const result = job ? await run(job, compiled, mode === '--revm-input')
    : mode === '--compile' ? compiled.config : {config: compiled.config, runtime: compiled.runtime};
  process.stdout.write(JSON.stringify(result) + '\n');
}

module.exports = {compile};
if (require.main === module) main().catch(error => {
  console.error(error.stack.slice(0, 1800), error.data || '');
  process.exitCode = 1;
});
