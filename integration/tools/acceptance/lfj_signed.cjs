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
const {mineOrders} = require('./lfj_receipts.cjs');
const {checkWalletVm} = require('./evm_wallet_vm.cjs');
const {tokenAccounts, balanceSlot, allowanceSlot} = require('./lfj_allowance_layout.cjs');
const decimal = value => String(BigInt(value === '0x' ? 0 : value));
const transfer = ethers.utils.id('Transfer(address,address,uint256)');

async function replay(orders, archive, compiled, archived) {
    const {pool: {token0: x, token1: y, pool_id: id, lfj: s}, installed, snapshot} = archive;
    const {rpc, set, reserve, reads, writes, executed} = await prepare(archive, compiled, archived);
    const balanceKey = archived ? balanceSlot : (_, holder) => mapping(holder, 0);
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
        const payerSlot = balanceKey(sell, owner), recipientSlot = balanceKey(buy, recipient);
        const approval = archived ? allowanceSlot(sell, owner, target) : mapping(target, mapping(owner, 1));
        async function balances() {
            const point = {
                nonce: decimal(await rpc('eth_getTransactionCount', owner, 'latest')),
                native: decimal(await rpc('eth_getBalance', owner, 'latest')),
                payerSell: await storage(sell, payerSlot), recipientBuy: await storage(buy, recipientSlot),
                poolSell: await storage(sell, balanceKey(sell, id)), poolBuy: await storage(buy, balanceKey(buy, id)),
                allowance: await storage(sell, approval),
            };
            const reserves = zero ? packed(point.poolSell, point.poolBuy) : packed(point.poolBuy, point.poolSell);
            assert.equal(await storage(id, word(5)), String(reserves));
            return point;
        }
        async function fund(success) {
            await set(sell, payerSlot, budget);
            await set(sell, approval, success ? dx : dx - 1n);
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
            if (archived && indices.length === 1) {
                await checkWalletVm(rpc, orders[i].latest, c.signedTransaction, success ? 'success' : 'allowance');
            }
            pending.set(c.hash, {c, success});
        }
        assert.equal(pending.size, indices.length);
        reads.clear();
        writes.length = 0;
        executed.clear();
        const {block, rows} = await mineOrders(rpc, pending, s.timestamp + 2);
        assert(executed.has(id) && executed.has(s.implementation));
        // Both balanceOf calls precede transferFrom even on the short-allowance branch.
        if (archived) for (const {address} of archived.contracts) assert(executed.has(address));
        for (const key of reads) assert(installed.has(key), 'unarchived LFJ read');
        const pool = {...reserve}, received = {[x]: 0n, [y]: 0n};
        for (const {c, success} of pending.values()) {
            if (success) {
                pool[c.sell] += c.dx;
                pool[c.buy] -= c.dy;
                received[c.buy] += c.dy;
            }
        }
        // The same recipient and pair see the aggregate movement of all
        // successful trades, even when this particular payer's call reverted.
        for (const {transaction, receipt, before, after} of rows) {
            const {c, success} = pending.get(transaction.hash);
            const fee = BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice);
            if (archived) {
                assert(BigInt(receipt.gasUsed) < BigInt(transaction.gas));
                assert.equal(BigInt(receipt.effectiveGasPrice), BigInt(transaction.gasPrice));
                if (success) {
                    const transfers = receipt.logs.filter(log => log.topics[0] === transfer);
                    assert.deepEqual(transfers.map(({address, topics, data}) => [address, topics, data]), [
                        [c.sell, [transfer, word(c.owner), word(id)], word(c.dx)],
                        [c.buy, [transfer, word(id), word(c.recipient)], word(c.dy)],
                    ]);
                }
            }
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
    if (archived) return isolated;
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
    const compiled = compile('LfjSingleSwap', target);
    const rows = await withLfjArchive(process.argv[2], archive => replay(orders, archive, compiled));
    // Use a fresh provider so no synthetic token storage survives into this run.
    const archived = {contracts: tokenAccounts('single'), balanceSlot};
    rows.archived = await withLfjArchive(process.argv[2], archive => replay(orders, archive, compiled, archived));
    process.stdout.write(JSON.stringify(rows));
}

main().catch(error => {
    // Provider and decoding exceptions may include raw request parameters.
    const locations = String(error.stack).match(/lfj_(?:signed|receipts)\.cjs:\d+:\d+/g) || [];
    console.error('Local LFJ replay failed', locations.slice(0, 4).join(' '));
    process.exitCode = 1;
});
