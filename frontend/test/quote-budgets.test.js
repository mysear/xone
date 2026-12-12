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

test('older Router flags explain truncated quotes without structured reasons', () => {
  assert.equal(quoteBudgetText({
    budgetExhausted:true, traversalBudget:{budgetExhausted:true}, costRanking:{simulationBudgetExhausted:true},
  }), '池状态遍历上限 / 成本模拟预算');
  assert.equal(quoteBudgetText({budgetExhausted:true,budgetReasons:[]}), '计算预算');
});

test('Retry-After accepts whole seconds and defaults to a short cooldown', () => {
  assert.equal(retryAfterSeconds('60'), 60);
  assert.equal(retryAfterSeconds('003'), 3);
  for (const header of [null, '', '0', '-2', '+4', '1.5', '2e3', '5s', '9999999999999999999']) {
    assert.equal(retryAfterSeconds(header), 1);
  }
});
