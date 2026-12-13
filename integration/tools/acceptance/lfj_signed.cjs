#!/usr/bin/env node
'use strict';

// The harness has no network provider. Only ephemeral test envelopes enter
// this process, through stdin. Each branch mines into a disposable local fork.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {ethers} = require(path.resolve(__dirname, '../../.runtime/stable-reference/node_modules/ethers'));
const {compile} = require('./base_execution.cjs');
const {withLfjArchive, mapping, packed} = require('./grid_lfj.cjs');
const {prepare, target} = require('./lfj_execution.cjs');
const {word} = require('./grid_v3.cjs');
const decimal = value => String(BigInt(value === '0x' ? 0 : value));

async function replay(orders, archive) {
    const compiled = compile('LfjSingleSwap', target);
    const {pool: {token0: x, token1: y, pool_id: id, lfj: s}, installed, snapshot} = archive;
    const {rpc, set, reserve, reads, writes, executed} = await prepare(archive, compiled);
    const storage = async (address, key) => decimal(await rpc('eth_getStorageAt', address, key, 'latest'));
    const cases = [];
    for (const {latest, signedTransaction} of orders) {
        assert.equal(latest.authority, 'LATEST_BLOCK_RPC');
        assert.equal(latest.lfjSimulation.quoteBlockHash, snapshot.reference.block.hash);
        assert.deepEqual(latest.binding.executor, compiled.config);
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
        assert.deepEqual(latest.binding.transaction, {chain_key: 'evm:43114', from: owner, to: target, value: '0', data});
        const [exact, zero, caller, recipient, input] = compiled.abi.decodeFunctionData('execute', data);
        const [sell, buy] = zero ? [x, y] : [y, x];
        const dx = BigInt(input.toString()), dy = BigInt(latest.binding.expected_output);
        const budget = BigInt(latest.callerBalance.observedBalance);
        assert.equal(exact, latest.binding.exact_out);
        assert.equal(caller.toLowerCase(), owner);
        assert.equal(latest.binding.max_input, String(dx));
        assert.equal(latest.callerApproval.observedAllowance, String(dx));
        assert.equal(latest.callerNativeBalance, '1000000000000000000');
        assert(budget >= dx);
        const payerSlot = mapping(owner, 0), recipientSlot = mapping(recipient, 0);
        const allowanceSlot = mapping(target, mapping(owner, 1)), poolSlot = mapping(id, 0);
        async function balances() {
            const point = {
                nonce: decimal(await rpc('eth_getTransactionCount', owner, 'latest')),
                native: decimal(await rpc('eth_getBalance', owner, 'latest')),
                payerSell: await storage(sell, payerSlot), recipientBuy: await storage(buy, recipientSlot),
                poolSell: await storage(sell, poolSlot), poolBuy: await storage(buy, poolSlot),
                allowance: await storage(sell, allowanceSlot),
            };
            const reserves = zero ? packed(point.poolSell, point.poolBuy) : packed(point.poolBuy, point.poolSell);
            assert.equal(await storage(id, word(5)), String(reserves));
            return point;
        }
        async function fund(success) {
            await set(sell, payerSlot, budget);
            await set(sell, allowanceSlot, success ? dx : dx - 1n);
            await rpc('evm_setAccountNonce', owner, '0x9');
            await rpc('evm_setAccountBalance', owner, ethers.utils.hexValue(BigInt(latest.callerNativeBalance)));
            assert.deepEqual(await balances(), {nonce: '9', native: latest.callerNativeBalance,
                payerSell: String(budget), recipientBuy: '0', poolSell: String(reserve[sell]),
                poolBuy: String(reserve[buy]), allowance: String(success ? dx : dx - 1n)});
        }
        cases.push({owner, recipient: recipient.toLowerCase(), sell, buy, dx, dy, balances, fund,
            hash: tx.hash, signedTransaction});
    }
    assert.equal(new Set(cases.map(c => c.owner)).size, cases.length);
    assert.equal(new Set(cases.map(c => c.recipient)).size, 1);
    assert(!cases.some(c => c.owner === c.recipient));

    const root = await rpc('eth_getBlockByNumber', 'latest', false);
    async function mine(indices, funded) {
        const checkpoint = await rpc('evm_snapshot');
        const pending = new Map();
        for (const i of indices) {
            const c = cases[i];
            const success = funded.includes(i);
            await c.fund(success);
            pending.set(c.hash, {c, success});
        }
        for (const item of pending.values()) item.before = await item.c.balances();
        reads.clear();
        writes.length = 0;
        executed.clear();
        // Mine at the preflight clock. Equal tips do not prescribe ordering.
        await rpc('miner_stop');
        for (const {c} of pending.values()) {
            assert.equal(await rpc('eth_sendRawTransaction', c.signedTransaction), c.hash);
        }
        await rpc('evm_mine', s.timestamp + 2);
        const block = await rpc('eth_getBlockByNumber', 'latest', false);
        assert.equal(BigInt(block.timestamp), BigInt(s.timestamp + 2));
        assert.equal(block.transactions.length, indices.length);
        assert.deepEqual(new Set(block.transactions), new Set(pending.keys()));
        assert(executed.has(id) && executed.has(s.implementation));
        for (const key of reads) assert(installed.has(key), 'unarchived LFJ read');
        const logs = await rpc('eth_getLogs', {fromBlock: block.number, toBlock: block.number});
        let offset = 0;
        const rows = [];
        const pool = {...reserve}, received = {[x]: 0n, [y]: 0n};
        for (const hash of block.transactions) {
            const {c, success, before} = pending.get(hash);
            const receipt = await rpc('eth_getTransactionReceipt', hash);
            const transaction = await rpc('eth_getTransactionByHash', hash);
            for (const key of ['r', 's', 'v', 'yParity', 'raw']) delete transaction[key];
            assert.equal(receipt.blockHash, block.hash);
            assert.equal(receipt.status, success ? '0x1' : '0x0');
            assert.equal(receipt.logs.length > 0, success);
            // Ganache numbers receipt logs within a transaction. Keep those
            // indices and use block-wide logs only after matching every field.
            const receiptLogIndices = receipt.logs.map(log => log.logIndex);
            receipt.logs = receipt.logs.map((log, local) => {
                const global = logs[offset];
                assert.equal(BigInt(log.logIndex), BigInt(local));
                assert.equal(BigInt(global.logIndex), BigInt(offset++));
                assert.deepEqual(log, {...global, logIndex: log.logIndex});
                return global;
            });
            if (success) {
                pool[c.sell] += c.dx;
                pool[c.buy] -= c.dy;
                received[c.buy] += c.dy;
            }
            const after = await c.balances();
            rows.push({transaction, receipt, before, after, receiptLogIndices});
        }
        assert.equal(offset, logs.length);
        // The same recipient and pair see the aggregate movement of all
        // successful trades, even when this particular payer's call reverted.
        for (const {transaction, receipt, before, after} of rows) {
            const {c, success} = pending.get(transaction.hash);
            const fee = BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice);
            assert.deepEqual(after, {...before, nonce: '10', native: String(BigInt(before.native) - fee),
                recipientBuy: String(received[c.buy]), poolSell: String(pool[c.sell]), poolBuy: String(pool[c.buy]),
                ...(success ? {payerSell: String(BigInt(before.payerSell) - c.dx), allowance: '0'} : {})});
        }
        // Ganache instamines an empty block on resume. Revert that block
        // together with the branch so every case starts at the same root.
        await rpc('miner_start');
        assert(await rpc('evm_revert', checkpoint));
        const restored = await rpc('eth_getBlockByNumber', 'latest', false);
        assert.equal(restored.hash, root.hash);
        assert.equal(restored.number, root.number);
        return {block, rows};
    }
    async function single(i, success) {
        const {block, rows: [{transaction, receipt, before, after}]} = await mine([i], success ? [i] : []);
        return {block, transaction, receipt, before, after};
    }
    const isolated = [];
    for (const i of cases.keys()) {
        isolated.push({success: await single(i, true), revert: await single(i, false)});
    }
    // Preserve the active bin for the cross-bin fill on one branch. On
    // the other, exact-output and reverse orders all use the active bin.
    const blocks = [
        await mine([4, 0, 1, 2, 3, 5], [4]),
        await mine([5, 3, 2, 1, 0, 4], [1, 2, 3, 5]),
    ];
    assert.equal(blocks[0].block.number, blocks[1].block.number);
    assert.notEqual(blocks[0].block.hash, blocks[1].block.hash);
    return {isolated, blocks};
}

async function main() {
    assert.equal(process.argv.length, 3);
    const orders = JSON.parse(fs.readFileSync(0, 'utf8'));
    assert(Array.isArray(orders) && orders.length === 6);
    const rows = await withLfjArchive(process.argv[2], archive => replay(orders, archive));
    process.stdout.write(JSON.stringify(rows));
}

main().catch(error => {
    // Provider and decoding exceptions may include raw request parameters.
    const locations = String(error.stack).match(/lfj_signed\.cjs:\d+:\d+/g) || [];
    console.error('Local LFJ replay failed', locations.slice(0, 4).join(' '));
    process.exitCode = 1;
});
