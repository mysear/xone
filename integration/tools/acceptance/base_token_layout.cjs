#!/usr/bin/env node
'use strict';

// Exercise the archived runtimes at their original addresses. Only the
// selected holder's balance and allowance slots are synthetic.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {ethers} = require(path.resolve(__dirname, '../../.runtime/stable-reference/node_modules/ethers'));
const {withArchive, word} = require('./grid_v3.cjs');
const {verifyHeader} = require('./r01_public_catalog_evm_commitments.cjs');
const {verifyPrestate} = require('./r01_public_catalog_proof.cjs');

const weth = '0x4200000000000000000000000000000000000006';
const usdc = '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913';
const implementation = '0x2ce6311ddae708829bc0784c967b7d77d19fd779';
const pointer = '0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
const owner = '0x0000000000000000000000000000000000001234';
const spender = '0x0000000000000000000000000000000000002010';
const slot = (address, index) => ethers.utils.keccak256(
  ethers.utils.defaultAbiCoder.encode(['address', 'uint256'], [address, index]));
const abi = new ethers.utils.Interface([
  'function balanceOf(address) view returns (uint256)',
  'function allowance(address,address) view returns (uint256)',
]);

function archive() {
  const input = JSON.parse(fs.readFileSync(process.env.XONE_BASE_PRESTATE, 'utf8'));
  assert.equal(input.chain, 'base');
  assert.equal(input.chain_id, '8453');
  assert.equal(input.expected_block_hash, input.block.hash);
  assert.equal(input.block.hash, '0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484');
  const header = verifyHeader(input.chain, input.block);
  assert.equal(header.height, 63180533);
  const deployments = [];
  function account(address, codeHash) {
    const rows = input.deployments.filter(d => d.address === address);
    assert.equal(rows.length, 1);
    deployments.push(rows[0]);
    const {code, proof} = rows[0];
    assert.equal(proof.address, address);
    assert.equal(proof.codeHash, codeHash);
    assert.equal(ethers.utils.keccak256(code), codeHash);
    return {address, code, codeHash, storage:proof.storageProof.map(p => [p.key, p.value])};
  }
  const accounts = [
    account(weth, '0x8a3a1f6a9f9dce633117adee5b458245835a8645a8c8726a26382a4622508b1c'),
    account(usdc, '0xa6705a10bb756b5dea144591118be77d7af0c3eee3bf2dfe2583dcb0364fefab'),
    account(implementation, '0x11b75a237997ab8328f65b2d5a55c10f0346d0a175741ed42ddf4f2c66b9e873'),
  ];
  const pointers = accounts[1].storage.filter(([key]) => key === pointer);
  assert.deepEqual(pointers, [[pointer, implementation]]);
  return {accounts, deployments, block:input.block};
}

async function verifiedTokenAccounts() {
  const {accounts, deployments, block} = archive();
  // Base uses Ethereum's four-field account and unmodified storage keys.
  // As in verifyEvidence, select that trie profile only after verifying the
  // native header and chain identity.
  const proof = await verifyPrestate({chain_id:'1', block, expected_block_hash:block.hash, deployments});
  assert.equal(proof.accounts, 3);
  assert.equal(proof.absent_accounts, 0);
  assert.equal(proof.storage_slots, 14);
  return accounts;
}

async function main() {
  const accounts = await verifiedTokenAccounts();
  const block = {chain_key:'evm:8453', timestamp_ms:1795826482000};
  await withArchive({pools:[], accounts, block, origin:owner}, {}, async ({rpc, view}) => {
    const proxySlot = await rpc('eth_getStorageAt', usdc, pointer, 'latest');
    assert.equal(proxySlot, word(implementation));
    const flag = 1n << 255n;
    const wide = (1n << 233n) + 123n;
    for (const [token, balances, allowances] of [[weth, 3, 4], [usdc, 9, 10]]) {
      const balanceKey = slot(owner, balances);
      const allowanceKey = slot(spender, slot(owner, allowances));
      for (const [balance, allowance] of [[wide, flag + 17n], [flag + wide, (flag << 1n) - 1n], [0n, 0n]]) {
        await rpc('evm_setAccountStorageAt', token, balanceKey, word(balance));
        await rpc('evm_setAccountStorageAt', token, allowanceKey, word(allowance));
        const actual = await view(token, abi.encodeFunctionData('balanceOf', [owner]));
        const allowed = await view(token, abi.encodeFunctionData('allowance', [owner, spender]));
        assert.equal(actual, word(token === usdc ? balance % flag : balance));
        assert.equal(allowed, word(allowance));
      }
    }
  });
  console.log('Base archived WETH and USDC proxy getters matched 12 balance and allowance checks.');
}

module.exports = {verifiedTokenAccounts};

if (require.main === module) main().catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
