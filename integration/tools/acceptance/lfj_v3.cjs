#!/usr/bin/env node
'use strict';

// Historical price state and pool runtimes, controlled ERC20s, no network.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {gunzipSync} = require('node:zlib');
const {createHash} = require('node:crypto');
const runtime = require('node:module').createRequire(path.resolve(__dirname, '../../.runtime/stable-reference/package.json'));
const ganache = runtime('ganache');
const {ethers} = runtime('ethers');
const {compile} = require('./base_execution.cjs');
const {address, word, codeHash} = require('./grid_v3.cjs');
const {mapping, packed} = require('./grid_lfj.cjs');
const target = '0x0000000000000000000000000000000000002230';
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const witnessHash = 'c6b4cc972c7831a8b38fc4a74e8a46cc73e7646f79a01212490f0b6070e060b8';
const rpcHash = '6f67699f5001eef0f2184e6938c5fb1a76dd40c335f667cac7693837aa6486b3';

function verifyRpc({funding, simulation, latest, latestCall}, amounts) {
    for (const {lfjSimulation: result} of [simulation, latest]) {
        assert.deepEqual([result.spent, result.received, result.intermediateSurplus], amounts);
    }
    const [{to, data, gas, nonce, chainId, value, maxFeePerGas, maxPriorityFeePerGas, accessList}] = latestCall;
    const unsignedTransaction = ethers.utils.serializeTransaction({
        type: 2, chainId: Number(chainId), nonce: Number(nonce), gasLimit: gas, maxFeePerGas,
        maxPriorityFeePerGas, accessList, to, data, value,
    });
    const {gasUnits, baseFeePerGas} = latest.lfjSimulation.gasEstimate;
    const base = BigInt(baseFeePerGas) * BigInt(gasUnits);
    const priority = BigInt(maxPriorityFeePerGas) * BigInt(gasUnits);
    const maximum = BigInt(gas) * BigInt(maxFeePerGas);
    assert.deepEqual(latest.lfjFees, {unsignedTransaction, status: 'ESTIMATED', nonce: String(BigInt(nonce)),
        gasLimit: String(BigInt(gas)), maxFeePerGas: String(BigInt(maxFeePerGas)),
        maxPriorityFeePerGas: String(BigInt(maxPriorityFeePerGas)), baseFee: String(base),
        priorityFee: String(priority), totalFee: String(base + priority), maximumFunding: String(maximum),
        nativeBalanceCoversMaximum: BigInt(latest.callerNativeBalance) >= maximum});
    return {funding_hash: funding.buildHash, simulation_hash: simulation.buildHash,
        latest_hash: latest.buildHash, unsigned_hash: ethers.utils.keccak256(unsignedTransaction)};
}

function archive(block, pair) {
    const witness = fs.readFileSync(process.env.XONE_AVALANCHE_WITNESS);
    const rpc = fs.readFileSync(process.env.XONE_AVALANCHE_RPC);
    assert.equal(sha(witness), witnessHash);
    assert.equal(sha(rpc), rpcHash);
    const {sources, reference} = JSON.parse(witness);
    assert.deepEqual(reference.block, block);
    assert.equal(sources.length, 2);
    assert.notEqual(sources[0].source_id, sources[1].source_id);
    const anchor = {blockHash: block.hash, requireCanonical: true};
    function read(method, param) {
        const results = sources.map(({records}) => {
            const row = records.find(({request: q}) => q.method === method &&
                (method === 'eth_call' ? q.params[0].to === param.to && q.params[0].data === param.data :
                    q.params[0] === param));
            assert.deepEqual(row.request.params[1], anchor);
            return JSON.parse(row.response).result;
        });
        assert.equal(results[0], results[1]);
        return results[0];
    }
    // The pinned parser capture contains the proof results. The VM does
    // not verify the Merkle paths or attest the chain's finality.
    const slots = new Map();
    for (const [key, result] of Object.entries(JSON.parse(gunzipSync(rpc)))) {
        if (!key.startsWith('["eth_getProof"') || result.address !== pair) continue;
        const [, [owner, , at]] = JSON.parse(key);
        if (at.blockHash !== block.hash) continue;
        assert.deepEqual(at, anchor);
        assert.equal(owner, pair);
        for (const {key, value} of result.storageProof) slots.set(key, word(value));
    }
    assert.equal(slots.size, 33);
    return {read, slots};
}

async function run(raw, orders, last, compiled) {
    const {config, runtime, abi, token} = compiled;
    const [uni, pair] = last.pools;
    const {pool_id: lb, lfj: s, token0: btc, token1: usd} = pair;
    const {pool_id: v3, token0: usdt, v3: core} = uni;
    const {read, slots} = archive(last.reference.block, lb);
    const rpc = (method, ...params) => raw.request({method, params});
    const set = (a, k, n) => rpc('evm_setAccountStorageAt', a, word(k), word(n));
    for (const [addr, digest] of [[lb, s.code_sha256], [s.implementation, s.implementation_code_sha256],
        [v3, core.code_sha256]]) {
        const code = read('eth_getCode', addr);
        assert.equal(codeHash(code), digest);
        await rpc('evm_setAccountCode', addr, code);
    }
    const installed = new Set();
    async function put(pool, key, n) {
        if (pool === lb) {
            // Avalanche's storage proofs omit bit 248, unlike Solidity.
            assert.equal(slots.get(word(BigInt(key) & ~(1n << 248n))), word(n));
        }
        installed.add(pool + word(key));
        await set(pool, key, n);
    }
    await put(lb, 3, 1);
    await put(lb, 4, s.parameters);
    await put(lb, 5, packed(s.raw_reserve0, s.raw_reserve1));
    await put(lb, 6, packed(s.protocol_fees0, s.protocol_fees1));
    assert.deepEqual(s.oracle_samples, []);
    for (const b of s.bins) await put(lb, mapping(b.id, 7), packed(b.reserve0, b.reserve1));
    const slot0 = read('eth_call', {to: v3, data: '0x3850c7bd'});
    const values = slot0.slice(2).match(/.{64}/g).map(h => BigInt('0x' + h));
    assert.deepEqual(values, [BigInt(core.sqrt_price_x96), BigInt(core.tick), 0n, 1n, 1n, 0n, 1n]);
    await put(v3, 0, values[0] | values[1] << 160n | 1n << 200n | 1n << 216n | 1n << 240n);
    await put(v3, 4, core.liquidity);
    assert.equal(core.tick_words[0].word_pos, 0);
    await put(v3, mapping(0, 6), core.tick_words[0].bitmap);
    // The archived paths stay inside the current tick range. Historical
    // fee accumulators are missing, but do not drive the swap amounts.
    const modeled = [1, 2].map(word);
    await rpc('evm_setAccountCode', target, runtime);
    for (const asset of [btc, usdt, usd]) await rpc('evm_setAccountCode', asset, token);
    const liquidity = 1n << 160n;
    for (const asset of [usdt, usd]) await set(asset, mapping(v3, 0), liquidity);
    await set(btc, mapping(lb, 0), s.raw_reserve0);
    await set(usd, mapping(lb, 0), s.raw_reserve1);
    // A pre-existing balance must never subsidize or enlarge the second hop.
    const seed = 997n;
    await set(usd, mapping(target, 0), seed);
    assert.equal(BigInt((await rpc('eth_getBlockByNumber', 'latest', false)).timestamp), BigInt(s.timestamp));

    const reads = new Set(), writes = new Map(), executed = new Set();
    raw.on('ganache:vm:tx:step', ({data}) => {
        const account = address(data.address);
        if (account === lb || account === v3) {
            executed.add(address(data.codeAddress));
            if (data.opcode.name === 'SLOAD') reads.add(account + word(data.stack.at(-1)));
        }
        if (data.opcode.name === 'SSTORE') writes.set(account + word(data.stack.at(-1)), BigInt(data.stack.at(-2)));
    });
    const rows = [];
    for (const [index, {request: req, response: q, build, rpc: evidence}] of orders.entries()) {
        const first = index % 2 === 0;
        const exactIn = req.kind === 'EXACT_IN';
        assert.equal(req.kind, index < 2 ? 'EXACT_OUT' : 'EXACT_IN');
        const {caller, recipient, sellToken: sell, buyToken: buy} = req;
        const {amounts, hops} = q.routeSettlements[0];
        const [dx, mid, dy] = (exactIn ? amounts :
            [hops[0].amountIn, hops[1].amountIn, hops[1].amountDelivered]).map(BigInt);
        const gross = exactIn ? mid : BigInt(hops[0].amountDelivered);
        const refund = gross - mid, wanted = BigInt(q.minBuyAmount);
        const budget = BigInt(exactIn ? req.sellAmount : req.maxSellAmount);
        const surplus = exactIn ? 0n : dy - wanted;
        if (exactIn) {
            assert.equal(dx, budget);
            assert(wanted > 0n && wanted < dy);
        } else assert.equal(wanted, BigInt(req.buyAmount));
        const deadline = Math.floor((q.validity.expiresAtMs - 1) / 1000);
        const method = exactIn ? 'executeExactIn' : 'execute';
        const args = exactIn ? [first, caller, recipient, dx, wanted, deadline] :
            [first, caller, recipient, dx, mid, gross, wanted, dy, deadline];
        const encode = edits => abi.encodeFunctionData(method, Object.assign([...args], edits));
        const data = encode({});
        const tx = {chain_key: 'evm:43114', from: caller, to: target, value: '0', data};
        const bound = build.binding;
        assert.deepEqual(build.transaction, tx);
        assert.deepEqual(bound.transaction, tx);
        assert.deepEqual(bound.executor, config);
        assert.equal(build.intermediateSurplusRecipient, caller);
        assert.equal(build.recipient, recipient);
        assert.deepEqual(bound.allowance, {token: sell, owner: caller, spender: target, amount: String(dx)});
        assert.equal(bound.lfj_first, first);
        assert.deepEqual([bound.max_input, bound.mid_input, bound.mid_delivered, bound.intermediate_surplus,
            bound.min_output, bound.expected_output, bound.output_surplus],
            [dx, mid, gross, refund, wanted, dy, surplus].map(String));
        const allowance = mapping(target, mapping(caller, 1));
        const call = payload => rpc('eth_call', {from: caller, to: target, data: payload, gas: '0xb71b00'}, 'latest');
        await set(sell, mapping(caller, 0), budget);
        await set(sell, allowance, dx - 1n);
        await assert.rejects(call(data), /revert/);
        await set(sell, allowance, dx);
        const rejects = {expired: {[args.length - 1]: s.timestamp - 1}, caller: {1: recipient}, recipient: {2: lb},
            input: {3: dx + 1n}, ...(exactIn ? {zero_input: {3: 0}, zero_min: {4: 0}, minimum: {4: dy + 1n}} :
                {mid: {4: mid + 1n}, delivered: {5: gross + 1n}, output: {7: dy + 1n}})};
        for (const changed of Object.values(rejects)) await assert.rejects(call(encode(changed)), /revert/);
        await assert.rejects(call(abi.encodeFunctionData('uniswapV3SwapCallback', [1, -1, '0x'])), /revert/);
        await set(usd, mapping(lb, 0), BigInt(s.raw_reserve1) + 1n);
        await assert.rejects(call(data), /revert/);
        await set(usd, mapping(lb, 0), s.raw_reserve1);
        const boundary = exactIn ? await call(encode({4: dy})) : undefined;
        reads.clear();
        writes.clear();
        executed.clear();
        const result = evidence ? await rpc('eth_call', evidence.call[0], 'latest') : await call(build.transaction.data);
        if (exactIn) assert.equal(result, boundary);
        const observed = abi.decodeFunctionResult(method, result).map(String);
        assert.deepEqual(observed, [dx, dy, refund].map(String));
        for (const addr of [lb, s.implementation, v3]) assert(executed.has(addr));
        for (const key of reads) assert(installed.has(key) || modeled.some(k => v3 + k === key), 'unknown slot ' + key);
        const balance = (token, account, n) => assert.equal(writes.get(token + mapping(account, 0)), n);
        balance(sell, caller, budget - dx);
        assert.equal(writes.get(sell + allowance), 0n);
        balance(buy, recipient, dy);
        balance(usd, target, seed);
        if (refund) balance(usd, caller, refund);
        else assert(!writes.has(usd + mapping(caller, 0)));
        balance(sell, first ? lb : v3, (first ? BigInt(s.raw_reserve0) : liquidity) + dx);
        balance(usd, first ? lb : v3, (first ? BigInt(s.raw_reserve1) : liquidity) - gross);
        balance(usd, first ? v3 : lb, (first ? liquidity : BigInt(s.raw_reserve1)) + mid);
        balance(buy, first ? v3 : lb, (first ? liquidity : BigInt(s.raw_reserve0)) - dy);
        rows.push({kind: req.kind, lfj_first: first, binding_hash: build.bindingHash, spent: String(dx), received: String(dy),
            rpc: evidence ? verifyRpc(evidence, observed) : undefined,
            intermediate_input: String(mid), intermediate_delivered: String(gross), returned_to_payer: String(refund),
            minimum_output: String(wanted), preserved_executor_balance: String(seed),
            output_surplus: String(surplus), pool_reads: [...reads], rejected: [...Object.keys(rejects),
                'short_allowance', 'callback', 'donation']});
    }
    return {engine: 'GANACHE_SHANGHAI_AVALANCHE_LFJ_V3_CONTROLLED_ERC20', block_hash: s.block_hash,
        executor: config, ledger_sha256: codeHash(token), zero_initialized_v3_fee_growth: modeled,
        witness_sha256: witnessHash, proof_archive_sha256: rpcHash, rows};
}

async function main() {
    const compiled = compile('LfjV3Swap', target);
    if (process.argv.length === 3 && process.argv[2] === '--runtime') return console.log(compiled.runtime);
    if (process.argv.length === 3 && process.argv[2] === '--compile') return console.log(JSON.stringify(compiled.config));
    if (process.env.XONE_LFJ_V3_RUNTIME) assert.equal(process.env.XONE_LFJ_V3_RUNTIME, compiled.runtime);
    assert.equal(process.argv.length, 5);
    const [quotes, window, output] = process.argv.slice(2);
    const inputs = [quotes, window].map(file => fs.readFileSync(file));
    // Hash the original JSON with Python to preserve wide integers.
    execFileSync('python3.11', ['-c', [
        'import json, os, sys',
        'from grid_avalanche_paths import verify_window',
        'orders, snapshot = json.load(sys.stdin)',
        'verify_window(orders, snapshot["successors"][-1], require_build=True, require_both=os.getenv("XONE_LFJ_V3_BOTH") == "1")',
    ].join('\n')], {
        cwd: __dirname,
        input: Buffer.concat([Buffer.from('['), inputs[0], Buffer.from(','), inputs[1], Buffer.from(']')]),
    });
    const [orders, report] = inputs.map(data => JSON.parse(data));
    const last = report.successors.at(-1);
    const raw = ganache.provider({logging: {quiet: true}, wallet: {deterministic: true},
        chain: {chainId: 43114, hardfork: 'shanghai', time: new Date(last.reference.block.timestamp_ms)},
        miner: {timestampIncrement: 0}});
    try {
        const result = await run(raw, orders, last, compiled);
        result.quotes_sha256 = sha(inputs[0]);
        result.window_sha256 = sha(inputs[1]);
        fs.writeFileSync(output, JSON.stringify(result, null, 2) + '\n', {flag: 'wx'});
        console.log('Verified ' + result.rows.length + ' original LFJ/V3 swaps including intermediate balances and ' +
            result.rows.reduce((n, row) => n + row.rejected.length, 0) + ' rejected calls.');
    } finally {
        await raw.disconnect();
    }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
