#!/usr/bin/env node
'use strict';

// Reuse the sealed successor verifier's typed OP receipts and bloom checks for
// the full six-block archive. No code is executed from either input directory.
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const packages = path.resolve(__dirname, '../../.runtime/receipt-root-reference/node_modules');
const {RLP} = require(path.join(packages, '@ethereumjs/rlp'));
const {Trie} = require(path.join(packages, '@ethereumjs/trie'));
const {keccak256} = require(path.join(packages, 'ethereum-cryptography/keccak'));
const {verifyBody} = require('./r01_public_catalog_evm_commitments.cjs');
const hashes = [
  '0xd75271fe737c04b572c7f42426e5108221fa31b49cc15097c4387ee41ade0b02',
  '0xd23d6e329b6eda9087d73d0d30c8abd427e4fe552b65bd9d1465eec47867ab92',
  '0x2d3864657cf946c2e6f25c48f187eb2b51063f4f1b2906af5c51f71583601507',
  '0x56be0a78243ec6f2b9be34a9f131aefd811ddecfe0351289dd646ca3f0c391ed',
  '0xfacfc2b9acda5fe46fc4a36912c99bf1026933e11de9c6a6f868688d9145f604',
  '0xad02e6bf991b52afdaf139f894c7d7c44a0efbb7315405c3ffd4f8f060b6e5fd',
];
const providers = {base:'https://mainnet.base.org', tenderly:'https://base.gateway.tenderly.co'};
const pool = '0x93630ed14c0440de30fbefa9ae1d02fced855862';
const swapTopic = '0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67';
const sha = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
const toHex = bytes => '0x' + Buffer.from(bytes).toString('hex');
const factory = '0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a';
const created = '0xab0d57f0df537bb25e80245ef7748fa62353808c54d6e528a9dd20887aed9ac2';
const initialize = '0x98636036cb66a9c19a37435efc1e90142190214e8abeb821bdba3f2990dd4c95';
const word = address => '0x' + address.slice(2).padStart(64, '0');

function hexBytes(value) {
  assert.match(value, /^0x(?:[0-9a-f]{2})*$/);
  return Buffer.from(value.slice(2), 'hex');
}

function quantity(value) {
  assert.match(value, /^0x(?:0|[1-9a-f][0-9a-f]*)$/);
  return BigInt(value);
}

function rlpInteger(value) {
  if (!value) return Buffer.alloc(0);
  const n = value.toString(16);
  return Buffer.from(n.length % 2 ? '0' + n : n, 'hex');
}

function readResponse(directory, source, height, name, method, params) {
  const matches = source.rpc.filter(row => row.height === height && row.request.method === method);
  assert.equal(matches.length, 1);
  const [row] = matches;
  assert.deepEqual(row.request, {jsonrpc:'2.0', id:1, method, params});
  assert.equal(row.http_status, 200);
  assert.equal(row.error, undefined);
  assert.equal(row.path, name);
  const raw = fs.readFileSync(path.join(directory, name));
  assert.equal(raw.length, row.bytes);
  assert.equal(sha(raw), row.sha256);
  const {id, jsonrpc, result, error} = JSON.parse(raw);
  assert.equal(id, 1);
  assert.equal(jsonrpc, '2.0');
  assert.equal(error, undefined);
  return result;
}

function logsBloom(logs) {
  const bloom = Buffer.alloc(256);
  for (const {address, topics} of logs) for (const value of [address, ...topics]) {
    const digest = keccak256(hexBytes(value));
    for (let i = 0; i < 6; i += 2) {
      const bit = ((digest[i] << 8) | digest[i + 1]) & 2047;
      bloom[255 - (bit >> 3)] |= 1 << (bit & 7);
    }
  }
  return bloom;
}

function priceState(price, tick) {
  assert(price > 0n && price < (1n << 160n) && tick >= -887272n && tick <= 887272n);
  return {sqrt_price_x96: price.toString(), tick: Number(tick)};
}

async function verifyReceipts(header, receipts) {
  assert.equal(receipts.length, header.transactions.length);
  const trie = new Trie({useKeyHashing:false});
  const canonical = [], pool_swap_logs = [], pool_swap_state = [], receipt_types = {};
  const bloom = Buffer.alloc(256);
  let lastGas = 0n;
  let logIndex = 0n;
  for (const [index, receipt] of receipts.entries()) {
    const tx = header.transactions[index];
    assert.equal(receipt.blockHash, header.hash);
    assert.equal(receipt.blockNumber, header.number);
    assert.equal(receipt.transactionHash, tx.hash);
    assert.equal(quantity(receipt.transactionIndex), BigInt(index));
    assert.equal(receipt.type, tx.type);
    const gas = quantity(receipt.cumulativeGasUsed);
    assert.equal(gas - lastGas, quantity(receipt.gasUsed));
    lastGas = gas;
    const values = receipt.logs.map(log => {
      assert.equal(log.blockHash, header.hash);
      assert.equal(log.blockNumber, header.number);
      assert.equal(log.transactionHash, tx.hash);
      assert.equal(quantity(log.transactionIndex), BigInt(index));
      assert.equal(quantity(log.logIndex), logIndex++);
      assert.equal(log.removed, false);
      const data = hexBytes(log.data);
      assert.equal(receipt.status, '0x1');
      if (log.address === pool && log.topics[0] === swapTopic) {
        assert.equal(data.length, 160);
        assert.equal(log.topics.length, 3);
        const uint = offset => BigInt(toHex(data.subarray(offset, offset + 32)));
        const signed = offset => BigInt.asIntN(256, uint(offset));
        assert(signed(0) < 0n && signed(32) > 0n && uint(96) < (1n << 128n));
        const log_index = Number(logIndex - 1n);
        pool_swap_logs.push({transaction_hash: tx.hash, transaction_index: index, log_index,
          amount0: signed(0).toString(), amount1: signed(32).toString()});
        pool_swap_state.push({log_index, liquidity: uint(96).toString(), ...priceState(uint(64), signed(128))});
      }
      return [hexBytes(log.address), log.topics.map(hexBytes), data];
    });
    const receiptBloom = logsBloom(receipt.logs);
    assert.equal(toHex(receiptBloom), receipt.logsBloom);
    for (const [i,value] of receiptBloom.entries()) bloom[i] |= value;
    const type = quantity(receipt.type);
    const status = quantity(receipt.status);
    assert(type <= 127n && (status === 0n || status === 1n));
    const fields = [rlpInteger(status), rlpInteger(gas), receiptBloom, values];
    if (type === 126n) {
      assert.equal(quantity(receipt.depositReceiptVersion), 1n);
      fields.push(rlpInteger(quantity(receipt.depositNonce)), rlpInteger(quantity(receipt.depositReceiptVersion)));
    } else {
      assert(receipt.depositNonce == null && receipt.depositReceiptVersion == null);
    }
    const encoded = RLP.encode(fields);
    const typed = type ? Buffer.concat([Buffer.from([Number(type)]), encoded]) : encoded;
    await trie.put(RLP.encode(rlpInteger(BigInt(index))), typed);
    canonical.push(toHex(typed));
    receipt_types[receipt.type] = (receipt_types[receipt.type] || 0) + 1;
  }
  assert.equal(lastGas, quantity(header.gasUsed));
  assert.equal(toHex(bloom), header.logsBloom);
  assert.equal(toHex(trie.root()), header.receiptsRoot);
  return {receipt_count:receipts.length, log_count:Number(logIndex), receipts_root:header.receiptsRoot,
    encoded_receipts_sha256:sha(JSON.stringify(canonical)), receipt_types, pool_swap_logs, pool_swap_state};
}


function poolEvents(height, receipts) {
  const logs = receipts.flatMap(r => r.logs);
  const creations = logs.filter(l => l.address === factory && l.topics[0] === created && l.data === word(pool));
  const initializations = logs.filter(l => l.address === pool && l.topics[0] === initialize);
  if (height !== 48157126) {
    assert.equal(creations.length + initializations.length, 0);
    if (height === 48157125) assert(!logs.some(l => l.address === pool));
    return null;
  }
  assert.equal(creations.length, 1);
  assert.equal(initializations.length, 1);
  const [creation] = creations, [init] = initializations;
  assert.deepEqual(creation.topics, [created, word('0x2bb53d9b7758924a316f71a4585dd75498f84679'),
    word('0x4200000000000000000000000000000000000006'), word('0xc8')]);
  assert.deepEqual(init.topics, [initialize]);
  assert.equal(init.transactionHash, creation.transactionHash);
  assert(quantity(init.logIndex) < quantity(creation.logIndex));
  assert.equal(hexBytes(init.data).length, 64);
  const price = BigInt(init.data.slice(0, 66));
  const tick = BigInt.asIntN(256, BigInt('0x' + init.data.slice(66)));
  return {transaction_hash: creation.transactionHash, transaction_index: Number(quantity(creation.transactionIndex)),
    creation_index: Number(quantity(creation.logIndex)), initialization_index: Number(quantity(init.logIndex)),
    ...priceState(price, tick), tick_spacing: 200};
}

function capture(directory, count) {
  const raw = fs.readFileSync(path.join(directory, 'capture.json'));
  const {chain_id, sources} = JSON.parse(raw);
  assert.equal(chain_id, 8453);
  assert.deepEqual(Object.keys(sources).sort(), Object.keys(providers).sort());
  for (const [label, endpoint] of Object.entries(providers)) {
    assert.equal(sources[label].endpoint, endpoint);
    assert.equal(sources[label].rpc.length, count * 2);
  }
  return {directory, sources, sha256: sha(raw)};
}

async function verifyWindow(prefix, successors) {
  const before = capture(prefix, 2), after = capture(successors, 4);
  const report = JSON.parse(fs.readFileSync(path.join(successors, 'verification.json')));
  assert.equal(report.chain_id, 8453);
  assert.equal(report.capture_sha256, after.sha256);
  assert.equal(report.previous_anchor, hashes[1]);
  assert.equal(report.blocks.length, 4);
  const blocks = [];
  for (const [i, hash] of hashes.entries()) {
    const height = 48157125 + i;
    const {directory, sources} = i < 2 ? before : after;
    const checked = {height, hash, providers: {}};
    let first;
    for (const [label, endpoint] of Object.entries(providers)) {
      const source = sources[label];
      const header = readResponse(directory, source, height, `${label}-${height}-block.json`,
        'eth_getBlockByHash', [hash, true]);
      const receipts = readResponse(directory, source, height, `${label}-${height}-receipts.json`,
        'eth_getBlockReceipts', [hash]);
      assert.equal(header.hash, hash);
      if (i > 0) assert.equal(header.parentHash, hashes[i - 1]);
      assert.equal(quantity(header.number), BigInt(height));
      const body = await verifyBody('base', header);
      // The original four-block successor report retained amounts only.
      const {pool_swap_state, ...receipt} = await verifyReceipts(header, receipts);
      const facts = {height, hash, parent_hash: header.parentHash, state_root: header.stateRoot,
        transactions_root: header.transactionsRoot, raw_transaction_bytes_sha256: body.raw_transaction_bytes_sha256,
        ...receipt, pool_swap_state, creation: poolEvents(height, receipts)};
      if (!first) first = facts;
      else assert.deepEqual(facts, first);
      checked.parent_hash = header.parentHash;
      checked.providers[label] = {endpoint, ...receipt, native_body_transactions_verified: body.native_body_transactions_verified,
        raw_transaction_bytes_sha256: body.raw_transaction_bytes_sha256};
    }
    if (height === 48157126) {
      assert.equal(first.pool_swap_logs.length, 10);
      for (const [j, swap] of first.pool_swap_logs.entries()) {
        assert.equal(swap.transaction_hash, first.creation.transaction_hash);
        assert.equal(swap.log_index, 207 + 3 * j);
        assert.equal(swap.amount1, j < 2 ? '95000000000000000' : '92000000000000000');
      }
    } else if (i >= 2) {
      assert.deepEqual(first.pool_swap_logs, height === 48157130 ? [{
        transaction_hash: '0x4885559d9b8fd60d2b6279a9449eac7bf64cc5abc465761dc71608e09c432f03',
        transaction_index: 44, log_index: 297, amount0: '-49768957591105055774872270',
        amount1: '198000000000000000',
      }] : []);
      assert.deepEqual(checked, report.blocks[i - 2]);
    }
    blocks.push(first);
  }
  const total = key => blocks.reduce((n, b) => n + b[key], 0);
  return {passed: true, chain_id: 8453, scope: 'BASE_FIXED_BLOCK_COMMITMENTS', state_proofs_verified: false,
    providers, prefix_capture_sha256: before.sha256, successor_capture_sha256: after.sha256,
    receipt_count: total('receipt_count'), log_count: total('log_count'), blocks};
}

module.exports = {verifyWindow, verifyReceipts, poolEvents};

if (require.main === module) {
  assert.equal(process.argv.length, 4, 'Usage: base_fixed_commitments.cjs PREFIX SUCCESSORS');
  verifyWindow(...process.argv.slice(2)).then(result => console.log(JSON.stringify(result)))
    .catch(error => { console.error(error); process.exitCode = 1; });
}
