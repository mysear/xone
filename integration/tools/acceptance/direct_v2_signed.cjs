'use strict';

// Keys and raw bytes remain in memory. Only the verifier's stdin and the
// in-process VM see signed payloads. Never forward child/VM diagnostics.
const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const {ethers} = require('node:module').createRequire(
  require('node:path').resolve(__dirname, '../../.runtime/stable-reference/package.json'))('ethers');
const {keccak256, hexConcat, hexZeroPad, hexlify, RLP} = ethers.utils;
const padded = (n, width) => hexZeroPad(hexlify(n), width);

// Controlled Jovian parameters used by base_fee_oracle.cjs. This is a
// synthetic L1-info deposit, not a claim of inclusion in the quoted block.
function jovianDeposit(timestamp) {
  const origin = ethers.utils.id('direct-v2-controlled-l1');
  const sequence = 0;
  const source = keccak256(hexConcat([padded(1, 32), keccak256(hexConcat([origin, padded(sequence, 32)]))]));
  const data = hexConcat(['0x3db6be2b', padded(1000000, 4), padded(1, 4), padded(sequence, 8),
    padded(timestamp - 1, 8), padded(1, 8), padded(1000, 32), padded(1, 32), origin,
    padded(1, 32), padded(1, 4), padded(17, 8), padded(1, 2)]);
  const deposit = hexConcat(['0x7e', RLP.encode([source, '0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001',
    '0x4200000000000000000000000000000000000015', '0x', '0x', '0x0f4240', '0x', data])]);
  return {deposit, deposit_hash: keccak256(deposit)};
}

// Compare Rust FastLZ against the local OP implementation. getL1GasUsed
// adds 68 bytes for a signature, even on already signed input. Recover the
// unique compressor length from its regression and omit that allowance.
async function signedDataFee(rpc, wire) {
  const abi = new ethers.utils.Interface(['function getL1GasUsed(bytes)']);
  const data = abi.encodeFunctionData('getL1GasUsed', [wire]);
  const gas = BigInt(await rpc('eth_call', {to: '0x420000000000000000000000000000000000000f', data}, 'latest'));
  const scaled = size => {
    const value = size * 836500n - 42585600n;
    return value > 100000000n ? value : 100000000n;
  };
  const bytes = BigInt(ethers.utils.arrayify(wire).length);
  const matches = [];
  for (let n = 1n; n <= bytes + (bytes + 31n) / 32n; n++) {
    if (scaled(n + 68n) * 16n / 1000000n === gas) matches.push(n);
  }
  assert.equal(matches.length, 1);
  return scaled(matches[0]) * 16000000001n / 1000000000000n;
}

async function submitSigned({wallet, verifier, captured}, rpc, block) {
  let phase = 'sign';
  try {
    const {preparation, unsigned} = captured;
    const {result, funding, fees} = preparation;
    const caller = wallet.address.toLowerCase();
    const chain = unsigned.chainId;
    const op = chain !== 56;
    const time = Number(BigInt(block.timestamp_ms) / 1000n);
    const attributes = op ? jovianDeposit(time) : {deposit: null, deposit_hash: null};
    const sign = async (fields, signer = wallet) => {
      const signed_transaction = await signer.signTransaction(fields);
      return {signed_transaction, transaction_hash: keccak256(signed_transaction)};
    };
    const signed = await sign(unsigned);
    const request = {
      preparation: {result, fees, funding}, preparation_hash: result.preparation_hash,
      chain_id: chain, caller, gas_used: Number(fees.gas_limit), base_fee_per_gas: funding.base_fee_per_gas,
      block_time: time, ...attributes, ...signed,
    };
    const check = patch => JSON.parse(execFileSync(verifier, [], {
      input: JSON.stringify({...request, ...patch}), timeout: 15000, encoding: 'utf8',
      stdio: ['pipe', 'pipe', 'pipe'],
    }));
    const rejected = {};
    const reject = (name, patch, expected = 'EVM_PREPARATION_SIGNED_MISMATCH') => {
      phase = 'reject-' + name;
      const response = check(patch);
      assert.equal(response.ok, false);
      assert.equal(response.error, expected);
      rejected[name] = response.error;
    };
    reject('wrongSigner', await sign(unsigned, ethers.Wallet.createRandom()));
    reject('signedChain', await sign({...unsigned, chainId: chain + 1}));
    reject('signedTarget', await sign({...unsigned, to: caller}));
    reject('transactionHash', {transaction_hash: ethers.constants.HashZero});
    reject('templateHash', {preparation_hash: '0'.repeat(64)}, 'DIRECT_V2_PREPARATION_MISMATCH');
    reject('feeBudget', {preparation: {result, funding, fees: {...fees, max_network_fee: '1'}}}, 'DIRECT_V2_FEE_MISMATCH');
    const deadline = ethers.BigNumber.from('0x' + unsigned.data.slice(-64)).toNumber();
    assert(time > 0 && time <= deadline);
    reject('missingTime', {block_time: 0}, 'DIRECT_V2_DEADLINE');
    reject('expired', {block_time: deadline + 1}, 'DIRECT_V2_DEADLINE');
    if (op) reject('depositHash', {deposit_hash: ethers.constants.HashZero}, 'DIRECT_V2_DEPOSIT_MISMATCH');
    phase = 'before-submit';
    const l1 = op ? await signedDataFee(rpc, signed.signed_transaction) : 0n;
    const operator = gas => op ? gas * 100n + 17n : 0n;
    const maximum = BigInt(fees.gas_limit) * BigInt(fees.max_fee_per_gas) + operator(BigInt(fees.gas_limit)) + l1;
    assert(maximum <= BigInt(result.max_network_fee));
    function verify(patch) {
      const verified = check(patch);
      assert.equal(verified.ok, true);
      assert.equal(verified.transaction_hash, signed.transaction_hash);
      const used = BigInt(patch.gas_used ?? request.gas_used);
      const price = BigInt(patch.base_fee_per_gas ?? request.base_fee_per_gas) + BigInt(fees.max_priority_fee_per_gas);
      const cap = BigInt(fees.max_fee_per_gas);
      const execution = used * (price < cap ? price : cap);
      const amounts = {execution_fee: String(execution), operator_fee: String(operator(used)),
        l1_data_fee: String(l1), gross_charge: String(execution + operator(used) + l1), maximum_funding: String(maximum)};
      for (const [key, value] of Object.entries(amounts)) assert.equal(verified[key], value);
      return {...amounts, gas_units: String(used), base_fee_per_gas: patch.base_fee_per_gas ?? request.base_fee_per_gas};
    }
    const before = verify({});
    phase = 'submit';
    const hash = await rpc('eth_sendRawTransaction', signed.signed_transaction);
    assert.equal(hash, signed.transaction_hash);
    phase = 'settle';
    const receipt = await rpc('eth_getTransactionReceipt', hash);
    const header = await rpc('eth_getBlockByHash', receipt.blockHash, false);
    assert.equal(header.transactions[Number(receipt.transactionIndex)], hash);
    assert.equal(Number(header.timestamp), time);
    const settled = verify({gas_used: Number(receipt.gasUsed), base_fee_per_gas: BigInt(header.baseFeePerGas).toString()});
    assert.equal(BigInt(settled.execution_fee), BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice));
    return {transaction_hash: hash, before, settled, rejected, deposit_hash: attributes.deposit_hash,
      base_fee_per_gas: BigInt(header.baseFeePerGas).toString(), signature_verified: true};
  } catch (e) {
    const line = e.stack?.match(/direct_v2_signed\.cjs:\d+:\d+/)?.[0] ?? '';
    throw new Error('Isolated signed verification failed at ' + phase + ' ' + line);
  }
}

module.exports = {submitSigned};
