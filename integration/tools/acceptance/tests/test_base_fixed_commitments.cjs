'use strict';

const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {test, before, after} = require('node:test');
const {verifyWindow, verifyReceipts, poolEvents} = require('../base_fixed_commitments.cjs');

const evidence = path.resolve(__dirname, '../../../test/source/deployment-catalog/evidence');
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'base-fixed-'));
const prefix = path.join(scratch, 'prefix');
const successors = path.join(scratch, 'successors');
const read = file => JSON.parse(fs.readFileSync(path.join(prefix, file)));

before(() => {
  for (const [dir, label] of [[prefix, 'prefix-48157125-48157126'], [successors, 'successors-48157127-48157130']]) {
    fs.mkdirSync(dir);
    execFileSync('tar', ['-xzf', path.join(evidence, 'base-slipstream-fixed-' + label + '.tar.gz'), '-C', dir]);
  }
});
after(() => fs.rmSync(scratch, {recursive: true}));

test('six consecutive dual-source blocks include the factory and the successor swap', async () => {
  const result = await verifyWindow(prefix, successors);
  assert.equal(result.state_proofs_verified, false);
  assert.equal(result.receipt_count, 822);
  assert.equal(result.log_count, 2747);
  assert.deepEqual(result.blocks.map(b => b.height), [48157125, 48157126, 48157127, 48157128, 48157129, 48157130]);
  assert.deepEqual(result.blocks.map(b => b.pool_swap_state.length), [0, 10, 0, 0, 0, 1]);
  const event = result.blocks[1].creation;
  assert.deepEqual([event.transaction_index, event.initialization_index, event.creation_index], [72, 197, 198]);
  assert.equal(result.blocks[5].pool_swap_logs[0].log_index, 297);
});

test('OP deposit fields, bloom and log order are part of the evidence', async () => {
  const block = read('base-48157126-block.json').result;
  const receipts = read('base-48157126-receipts.json').result;
  const first = receipts[0];
  assert.equal(first.type, '0x7e');
  const nonce = first.depositNonce;
  first.depositNonce = '0x' + (BigInt(nonce) + 1n).toString(16);
  await assert.rejects(verifyReceipts(block, receipts), {expected: block.receiptsRoot});
  first.depositNonce = nonce;
  const log = receipts.find(r => r.logs.length).logs[0];
  log.logIndex = '0x1';
  await assert.rejects(verifyReceipts(block, receipts), {expected: 0n});
  log.logIndex = '0x0';
  log.address = '0x' + '00'.repeat(20);
  await assert.rejects(verifyReceipts(block, receipts), assert.AssertionError);
});

test('factory initialization must refer to the same transaction', () => {
  const receipts = read('base-48157126-receipts.json').result;
  const fact = poolEvents(48157126, receipts);
  const log = receipts.flatMap(r => r.logs)[fact.initialization_index];
  log.transactionHash = '0x' + '00'.repeat(32);
  assert.throws(() => poolEvents(48157126, receipts), assert.AssertionError);
});

test('a rehashed response cannot change the fixed state root', async () => {
  const dir = path.join(scratch, 'mutated');
  fs.cpSync(prefix, dir, {recursive: true});
  const file = 'base-48157125-block.json';
  const manifest = read('capture.json');
  const entry = manifest.sources.base.rpc.find(r => r.path === file);
  const response = read(file);
  response.result.stateRoot = '0x' + '00'.repeat(32);
  const raw = Buffer.from(JSON.stringify(response));
  entry.sha256 = crypto.createHash('sha256').update(raw).digest('hex');
  entry.bytes = raw.length;
  fs.writeFileSync(path.join(dir, file), raw);
  fs.writeFileSync(path.join(dir, 'capture.json'), JSON.stringify(manifest));
  await assert.rejects(verifyWindow(dir, successors), /CHAIN_NATIVE_HEADER_HASH/);
});
