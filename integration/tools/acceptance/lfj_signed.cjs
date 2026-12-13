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
    const rows = [];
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
        async function branch(success) {
            const checkpoint = await rpc('evm_snapshot');
            await set(sell, payerSlot, budget);
            await set(sell, allowanceSlot, success ? dx : dx - 1n);
            await rpc('evm_setAccountNonce', owner, '0x9');
            await rpc('evm_setAccountBalance', owner, ethers.utils.hexValue(BigInt(latest.callerNativeBalance)));
            const before = await balances();
            assert.deepEqual(before, {nonce: '9', native: latest.callerNativeBalance,
                payerSell: String(budget), recipientBuy: '0', poolSell: String(reserve[sell]),
                poolBuy: String(reserve[buy]), allowance: String(success ? dx : dx - 1n)});
            reads.clear();
            writes.length = 0;
            executed.clear();
            // Mine at the preflight clock. Ganache determines its own base fee,
            // gas use, transaction index and block hash, independent of the stub.
            await rpc('miner_stop');
            const hash = await rpc('eth_sendRawTransaction', signedTransaction);
            assert.equal(hash, tx.hash);
            await rpc('evm_mine', s.timestamp + 2);
            const receipt = await rpc('eth_getTransactionReceipt', hash);
            const block = await rpc('eth_getBlockByHash', receipt.blockHash, false);
            const transaction = await rpc('eth_getTransactionByHash', hash);
            for (const key of ['r', 's', 'v', 'yParity', 'raw']) delete transaction[key];
            assert.deepEqual(block.transactions, [hash]);
            assert.equal(BigInt(block.timestamp), BigInt(s.timestamp + 2));
            assert.equal(receipt.status, success ? '0x1' : '0x0');
            assert.equal(receipt.logs.length > 0, success);
            assert(executed.has(id) && executed.has(s.implementation));
            for (const key of reads) assert(installed.has(key), 'unarchived LFJ read');
            const after = await balances();
            const fee = BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice);
            assert.deepEqual(after, {...before, nonce: '10', native: String(BigInt(before.native) - fee),
                ...(success ? {payerSell: String(budget - dx), recipientBuy: String(dy),
                    poolSell: String(reserve[sell] + dx), poolBuy: String(reserve[buy] - dy),
                    allowance: '0'} : {})});
            assert(await rpc('evm_revert', checkpoint));
            await rpc('miner_start');
            return {block, transaction, receipt, before, after};
        }
        rows.push({success: await branch(true), revert: await branch(false)});
    }
    return rows;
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
