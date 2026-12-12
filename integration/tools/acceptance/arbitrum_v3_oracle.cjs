'use strict';

const assert = require('node:assert/strict');

const Q96 = 1n << 96n;
const liquidity = 10n ** 12n;
const million = 1_000_000n;
const ceil = (n, d) => (n + d - 1n) / d;

// Both pools start at price 1 with the same liquidity between ticks -600 and
// +600. Use the token deltas of one V3 price step, rounding against the trader.
function swap(amount, reverse, exactOut, fee) {
  const retained = million - BigInt(fee);
  const scaled = liquidity * Q96;
  let next;
  if (exactOut) {
    next = reverse ? ceil(scaled * Q96, scaled - amount * Q96)
      : Q96 - ceil(amount * Q96, liquidity);
  } else {
    const paid = amount * retained / million;
    next = reverse ? Q96 + paid * Q96 / liquidity
      : ceil(scaled * Q96, scaled + paid * Q96);
  }
  const delta = reverse ? next - Q96 : Q96 - next;
  assert(delta > 0n && delta * 10000n < Q96, 'outside the one-step fixture range');
  if (exactOut) {
    const paid = reverse ? ceil(liquidity * delta, Q96) : ceil(scaled * delta, Q96 * next);
    return {input:ceil(paid * million, retained), output:amount};
  }
  const output = reverse ? scaled * delta / (Q96 * next) : liquidity * delta / Q96;
  return {input:amount, output};
}

// baseline is the execution debit of each separately mined local transaction.
// The fixed test price converts 10^10 wei into one token atom in either direction.
function checkRanking({q,sim,req,reverse,fee,expensive,sourceFee,baseline}) {
  assert.equal(sourceFee, 20_006_000n);
  assert.equal(baseline.size, 2);
  assert(['EXACT_OUT','EXACT_IN'].includes(req.mode));
  const exactOut = req.mode === 'EXACT_OUT';
  const amount = BigInt(exactOut ? req.buyAmount : req.sellAmount);
  const ranking = q.quality.costRanking;
  assert.equal(ranking.objective, exactOut ? 'MINIMUM_INPUT_PLUS_CANDIDATE_COST'
    : 'MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST');
  const executions = Object.entries(ranking.candidateExecutions);
  assert.equal(executions.length, 2);
  const candidates = [500,3000].map(tier => {
    const {input,output} = swap(amount,reverse,exactOut,tier);
    const gross = exactOut ? input : output;
    const localWei = BigInt(baseline.get(tier));
    assert(localWei > 0n);
    const posterGas = expensive && tier === 500 ? 250_000n : 321n;
    const posterWei = sourceFee * posterGas;
    const feeAtoms = ceil(localWei + posterWei, 10n ** 10n);
    const net = exactOut ? gross + feeAtoms : gross - feeAtoms;
    // The two gross amounts are distinct. Match by amount independently
    // of the calldata decoder used to submit the Ganache transactions.
    const matched = executions.filter(([,e]) => e.outcome.actual_input_consumed === String(input)
      && e.outcome.actual_buy_amount === String(output));
    assert.equal(matched.length, 1, 'missing or duplicate execution for fee tier ' + tier);
    const [[planHash,{costs}]] = matched;
    assert.equal(costs.payerNetNativeDebit,String(localWei));
    assert.equal(costs.arbitrumFeeEstimate.gasEstimateForL1,String(posterGas));
    assert.equal(costs.l1DataNative,String(posterWei));
    assert.equal(costs.estimatedPayerNetNativeDebit,String(localWei + posterWei));
    return {tier,planHash,input:String(input),output:String(output),localWei:String(localWei),
      posterWei:String(posterWei),feeAtoms:String(feeAtoms),gross:String(gross),net:String(net)};
  });
  const better = (a,b) => exactOut ? BigInt(a) < BigInt(b) : BigInt(a) > BigInt(b);
  const [low,high] = candidates;
  assert(better(low.gross,high.gross), 'expected a strict gross advantage for 500');
  const winner = expensive ? high : low;
  assert(better(winner.net,expensive ? low.net : high.net), 'expected a strict net advantage');
  assert.equal(fee,winner.tier);
  assert.equal(ranking.selectedPlanHash,winner.planHash);
  assert.equal(q.planHash,winner.planHash);
  assert.equal(q.consumedIn,winner.input);
  assert.equal(q.grossBuyAmount,winner.output);
  assert.equal(sim.costs.payerNetNativeDebit,winner.localWei);
  assert.equal(sim.costs.l1DataNative,winner.posterWei);
  assert.equal(q.feeAdjustedAmount.baseAtoms,winner.gross);
  assert.equal(q.feeAdjustedAmount.feeAtoms,winner.feeAtoms);
  assert.equal(q.feeAdjustedAmount.signedAmountAtoms,winner.net);
  assert.equal(q.feeAdjustedAmount.token,exactOut ? req.sellToken : req.buyToken);
  return {grossWinner:low.tier,netWinner:winner.tier,candidates};
}

module.exports = {checkRanking};
