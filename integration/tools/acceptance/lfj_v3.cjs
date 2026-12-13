#!/usr/bin/env node
'use strict';

// Historical pools, controlled balances, model and archived ERC20s, no network.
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
const {mineOrders} = require('./lfj_receipts.cjs');
const {checkWalletVm} = require('./evm_wallet_vm.cjs');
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

// Ganache otherwise uses a temporary directory even for an in-process chain.
// Provide the binary LevelDOWN operations used by this fresh, unforked VM.
function memoryStore() {
    const {AbstractLevelDOWN, AbstractIterator} = runtime('ganache/node_modules/abstract-leveldown');
    const entries = new Map();
    const id = key => Buffer.from(key).toString('hex');
    class Store extends AbstractLevelDOWN {
        _get(key, options, done) {
            const value = entries.get(id(key));
            if (!value) return super._get(key, options, done);
            this._nextTick(done, null, Buffer.from(value));
        }
        _put(key, value, options, done) {
            entries.set(id(key), Buffer.from(value));
            this._nextTick(done);
        }
        _del(key, options, done) {
            entries.delete(id(key));
            this._nextTick(done);
        }
        _batch(ops, options, done) {
            for (const {type, key, value} of ops) {
                if (type === 'put') entries.set(id(key), Buffer.from(value));
                else if (type === 'del') entries.delete(id(key));
                else throw new Error('Unsupported batch operation');
            }
            this._nextTick(done);
        }
        _iterator(opts) {
            const rows = [...entries].filter(([key]) =>
                (opts.gte === undefined || key >= id(opts.gte)) && (opts.gt === undefined || key > id(opts.gt)) &&
                (opts.lte === undefined || key <= id(opts.lte)) && (opts.lt === undefined || key < id(opts.lt)));
            rows.sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0);
            if (opts.reverse) rows.reverse();
            const iterator = new AbstractIterator(this);
            let index = 0;
            iterator._next = done => {
                if (index === rows.length || index === opts.limit) return this._nextTick(done);
                const [key, value] = rows[index++];
                this._nextTick(done, null, opts.keys ? Buffer.from(key, 'hex') : undefined,
                    opts.values ? Buffer.from(value) : undefined);
            };
            return iterator;
        }
    }
    return new Store();
}

// Only the disposable in-process provider receives the temporary envelopes.
// Never include the signature in the output or in error diagnostics.
async function replaySigned(orders, compiled, last, vm) {
    const {rpc, set, checkTrace, resetTrace, seed, liquidity, archived, balanceKey, allowanceKey} = vm;
    const [{pool_id: v3, token0: usdt}, {pool_id: lb, token0: btc, token1: usd, lfj: s}] = last.pools;
    const decimal = value => String(BigInt(value === '0x' ? 0 : value));
    const storage = async (token, slot) => decimal(await rpc('eth_getStorageAt', token, slot, 'latest'));
    const balance = (token, account) => storage(token, balanceKey(token, account));
    const root = await rpc('eth_getBlockByNumber', 'latest', false);
    const cases = [], owners = new Set();
    assert.equal(orders.length, 5);
    for (const [i, {latest, signedTransaction}] of orders.entries()) {
        const first = i % 2 === 0, exactIn = i >= 2;
        const {binding, callerNativeBalance, callerBalance, callerApproval} = latest;
        assert.equal(latest.authority, 'LATEST_BLOCK_RPC');
        assert.equal(latest.lfjSimulation.quoteBlockHash, last.reference.block.hash);
        assert.equal(latest.quoteKind, exactIn ? 'EXACT_IN' : 'EXACT_OUT');
        assert.equal(binding.lfj_first, first);
        assert.deepEqual(binding.executor, compiled.config);
        const tx = ethers.utils.parseTransaction(signedTransaction);
        const {type, chainId, nonce, to, value, data, gasLimit, maxFeePerGas, maxPriorityFeePerGas, accessList} = tx;
        assert.equal(type, 2);
        assert.equal(chainId, 43114);
        assert.equal(nonce, 9);
        assert.equal(to.toLowerCase(), target);
        assert(value.isZero());
        assert.deepEqual(accessList, []);
        assert.equal(ethers.utils.serializeTransaction({type, chainId, nonce, to, value, data,
            gasLimit, maxFeePerGas, maxPriorityFeePerGas, accessList}), latest.lfjFees.unsignedTransaction);
        const owner = tx.from.toLowerCase();
        assert(!owners.has(owner));
        owners.add(owner);
        assert.deepEqual(binding.transaction, {chain_key: 'evm:43114', from: owner, to: target, value: '0', data});
        const [direction, caller, dest, input] = compiled.abi.decodeFunctionData(exactIn ? 'executeExactIn' : 'execute', data);
        const recipient = dest.toLowerCase(), dx = BigInt(input.toString());
        assert.equal(direction, first);
        assert.equal(caller.toLowerCase(), owner);
        assert.equal(recipient, latest.recipient);
        assert.equal(binding.max_input, String(dx));
        assert.equal(callerApproval.observedAllowance, String(dx));
        assert.equal(callerNativeBalance, '1000000000000000000');
        const [sell, buy, a, b] = first ? [btc, usdt, lb, v3] : [usdt, btc, v3, lb];
        const allowanceSlot = allowanceKey(sell, owner, target);
        async function balances() {
            const point = {
                nonce: decimal(await rpc('eth_getTransactionCount', owner, 'latest')),
                native: decimal(await rpc('eth_getBalance', owner, 'latest')),
                payerSell: await balance(sell, owner), recipientBuy: await balance(buy, recipient),
                allowance: await storage(sell, allowanceSlot), payerMid: await balance(usd, owner),
                executorMid: await balance(usd, target), firstSell: await balance(sell, a),
                firstMid: await balance(usd, a), secondMid: await balance(usd, b), secondBuy: await balance(buy, b),
            };
            const reserves = first ? packed(point.firstSell, point.firstMid) : packed(point.secondBuy, point.secondMid);
            assert.equal(await storage(lb, word(5)), String(reserves));
            return point;
        }
        async function fund(success) {
            const allowance = success ? dx : dx - 1n;
            await set(sell, balanceKey(sell, owner), callerBalance.observedBalance);
            await set(sell, allowanceSlot, allowance);
            await rpc('evm_setAccountNonce', owner, '0x9');
            await rpc('evm_setAccountBalance', owner, ethers.utils.hexValue(BigInt(callerNativeBalance)));
            const before = await balances();
            assert.deepEqual(before, {
                nonce: '9', native: callerNativeBalance, payerSell: callerBalance.observedBalance,
                recipientBuy: '0', allowance: String(allowance), payerMid: '0', executorMid: String(seed),
                firstSell: String(first ? s.raw_reserve0 : liquidity), firstMid: String(first ? s.raw_reserve1 : liquidity),
                secondMid: String(first ? liquidity : s.raw_reserve1), secondBuy: String(first ? liquidity : s.raw_reserve0),
            });
        }
        cases.push({first, exactIn, recipient, binding, dx, buy, balances, fund, hash: tx.hash, signedTransaction});
    }
    assert.equal(new Set(cases.map(c => c.recipient)).size, 1);
    assert(!owners.has(cases[0].recipient));

    // Decode actual hop amounts. A prior fill changes the V3 price, so
    // an ExactIn can differ from its isolated quote on the shared branch.
    function fill(c, receipt, isolated) {
        const {first, exactIn, binding, dx} = c;
        // Decode the pool events separately, retaining all native token logs in the receipt.
        const logs = archived ? receipt.logs.filter(log => log.address === lb || log.address === v3) : receipt.logs;
        const uni = first ? logs.at(-1) : logs[0];
        assert.equal(uni.address, v3);
        const [delta0, delta1] = ethers.utils.defaultAbiCoder.decode(['int256', 'int256'], uni.data)
            .map(n => BigInt(n.toString()));
        let paid = 0n, sent = 0n;
        const mask = (1n << 128n) - 1n;
        for (const log of first ? logs.slice(0, -1) : logs.slice(1)) {
            assert.equal(log.address, lb);
            const words = log.data.slice(2).match(/.{64}/g).map(h => BigInt('0x' + h));
            assert.equal(words.length, 6);
            const input = words[1] + words[5]; // net bin input plus protocol share
            paid += first ? input & mask : input >> 128n;
            sent += first ? words[2] >> 128n : words[2] & mask;
        }
        const [spent, gross, mid, dy] = first ? [paid, sent, delta1, -delta0] : [delta0, -delta1, paid, sent];
        assert.equal(spent, dx);
        assert(mid > 0n && gross >= mid && dy >= BigInt(binding.min_output));
        if (exactIn) assert.equal(gross, mid);
        if (archived) {
            const transfer = ethers.utils.id('Transfer(address,address,uint256)');
            const flows = receipt.logs.filter(log => log.topics[0] === transfer)
                .map(log => [log.address, ...log.topics.slice(1), log.data]);
            const [a, b] = first ? [lb, v3] : [v3, lb];
            const owner = binding.transaction.from;
            // V3 pays out before collecting the callback input. LFJ is prepaid.
            const incoming = [first ? btc : usdt, word(owner), word(a), word(dx)];
            const delivered = [usd, word(a), word(target), word(gross)];
            const onward = [usd, word(target), word(b), word(mid)];
            const outgoing = [c.buy, word(b), word(c.recipient), word(dy)];
            const expected = first ? [incoming, delivered, outgoing, onward] : [delivered, incoming, onward, outgoing];
            if (gross > mid) expected.push([usd, word(target), word(owner), word(gross - mid)]);
            assert.deepEqual(flows, expected);
        }
        if (!exactIn || isolated) {
            assert.equal(gross, BigInt(binding.mid_delivered));
            assert.equal(mid, BigInt(binding.mid_input));
            assert.equal(dy, BigInt(binding.expected_output));
        }
        return {gross, mid, dy};
    }

    function initialState() {
        return {received: {[btc]: 0n, [usdt]: 0n}, lbBtc: BigInt(s.raw_reserve0),
            lbUsd: BigInt(s.raw_reserve1), uniUsdt: liquidity, uniUsd: liquidity};
    }
    function shared(c, state) {
        const {lbBtc, lbUsd, uniUsdt, uniUsd, received} = state;
        return {recipientBuy: String(received[c.buy]), executorMid: String(seed),
            firstSell: String(c.first ? lbBtc : uniUsdt), firstMid: String(c.first ? lbUsd : uniUsd),
            secondMid: String(c.first ? uniUsd : lbUsd), secondBuy: String(c.first ? uniUsdt : lbBtc)};
    }
    async function mineBlock(indices, short, timestamp, state) {
        const pending = new Map();
        for (const i of indices) {
            const c = cases[i], success = i !== short;
            pending.set(c.hash, {c, success});
        }
        assert.equal(pending.size, indices.length);
        resetTrace();
        const {block, rows} = await mineOrders(rpc, pending, timestamp);
        for (const {transaction, before} of rows) {
            const {c} = pending.get(transaction.hash);
            assert.deepEqual(before, {...before, ...shared(c, state)});
        }
        for (const {transaction, receipt} of rows) {
            const item = pending.get(transaction.hash);
            if (!item.success) continue;
            const {c} = item;
            const {gross, mid, dy} = fill(c, receipt, rows.length === 1);
            item.refund = gross - mid;
            state.received[c.buy] += dy;
            state.lbBtc += c.first ? c.dx : -dy;
            state.lbUsd += c.first ? -gross : mid;
            state.uniUsdt += c.first ? -dy : c.dx;
            state.uniUsd += c.first ? mid : -gross;
        }
        if (rows.length > 1 || indices[0] !== short) checkTrace();
        for (const {transaction, receipt, before, after} of rows) {
            const {c, success, refund} = pending.get(transaction.hash);
            const fee = BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice);
            assert.deepEqual(after, {...before, nonce: '10', native: String(BigInt(before.native) - fee),
                ...shared(c, state),
                ...(success ? {payerSell: String(BigInt(before.payerSell) - c.dx),
                    allowance: '0', payerMid: String(refund)} : {})});
        }
        return {block, rows};
    }
    async function mine(indices, short) {
        const checkpoint = await rpc('evm_snapshot');
        for (const i of indices) {
            const success = i !== short;
            await cases[i].fund(success);
            if (archived && indices.length === 1) {
                await checkWalletVm(rpc, orders[i].latest, cases[i].signedTransaction, success ? 'success' : 'allowance');
            }
        }
        const result = await mineBlock(indices, short, s.timestamp + 2, initialState());
        await rpc('miner_start');
        assert(await rpc('evm_revert', checkpoint));
        assert.equal((await rpc('eth_getBlockByNumber', 'latest', false)).hash, root.hash);
        return result;
    }
    async function single(i, success) {
        const {block, rows: [{transaction, receipt, before, after}]} = await mine([i], success ? null : i);
        return {block, transaction, receipt, before, after};
    }
    const isolated = [];
    for (const i of cases.keys()) {
        isolated.push({success: await single(i, true), revert: await single(i, false)});
    }
    if (archived) return isolated;
    const blocks = [
        await mine([0, 2, 3, 4, 1], 1),
        await mine([1, 3, 2, 4, 0], 0),
    ];
    assert.equal(blocks[0].block.number, blocks[1].block.number);
    assert.notEqual(blocks[0].block.hash, blocks[1].block.hash);
    assert.notDeepEqual(blocks[0].block.transactions, blocks[1].block.transactions);
    // All funding writes precede the common parent. No resets, synthetic
    // deposits or miner restarts may intervene between the two heights.
    const short = 3;
    for (const [i, c] of cases.entries()) await c.fund(i !== short);
    const parent = await rpc('eth_getBlockByNumber', 'latest', false);
    async function branch(first, second) {
        const checkpoint = await rpc('evm_snapshot');
        const state = initialState();
        const a = await mineBlock(first, short, s.timestamp + 1, state);
        const b = await mineBlock(second, short, s.timestamp + 2, state);
        assert.equal(a.block.parentHash, parent.hash);
        assert.equal(b.block.parentHash, a.block.hash);
        assert.equal(BigInt(a.block.number), BigInt(parent.number) + 1n);
        assert.equal(BigInt(b.block.number), BigInt(a.block.number) + 1n);
        assert.equal(a.block.transactions[0], cases[first[0]].hash);
        await rpc('miner_start');
        assert(await rpc('evm_revert', checkpoint));
        assert.equal((await rpc('eth_getBlockByNumber', 'latest', false)).hash, parent.hash);
        return [a, b];
    }
    const chains = [await branch([0, 1], [4, 2, 3]), await branch([1, 0], [4, 3, 2])];
    for (const i of [0, 1]) assert.notEqual(chains[0][i].block.hash, chains[1][i].block.hash);
    return {isolated, blocks, chains};
}

async function run(raw, orders, last, compiled, signed, archived) {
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
    const layout = archived ? require('./lfj_allowance_layout.cjs') : null;
    const balanceKey = layout ? layout.balanceSlot : (_, owner) => mapping(owner, 0);
    const allowanceKey = layout ? layout.allowanceSlot : (_, owner, spender) => mapping(spender, mapping(owner, 1));
    const accounts = layout ? layout.tokenAccounts('mixed') : [];
    if (archived) {
        for (const {address, code, storage} of accounts) {
            await rpc('evm_setAccountCode', address, code);
            for (const [key, value] of storage) await set(address, key, value);
        }
    } else {
        for (const asset of [btc, usdt, usd]) await rpc('evm_setAccountCode', asset, token);
    }
    const liquidity = 1n << 160n;
    for (const asset of [usdt, usd]) await set(asset, balanceKey(asset, v3), liquidity);
    await set(btc, balanceKey(btc, lb), s.raw_reserve0);
    await set(usd, balanceKey(usd, lb), s.raw_reserve1);
    // A pre-existing balance must never subsidize or enlarge the second hop.
    const seed = 997n;
    await set(usd, balanceKey(usd, target), seed);
    assert.equal(BigInt((await rpc('eth_getBlockByNumber', 'latest', false)).timestamp), BigInt(s.timestamp));

    const reads = new Set(), writes = new Map(), executed = new Set();
    raw.on('ganache:vm:tx:step', ({data}) => {
        const account = address(data.address);
        if (account === lb || account === v3 || (archived && (account === btc || account === usd || account === usdt))) {
            executed.add(address(data.codeAddress));
        }
        if (account === lb || account === v3) {
            if (data.opcode.name === 'SLOAD') reads.add(account + word(data.stack.at(-1)));
        }
        if (data.opcode.name === 'SSTORE') writes.set(account + word(data.stack.at(-1)), BigInt(data.stack.at(-2)));
    });
    function resetTrace() {
        reads.clear();
        writes.clear();
        executed.clear();
    }
    function checkTrace() {
        for (const addr of [lb, s.implementation, v3]) assert(executed.has(addr));
        for (const {address} of accounts) assert(executed.has(address));
        for (const key of reads) assert(installed.has(key) || modeled.some(k => v3 + k === key), 'unknown slot ' + key);
    }
    if (signed) return replaySigned(orders, compiled, last,
        {rpc, set, checkTrace, resetTrace, seed, liquidity, archived, balanceKey, allowanceKey});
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
        resetTrace();
        const result = evidence ? await rpc('eth_call', evidence.call[0], 'latest') : await call(build.transaction.data);
        if (exactIn) assert.equal(result, boundary);
        const observed = abi.decodeFunctionResult(method, result).map(String);
        assert.deepEqual(observed, [dx, dy, refund].map(String));
        checkTrace();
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
    const [quotes, window, output] = process.argv.slice(2);
    const signed = quotes === '--signed';
    assert.equal(process.argv.length, signed ? 4 : 5);
    const windowBytes = fs.readFileSync(window);
    const quoteBytes = signed ? null : fs.readFileSync(quotes);
    // Hash the original JSON with Python to preserve wide integers.
    // Keep signed orders out of subprocesses, including Python diagnostics.
    execFileSync('python3.11', ['-c', (signed ? [
        'import json, sys',
        'from grid_avalanche_paths import canonical, require, REFERENCE, BLOCK_POOLS',
        'last = json.load(sys.stdin)["successors"][-1]',
        'ref = last["reference"]',
        'require(canonical(ref) == REFERENCE and canonical([ref["block"], last["pools"]]) == BLOCK_POOLS, "unexpected snapshot")',
    ] : [
        'import json, os, sys',
        'from grid_avalanche_paths import verify_window',
        'orders, snapshot = json.load(sys.stdin)',
        'verify_window(orders, snapshot["successors"][-1], require_build=True, require_both=os.getenv("XONE_LFJ_V3_BOTH") == "1")',
    ]).join('\n')], {
        cwd: __dirname,
        input: signed ? windowBytes : Buffer.concat([Buffer.from('['), quoteBytes, Buffer.from(','), windowBytes, Buffer.from(']')]),
    });
    const orders = JSON.parse(signed ? fs.readFileSync(0) : quoteBytes);
    const last = JSON.parse(windowBytes).successors.at(-1);
    async function execute(archived) {
        const raw = ganache.provider({logging: {quiet: true}, wallet: {deterministic: true},
            ...(signed ? {database: {db: memoryStore()}} : {}),
            chain: {chainId: 43114, hardfork: 'shanghai', time: new Date(last.reference.block.timestamp_ms)},
            miner: {timestampIncrement: 0}});
        try {
            return await run(raw, orders, last, compiled, signed, archived);
        } finally {
            await raw.disconnect();
        }
    }
    const result = await execute(false);
    if (signed) {
        result.archived = await execute(true);
        return process.stdout.write(JSON.stringify(result));
    }
    result.quotes_sha256 = sha(quoteBytes);
    result.window_sha256 = sha(windowBytes);
    fs.writeFileSync(output, JSON.stringify(result, null, 2) + '\n', {flag: 'wx'});
    console.log('Verified ' + result.rows.length + ' original LFJ/V3 swaps including intermediate balances and ' +
        result.rows.reduce((n, row) => n + row.rejected.length, 0) + ' rejected calls.');
}

main().catch(error => {
    if (process.argv[2] === '--signed') {
        const at = error.stack?.match(/lfj_(?:v3|receipts)\.cjs:\d+:\d+/);
        console.error('LFJ/V3 signed replay failed', at?.[0] || '');
    } else console.error(error);
    process.exitCode = 1;
});
