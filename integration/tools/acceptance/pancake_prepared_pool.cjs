'use strict';

const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const {createHash} = require('node:crypto');
const path = require('node:path');
const {ethers} = require('../../.runtime/stable-reference/node_modules/ethers');

const factory = '0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865';
const deployer = '0x41ff9aa7e16b8b1a8a8dc4f0efacd93d02d071c9';
const initHash = '0x6ce8eb472fa82df5469c6ab6d485f17c3ad13c8cd7af59b3d4a8026c5ce0f7e2';
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const word = n => ethers.utils.hexZeroPad(ethers.utils.hexlify(n), 32);
const maxLiquidity = spacing => ((1n << 128n) - 1n) / BigInt(2 * Math.floor(887272 / spacing) + 1);

// solc 0.7.6 immutableReferences from pancake-v3-bsc-artifacts.cjs for
// PancakeV3Pool, BSC 0x36696169c63e42cd08ce11f5deebbcebae652050.
const references = [
  [factory, [8694, 8735, 10453, 10494, 10915, 10960, 11001]],
  ['0x55d398326f99059ff775485246999027b3197955', [2324, 5186, 7120, 8194, 9074, 16564]],
  ['0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c', [4884, 7169, 8296, 9208, 11277, 16893]],
  [500, [3488, 6983, 7038, 11313, 11776, 11842, 11913, 11984]],
  [10, [3249, 11241, 20280, 20330]],
  [maxLiquidity(10), [8563, 20173, 20228]],
];

function poolTemplate() {
  const archive = path.resolve(__dirname, '../../test/source/deployment-catalog/evidence/bsc-pancake-v3-136166651.tar.gz');
  const member = 'integration/test/source/deployment-catalog/evm-continuation-v2/bsc-lm-proof.CnFonFFC/rpc/0030-eth_getCode.json';
  const record = JSON.parse(execFileSync('tar', ['-xOzf', archive, member], {maxBuffer: 1 << 20}));
  const bytes = Buffer.from(ethers.utils.arrayify(record.response.result));
  assert.equal(sha(bytes), '6f7c2c383cf54526289aea7bf8f4008b0e10eed74c90a6f6ca1f1b83caa02703');
  for (const [original, offsets] of references) {
    for (const offset of offsets) {
      assert.equal(ethers.utils.hexlify(bytes.subarray(offset, offset + 32)), word(original));
      bytes.fill(0, offset, offset + 32);
    }
  }
  // Entire compiler output with only the constructor's immutable words cleared.
  assert.equal(sha(bytes), 'c0cf8a5b576a703a6425c06dd87dabb99629129bf7bb83e33bd3520172f4a605');
  return bytes;
}

let template;
function poolCode(pool) {
  const {token0, token1, fee_numerator: fee, v3} = pool;
  assert.equal(v3.factory, factory);
  assert(BigInt(token0) < BigInt(token1));
  assert.equal(pool.fee_denominator, 1000000);
  assert.equal(fee, 3000);
  assert.equal(v3.tick_spacing, 60);
  const salt = ethers.utils.keccak256(ethers.utils.defaultAbiCoder.encode(
    ['address', 'address', 'uint24'], [token0, token1, fee]));
  assert.equal(ethers.utils.getCreate2Address(deployer, salt, initHash).toLowerCase(), pool.pool_id);
  const values = [factory, token0, token1, fee, v3.tick_spacing, maxLiquidity(v3.tick_spacing)];
  template ??= poolTemplate();
  const bytes = Buffer.from(template);
  references.forEach(([, offsets], i) => {
    for (const offset of offsets) bytes.set(ethers.utils.arrayify(word(values[i])), offset);
  });
  return ethers.utils.hexlify(bytes);
}

// Solidity packs fields from the least significant end of a storage word.
// Negative widths denote signed fields, including int128 liquidityNet.
function pack(...fields) {
  let offset = 0, result = 0n;
  for (const [raw, width] of fields) {
    const value = BigInt(raw), bits = Math.abs(width);
    assert.equal(width < 0 ? BigInt.asIntN(bits, value) : BigInt.asUintN(bits, value), value);
    result |= BigInt.asUintN(bits, value) << BigInt(offset);
    offset += bits;
  }
  assert(offset <= 256);
  return result;
}

function mapping(key, slot) {
  return BigInt(ethers.utils.solidityKeccak256(['int256', 'uint256'], [key, slot]));
}

// Controlled no-LM bank. Populate every slot read by swaps, including both
// bitmap words and the tick data. No LP position is needed for a swap.
function poolImage(pool, timestamp = pool.v3.oracle.bank_unix_timestamp) {
  assert.equal(pool.chain_key, 'evm:56');
  assert.equal(pool.protocol, 'pancake-v3');
  const code = poolCode(pool);
  const {v3} = pool, {oracle, swap_fees: fees} = v3, latest = oracle.latest_observation;
  assert.equal(oracle.bank_unix_timestamp, timestamp);
  assert.equal(latest.block_timestamp, timestamp);
  assert.equal(oracle.observation_index, 0);
  assert.equal(oracle.observation_cardinality, 1);
  assert.equal(oracle.observation_cardinality_next, 1);
  const storage = {};
  const put = (slot, value) => { storage[word(slot)] = word(BigInt(value)); };
  put(0, pack([v3.sqrt_price_x96, 160], [v3.tick, -24], [oracle.observation_index, 16],
    [oracle.observation_cardinality, 16], [oracle.observation_cardinality_next, 16]));
  put(1, pack([v3.fee_protocol, 32], [1, 8]));
  put(2, fees.fee_growth_global0_x128);
  put(3, fees.fee_growth_global1_x128);
  put(4, pack([fees.protocol_fees0, 128], [fees.protocol_fees1, 128]));
  put(5, v3.liquidity);
  put(9, pack([timestamp, 32], [latest.tick_cumulative, -56],
    [latest.seconds_per_liquidity_cumulative_x128, 160], [1, 8]));
  put(65544, 0); // lmPool

  const bitmap = new Map();
  let active = 0n;
  assert.equal(fees.ticks.length, v3.ticks.length);
  assert.equal(oracle.ticks.length, v3.ticks.length);
  v3.ticks.forEach(({tick, liquidity_gross, liquidity_net}, index) => {
    const growth = fees.ticks[index], time = oracle.ticks[index];
    assert.equal(growth.tick, tick);
    assert.equal(time.tick, tick);
    const compressed = tick / v3.tick_spacing;
    assert(Number.isInteger(compressed));
    const pos = compressed >> 8, bit = 1n << BigInt(compressed & 255);
    bitmap.set(pos, (bitmap.get(pos) ?? 0n) | bit);
    if (tick <= v3.tick) active += BigInt(liquidity_net);
    const slot = mapping(tick, 6);
    put(slot, pack([liquidity_gross, 128], [liquidity_net, -128]));
    put(slot + 1n, growth.fee_growth_outside0_x128);
    put(slot + 2n, growth.fee_growth_outside1_x128);
    put(slot + 3n, pack([time.tick_cumulative_outside, -56],
      [time.seconds_per_liquidity_outside_x128, 160], [time.seconds_outside, 32], [1, 8]));
  });
  assert.equal(active, BigInt(v3.liquidity));
  for (const {word_pos, bitmap: bits} of v3.tick_words) {
    assert.equal(bitmap.get(word_pos) ?? 0n, BigInt(bits));
    bitmap.delete(word_pos);
    put(mapping(word_pos, 7), bits);
  }
  assert.equal(bitmap.size, 0);
  return {code, storage};
}

module.exports = {poolImage};
