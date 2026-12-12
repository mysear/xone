import test from 'node:test';
import assert from 'node:assert/strict';
import {quoteFundingRows, quoteFeesMatch, quoteFeeRows} from '../src/model.js';

function sample() {
  const binding = '2'.repeat(64);
  return {planHash: 'selected', chainKey: 'evm:1337', quality: {costRanking: {
    selectedPlanHash: 'selected', costAdjustmentApplied: true,
    selectedExecution: {bindingHash: binding, authority: 'PROVIDED_LOCAL_STATE', verification: {success: true}, transaction: {from: 'payer'}}
  }}, costs: {bindingHash: binding, selectedPlanHash: 'selected', chainKey: 'evm:1337', nativeUnit: 'EVM_NATIVE_ATOMS',
    chainFeeCompleteness: 'LOCAL_EVM_ONLY', payerNetNativeDebit: '9', nativeFunding: {bindingHash: binding, payer: 'payer',
      wrappedPrincipalNative: '99999999999999999999', totalNetDebitNative: '100000000000000000008',
      minimumOpeningBalanceNative: '100000000000000000123', sourceBalanceNative: '200000000000000000000'}}};
}

test('selected quote displays principal, network fee and reserve as exact wei', () => {
  const q = sample();
  const rows = Object.fromEntries(quoteFundingRows(q));
  assert.equal(rows['包装本金'], '99999999999999999999 wei');
  assert.equal(rows['付款人网络费（本地仿真）'], '9 wei');
  assert.equal(rows['执行所需最低起始余额'], '100000000000000000123 wei');
  q.quality.costRanking.costAdjustmentApplied = false;
  assert.equal(Object.fromEntries(quoteFundingRows(q))['报价排序依据'], '按毛额比较');
  assert.deepEqual(quoteFundingRows({}), []);
});

test('stale binding, impossible funding or lossy JSON numbers withhold amounts', () => {
  for (const mutate of [q => { q.planHash = 'old'; }, q => { q.costs.nativeFunding.bindingHash = 'foreign'; },
    q => { q.costs.nativeFunding.totalNetDebitNative = '4'; }, q => { q.costs.payerNetNativeDebit = 9; }]) {
    const q = sample(); mutate(q);
    assert.deepEqual(quoteFundingRows(q), [['资金估算', '所选路线的费用证据不一致']]);
  }
});

test('native swaps separate consumed principal from the network debit', () => {
  const q = sample();
  const funding = q.costs.nativeFunding;
  q.consumedIn = funding.wrappedPrincipalNative;
  delete funding.wrappedPrincipalNative;
  Object.assign(funding,{scope:'DECLARED_NATIVE_VALUE_EVM_OPERATIONS',
    swapPrincipalNative:q.consumedIn, networkFeeDebitNative:'9'});
  const rows = Object.fromEntries(quoteFundingRows(q));
  assert.equal(rows['兑换本金'], q.consumedIn + ' wei');
  assert.equal(rows['包装本金'], undefined);
  assert.equal(rows['付款人网络费（本地仿真）'], '9 wei');
  funding.networkFeeDebitNative = '8';
  assert.equal(quoteFundingRows(q)[0][0],'资金估算');
});

test('verified execution gas and the local payer debit retain distinct bindings', () => {
  const q = sample(), fields = {kind:'EXACT_OUT',caller:'payer'};
  Object.assign(q,{kind:fields.kind,feeAdjustedAmount:null,netSellAmountEstimate:null,
    unavailableReason:'AUTHORIZED_TOKEN_PRICE_UNAVAILABLE',
    verification:{level:'VERIFIED',success:true,planHash:q.planHash}});
  const ranking = q.quality.costRanking;
  ranking.costAdjustmentApplied = false;
  ranking.selectedExecution.costs = structuredClone(q.costs);
  Object.assign(q.costs,{chainFeeCompleteness:'VERIFIED_EVM_EXECUTION_ONLY',gasNative:'15',
    feeBreakdown:[{kind:'EVM_EXECUTION',amountNative:'15'}],
    sourceEvidence:{kind:'CANONICAL_RPC_SIMULATED_EXECUTION',planHash:q.planHash,nodeEvidenceHash:'b'.repeat(64)}});
  assert.ok(quoteFeesMatch(fields,q));
  const rows = Object.fromEntries([...quoteFeeRows(q), ...quoteFundingRows(q)]);
  assert.equal(rows['节点仿真执行费'],'15 wei');
  assert.equal(rows['付款人网络费净支出（本地仿真，含执行费）'],'9 wei');
  assert.equal(rows['付款人预计原币支出'],'100000000000000000008 wei');
  for (const change of [
    quote => {quote.costs.sourceEvidence.nodeEvidenceHash = 'missing';},
    quote => {quote.costs.sourceEvidence.planHash = 'other';},
    quote => {quote.costs.gasNative = '9';},
    quote => {quote.quality.costRanking.selectedExecution.costs.nativeFunding.payer = 'other';},
    quote => {quote.quality.costRanking.selectedExecution.costs.payerNetNativeDebit = '15';}
  ]) {
    const changed = structuredClone(q);
    change(changed);
    assert.equal(quoteFeesMatch(fields,changed),false);
    assert.equal(quoteFundingRows(changed)[0][0],'资金估算');
  }
});
