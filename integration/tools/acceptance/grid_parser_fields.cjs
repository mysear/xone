#!/usr/bin/env node
'use strict';

// Run the same archive-backed getters as the independent quote grid, but
// with the sender and additional factory reads required by the Go owner.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const {createHash} = require('node:crypto');
const path = require('node:path');
const {balances, archiveFactory, pairIds} = require('./grid_v2_balances.cjs');
const {verifyPrestate, storageTrieKey} = require('./r01_public_catalog_proof.cjs');
const {ethers} = require(path.resolve(__dirname, '../../.runtime/stable-reference/node_modules/ethers'));

function registrySlot(first, second) {
  const hash = (address, slot) => ethers.utils.keccak256(
    ethers.utils.defaultAbiCoder.encode(['address', 'uint256'], [address, slot]));
  return hash(second, hash(first, 2));
}

function factoryRequest(d, p) {
  const keys = [registrySlot(p.token0, p.token1), registrySlot(p.token1, p.token0)];
  return {method: 'eth_getProof', params: [p.v2.factory, keys,
    {blockHash: d.expected_block_hash, requireCanonical: true}]};
}

function factoryAccount(d, p) {
  const account = d.deployments.find(a => a.address.toLowerCase() === p.v2.factory);
  assert(account && account.code !== '0x', 'missing factory runtime');
  return account;
}

async function prepare(d, p, supplement) {
  if (!supplement) return;
  assert(p.v2, 'unexpected supplement');
  assert.equal(supplement.block_hash, d.expected_block_hash);
  const account = factoryAccount(d, p);
  const {proof} = supplement;
  const keys = factoryRequest(d, p).params[1];
  assert.deepEqual(proof.storageProof.map(s => storageTrieKey(s.key)).sort(), keys.slice().sort());
  // Both BSC and Ethereum use the Ethereum account and storage trie encoding.
  // The original archive's header was authenticated by prestate() before this
  // check. No state root, runtime or header comes from the supplemental file.
  await verifyPrestate({chain_id: '1', block: d.block, deployments: [{...account, proof}]});
  const slots = new Map(account.proof.storageProof.map(s => [storageTrieKey(s.key), s]));
  for (const entry of proof.storageProof) slots.set(storageTrieKey(entry.key), entry);
  account.proof.storageProof = [...slots.values()];
}

async function fields(d, p, view) {
  const missing = [];
  if (!p.v2) return {missing};
  const factory_request = factoryRequest(d, p);
  const entries = factoryAccount(d, p).proof.storageProof;
  const storage = new Map(entries.map(s => [storageTrieKey(s.key), s.value]));
  for (const [i, key] of factory_request.params[1].entries()) {
    if (!storage.has(key)) {
      missing.push(i ? 'MISSING_FACTORY_PAIR_REVERSE_PROOF' : 'MISSING_FACTORY_PAIR_FORWARD_PROOF');
      continue;
    }
    assert.equal(BigInt(storage.get(key)), BigInt(p.pool_id), 'factory registry conflict');
    const args = i ? [p.token1, p.token0] : [p.token0, p.token1];
    assert.equal((await view(p.v2.factory, 'getPair', ...args)).toLowerCase(), p.pool_id);
  }
  if (p.protocol !== 'pancake-v2' || missing.length) return {missing, factory_request};
  const accounts = [p.pool_id, p.v2.factory, p.token0, p.token1];
  const proofs = d.deployments.filter(a => accounts.includes(a.address.toLowerCase())).map(a => a.proof);
  assert.equal(proofs.length, accounts.length, 'missing native proof account');
  return {missing, factory_request, proofs};
}

async function main(args) {
  assert([2, 3].includes(args.length), 'grid_parser_fields.cjs (REPORT_ROOT|--from-archives) NEW_OUTPUT [SUPPLEMENT]');
  const [root, output, file] = args;
  const archived = root === '--from-archives';
  const ids = archived ? pairIds : ['base-aerodrome-v2', 'optimism-velodrome-v2', ...pairIds];
  const supplements = new Map();
  let supplement_sha256;
  if (file) {
    const bytes = fs.readFileSync(file);
    supplement_sha256 = createHash('sha256').update(bytes).digest('hex');
    const doc = JSON.parse(bytes);
    assert.deepEqual(Object.keys(doc), ['rows']);
    assert(Array.isArray(doc.rows) && doc.rows.length);
    for (const row of doc.rows) {
      assert.deepEqual(Object.keys(row).sort(), ['archive_id', 'block_hash', 'proof']);
      assert(ids.includes(row.archive_id) && !supplements.has(row.archive_id));
      supplements.set(row.archive_id, row);
    }
  }
  const rows = [];
  for (const id of ids) {
    const supplement = supplements.get(id);
    const parser = {prepare: (d, p) => prepare(d, p, supplement), fields};
    const row = archived ? await archiveFactory(id, parser) : await balances(root, id, parser);
    if (supplement) {
      row.supplement_sha256 = supplement_sha256;
      row.factory_proof = supplement.proof;
    }
    rows.push(row);
  }
  fs.writeFileSync(output, JSON.stringify({rows}) + '\n', {flag: 'wx'});
}

module.exports = {prepare, fields, factoryRequest};
if (require.main === module) main(process.argv.slice(2)).catch(error => {
  console.error(error.stack.slice(0, 1200));
  process.exitCode = 1;
});
