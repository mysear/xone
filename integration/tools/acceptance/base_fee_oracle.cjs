#!/usr/bin/env node
'use strict';

// OP Jovian implementation runtimes with controlled L1Block inputs. This
// local model does not assert the fork or deployment at a historical Base block.
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const readline = require('node:readline');
const runtime = path.resolve(__dirname, '../../.runtime');
const dependencies = require('node:module').createRequire(path.join(runtime, 'stable-reference/package.json'));
const ganache = dependencies('ganache');
const {ethers} = dependencies('ethers');
const reference = path.join(runtime, 'design-review/op-karst-reference/source',
  'optimism-60360273aada79572fe2212497de578ad2fa249b/op-node/rollup/derive/jovian_upgrade_transactions.go');
const digest = 'b2f297324c71175615c9c526fa1cf905fe480cd105a75b80b72679503248b229';
const oracle = '0x420000000000000000000000000000000000000f';
const l1 = '0x4200000000000000000000000000000000000015';
const word = n => '0x' + BigInt(n).toString(16).padStart(64, '0');
const selector = name => ethers.utils.id(name).slice(0, 10);

function deployed(source, name) {
  const line = source.split('\n').find(row => row.trimStart().startsWith(name + ' ='));
  assert(line, name);
  // Both pinned constructors use PUSH2 length, CODECOPY from byte 32, RETURN.
  const match = line.match(/common\.FromHex\("0x608060405234801561001057600080fd5b5061([0-9a-f]{4})806100206000396000f3fe([0-9a-f]+)"\)/);
  assert(match, name);
  assert.equal(parseInt(match[1], 16), match[2].length / 2);
  return '0x' + match[2];
}

async function installOracle(rpc) {
  const source = fs.readFileSync(reference, 'utf8');
  assert.equal(crypto.createHash('sha256').update(source).digest('hex'), digest);
  const code = deployed(source, 'gasPriceOracleJovianDeploymentBytecode');
  const store = (addr, slot, value) => rpc('evm_setAccountStorageAt', addr, word(slot), word(value));
  const read = (to, data) => rpc('eth_call', {to, data, gas: '0x4c4b40'}, 'latest');
  await rpc('evm_setAccountCode', l1, deployed(source, 'l1BlockJovianDeploymentBytecode'));
  await rpc('evm_setAccountCode', oracle, code);
  // contracts-bedrock/snapshots/storageLayout/{GasPriceOracle,L1Block}.json
  await store(oracle, 0, 0x01010101);
  await store(l1, 1, 1000);
  await store(l1, 3, (1000000n << 96n) | (1n << 64n));
  await store(l1, 7, 1);
  await store(l1, 8, (1n << 64n) | 17n);
  for (const [name, expected] of Object.entries({
    isEcotone: 1, isFjord: 1, isIsthmus: 1, isJovian: 1,
    l1BaseFee: 1000, baseFeeScalar: 1000000, blobBaseFee: 1, blobBaseFeeScalar: 1,
  })) {
    assert.equal(await read(oracle, selector(name + '()')), word(expected), name);
  }
  assert.equal(await read(l1, selector('operatorFeeScalar()')), word(1));
  assert.equal(await read(l1, selector('operatorFeeConstant()')), word(17));
  return {address: oracle, code_sha256: crypto.createHash('sha256').update(ethers.utils.arrayify(code)).digest('hex'),
    source_sha256: digest};
}

async function withOracle(fn) {
  const vm = ganache.provider({wallet: {totalAccounts: 0}, logging: {quiet: true},
    chain: {chainId: 8453, networkId: 8453, hardfork: 'shanghai'}});
  const rpc = (method, ...params) => vm.request({method, params});
  const read = (to, data) => rpc('eth_call', {to, data, gas: '0x4c4b40'}, 'latest');
  try {
    await installOracle(rpc);
    const operator = selector('getOperatorFee(uint256)');
    const dataFee = selector('getL1Fee(bytes)');
    const call = async data => {
      assert.equal(typeof data, 'string');
      assert.match(data, /^0x[0-9a-f]{8}(?:[0-9a-f]{64})+$/);
      assert([operator, dataFee].includes(data.slice(0, 10)));
      const result = await read(oracle, data);
      assert.match(result, /^0x[0-9a-f]{64}$/);
      return result;
    };
    assert.equal(await call(operator + word(500000).slice(2)), word(50000017));
    return await fn(call);
  } finally {
    await vm.disconnect();
  }
}

module.exports = {withOracle, installOracle};
if (require.main === module) {
  withOracle(async call => {
    const input = readline.createInterface({input: process.stdin, crlfDelay: Infinity});
    console.log(JSON.stringify({ready: true}));
    for await (const line of input) {
      const {data} = JSON.parse(line);
      console.log(JSON.stringify({result: await call(data)}));
    }
  }).catch(error => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
