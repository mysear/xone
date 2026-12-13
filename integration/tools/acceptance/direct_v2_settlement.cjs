'use strict';

const assert = require('node:assert/strict');
const next = hex => '0x' + (BigInt(hex) + 1n).toString(16);
const flip = hex => hex.slice(0, -1) + (hex.endsWith('0') ? '1' : '0');
// Keep changed values representable, including a fully funded uint256 account.
const different = value => String(BigInt(value) === 0n ? 1n : BigInt(value) - 1n);

function checkSettlementNegatives(check, patch, budget, emitsApproval) {
  const {settlement} = patch;
  const {receipt, block, parent, transaction, before, after} = settlement;
  const rejected = {};
  function reject(name, fields, expected = 'DIRECT_V2_SETTLEMENT_MISMATCH') {
    const response = check({...patch, ...fields});
    // Never include the request, transaction or verifier diagnostics in errors.
    assert(response.ok === false && response.error === expected, name);
    rejected[name] = expected;
  }
  function change(group, fields) {
    for (const [key, value] of Object.entries(fields)) {
      const changed = {...settlement[group], [key]: value};
      reject(group + '.' + key, {settlement: {...settlement, [group]: changed}});
    }
  }
  reject('dualEvidence', {revert: {receipt, block, parent, transaction, before, after}},
    'INVALID_DIRECT_V2_REVIEW');
  change('receipt', {
    status: '0x0', transactionHash: flip(receipt.transactionHash), transactionIndex: '0x1',
    blockHash: flip(receipt.blockHash), blockNumber: next(receipt.blockNumber),
    from: flip(receipt.from), to: flip(receipt.to), gasUsed: next(receipt.gasUsed),
    cumulativeGasUsed: next(receipt.cumulativeGasUsed), effectiveGasPrice: next(receipt.effectiveGasPrice),
    logsBloom: flip(receipt.logsBloom), logs: [],
  });
  // Matching header and receipt blooms must still agree with the actual logs.
  const logsBloom = flip(receipt.logsBloom);
  reject('sharedBloom', {settlement: {...settlement,
    receipt: {...receipt, logsBloom}, block: {...block, logsBloom}}});
  change('block', {
    hash: flip(block.hash), parentHash: flip(block.parentHash), number: next(block.number),
    timestamp: next(block.timestamp), baseFeePerGas: next(block.baseFeePerGas),
    gasUsed: next(block.gasUsed), transactions: [transaction.hash, flip(transaction.hash)],
  });
  change('parent', {hash: flip(parent.hash), number: next(parent.number)});
  change('transaction', {
    hash: flip(transaction.hash), input: flip(transaction.input), gasPrice: next(transaction.gasPrice),
    nonce: next(transaction.nonce), r: flip(transaction.r), s: flip(transaction.s),
    yParity: BigInt(transaction.v) === 0n ? '0x1' : '0x0',
  });
  for (const group of ['before', 'after']) {
    const snapshot = settlement[group];
    change(group, {blockHash: flip(snapshot.blockHash)});
    for (const key of ['payer', 'recipient', 'poolIn', 'poolOut', 'heldIn', 'heldOut',
      'allowance', 'native', 'nonce']) {
      change(group, {[key]: different(snapshot[key])});
    }
  }
  // An unchanged approval and a spent-down approval are never interchangeable.
  const spent = BigInt(before.payer) - BigInt(after.payer);
  const opposite = before.allowance === after.allowance
    ? String(BigInt(before.allowance) - spent) : before.allowance;
  reject('wrongAllowanceDebit', {settlement: {...settlement, after: {...after, allowance: opposite}}});
  // Preserve the observed delta while replacing the authenticated funding.
  const max = (1n << 256n) - 1n;
  for (const key of ['payer', 'allowance']) {
    const start = BigInt(before[key]), end = BigInt(after[key]);
    function replace(name, value) {
      reject(name + '.' + key, {settlement: {...settlement,
        before: {...before, [key]: String(value)}, after: {...after, [key]: String(value - (start - end))}}});
    }
    if (start < max || end > 0n) replace('shifted', start < max ? start + 1n : start - 1n);
    if (start !== budget) replace('budgetAsFunding', budget);
  }
  // Keep token totals unchanged while moving the executor's funds to a user.
  for (const [held, user] of [['heldIn', 'payer'], ['heldOut', 'recipient']]) {
    if (BigInt(after[held]) > 0n && BigInt(after[user]) < max) {
      reject('diverted.' + held, {settlement: {...settlement, after: {...after,
        [held]: String(BigInt(after[held]) - 1n), [user]: String(BigInt(after[user]) + 1n)}}});
    }
  }
  const {pool, plan, executor_sha256} = settlement;
  change('pool', {
    reserve0: different(pool.reserve0), reserve1: different(pool.reserve1),
    fee_numerator: pool.fee_numerator + 1, fee_denominator: pool.fee_denominator + 1,
  });
  change('plan', {plan: {...plan.plan, plan_hash: flip(plan.plan.plan_hash)}});
  if (plan.kind === 'EXACT_OUT') {
    const {allocation} = plan.plan;
    const changed = {...allocation, input_budget: different(allocation.input_budget)};
    reject('plan.inputBudget', {settlement: {...settlement,
      plan: {...plan, plan: {...plan.plan, allocation: changed}}}});
  }
  reject('executorHash', {settlement: {...settlement, executor_sha256: flip(executor_sha256)}});
  reject('feeRecipient', {settlement: {...settlement,
    fee_recipient: settlement.fee_recipient ? flip(settlement.fee_recipient) : receipt.from}});

  // Retain the exact bloom: permute emitters, topics or rows, or edit only
  // unindexed data. Reindex reordered rows so the event sequence itself matters.
  const {logs} = receipt;
  assert(logs.length >= 4);
  function checkLogs(name, rows) {
    reject(name, {settlement: {...settlement, receipt: {...receipt, logs: rows}}});
  }
  function edit(i, name, fields) {
    const rows = logs.slice();
    rows[i] = {...rows[i], ...fields};
    checkLogs('log' + i + '.' + name, rows);
  }
  const [first, second, ...rest] = logs;
  checkLogs('reordered', [{...second, logIndex: first.logIndex}, {...first, logIndex: second.logIndex}, ...rest]);
  const output = emitsApproval ? 2 : 1;
  assert.notEqual(first.address, logs[output].address);
  checkLogs('emitters', logs.map((row, i) => i === 0 ? {...row, address: logs[output].address}
    : i === output ? {...row, address: first.address} : row));
  // Archived BSC USDT alone emits Approval, immediately after Transfer.
  const approval = {...first, topics: [
    '0x8c5be1e5ebec7d5bd14f71427d1e84f3dd0314c0f7b2291e5b200ac8c7c3b925',
    first.topics[1], '0x' + transaction.to.slice(2).padStart(64, '0')],
    data: '0x' + BigInt(after.allowance).toString(16).padStart(64, '0')};
  checkLogs('forgedApproval', [approval, ...logs.map(row => ({...row, logIndex: next(row.logIndex)}))]);
  const approvals = logs.filter(row => row.topics[0] === approval.topics[0]);
  assert.equal(approvals.length, emitsApproval ? 1 : 0);
  if (emitsApproval) {
    assert.deepEqual(second, {...approval, logIndex: second.logIndex});
    checkLogs('missingApproval', [first, ...rest.map((row, i) => ({...row, logIndex: logs[i + 1].logIndex}))]);
    edit(1, 'spender', {topics: [approval.topics[0], approval.topics[1], first.topics[2]]});
  }
  const last = logs.at(-1);
  checkLogs('signatures', [{...first, topics: [last.topics[0], ...first.topics.slice(1)]},
    ...logs.slice(1, -1), {...last, topics: [first.topics[0], ...last.topics.slice(1)]}]);
  checkLogs('duplicate', [...logs, {...first, logIndex: next(logs.at(-1).logIndex)}]);
  for (const [key, value] of Object.entries({
    removed: true, logIndex: next(first.logIndex), transactionIndex: '0x1',
    transactionHash: flip(first.transactionHash), blockHash: flip(first.blockHash),
    blockNumber: next(first.blockNumber),
  })) edit(0, key, {[key]: value});
  for (const [i, {topics, data}] of logs.entries()) {
    if (topics.length >= 3 && topics[1] !== topics[2]) {
      edit(i, 'indexed', {topics: [topics[0], topics[2], topics[1], ...topics.slice(3)]});
    }
    assert(/^0x(?:[\da-fA-F]{64})+$/.test(data));
    for (let end = 66, word = 0; end <= data.length; end += 64, word++) {
      edit(i, 'data' + word, {data: flip(data.slice(0, end)) + data.slice(end)});
    }
  }
  return rejected;
}

module.exports = {checkSettlementNegatives};
