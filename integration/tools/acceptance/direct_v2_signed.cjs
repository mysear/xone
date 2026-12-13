'use strict';

// Keys and raw bytes remain in memory. Only the verifier's stdin and the
// in-process VM see signed payloads. Never forward child/VM diagnostics.
const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const {canonicalHash} = require('./direct_v2_rpc.cjs');
const {checkRevertNegatives} = require('./direct_v2_revert.cjs');
const {checkSettlementNegatives} = require('./direct_v2_settlement.cjs');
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

async function submitSigned({wallet, verifier, captured}, rpc, block, state, revoke, {inputBudget, ...context}) {
  let phase = 'sign';
  try {
    const {preparation, unsigned} = captured;
    const {result, funding, fees} = preparation;
    const {preparation_hash, ...commitment} = result;
    const policy = commitment.allowance_policy;
    assert.equal(canonicalHash(commitment), preparation_hash);
    assert.equal(policy.token, funding.sell_token);
    assert(['DECREMENT', 'PRESERVE_MAX'].includes(policy.mode));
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
    // A valid policy switch must fail against the retained hash. Malformed or
    // misdirected policies must fail even when their hash is self-consistent.
    function rejectPolicy(name, changed, rehash = false) {
      const data = {...commitment, allowance_policy: changed};
      const digest = rehash ? canonicalHash(data) : preparation_hash;
      reject(name, {preparation_hash: digest,
        preparation: {result: {...data, preparation_hash: digest}, funding, fees}}, 'DIRECT_V2_PREPARATION_MISMATCH');
    }
    rejectPolicy('allowanceMode', {...policy, mode: policy.mode === 'PRESERVE_MAX' ? 'DECREMENT' : 'PRESERVE_MAX'});
    if (chain === 8453 && funding.allowance === ethers.constants.MaxUint256.toString()) {
      const usdc = policy.token === '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913';
      assert.equal(policy.mode, usdc ? 'DECREMENT' : 'PRESERVE_MAX');
      rejectPolicy('runtimeAllowanceMode', {...policy, mode: usdc ? 'PRESERVE_MAX' : 'DECREMENT'}, true);
    }
    const code = policy.code_sha256;
    rejectPolicy('allowanceCode', {...policy, code_sha256: (code.startsWith('0') ? '1' : '0') + code.slice(1)});
    rejectPolicy('allowanceMissing', undefined, true);
    rejectPolicy('allowanceToken', {...policy, token: unsigned.to}, true);
    rejectPolicy('allowanceUnknown', {...policy, mode: 'UNKNOWN'}, true);
    rejectPolicy('allowanceShortCode', {...policy, code_sha256: code.slice(1)}, true);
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
    function verify(patch, verified = check(patch)) {
      assert.equal(verified.ok, true);
      assert.equal(verified.transaction_hash, signed.transaction_hash);
      assert.equal(verified.allowance_mode, policy.mode);
      const used = BigInt(patch.gas_used ?? request.gas_used);
      const price = BigInt(patch.base_fee_per_gas ?? request.base_fee_per_gas) + BigInt(fees.max_priority_fee_per_gas);
      const cap = BigInt(fees.max_fee_per_gas);
      const execution = used * (price < cap ? price : cap);
      const amounts = {execution_fee: String(execution), operator_fee: String(operator(used)),
        l1_data_fee: String(l1), gross_charge: String(execution + operator(used) + l1), maximum_funding: String(maximum)};
      for (const [key, value] of Object.entries(amounts)) assert.equal(verified[key], value);
      if (patch.revert) {
        assert.equal(verified.status, 'REVERTED');
        assert.equal(verified.spent, '0');
        assert.equal(verified.received, '0');
        assert.equal(verified.expired, patch.block_time > deadline);
        assert.equal(verified.native_debit, amounts.execution_fee);
      }
      return {...amounts, gas_units: String(used), base_fee_per_gas: patch.base_fee_per_gas ?? request.base_fee_per_gas};
    }
    const before = verify({});
    const head = () => rpc('eth_getBlockByNumber', 'latest', false);
    const original = await head();
    async function balances(header) {
      const {number, hash} = header;
      const tokens = await state(number);
      const native = BigInt(await rpc('eth_getBalance', caller, number));
      const nonce = BigInt(await rpc('eth_getTransactionCount', caller, number));
      assert.equal((await rpc('eth_getBlockByNumber', number, false)).hash, hash);
      const values = Object.entries({...tokens, native, nonce}).map(([k, v]) => [k, String(v)]);
      return {...Object.fromEntries(values), blockHash: hash};
    }
    const initial = await balances(original);
    assert.equal(initial.payer, funding.token_balance);
    assert.equal(initial.allowance, funding.allowance);
    assert(BigInt(initial.allowance) > 0n);
    async function reverted(expired) {
      phase = expired ? 'expired' : 'revoked';
      const snapshot = await rpc('evm_snapshot');
      try {
        if (expired) await rpc('evm_mine', deadline + 1);
        else await revoke();
        const parent = await head();
        const before = await balances(parent);
        assert.deepEqual(before, {...initial, blockHash: parent.hash, allowance: expired ? initial.allowance : '0'});
        const hash = await rpc('eth_sendRawTransaction', signed.signed_transaction);
        assert.equal(hash, signed.transaction_hash);
        const receipt = await rpc('eth_getTransactionReceipt', hash);
        const block = await head();
        const transaction = await rpc('eth_getTransactionByHash', hash);
        const after = await balances(block);
        assert.equal(block.parentHash, parent.hash);
        assert.deepEqual(block.transactions, [hash]);
        assert.equal(receipt.status, '0x0');
        assert.deepEqual(receipt.logs, []);
        assert.equal(Number(block.timestamp) > deadline, expired);
        const debit = BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice);
        assert(debit > 0n);
        assert.deepEqual(after, {...before, blockHash: block.hash, nonce: String(BigInt(before.nonce) + 1n),
          native: String(BigInt(before.native) - debit)});
        const patch = {gas_used: Number(receipt.gasUsed), block_time: Number(block.timestamp),
          base_fee_per_gas: BigInt(block.baseFeePerGas).toString(),
          revert: {receipt, block, parent, transaction, before, after}};
        const revertFees = verify(patch);
        assert.equal(revertFees.execution_fee, String(debit));
        const rejected = checkRevertNegatives(check, patch);
        // A finite approval does not distinguish the two modes. If the
        // parent instead has a max approval, its runtime policy must match.
        const max = ethers.constants.MaxUint256.toString();
        if (chain === 8453 && funding.allowance !== max) {
          const mode = policy.mode === 'PRESERVE_MAX' ? 'DECREMENT' : 'PRESERVE_MAX';
          const data = {...commitment, allowance_policy: {...policy, mode}};
          const digest = canonicalHash(data);
          const changed = {...patch, preparation_hash: digest,
            preparation: {result: {...data, preparation_hash: digest}, funding, fees}};
          assert.equal(check(changed).ok, true);
          const revert = {...patch.revert, before: {...before, allowance: max}, after: {...after, allowance: max}};
          verify({...patch, revert});
          const response = check({...changed, revert});
          assert.equal(response.ok, false);
          assert.equal(response.error, 'DIRECT_V2_REVERT_MISMATCH');
          rejected.parentMaxAllowanceMode = response.error;
        }
        // Never serialize the transaction or the signed verifier input.
        return {transaction_hash: hash, status: receipt.status, expired, block_time: patch.block_time,
          setup: expired ? 'MINE_AFTER_DEADLINE' : 'CLEAR_TEST_ALLOWANCE_SLOT',
          spent: '0', received: '0', log_count: receipt.logs.length, before, after,
          native_debit: String(debit), effective_gas_price: String(BigInt(receipt.effectiveGasPrice)),
          fees: revertFees, rejected};
      } finally {
        assert.equal(await rpc('evm_revert', snapshot), true);
        assert.deepEqual(await balances(await head()), initial);
        assert.equal(await rpc('eth_getTransactionReceipt', signed.transaction_hash), null);
      }
    }
    const reverts = {expired: await reverted(true), revoked: await reverted(false)};
    phase = 'submit';
    const hash = await rpc('eth_sendRawTransaction', signed.signed_transaction);
    assert.equal(hash, signed.transaction_hash);
    phase = 'settle';
    const receipt = await rpc('eth_getTransactionReceipt', hash);
    const header = await rpc('eth_getBlockByHash', receipt.blockHash, false);
    assert.equal(receipt.status, '0x1');
    assert.equal(header.parentHash, original.hash);
    assert.deepEqual(header.transactions, [hash]);
    assert.equal(Number(header.timestamp), time);
    const transaction = await rpc('eth_getTransactionByHash', hash);
    const after = await balances(header);
    const patch = {gas_used: Number(receipt.gasUsed), block_time: Number(header.timestamp),
      base_fee_per_gas: BigInt(header.baseFeePerGas).toString(),
      settlement: {...context, receipt, block: header, parent: original, transaction, before: initial, after}};
    const verified = check(patch);
    const settled = verify(patch, verified);
    const spent = BigInt(initial.payer) - BigInt(after.payer);
    const received = BigInt(after.recipient) - BigInt(initial.recipient);
    const debit = BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice);
    const budget = BigInt(inputBudget);
    assert(spent > 0n && spent <= budget && received > 0n);
    const preserved = policy.mode === 'PRESERVE_MAX' && initial.allowance === ethers.constants.MaxUint256.toString();
    assert.equal(BigInt(initial.allowance) - BigInt(after.allowance), preserved ? 0n : spent);
    assert.equal(after.heldIn, initial.heldIn);
    assert.equal(after.heldOut, initial.heldOut);
    assert.equal(verified.status, 'SETTLED');
    assert.equal(verified.spent, String(spent));
    assert.equal(verified.received, String(received));
    assert.equal(verified.unused_budget, String(budget - spent));
    assert.equal(verified.remaining_allowance, after.allowance);
    assert.equal(verified.payer_balance_after, after.payer);
    assert.equal(verified.recipient_balance_after, after.recipient);
    assert.equal(verified.pool_fee, String(BigInt(initial.poolIn) + spent - BigInt(after.poolIn)));
    assert.equal(verified.native_debit, String(debit));
    assert.equal(settled.execution_fee, String(debit));
    assert.equal(BigInt(initial.native) - BigInt(after.native), debit);
    assert.equal(BigInt(after.nonce), BigInt(initial.nonce) + 1n);
    phase = 'settlement-negatives';
    const failures = checkSettlementNegatives(check, patch, budget);
    // Retain logs and balance evidence without the signed transaction or its signature fields.
    const settlement = {transaction_hash: hash, status: receipt.status, block_time: patch.block_time,
      block_number: header.number, parent_hash: header.parentHash, before: initial, after,
      spent: verified.spent, received: verified.received, unused_budget: verified.unused_budget,
      allowance_mode: verified.allowance_mode, remaining_allowance: verified.remaining_allowance,
      payer_balance_after: verified.payer_balance_after,
      recipient_balance_after: verified.recipient_balance_after,
      pool_fee: verified.pool_fee, fee_recipient: context.fee_recipient,
      native_debit: verified.native_debit, effective_gas_price: String(BigInt(receipt.effectiveGasPrice)),
      logs: receipt.logs, logs_bloom: receipt.logsBloom, rejected: failures};
    return {transaction_hash: hash, allowance_policy: policy, before, settled, settlement, rejected, reverts, deposit_hash: attributes.deposit_hash,
      base_fee_per_gas: BigInt(header.baseFeePerGas).toString(), signature_verified: true};
  } catch (e) {
    const line = e.stack?.match(/direct_v2_(?:signed|revert|settlement)\.cjs:\d+:\d+/)?.[0] ?? '';
    const label = /_(?:revert|settlement)\./.test(line) && /^[A-Za-z0-9]{1,24}(?:\.[A-Za-z0-9]{1,32})?$/.test(e.message)
      ? ' ' + e.message : '';
    throw new Error('Isolated signed verification failed at ' + phase + ' ' + line + label);
  }
}

module.exports = {submitSigned};
