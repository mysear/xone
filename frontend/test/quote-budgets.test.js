import test from 'node:test';
import assert from 'node:assert/strict';
import {quoteBudgetText, retryAfterSeconds} from '../src/model.js';

test('quote budgets preserve Router order, unknown codes and candidate counts', () => {
  const quality = {
    budgetExhausted:true,
    candidateSearch:{candidateLimitDropped:3, poolLimitHit:true},
    budgetReasons:['VERIFICATION_DEADLINE','CANDIDATE_LIMIT','SIMULATION_ATTEMPT_DEADLINE','NEW_LIMIT'],
  };
  assert.equal(quoteBudgetText(quality), '方案验证超时 / 候选路线数量上限（截断 3 条） / 单次成本模拟超时 / NEW_LIMIT');
  assert.equal(quoteBudgetText({...quality,budgetExhausted:false}), '');
  assert.equal(quoteBudgetText(undefined), '');
});

test('fee probe overflow reports a route limit without claiming a simulation attempt', () => {
  const quality = {
    budgetExhausted:true, budgetReasons:['FEE_PROBE_PATH_LIMIT'],
    candidateSearch:{executionFeePruning:{reason:'PROBE_PATH_LIMIT', paths:33, pathsLowerBound:true, simulationAttempts:0}},
  };
  assert.equal(quoteBudgetText(quality), '费用探测路线数量上限');
});

for (const [code, label] of [
  ['SIMULATION_BUSY', '成本模拟资源繁忙'],
  ['SBF_SIMULATION_BUSY', 'Solana 成本模拟资源繁忙'],
]) {
  test(`${code} interrupts pricing without implying the plan cap was reached`, () => {
    const costRanking = {simulationRetryable:true, unavailableReasons:{[code]:1}};
    const quality = {
      budgetExhausted:true,
      budgetReasons:[code,'PRICING_INTERRUPTED'],
      costRanking:{...costRanking, simulationBusyCutoff:true, simulationBudgetExhausted:true, costAdjustmentApplied:true},
    };
    assert.equal(quoteBudgetText(quality), `${label} / 成本计价中断`);
    assert.equal(quoteBudgetText({
      budgetExhausted:false, budgetReasons:[],
      costRanking:{...costRanking, simulationBudgetExhausted:false, costAdjustmentApplied:false},
    }), '');
  });
}

test('older Router flags explain truncated quotes without structured reasons', () => {
  assert.equal(quoteBudgetText({
    budgetExhausted:true, traversalBudget:{budgetExhausted:true}, costRanking:{simulationBudgetExhausted:true},
  }), '池状态遍历上限 / 成本模拟预算');
  assert.equal(quoteBudgetText({budgetExhausted:true,budgetReasons:[]}), '计算预算');
});

test('shared search labels cumulative work across bases without treating it as a per-attempt cap', () => {
  const quality = {
    budgetExhausted:true,
    sharedSearch:{
      sharedPrefix:{attempts:2, branchEvaluations:498, branchTruncated:true},
      sharedSuffix:{attempts:2, branchEvaluations:84, branchTruncated:false},
      sharedDag:{attempts:3, branchEvaluations:760, branchTruncated:true,
        integerReplays:125, integerTruncated:true, refinementReplays:72, refinementTruncated:true},
    },
    sharedRefinementDeadlineHit:true,
    budgetReasons:['SHARED_REFINEMENT_DEADLINE','SHARED_BRANCH_LIMIT','SHARED_DAG_INTEGER_LIMIT','SHARED_DAG_REFINEMENT_LIMIT'],
  };
  const expected = '共享路线优化超时 / 共享分支评估上限（前缀累计 498 次、路径图累计 760 次）' +
    ' / 共享路径图整数枚举上限（累计 125 次） / 共享路径图精调上限（累计 72 次）';
  assert.equal(quoteBudgetText(quality), expected);
  assert.equal(quoteBudgetText({...quality, budgetReasons:[]}), expected);
  assert.equal(quoteBudgetText({...quality, budgetExhausted:false}), '');
  assert.equal(quoteBudgetText({budgetExhausted:true, budgetReasons:['SHARED_BRANCH_LIMIT']}), '共享分支评估上限');
});

test('Retry-After accepts whole seconds and defaults to a short cooldown', () => {
  assert.equal(retryAfterSeconds('60'), 60);
  assert.equal(retryAfterSeconds('003'), 3);
  for (const header of [null, '', '0', '-2', '+4', '1.5', '2e3', '5s', '9999999999999999999']) {
    assert.equal(retryAfterSeconds(header), 1);
  }
});
