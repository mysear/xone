import test from 'node:test';
import assert from 'node:assert/strict';
import {quoteFeesMatch, quoteFeeRows} from '../src/model.js';

const fields = {kind:'EXACT_IN', sellToken:'A', buyToken:'B'};
const at = 1700000000000;
function sample(out = false) {
  const consumedIn = String((1n << 256n) - 1n), grossBuyAmount = '5';
  const baseAtoms = out ? consumedIn : grossBuyAmount;
  const signedAmountAtoms = out ? String((1n << 256n) + 6n) : '-2';
  const objective = {token:out ? 'A' : 'B', signedAmountAtoms, feeAtoms:'7', chainFeeCompleteness:'LOCAL_EVM_ONLY'};
  const snapshotRef = {block:{chain_key:'evm:1337',hash:'block'},canonical_epoch:1};
  const sourceEvidence = {kind:'SAME_SELECTED_PLAN_LOCAL_EXECUTION',planHash:'plan', quoteViewId:'view', bindingHash:'binding', snapshotRef};
  return {
    ...sourceEvidence, kind:out ? 'EXACT_OUT' : 'EXACT_IN', chainKey:'evm:1337', consumedIn, grossBuyAmount,
    unavailableReason:'COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE',
    [out ? 'netSellAmountEstimate' : 'netBuyAmountEstimate']:null,
    feeAdjustedAmount:{...objective, baseAtoms, rankingApplied:true, valuationTimestampMs:at},
    quality:{costRanking:{costAdjustmentApplied:true}},
    costs:{
      sourceEvidence, rankingObjective:objective, chainFeeCompleteness:objective.chainFeeCompleteness,
      quoteRankingApplied:true, deductedFromQuoteOutput:false, chainKey:'evm:1337',
      bindingHash:'binding', nativeUnit:'EVM_NATIVE_ATOMS', payerNetNativeDebit:'4',
      transactionEconomics:{
        actualInput:consumedIn, actualOutput:grossBuyAmount, buyPrice:{token:'B'}, sellPrice:{token:'A'},
        valuationTimestampMs:at, bindingHash:'binding', deductedFromQuoteOutput:false,
        buyTokenFee:'7', sellTokenFee:'7', payerNetNativeDebit:'4',
      },
    },
  };
}

test('partial objectives preserve negative output and over-uint256 input without changing settlement', () => {
  for (const out of [false,true]) {
    const q = sample(out);
    const request = {...fields, kind:q.kind};
    assert.ok(quoteFeesMatch(request, q));
    const rows = Object.fromEntries(quoteFeeRows(q));
    assert.match(rows['完整净额'], /尚未覆盖/);
    assert.equal(rows['付款人网络费（本地仿真）'], '4 wei');
    assert.ok(rows['计价币种与时间'].includes(new Date(at).toISOString()));
    assert.ok(rows[out ? '计入网络费的输入估算' : '扣除网络费的输出估算'].includes('= ' + q.feeAdjustedAmount.signedAmountAtoms));
    for (const change of [{feeAtoms:7}, {token:'C'}, {baseAtoms:'1'}, {rankingApplied:false},
      {signedAmountAtoms:'1'}, {valuationTimestampMs:at+1}, {chainFeeCompleteness:'OTHER'}]) {
      assert.equal(quoteFeesMatch(request, {...q,feeAdjustedAmount:{...q.feeAdjustedAmount,...change}}), false);
    }
    assert.equal(quoteFeesMatch(request, {...q,planHash:'other'}), false);
    assert.equal(quoteFeesMatch(request, {...q,snapshotRef:{...q.snapshotRef,canonical_epoch:2}}), false);
    assert.equal(quoteFeesMatch(request, {...q,feeAdjustedAmount:null}), false);
    q.costs.transactionEconomics.deductedFromQuoteOutput = true;
    assert.equal(quoteFeesMatch(request, q), false);
  }
});

test('same-unit Solana fees exclude retained rent and can be disclosed without affecting ranking', () => {
  const q = sample();
  q.chainKey = 'solana:test';
  q.snapshotRef.block.chain_key = q.chainKey;
  q.quality.costRanking.costAdjustmentApplied = false;
  const chainFeeCompleteness = 'PREPARED_MESSAGE_SBF_NETWORK_FEE';
  Object.assign(q.feeAdjustedAmount,{chainFeeCompleteness, rankingApplied:false, valuationTimestampMs:null});
  q.costs = {nativeUnit:'LAMPORTS', networkFeeNative:'7', retainedRentDepositNative:'100',
    sourceEvidence:{planHash:'plan', quoteViewId:'view', feeAtoms:'7', buyToken:'B', snapshotRef:q.snapshotRef},
    chainFeeCompleteness, quoteRankingApplied:false, deductedFromQuoteOutput:false, tokenValuationStatus:'NATIVE_UNIT_IDENTITY'};
  assert.ok(quoteFeesMatch(fields,q));
  assert.equal(Object.fromEntries(quoteFeeRows(q))['消息网络费'],'7 lamports');
  q.costs.networkFeeNative = '107';
  assert.equal(quoteFeesMatch(fields,q),false);
});

test('a missing token price keeps only the known native cost', () => {
  const q = {kind:'EXACT_IN', planHash:'plan', netBuyAmountEstimate:null, feeAdjustedAmount:null,
    verification:{level:'VERIFIED',success:true,planHash:'plan'},
    unavailableReason:'AUTHORIZED_TOKEN_PRICE_UNAVAILABLE',
    costs:{chainFeeCompleteness:'VERIFIED_EVM_EXECUTION_ONLY', gasNative:'123',
      sourceEvidence:{kind:'CANONICAL_RPC_SIMULATED_EXECUTION',planHash:'plan',nodeEvidenceHash:'a'.repeat(64)},
      feeBreakdown:[{kind:'EVM_EXECUTION',amountNative:'123'}]}};
  assert.ok(quoteFeesMatch(fields,q));
  assert.deepEqual(quoteFeeRows(q),[['完整净额','不可用 · 缺少可信的目标币种价格'],['节点仿真执行费','123 wei']]);
  assert.equal(quoteFeesMatch(fields,{...q,netBuyAmountEstimate:'1'}),false);
});
