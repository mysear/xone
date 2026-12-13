'use strict';

const assert = require('node:assert/strict');

// Both LFJ replays use ephemeral signed envelopes on a disposable Ganache
// branch. Equal tips do not prescribe ordering. Read the actual block order
// and project each account's balances at the boundaries of the entire block.
async function mineOrders(rpc, pending, timestamp) {
    for (const item of pending.values()) item.before = await item.c.balances();
    await rpc('miner_stop');
    for (const {c} of pending.values()) {
        assert.equal(await rpc('eth_sendRawTransaction', c.signedTransaction), c.hash);
    }
    await rpc('evm_mine', timestamp);
    const block = await rpc('eth_getBlockByNumber', 'latest', false);
    assert.equal(BigInt(block.timestamp), BigInt(timestamp));
    assert.equal(block.transactions.length, pending.size);
    assert.deepEqual(new Set(block.transactions), new Set(pending.keys()));
    const logs = await rpc('eth_getLogs', {fromBlock: block.number, toBlock: block.number});
    let offset = 0;
    const rows = [];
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
        rows.push({transaction, receipt, before, after: await c.balances(), receiptLogIndices});
    }
    assert.equal(offset, logs.length);
    return {block, rows};
}

module.exports = {mineOrders};
