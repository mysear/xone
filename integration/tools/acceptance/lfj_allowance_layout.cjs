#!/usr/bin/env node
'use strict';

// Exercise allowance(owner,spender) on the code versions accepted by the
// Coreth proof verifier. Ganache takes ordinary Solidity storage keys. The
// Avalanche asset-partition mask belongs only to the physical trie proof.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {gunzipSync} = require('node:zlib');
const {ethers} = require(path.resolve(__dirname, '../../.runtime/stable-reference/node_modules/ethers'));
const {withArchive, word} = require('./grid_v3.cjs');

const root = path.resolve(__dirname, '../../..');
const wavax = '0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7';
const btc = '0x152b9d0fdc40c096757f570a51e494bd4b943e50';
const usdc = '0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e';
const usdt = '0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7';
const fiatSlot = '0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
const tetherSlot = '0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc';
const fiat = '0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6';
const earlier = '0xa3fa3d254bf6af295b5b22cc6730b04144314890';
const tether = '0xba2a995bd4ab9e605454ccef88169352cd5f75a6';

const balanceIndices = new Map([[wavax, 3], [btc, 0], [usdc, 9], [usdt, 51]]);
const slot = (addr, base) => ethers.utils.keccak256(
  ethers.utils.defaultAbiCoder.encode(['address','uint256'], [addr, base]));
const balanceSlot = (token, owner) => slot(owner, balanceIndices.get(token));
const allowanceSlot = (token, owner, spender) => slot(spender, slot(owner, balanceIndices.get(token) + 1));

function tokenAccounts(route) {
  assert(['single', 'mixed', 'all'].includes(route));
  const catalog = 'integration/test/source/deployment-catalog/';
  const archive = JSON.parse(execFileSync('tar', ['-xOzf',
    path.join(root, catalog, 'evidence/avalanche-lfj-v21-101598757.tar.gz'),
    catalog + 'evm-continuation-v2/avalanche-lfj-anchor.EbsiIkbo/prestate-evidence.json'],
  {maxBuffer: 16 * 1024 * 1024}));
  const original = address => archive.deployments.find(d => d.address === address).code;
  function account(address, code, digest, storage = []) {
    const codeHash = '0x' + digest;
    assert.equal(ethers.utils.keccak256(code), codeHash);
    return {address, code, codeHash, storage};
  }
  const contracts = [
    account(usdc, original(usdc), '7140a935aa3bb55d334d6d325fea277e47674770b10823feefa6f8b2c58af5fc',
      [[fiatSlot, route === 'mixed' ? earlier : fiat]]),
  ];
  if (route !== 'mixed') {
    contracts.push(
      account(wavax, original(wavax), 'be0979d9ff9e744b48d32e81fd67db0d32dfc74120989df9b7b1588e2aff8597'),
      account(fiat, original(fiat), '4ff47fa5d29bc7c2d76a746ea8b176d9509b49dd16d974a186d94af41ecf6d62'),
    );
  }
  if (route === 'single') return contracts;
  const gzip = file => JSON.parse(gunzipSync(fs.readFileSync(file)));
  const rpc = gzip(process.env.XONE_AVALANCHE_RPC);
  const blockHash = rpc['["eth_getBlockByNumber",["0x1f1b426",false]]'].hash;
  const mixed = address => rpc[JSON.stringify(['eth_getCode', [address, {blockHash, requireCanonical:true}]])];
  const recorded = gzip(path.join(root,
    'chain-parser-go/test/fixtures/native-contract-storage/testdata/avalanche-99661976-window-state.json.gz'));
  const window = address => JSON.parse(recorded[address + '-eth_getCode'].response).result;
  return [
    ...contracts,
    account(btc, mixed(btc), '953e52cc9e49cef1765949fbd27c080c820d2162078ce033e1b080867c9e4bd6'),
    account(earlier, mixed(earlier), '0d7dde7ac21a8d1bb72a85526e6e68a3de96e7a24504e0dfe7f95287920569ce'),
    account(usdt, window(usdt), 'fc1ea81db44e2de921b958dc92da921a18968ff3f3465bd475fb86dd1af03986', [[tetherSlot, tether]]),
    account(tether, window(tether), '48e8de4f461df8825adf6a95d8961532f1845662de2c6c92868dc5b473124b54'),
  ];
}

async function main() {
  const owner = '0x0000000000000000000000000000000000001234';
  const spender = '0x0000000000000000000000000000000000002010';
  const abi = new ethers.utils.Interface(['function allowance(address,address) view returns (uint256)']);
  const block = {chain_key:'evm:43114', timestamp_ms:1700000000000};
  const contracts = tokenAccounts('all');
  await withArchive({pools:[], accounts:contracts, block, origin:owner}, {}, async ({rpc, view}) => {
    const check = async (token, index) => {
      const key = slot(spender, slot(owner, index));
      for (const value of [(1n << 255n) + 731n, (1n << 256n) - 1n, 0n]) {
        await rpc('evm_setAccountStorageAt', token, key, word(value));
        const read = (a, b) => view(token, abi.encodeFunctionData('allowance', [a, b]));
        assert.equal(await read(owner, spender), word(value), token);
        assert.equal(await read(spender, owner), word(0), token);
      }
    };
    for (const [token, index] of [[wavax, 4], [btc, 1], [usdc, 10], [usdt, 52]]) {
      await check(token, index);
    }
    await rpc('evm_setAccountStorageAt', usdc, fiatSlot, word(earlier));
    await check(usdc, 10);
  });
  console.log('Avalanche WAVAX, BTC.b, USDC (two versions) and USDT: 30 allowance reads matched.');
}

module.exports = {tokenAccounts, balanceSlot, allowanceSlot};

if (require.main === module) main().catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
