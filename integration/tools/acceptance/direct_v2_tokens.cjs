'use strict';

// Only for the three fixed V2 archives authenticated by grid_v2.prestate.
// No layout is inferred from a ticker or a proxy's bytecode alone.
const assert = require('node:assert/strict');
const path = require('node:path');
const {ethers} = require(path.resolve(__dirname, '../../.runtime/stable-reference/node_modules/ethers'));
const pointer = '0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
const wrapped = Object.freeze({balance: 3, allowance: 4, preserve: true, packed: false, approval: false});
const usdc = Object.freeze({balance: 9, allowance: 10, preserve: false, packed: true, approval: false});
const usdt = Object.freeze({balance: 1, allowance: 2, preserve: false, packed: false, approval: true});
const weth = '0x4200000000000000000000000000000000000006';

// Pool token order followed by the implementation, if any. SHA-256 is over
// bytes of the deployed runtime, matching the execution preparation policy.
const profiles = {
  'evm:56': [
    ['0x55d398326f99059ff775485246999027b3197955', 'a5a6d887c581c25cba4104e4281a530044ba59d718e62cdaa80ef89900299d50', usdt],
    ['0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c', 'e96eee25c3a063ffcfbe4ae2aa2c44e5c99ddf236adb7828676f6fd7f8605742', wrapped],
  ],
  'evm:10': [
    ['0x0b2c639c533813f4aa9d7837caf62653d097ff85', '82b9f5bf79f2088c128f6881cad81e6d0996ddf79289b2bde7186fe2e55113aa', usdc],
    [weth, '8d75f3282b593592820b73745d79e2efb2dd9e7cf802bafac540f0d07d0caaa6', wrapped],
    ['0xded3b9a8dbedc2f9cb725b55d0e686a81e6d06dc', '56bcfc1eb945d424ca7645b9f39728d73b70c204090a74aab4a66f41c8a0edea'],
  ],
  'evm:8453': [
    [weth, '667c900c2c6da80d452501a9c6332e046384a0c438c3334ce6f71c86dd7b8735', wrapped],
    ['0x833589fcd6edb6e08f4c7c32d4f71b54bda02913', '98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607', usdc],
    ['0x2ce6311ddae708829bc0784c967b7d77d19fd779', 'dcb3b7ca28662970d0a7cdad420e529fb837d7bf8a246b1a680c20e153db79e8'],
  ],
};

function storage(account, key) {
  const entries = account.proof.storageProof.filter(item => BigInt(item.key) === BigInt(key));
  assert.equal(entries.length, 1, 'expected one proven token slot ' + key);
  return BigInt(entries[0].value);
}

function tokenProfile(d, p) {
  assert.equal(p.chain_key, 'evm:' + d.chain_id);
  const profile = profiles[p.chain_key];
  assert(profile, 'unsupported DirectV2 token archive');
  const layouts = {};
  const accounts = profile.map(([address, digest, layout], index) => {
    const rows = d.deployments.filter(a => a.address === address);
    assert.equal(rows.length, 1, 'expected one token account ' + address);
    const [account] = rows;
    assert.equal(account.proof.address, address);
    assert.equal(ethers.utils.sha256(account.code), '0x' + digest);
    if (layout) {
      assert.equal(p['token' + index], address);
      const key = ethers.utils.keccak256(ethers.utils.defaultAbiCoder.encode(
        ['address', 'uint256'], [p.pool_id, layout.balance]));
      // Compare the entire word, including the USDC blacklist flag.
      assert.equal(storage(account, key).toString(), p['reserve' + index]);
      if (layout === usdc) assert.equal(storage(account, pointer), BigInt(profile[2][0]));
      layouts[address] = layout;
    }
    return account;
  });
  return {accounts, layouts};
}

module.exports = {tokenProfile};

async function audit(directory) {
  const {prestate} = require('./grid_v2.cjs');
  const fs = require('node:fs');
  let rejected = 0;
  for (const id of ['bsc-pancake-v2', 'base-aerodrome-v2', 'optimism-velodrome-v2']) {
    const report = JSON.parse(fs.readFileSync(path.join(directory, id, 'report.json')));
    assert.equal(report.id, id);
    const d = await prestate(id, report);
    const [p] = report.parser_baseline.body.pools;
    const {accounts, layouts} = tokenProfile(d, p);
    function reject(change) {
      const copy = structuredClone(d);
      change(copy.deployments);
      assert.throws(() => tokenProfile(copy, p), assert.AssertionError);
      rejected++;
    }
    for (const {address} of accounts) {
      const row = rows => rows.find(a => a.address === address);
      reject(rows => { row(rows).code += '00'; });
      reject(rows => rows.push(row(rows)));
      if (layouts[address]) reject(rows => { row(rows).proof.storageProof = []; });
      if (layouts[address] === usdc) reject(rows => {
        const entry = row(rows).proof.storageProof.find(item => item.key === pointer);
        entry.value = '0x' + (BigInt(entry.value) | 1n << 200n).toString(16);
      });
    }
    assert.throws(() => tokenProfile(d, {...p, reserve1: '0'}), assert.AssertionError);
    rejected++;
  }
  console.log(JSON.stringify({pools: 3, rejected}));
}

if (require.main === module) audit(process.argv[2]).catch(err => {
  console.error(err.stack.slice(0, 800));
  process.exitCode = 1;
});
