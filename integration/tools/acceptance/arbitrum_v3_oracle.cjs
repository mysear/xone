'use strict';

const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');

const Q96 = 1n << 96n;
const million = 1_000_000n;
const ceil = (n, d) => (n + d - 1n) / d;

// Both pools start at price 1 with the same liquidity between ticks -600 and
// +600. Use the token deltas of one V3 price step, rounding against the trader.
function swap(amount, reverse, exactOut, fee, liquidity) {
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
  // A 1% move in sqrt price remains strictly inside the initialized boundaries.
  assert(delta > 0n && delta * 100n < Q96, 'outside the one-step fixture range');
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
    const {input,output} = swap(amount,reverse,exactOut,tier,10n ** 12n);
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

function checkSplitRanking({q,sim,req,reverse,sourceFee,candidates,expensive,budget,contention,maxPlans}) {
  assert.equal(sourceFee,20_006_000n);
  assert(['EXACT_IN','EXACT_OUT'].includes(req.mode));
  const exactOut = req.mode === 'EXACT_OUT';
  const amount = BigInt(exactOut ? req.buyAmount : req.sellAmount);
  assert.equal(amount,3_000_000n);
  const {costRanking:ranking,allocationSearch:search} = q.quality;
  assert.equal(search.splitParts,4);
  assert.equal(search.configuredMaxSplits,2);
  assert.equal(ranking.costAdjustmentApplied,true);
  assert.equal(ranking.objective,exactOut ? 'MINIMUM_INPUT_PLUS_CANDIDATE_COST'
    : 'MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST');
  assert.match(q.quality.optimalityClaim,
    /^ARBITRUM_ESTIMATED_FEE_OBJECTIVE_WITHIN_EVALUATED_(ALLOCATIONS|ORDERED_GRID)$/);
  // Finishing exactly at the cap is not by itself an interrupted search.
  const interrupted = ranking.optimizer.interrupted_candidates ?? 0;
  assert(Number.isSafeInteger(interrupted) && interrupted >= 0);
  const truncated = interrupted > 0;
  const busy = contention === 'busy';
  if (contention !== undefined) {
    assert(busy || contention === 'recovered');
    assert(expensive && !budget);
    assert.equal(maxPlans,6);
    assert.equal(interrupted,1);
    assert.equal(ranking.optimizer.priced_candidates,candidates.length);
    assert.equal(ranking.optimizer.unavailable_candidates,0);
    assert.equal(ranking.simulationRetryable,busy);
    assert.equal(ranking.simulationBusyCutoff ?? false,busy);
    assert.equal(ranking.simulationAttemptDeadlineHits,0);
    assert.equal(ranking.simulationDeadlineHit,false);
    assert.deepEqual(ranking.unavailableReasons,busy ? {SIMULATION_BUSY:1} : {MAX_SIMULATION_PLANS:1});
  } else {
    assert.equal(maxPlans,undefined);
  }
  if (budget) assert(truncated, 'one attempt must leave a competing plan unevaluated');
  assert.equal(ranking.maxSimulationPlans,maxPlans ?? (budget ? 1 : 16));
  // Admission failure consumes one attempt but never produces a mined candidate.
  assert.equal(ranking.simulationAttempts,candidates.length + Number(busy));
  assert(ranking.simulationAttempts <= ranking.maxSimulationPlans);
  if (busy) assert(ranking.simulationAttempts < maxPlans);
  else if (truncated) assert.equal(ranking.simulationAttempts,ranking.maxSimulationPlans);
  assert.equal(ranking.unavailableReasons.MAX_SIMULATION_PLANS ?? 0,busy ? 0 : interrupted);
  assert.equal(ranking.simulationBudgetExhausted,truncated);
  assert.equal(q.quality.budgetExhausted,truncated);
  const reason = busy ? 'SIMULATION_BUSY' : 'SIMULATION_LIMIT';
  assert.deepEqual(q.quality.budgetReasons,truncated ? [reason,'PRICING_INTERRUPTED'] : []);
  assert.equal(candidates.length,Object.keys(ranking.candidateExecutions).length);
  const better = (a,b) => exactOut ? BigInt(a) < BigInt(b) : BigInt(a) > BigInt(b);
  const quote = (n,tier) => swap(n,reverse,exactOut,tier,10n ** 9n);
  const gross = ({input,output}) => exactOut ? input : output;
  // Independent pools make leg order immaterial for gross amounts. The two
  // orders need not cost the same, so only rank fees from executed calldata.
  const grid = [0n,1n,2n,3n,4n].map(parts => {
    const low = amount * parts / 4n;
    const high = amount - low;
    const value = (low ? gross(quote(low,500)) : 0n) + (high ? gross(quote(high,3000)) : 0n);
    return {amount500:String(low),gross:String(value)};
  });
  const bestGrid = grid.reduce((a,b) => better(b.gross,a.gross) ? b : a);
  assert(better(bestGrid.gross,grid[0].gross) && better(bestGrid.gross,grid[4].gross));

  const scores = candidates.map(candidate => {
    const {planHash,legs} = candidate;
    assert(legs.length === 1 || legs.length === 2);
    assert.equal(new Set(legs.map(l=>l.fee)).size,legs.length);
    let input = 0n, output = 0n;
    for (const leg of legs) {
      assert([500,3000].includes(leg.fee));
      const expected = quote(BigInt(leg.amount),leg.fee);
      assert.equal(leg.input,String(expected.input));
      assert.equal(leg.output,String(expected.output));
      input += expected.input;
      output += expected.output;
    }
    assert.equal(exactOut ? output : input,amount);
    assert.equal(candidate.input,String(input));
    assert.equal(candidate.output,String(output));
    const gas = expensive && legs.length === 2 ? 1_200_000n : 321n;
    const localWei = BigInt(candidate.gasUnits) * 20_000_000n;
    const posterWei = sourceFee * gas;
    const feeAtoms = ceil(localWei + posterWei,10n ** 10n);
    const net = exactOut ? input + feeAtoms : output - feeAtoms;
    const {costs} = ranking.candidateExecutions[planHash];
    assert.equal(candidate.debit,String(localWei));
    assert.equal(candidate.posterGas,String(gas));
    assert.equal(costs.payerNetNativeDebit,String(localWei));
    assert.equal(costs.l1DataNative,String(posterWei));
    assert.equal(costs.estimatedPayerNetNativeDebit,String(localWei + posterWei));
    return {planHash,amount500:legs.find(l=>l.fee===500)?.amount ?? '0',
      gross:String(gross({input,output})),feeAtoms:String(feeAtoms),net:String(net)};
  });
  const winner = scores.find(s=>s.planHash===q.planHash);
  assert(winner && ranking.selectedPlanHash===q.planHash);
  assert(scores.every(s=>!better(s.net,winner.net)), 'better executed allocation was discarded');
  const selected = candidates.find(c=>c.planHash===q.planHash);
  assert.equal(q.routes.length,selected.legs.length);
  for (const [i,leg] of selected.legs.entries()) {
    assert.equal(q.routes[i].amount_in,leg.input);
    assert.equal(q.routes[i].amount_out,leg.output);
  }
  assert.equal(q.consumedIn,selected.input);
  assert.equal(q.grossBuyAmount,selected.output);
  assert.equal(q.refund,'0');
  assert.equal(sim.costs.payerNetNativeDebit,selected.debit);
  assert.equal(sim.costs.l1DataNative,String(sourceFee*BigInt(selected.posterGas)));
  assert.equal(q.feeAdjustedAmount.baseAtoms,winner.gross);
  assert.equal(q.feeAdjustedAmount.feeAtoms,winner.feeAtoms);
  assert.equal(q.feeAdjustedAmount.signedAmountAtoms,winner.net);
  assert.equal(q.feeAdjustedAmount.token,exactOut ? req.sellToken : req.buyToken);
  if (budget) {
    assert.equal(scores.length,1);
    assert.equal(winner.amount500,String(amount));
  } else {
    // A forced early cutoff need only expose the gross/net reversal.
    if (contention === undefined)
      assert(scores.some(s=>!better(bestGrid.gross,s.gross)), 'missed the grid leader');
    assert(scores.some(s=>s.amount500===String(amount)), 'missing direct baseline');
    assert.equal(selected.legs.length,expensive ? 1 : 2);
    if (expensive) assert.equal(selected.legs[0].fee,500);
    if (contention !== undefined) {
      assert.equal(ranking.optimizer.signed_objective_token_units,winner.net);
      assert.equal(ranking.optimizer.selected_cost_token_units,winner.feeAtoms);
    }
    assert(scores.some((s,i)=>better(winner.net,s.net) &&
      (expensive ? candidates[i].legs.length===2 && better(s.gross,winner.gross)
        : s.amount500===String(amount))));
  }
  return {grid,bestGrid,netWinner:winner.planHash,scores};
}

// Recreate the Rust commitments independently of the frontend, retaining u64
// values parsed as bigint. All object keys in this replay are ASCII.
function digest(value) {
  function encode(v) {
    if (typeof v === 'bigint') return String(v);
    if (typeof v === 'number') assert(Number.isSafeInteger(v));
    if (Array.isArray(v)) return '['+v.map(encode).join(',')+']';
    if (v && typeof v === 'object')
      return '{'+Object.keys(v).sort().map(k=>JSON.stringify(k)+':'+encode(v[k])).join(',')+'}';
    return JSON.stringify(v);
  }
  const canonical = encode(value).replace(/[<>&\u2028\u2029]/g,ch=>
    '\\u'+ch.charCodeAt(0).toString(16).padStart(4,'0'));
  return createHash('sha256').update(canonical).digest('hex');
}

function checkOrderedComparison(q,req,candidates,scores) {
  const ranking = q.quality.costRanking;
  const row = q.quality.orderedSingleRouteComparison;
  const seal = q.costs.sourceEvidence.orderedSingleRouteComparisonHash;
  if (q.routes.length === 1) {
    assert.equal(row,undefined);
    assert.equal(seal,undefined);
    return;
  }
  // Scores use actual Ganache balance changes and receipt gas plus the
  // separately modeled poster debit. Do not pick the reference via the API.
  const exactOut = req.mode === 'EXACT_OUT';
  const byPlan = new Map(candidates.map(c=>[c.planHash,c]));
  const singles = scores.filter(s=>byPlan.get(s.planHash).legs.length===1);
  assert(singles.length>0);
  const best = singles.reduce((a,b)=>
    (exactOut ? BigInt(a.net)<BigInt(b.net) : BigInt(a.net)>BigInt(b.net)) ? a : b);
  const winner = scores.find(s=>s.planHash===q.planHash);
  const delta = BigInt(winner.net)-BigInt(best.net);
  const improvement = exactOut ? -delta : delta;
  assert(improvement>0n);
  const receipt = byPlan.get(best.planHash);
  const execution = ranking.candidateExecutions[best.planHash];
  assert.deepEqual(ranking.selectedExecution,ranking.candidateExecutions[q.planHash]);
  assert.equal(execution.bundleHash,ranking.selectedExecution.bundleHash);
  const {comparisonHash,...body} = row;
  const {plan_hash,...plan} = row.singlePlan;
  assert.equal(digest(body),comparisonHash);
  assert.equal(comparisonHash,seal);
  assert.equal(plan_hash,best.planHash);
  assert.equal(digest(plan),plan_hash);
  assert.deepEqual(plan.context,{chain_key:req.chainKey,caller:req.caller,recipient:req.recipient,
    sell_token:req.sellToken,buy_token:req.buyToken,slippage_bps:req.slippageBps,deadline_ms:q.validity.expiresAtMs});
  assert.deepEqual(plan.snapshot,q.snapshotRef);
  assert.equal(plan.economic_policy_hash,q.economicPolicyHash);
  const {routes} = plan.allocation;
  assert.equal(routes.length,1);
  assert.equal(routes[0].amount_in,receipt.input);
  assert.equal(routes[0].amount_out,receipt.output);
  assert.deepEqual((routes[0].path??routes[0]).edges.map(e=>e.pool_id),[receipt.pool]);
  if (exactOut) {
    assert.equal(plan.allocation.input_budget,req.maxSellAmount);
    assert.equal(plan.allocation.target_output,req.buyAmount);
  } else {
    assert.equal(plan.allocation.sell_amount,req.sellAmount);
    assert.equal(plan.allocation.refund,'0');
  }
  assert.deepEqual(body,{
    scope:'EVALUATED_ORDERED_EVM_SINGLE_ROUTES',mode:req.mode,quoteViewId:q.quoteViewId,
    requestHash:q.requestHash,selectedPlanHash:q.planHash,selectedExecutionHash:digest(ranking.selectedExecution),
    token:exactOut?req.sellToken:req.buyToken,priceBookHash:ranking.priceBookHash,
    publicationRevision:ranking.publicationRevision,singlePlan:row.singlePlan,singlePlanHash:best.planHash,
    singleBindingHash:execution.bindingHash,singleExecutionHash:digest(execution),pools:[receipt.pool],
    input:receipt.input,output:receipt.output,feeAtoms:best.feeAtoms,objectiveAtoms:best.net,
    selectedObjectiveAtoms:winner.net,improvementAtoms:String(improvement),
  });
  assert.equal(ranking.optimizer.best_single_route.selected_improvement_token_units,String(improvement));
  return {singlePlanHash:best.planHash,singleObjectiveAtoms:best.net,selectedObjectiveAtoms:winner.net,
    improvementAtoms:String(improvement),comparisonHash};
}

module.exports = {checkRanking,checkSplitRanking,checkOrderedComparison,swap};
