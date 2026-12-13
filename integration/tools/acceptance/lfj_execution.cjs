#!/usr/bin/env node
'use strict';

// Local eth_call only. Observe writes made by the archived LFJ clone and
// modeled ledgers independently of the amounts returned by the executor.
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const {execFileSync} = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const {ethers} = require(path.resolve(__dirname, '../../.runtime/stable-reference/node_modules/ethers'));
const {address, codeHash, word} = require('./grid_v3.cjs');
const {withLfjArchive, mapping, packed} = require('./grid_lfj.cjs');
const {compile} = require('./base_execution.cjs');
const target = '0x0000000000000000000000000000000000002180';
const sha = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
const selector = name => ethers.utils.id(name + '()').slice(0, 10);

function verifyPreparation(build, request, dx) {
    const {caller, sellToken: token} = request;
    assert.equal(build.authority, 'QUOTE_PLAN');
    assert.equal(build.executionAdapterVersion, 'xone-lfj-single/1');
    assert.equal(build.quoteKind, request.kind);
    assert.equal(build.requiresSignature, true);
    assert.deepEqual(build.executorFee, {amount: '0', recipient: null});
    for (const key of ['deploymentVerified', 'signed', 'submitted', 'verified', 'ready',
        'productionReady', 'independentExecutionVerified']) {
        assert.equal(build[key], false);
    }
    assert.deepEqual(build.blockers, ['INDEPENDENT_EXECUTION_REQUIRED', 'DEPLOYMENT_UNVERIFIED',
        'CALLER_BALANCE_REQUIRED', 'CALLER_APPROVAL_REQUIRED', 'NATIVE_FEES_UNVERIFIED']);
    const funding = {token, owner: caller, requiredInput: String(dx), authority: 'QUOTE_PLAN', status: 'UNKNOWN'};
    assert.deepEqual(build.callerBalance, {...funding, observedBalance: null});
    assert.deepEqual(build.callerApproval, {...funding, observedAllowance: null, additionalApprovalNative: null,
        bindingHash: build.bindingHash, spender: target, scope: 'CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT'});
}

function verifyRpc(rpc, build, dx, dy, budget, header) {
    const {funding, simulation, call} = rpc;
    for (const checked of [funding, simulation]) {
        assert.deepEqual(checked.binding, build.binding);
        assert.deepEqual(checked.transaction, build.transaction);
        assert.equal(checked.bindingHash, build.bindingHash);
        assert.equal(checked.authority, 'FIXED_BLOCK_RPC');
        assert.equal(checked.deploymentVerified, true);
        assert.equal(checked.callerNativeBalance, '1000000000000000000');
        assert.deepEqual(checked.callerBalance, {...build.callerBalance, status: 'SUFFICIENT',
            observedBalance: String(budget), authority: 'FIXED_BLOCK_RPC'});
        assert.deepEqual(checked.callerApproval, {...build.callerApproval, status: 'SUFFICIENT',
            observedAllowance: String(dx), authority: 'FIXED_BLOCK_RPC', additionalApprovalNative: '0'});
        for (const field of ['signed', 'submitted', 'verified', 'ready', 'productionReady', 'independentExecutionVerified']) {
            assert.equal(checked[field], false);
        }
        assert.deepEqual(checked.blockers, ['INDEPENDENT_EXECUTION_REQUIRED', 'LIVE_STATE_CHECK_REQUIRED',
            'NATIVE_FEES_UNVERIFIED']);
    }
    assert(!Object.hasOwn(funding, 'lfjSimulation'));
    const {from, to, data} = build.transaction;
    assert.deepEqual(call, [{from, to, data, value: '0x0', gas: '0x4c4b40'},
        {blockHash: header.hash, requireCanonical: true}]);
    // Archive base fee and a controlled RPC estimate, not a measured gas charge.
    const baseFee = 0x1bf08eb00n;
    assert.deepEqual(simulation.lfjSimulation, {
        status: 'SUCCEEDED', reason: null, spent: String(dx), received: String(dy), blockHash: header.hash,
        latest: {number: header.number_or_slot, hash: header.hash, isSnapshot: true},
        gasEstimate: {blockHash: header.hash, gasUnits: 500000, baseFeePerGas: String(baseFee),
            estimatedBaseFee: String(baseFee * 500000n)},
        nativeBalanceCoversBaseFee: true,
    });
    const hashes = {funding_hash: funding.buildHash, simulation_hash: simulation.buildHash};
    if (Object.hasOwn(rpc, 'latest')) {
        const {latest, latestCall} = rpc;
        const head = {number: header.number_or_slot + 1, hash: '0x' + 'dd'.repeat(32), isSnapshot: false};
        const authority = 'LATEST_BLOCK_RPC';
        const type2 = {type: 2, chainId: 43114, nonce: 9, gasLimit: 600000, maxFeePerGas: 10000000000,
            maxPriorityFeePerGas: 100000000, accessList: [], to, data, value: 0};
        const unsignedTransaction = ethers.utils.serializeTransaction(type2);
        assert.deepEqual(latestCall, [{from, to, data, value: '0x0', type: '0x2', chainId: '0xa86a',
            nonce: '0x9', gas: '0x927c0', maxFeePerGas: '0x2540be400', maxPriorityFeePerGas: '0x5f5e100',
            accessList: []}, {blockHash: head.hash, requireCanonical: true}]);
        const tip = BigInt(type2.maxPriorityFeePerGas);
        assert.deepEqual(latest, {...simulation, buildHash: latest.buildHash, authority,
            callerBalance: {...simulation.callerBalance, authority},
            callerApproval: {...simulation.callerApproval, authority},
            blockers: ['INDEPENDENT_EXECUTION_REQUIRED', 'PRE_SUBMISSION_RECHECK_REQUIRED'],
            lfjSimulation: {...simulation.lfjSimulation, scope: 'SINGLE_RPC_PINNED_LATEST',
                quoteBlockHash: header.hash, blockHash: head.hash, latest: head,
                gasEstimate: {...simulation.lfjSimulation.gasEstimate, blockHash: head.hash}},
            lfjFees: {unsignedTransaction, status: 'ESTIMATED', nonce: String(type2.nonce),
                gasLimit: String(type2.gasLimit), maxFeePerGas: String(type2.maxFeePerGas),
                maxPriorityFeePerGas: String(tip), baseFee: String(baseFee * 500000n),
                priorityFee: String(tip * 500000n), totalFee: String((baseFee + tip) * 500000n),
                maximumFunding: String(BigInt(type2.gasLimit) * BigInt(type2.maxFeePerGas)),
                nativeBalanceCoversMaximum: true}});
        hashes.latest_hash = latest.buildHash;
        hashes.unsigned_hash = ethers.utils.keccak256(unsignedTransaction);
    }
    return hashes;
}

async function prepare({transport, pool}, {runtime, token}, archived) {
    const {token0: x, token1: y, pool_id: id, lfj: s} = pool;
    const rpc = (method, ...params) => transport.request({method, params});
    const set = (asset, key, n) => rpc('evm_setAccountStorageAt', asset, key, word(n));
    const reserve = {[x]: BigInt(s.raw_reserve0), [y]: BigInt(s.raw_reserve1)};
    await rpc('evm_setAccountCode', target, runtime);
    if (archived) {
        for (const contract of archived.contracts) {
            await rpc('evm_setAccountCode', contract.address, contract.code);
            for (const [key, value] of contract.storage) await set(contract.address, key, value);
        }
    }
    for (const asset of [x, y]) {
        if (!archived) await rpc('evm_setAccountCode', asset, token);
        await set(asset, archived ? archived.balanceSlot(asset, id) : mapping(id, 0), reserve[asset]);
    }
    const reads = new Set(), writes = [], executed = new Set();
    transport.on('ganache:vm:tx:step', ({data}) => {
        const account = address(data.address);
        if (account === id || archived) executed.add(address(data.codeAddress));
        if (account === id) {
            if (data.opcode.name === 'SLOAD') reads.add(word(data.stack.at(-1)));
        }
        if (data.opcode.name === 'SSTORE') {
            writes.push([account, word(data.stack.at(-1)), BigInt(data.stack.at(-2))]);
        }
    });
    return {rpc, set, reserve, reads, writes, executed};
}

async function run(grid, compiled, archive, requireHttp) {
    const {pool, pair, snapshot, installed, archiveDigest, sourceDigest, reportDigest} = archive;
    const {config, abi, token} = compiled;
    const {token0: x, token1: y, pool_id: id, lfj: s} = pool;
    const {rpc, set, reserve, reads, writes, executed} = await prepare(archive, compiled);
    const bins = new Map(s.bins.map(b => [mapping(b.id, 7), b.id]));
    const rows = [], combinations = new Set(), bindings = new Set();
    for (const {request, response: q, build, rpc: measured} of grid.rows) {
        const {caller, recipient, sellToken: sell, buyToken: buy} = request;
        const zero = sell === x, exact = request.kind === 'EXACT_OUT';
        assert(exact || request.kind === 'EXACT_IN');
        assert.equal(request.chainKey, 'evm:43114');
        assert.deepEqual([sell, buy], zero ? [x, y] : [y, x]);
        assert.equal(q.kind, request.kind);
        assert.deepEqual(q.snapshotRef, snapshot.reference);
        assert.equal(q.routes.length, 1);
        const edges = (exact ? q.routes[0] : q.routes[0].path).edges;
        assert.equal(edges.length, 1);
        assert.equal(edges[0].pool_id, id);
        assert.equal(edges[0].zero_for_one, zero);
        const dx = BigInt(q.consumedIn), dy = BigInt(q.grossBuyAmount);
        const budget = BigInt(exact ? request.maxSellAmount : request.sellAmount);
        const limit = BigInt(q.minBuyAmount);
        const surplus = exact ? dy - BigInt(request.buyAmount) : 0n;
        assert(budget >= dx && dy >= limit && limit > 0n);
        assert.equal(q.refund, '0');
        if (exact) {
            assert.equal(limit.toString(), request.buyAmount);
            assert.equal(q.buyAmount, request.buyAmount);
            assert.equal(q.maxSellAmount, String(dx));
            assert.equal(q.inputBudget, String(budget));
            assert.equal(q.requiredSellAmount, String(dx));
            assert.equal(q.unusedInputBudget, String(budget - dx));
            assert.equal(q.outputSurplus, String(surplus));
            const input = await pair.getSwapIn(limit, zero);
            assert.deepEqual(input.slice(0, 2).map(String), [String(dx), '0']);
        } else {
            assert.equal(q.sellAmount, request.sellAmount);
            assert.equal(dx, budget);
        }
        const output = await pair.getSwapOut(dx, zero);
        assert.deepEqual(output.slice(0, 2).map(String), ['0', String(dy)]);

        const deadline = Math.floor((q.validity.expiresAtMs - 1) / 1000);
        const args = [exact, zero, caller, recipient, dx, limit, deadline];
        const encode = changes => abi.encodeFunctionData('execute', Object.assign([...args], changes));
        const data = encode({});
        const binding = build.binding;
        verifyPreparation(build, request, dx);
        assert.equal(build.quoteId, q.quoteId);
        assert.equal(build.planHash, q.planHash);
        assert.deepEqual(build.snapshotRef, q.snapshotRef);
        assert.deepEqual(build.transaction, {chain_key: 'evm:43114', from: caller, to: target, value: '0', data});
        assert.deepEqual(binding.transaction, build.transaction);
        assert.deepEqual(binding.executor, config);
        assert.deepEqual(binding.allowance, {token: sell, owner: caller, spender: target, amount: String(dx)});
        assert.equal(binding.plan_hash, q.planHash);
        assert.equal(binding.exact_out, exact);
        assert.equal(binding.max_input, String(dx));
        assert.equal(binding.min_output, String(limit));
        assert.equal(binding.expected_output, String(dy));
        assert.equal(binding.output_surplus, String(surplus));
        assert.equal(build.bindingHash, binding.binding_hash);
        assert(!bindings.has(binding.binding_hash));
        bindings.add(binding.binding_hash);
        combinations.add(request.kind + zero);
        const checked = requireHttp || measured !== undefined
            ? verifyRpc(measured, build, dx, dy, budget, snapshot.reference.block) : undefined;

        const allowance = mapping(target, mapping(caller, 1));
        const call = payload => rpc('eth_call', {to: target, from: caller, data: payload, gas: '0xb71b00'}, 'latest');
        const rejected = [];
        const reject = async (name, changes, error) => {
            await assert.rejects(call(encode(changes)), {data: selector(error)});
            rejected.push(name);
        };
        await set(sell, mapping(caller, 0), budget);
        await set(buy, mapping(recipient, 0), 0n);
        await set(sell, allowance, dx - 1n);
        await reject('allowance', {}, 'Allowance');
        await set(sell, allowance, dx);
        await reject('expired', {6: s.timestamp - 1}, 'InvalidPlan');
        await reject('caller', {2: target}, 'InvalidPlan');
        await reject('recipient', {3: id}, 'InvalidPlan');
        if (exact) await reject('input_changed', {4: dx + 1n}, 'InputChanged');
        else await reject('output_limit', {5: dy + 1n}, 'OutputLimit');
        for (const asset of [sell, buy]) {
            await set(asset, mapping(id, 0), reserve[asset] + 1n);
            await reject(asset === sell ? 'donated_input' : 'donated_output', {}, 'SettlementMismatch');
            await set(asset, mapping(id, 0), reserve[asset]);
        }
        const atDeadline = await call(encode({6: s.timestamp}));
        const trace = async tx => {
            reads.clear();
            writes.length = 0;
            executed.clear();
            const result = await rpc('eth_call', tx, 'latest');
            assert.equal(result, atDeadline);
            assert(executed.has(id) && executed.has(s.implementation));
            for (const key of reads) assert(installed.has(key), 'missing LFJ state ' + key);
            return result;
        };
        // Replay exactly the transaction seen at the HTTP simulation boundary.
        const result = await trace(checked ? measured.call[0] : {to: target, from: caller, data, gas: '0xb71b00'});
        assert.deepEqual(abi.decodeFunctionResult('execute', result).map(String), [String(dx), String(dy)]);
        if (measured?.latest) {
            // The controlled next head retains the same pool image. Replay its
            // complete type-2 call, including the lower gas cap, on that image.
            const fixedWrites = writes.slice();
            const tx = measured.latestCall[0];
            await rpc('evm_setAccountNonce', caller, tx.nonce);
            await rpc('evm_setAccountBalance', caller, ethers.utils.hexValue(BigInt(measured.latest.callerNativeBalance)));
            assert.equal(await trace(tx), result);
            assert.deepEqual(writes, fixedWrites, 'LFJ latest settlement changed');
            checked.latest_writes_matched = true;
        }
        const record = (asset, slot, amount) => {
            assert.deepEqual(writes.filter(([a, k]) => a === asset && k === slot).map(w => w[2]), [amount]);
        };
        record(sell, mapping(caller, 0), budget - dx);
        record(sell, allowance, 0n);
        record(sell, mapping(id, 0), reserve[sell] + dx);
        record(buy, mapping(id, 0), reserve[buy] - dy);
        record(buy, mapping(recipient, 0), dy);
        assert.equal(writes.filter(([a]) => a !== id).length, 5);
        const paid = reserve[sell] + dx, delivered = reserve[buy] - dy;
        record(id, word(5), zero ? packed(paid, delivered) : packed(delivered, paid));
        const changedBins = writes.filter(([a, k]) => a === id && bins.has(k)).map(([, k]) => bins.get(k));
        assert(changedBins.length && new Set(changedBins).size === changedBins.length);
        rows.push({kind: request.kind, swap_for_y: zero, quote_id: q.quoteId, plan_hash: q.planHash,
            execution_binding_hash: q.executionBindingHash, binding_hash: binding.binding_hash,
            input_budget: String(budget), refund: q.refund,
            rpc: checked,
            spent: String(dx), received: String(dy), output_surplus: String(surplus),
            unspent: String(budget - dx), allowance_before: String(dx), allowance_after: '0',
            bins: changedBins, slots_read: reads.size, call_data: data, call_result: result, rejected});
    }
    assert.equal(rows.length, 6);
    assert.equal(combinations.size, 4);
    assert(rows.some(r => r.bins.length > 1), 'missing cross-bin execution');
    assert(rows.some(r => BigInt(r.output_surplus) > 0n), 'missing output surplus');
    return {engine: 'GANACHE_SHANGHAI_LFJ_V21_CONTROLLED_ERC20', archive_sha256: archiveDigest,
        report_sha256: reportDigest, prestate_sha256: sourceDigest, block_hash: s.block_hash,
        implementation_sha256: s.implementation_code_sha256, clone_sha256: s.code_sha256,
        executor: config, ledger_sha256: codeHash(token), rows};
}

async function main() {
    const compiled = compile('LfjSingleSwap', target);
    if (process.argv[2] === '--compile') return console.log(JSON.stringify(compiled.config));
    if (process.argv[2] === '--compile-with-runtime') {
        return console.log(JSON.stringify({config: compiled.config, runtime: compiled.runtime}));
    }
    const [file, directory, output, ...flags] = process.argv.slice(2);
    const fixed = flags.includes('--fixed-inputs');
    const latest = flags.includes('--require-latest');
    const http = flags.includes('--require-http');
    assert(file && directory && output && flags.every(flag =>
        ['--require-http', '--require-latest', '--fixed-inputs'].includes(flag)) &&
        new Set(flags).size === flags.length && !(latest && http), 'invalid LFJ replay arguments');
    const raw = fs.readFileSync(file);
    // Preserve integers wider than JS Number when rebuilding canonical hashes.
    const args = [path.join(__dirname, 'lfj_commitment.py'), directory];
    if (fixed) args.push('--fixed-inputs');
    const provenance = JSON.parse(execFileSync('python3.11', args, {input: raw, encoding: 'utf8'}));
    assert.equal(provenance.mode, fixed ? 'fixed-inputs' : 'original-report');
    assert.equal(provenance.grid_sha256, sha(raw), 'LFJ grid changed');
    assert.match(provenance.report_sha256, /^[0-9a-f]{64}$/);
    assert.match(provenance.fixed_inputs_sha256, /^[0-9a-f]{64}$/);
    assert.match(provenance.snapshot_sha256, /^[0-9a-f]{64}$/);
    assert.equal(typeof provenance.original_report, 'boolean');
    if (!fixed) assert.equal(provenance.original_report, true);
    const grid = JSON.parse(raw);
    if (latest) assert(grid.rows.every(row => row.rpc?.latest), 'missing LFJ latest preflight');
    const result = await withLfjArchive(directory, archive => run(grid, compiled, archive, http || latest),
        provenance.report_sha256);
    result.grid_sha256 = provenance.grid_sha256;
    result.provenance = provenance;
    fs.writeFileSync(output, JSON.stringify(result, null, 2) + '\n', {flag: 'wx'});
    console.log('Verified ' + result.rows.length + ' LFJ swaps and ' +
        result.rows.reduce((n, row) => n + row.rejected.length, 0) + ' rejected calls.');
}

module.exports = {prepare, target};

if (require.main === module) main().catch(error => {
    console.error(error.stack.slice(0, 1800), error.data || '');
    process.exitCode = 1;
});
