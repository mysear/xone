'use strict';

// Each mutation starts from the same mined branch. Keep the signed request in
// the caller's closure and retain only known, value-free verifier errors.
const assert = require('node:assert/strict');
const next = hex => '0x' + (BigInt(hex) + 1n).toString(16);
const flip = hex => hex.slice(0, -1) + (hex.endsWith('0') ? '1' : '0');
// Stay in range even for a uint256-max budget or the last usable nonce.
const different = n => n === 0n ? 1n : n - 1n;

function checkRevertNegatives(check, patch) {
  const {revert, ...measurement} = patch;
  const {receipt, block, parent, transaction, before, after} = revert;
  const rejected = {};
  function reject(name, test, expected = ['DIRECT_V2_REVERT_MISMATCH']) {
    const response = check(test);
    assert(response.ok === false && expected.includes(response.error), name);
    rejected[name] = response.error;
  }
  function change(group, fields) {
    for (const [key, value] of Object.entries(fields)) {
      const replacement = {...revert[group], [key]: value};
      reject(group + '.' + key, {...patch, revert: {...revert, [group]: replacement}});
    }
  }

  change('receipt', {
    status: '0x1', transactionHash: flip(receipt.transactionHash), transactionIndex: '0x1',
    blockHash: flip(receipt.blockHash), blockNumber: next(receipt.blockNumber),
    from: flip(receipt.from), to: flip(receipt.to),
    gasUsed: next(receipt.gasUsed), cumulativeGasUsed: next(receipt.cumulativeGasUsed),
    effectiveGasPrice: next(receipt.effectiveGasPrice),
    logs: [{address: receipt.to, topics: [], data: '0x'}], logsBloom: flip(receipt.logsBloom),
  });
  change('block', {
    hash: flip(block.hash), parentHash: flip(block.parentHash), timestamp: next(block.timestamp),
    number: next(block.number), baseFeePerGas: next(block.baseFeePerGas), gasUsed: next(block.gasUsed),
    transactions: [transaction.hash, flip(transaction.hash)],
  });
  change('parent', {hash: flip(parent.hash), number: next(parent.number)});
  const opposite = BigInt(transaction.v) === 0n ? '0x1' : '0x0';
  change('transaction', {
    hash: flip(transaction.hash), input: flip(transaction.input),
    nonce: '0x' + different(BigInt(transaction.nonce)).toString(16),
    r: flip(transaction.r), s: flip(transaction.s), v: opposite, yParity: opposite,
  });
  change('before', {blockHash: flip(before.blockHash)});
  change('after', {blockHash: flip(after.blockHash)});
  for (const key of ['payer', 'recipient', 'poolIn', 'poolOut', 'heldIn', 'heldOut',
    'allowance', 'native', 'nonce']) {
    change('after', {[key]: String(different(BigInt(after[key])))});
  }

  reject('signedBytes', {...patch, signed_transaction: '0x02'}, ['EVM_PREPARATION_SIGNED_MISMATCH']);
  reject('preparationHash', {...patch, preparation_hash: '0'.repeat(64)}, ['DIRECT_V2_PREPARATION_MISMATCH']);
  // Removing the receipt must never let an expired transaction pass the
  // pre-submission endpoint, even if its signature and fee inputs are valid.
  if (BigInt(block.timestamp) > BigInt('0x' + transaction.input.slice(-64))) {
    reject('expiryBypass', measurement, ['DIRECT_V2_DEADLINE']);
  }
  return rejected;
}

module.exports = {checkRevertNegatives};
