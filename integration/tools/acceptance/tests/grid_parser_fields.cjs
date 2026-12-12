#!/usr/bin/env node
'use strict';

// Synthetic account and storage tries exercise only the supplement gate.
// No synthetic RPC response is consumed by the process replay.
const assert = require('node:assert/strict');
const path = require('node:path');
const root = path.resolve(__dirname, '../../../.runtime');
const {Trie} = require(path.join(root, 'receipt-root-reference/node_modules/@ethereumjs/trie'));
const {ethers} = require(path.join(root, 'stable-reference/node_modules/ethers'));
const {prepare, fields, factoryRequest} = require('../grid_parser_fields.cjs');
const {keccak256, RLP, arrayify, hexlify, hexZeroPad, concat} = ethers.utils;
const p = {protocol: 'uniswap-v2', v2: {factory: '0x' + 'aa'.repeat(20)},
  pool_id: '0x' + 'bb'.repeat(20), token0: '0x' + '11'.repeat(20), token1: '0x' + '22'.repeat(20)};
const directions = [[p.token0, p.token1], [p.token1, p.token0]];
const slot = (a, b) => keccak256(concat([hexZeroPad(b, 32),
  keccak256(concat([hexZeroPad(a, 32), hexZeroPad('0x02', 32)]))]));
const keyBytes = key => arrayify(keccak256(key));
const proofNodes = async (trie, key) => (await trie.createProof(keyBytes(key))).map(node => hexlify(node));

async function fixture(reverse = p.pool_id) {
  const address = p.v2.factory, code = '0x00', codeHash = keccak256(code);
  const storage = new Trie(), accounts = new Trie();
  const storageProof = directions.map(([a, b], i) => ({key: slot(a, b), value: i ? reverse : p.pool_id}));
  for (const entry of storageProof) {
    await storage.put(keyBytes(entry.key), arrayify(RLP.encode(entry.value)));
  }
  for (const entry of storageProof) entry.proof = await proofNodes(storage, entry.key);
  const storageHash = hexlify(storage.root());
  const account = RLP.encode(['0x01', '0x', storageHash, codeHash]);
  await accounts.put(keyBytes(address), arrayify(account));
  const proof = {address, codeHash, nonce: '0x1', balance: '0x0', storageHash,
    storageProof, accountProof: await proofNodes(accounts, address)};
  const block_hash = '0x' + 'ee'.repeat(32);
  return [{block: {number: '0x1', stateRoot: hexlify(accounts.root())}, expected_block_hash: block_hash,
    deployments: [{address, code, proof: {...proof, storageProof: []}}]}, {block_hash, proof}];
}

async function main() {
  const [d, supplement] = await fixture();
  const request = factoryRequest(d, p);
  assert.deepEqual(request.params, [p.v2.factory, directions.map(([a, b]) => slot(a, b)),
    {blockHash: d.expected_block_hash, requireCanonical: true}]);
  assert.deepEqual((await fields(d, p, assert.fail)).missing,
    ['MISSING_FACTORY_PAIR_FORWARD_PROOF', 'MISSING_FACTORY_PAIR_REVERSE_PROOF']);
  await prepare(d, p, supplement);
  const seen = [];
  const result = await fields(d, p, async (address, name, ...args) => {
    assert.equal(address, p.v2.factory);
    assert.equal(name, 'getPair');
    seen.push(args);
    return p.pool_id;
  });
  assert.deepEqual(seen, directions);
  assert.deepEqual(result.missing, []);
  for (const change of [
    (state, row) => { row.block_hash = '0x' + 'ff'.repeat(32); },
    state => { state.block.stateRoot = '0x' + 'cc'.repeat(32); },
    (state, row) => { row.proof.storageProof.pop(); },
    (state, row) => { row.proof.storageProof[1] = row.proof.storageProof[0]; },
    (state, row) => { row.proof.storageProof[1].value = '0x0'; },
  ]) {
    const [state, row] = await fixture();
    change(state, row);
    await assert.rejects(prepare(state, p, row));
    assert.deepEqual(state.deployments[0].proof.storageProof, []);
  }
  // A real proof of a *different* reverse registration still fails.
  const [wrong, row] = await fixture('0x' + 'dd'.repeat(20));
  await prepare(wrong, p, row);
  await assert.rejects(fields(wrong, p, async () => p.pool_id), /factory registry conflict/);
  console.log('Synthetic factory proof accepted both directions and rejected six mutations.');
}

main().catch(error => {
  console.error(error.stack.slice(0, 1200));
  process.exitCode = 1;
});
