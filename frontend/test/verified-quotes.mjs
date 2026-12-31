// Pass one or more --shared-geth-refresh output directories from ordered_split_http.py.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {hash} from './build-fixture.js';
import {executionBindingMatches,parseQuoteResponse,quoteVerificationMatches, quoteFeesMatch, quoteFeeRows, quoteFundingRows, sharedSingleRouteRows} from '../src/model.js';

const roots = process.argv.slice(2);
assert.ok(roots.length, 'Usage: node frontend/test/verified-quotes.mjs <dir> [<dir> ...]');
const totals = {quotes:0, shared:0, mismatchesRejected:0};

async function check(dir, kind) {
  const read = async file => JSON.parse(await readFile(join(dir, file), 'utf8'));
  const quote = parseQuoteResponse(await readFile(join(dir,'verified-quote.json'),'utf8'));
  const policy = quote.searchPolicyLimits?.policyVersion;
  const supplement = policy === 'quote-search-policy/223';
  const requestBudget = supplement || ['quote-search-policy/222', 'quote-search-policy/221',
    'quote-search-policy/220', 'quote-search-policy/219'].includes(policy);
  const supplementLimits = quote.searchPolicyLimits?.supplement;
  assert.deepEqual(supplementLimits, supplement ? {
    maxLabelsPerTokenPerHop:2, maxBfsEdges:32768, maxPrices:4096,
    maxVerifications:8, maxAddedCandidates:4, remainingTimeDivisor:4,
    requestRemainingTimeDivisor:8,
  } : undefined);
  if (supplement) {
    const {supplement: work, retainedPaths, maxCandidates} = quote.quality.candidateSearch;
    for (const flag of ['ran','bfsLimitHit','priceLimitHit','verificationLimitHit',
      'candidateLimitHit','deadlineHit','traversalLimitHit']) {
      assert.equal(typeof work[flag], 'boolean', flag);
    }
    for (const [key, bound] of [['bfsEdges','maxBfsEdges'],['prices','maxPrices'],
      ['verifications','maxVerifications'],['added','maxAddedCandidates']]) {
      assert.ok(Number.isSafeInteger(work[key]) && work[key] >= 0 && work[key] <= supplementLimits[bound], key);
      if (!work.ran) assert.equal(work[key], 0);
    }
    assert.ok(work.added <= retainedPaths && retainedPaths - work.added <= maxCandidates);
  }
  assert.equal(quote.searchPolicyLimits?.multiAssetPoolSlotPolicy,
    requestBudget ? 'ONE_SLOT_PER_PHYSICAL_POOL_PER_PREFIX' : undefined);
  assert.equal(quote.searchPolicyLimits?.candidateSimulationBudgetScope,
    requestBudget ? 'REQUEST_ACROSS_REFRESH_ORDINARY_AND_SHARED_OP_TEMPLATES_SEPARATE' : undefined);
  const cap = requestBudget && (quote.chainKey.startsWith('solana:') ? quote.searchPolicyLimits.solanaCandidateCostMaxPlans
    : quote.searchPolicyLimits.evmCandidateCostMaxPlans);
  function checkAttempts(costRanking) {
    const attempts = costRanking?.requestAttempts;
    if (!requestBudget) {
      assert.equal(attempts, undefined);
      return;
    }
    if (!['requestAttempts','simulationAttempts','sharedSimulationAttempts','preSignatureFeeReserves']
      .some(key => costRanking?.[key] !== undefined)) return;
    assert.ok(Number.isSafeInteger(cap) && cap >= 0);
    const boundedCount = value => {
      assert.ok(Number.isSafeInteger(value) && value >= 0 && value <= cap);
      return value;
    };
    const {simulationAttempts=0,sharedSimulationAttempts=0,preSignatureFeeReserves={attemptedPlans:0}} = costRanking;
    const current = boundedCount(boundedCount(simulationAttempts) + boundedCount(sharedSimulationAttempts));
    const currentOp = boundedCount(preSignatureFeeReserves.attemptedPlans);
    if (attempts === undefined) return;
    assert.deepEqual(Object.keys(attempts).sort(),
      ['opTemplates','previousOpTemplates','previousSimulationPlans','reused','simulationPlans']);
    assert.equal(typeof attempts.reused, 'boolean');
    assert.ok(attempts.previousSimulationPlans > 0 || attempts.previousOpTemplates > 0);
    assert.equal(boundedCount(attempts.simulationPlans),
      boundedCount(attempts.previousSimulationPlans) + (attempts.reused ? 0 : current));
    assert.equal(boundedCount(attempts.opTemplates),
      boundedCount(attempts.previousOpTemplates) + (attempts.reused ? 0 : currentOp));
  }
  checkAttempts(quote.quality?.costRanking);
  if (requestBudget) {
    checkAttempts({simulationAttempts:cap,preSignatureFeeReserves:{attemptedPlans:cap}});
    for (const requestAttempts of [undefined, {previousSimulationPlans:1,simulationPlans:1,
      previousOpTemplates:0,opTemplates:0,reused:true}]) {
      assert.throws(() => checkAttempts({simulationAttempts:cap,sharedSimulationAttempts:1,requestAttempts}));
      assert.throws(() => checkAttempts({preSignatureFeeReserves:{attemptedPlans:cap+1},requestAttempts}));
    }
  }
  const branchOutput = requestBudget || policy === 'quote-search-policy/218';
  const branchTriple = branchOutput || policy === 'quote-search-policy/217';
  assert.deepEqual(quote.searchPolicyLimits?.sharedV2BranchTripleSeed, branchTriple ? {
    maxAtoms:128, maxBranchHops:2, maxEstimates:8001, maxProposals:1,
    ...(branchOutput ? {maxExactOutAtoms:512, maxExactOutEstimates:130305} : {}),
  } : undefined);
  const pairSeeds = branchTriple || policy === 'quote-search-policy/216';
  assert.deepEqual(quote.searchPolicyLimits?.sharedPairReserveSeeds, pairSeeds ? {
    policy:'UNISWAP_V2_COMPLETE_ORDERED_PAIR_BEST_PER_ORDER',
    maxOrderAtoms:128, maxHops:3, maxEstimates:762, maxProposals:6,
    minRemainingEvaluations:12, exactIn:true, exactOut:true,
  } : undefined);
  const reserveSeeds = pairSeeds || policy === 'quote-search-policy/215';
  assert.deepEqual(quote.searchPolicyLimits?.sharedTripleReserveSeeds, reserveSeeds ? {
    policy:'UNISWAP_V2_COMPLETE_AGGREGATE_PRIOR_FLOW_BEST_PER_ORDER',
    maxOrderAtoms:128, maxHops:3, maxEstimates:48006, maxProposals:6,
    minRemainingEvaluations:6, exactIn:true, exactOut:true,
  } : undefined);
  const neighborhood = reserveSeeds || policy === 'quote-search-policy/214';
  assert.deepEqual(quote.searchPolicyLimits?.sharedTripleNeighborhood, neighborhood ? {
    policy:'NEAREST_THIRD_FIRST_TWO_ALL_ORDERS_AFTER_COMPLETE_GRID',
    maxOrderAtoms:128, maxIntegerPlans:4096, radiusAtoms:3,
    maxProposals:294, exactIn:true, exactOut:true,
  } : undefined);
  const triple = neighborhood || policy === 'quote-search-policy/213';
  if (triple) assert.equal(quote.searchPolicyLimits.maxSharedIntegerPlans, 4096);
  assert.deepEqual(quote.searchPolicyLimits?.exactInSharedTripleRefinement, triple ? {
    scope:'THREE_SPLIT_ELIGIBLE_PATHS_WITH_SHARED_STATE_ABOVE_INTEGER_PLAN_LIMIT',
    policy:'NEAR_THIRDS_AND_TWO_QUARTERS_PLUS_ONE_ALL_ORDERS_AFTER_COMPLETE_GRID',
    maxOrderAtoms:128, maxIntegerPlans:4096, maxProposals:36,
  } : undefined);
  const sharedV2 = triple || policy === 'quote-search-policy/212';
  const connected = sharedV2 || policy === 'quote-search-policy/211';
  assert.equal(quote.searchPolicyLimits?.minIntermediateDegree, connected ? 3 : undefined);
  const bounded = connected || policy === 'quote-search-policy/210';
  const priced = bounded || policy === 'quote-search-policy/209';
  const gridEdges = priced || policy === 'quote-search-policy/208';
  const boundedLimits = {maxFeeProbePaths:32, feeProbePlanDivisor:2, feeProbeTimeDivisor:4,
    maxIndependentGridParts:32, minIndependentGridEvaluations:3};
  for (const [key, value] of Object.entries(boundedLimits)) {
    assert.equal(quote.searchPolicyLimits?.[key], bounded ? value : undefined, key);
  }
  const probe = quote.quality.candidateSearch?.executionFeePruning;
  const hit = probe?.pathLimitHit === true || probe?.reason === 'PROBE_PATH_LIMIT';
  const reasons = bounded ? quote.quality.budgetReasons : (quote.quality.budgetReasons ?? []);
  assert.ok(Array.isArray(reasons));
  assert.equal(hit, reasons.includes('FEE_PROBE_PATH_LIMIT'));
  if (bounded) {
    assert.equal(quote.quality.budgetExhausted, reasons.length > 0);
    assert.ok(Number.isInteger(probe.paths) && probe.paths >= 0 && probe.paths <= 33);
    assert.equal(probe.pathsLowerBound, probe.paths === 33);
    if (probe.pathsLowerBound) {
      assert.ok(hit || probe.reason === 'NO_COMPARABLE_EXECUTION_MODEL');
      assert.ok(Number.isInteger(probe.simulationAttempts) && probe.simulationAttempts >= 0 && probe.simulationAttempts <= 32);
    } else assert.ok(!hit);
  } else {
    assert.equal(probe?.pathsLowerBound, undefined);
    assert.ok(!hit);
  }
  const activeShared = gridEdges || policy === 'quote-search-policy/207';
  const seeds = quote.searchPolicyLimits?.sharedCurveSeeds;
  if (activeShared || seeds !== undefined) assert.equal(seeds?.maxProposalsPerPair, activeShared ? 8 : 4);
  if (activeShared) assert.equal(seeds?.maxPairs, 4);
  const activeRoutes = activeShared || policy === 'quote-search-policy/206';
  const activeCenter = activeRoutes || policy === 'quote-search-policy/205';
  const baseMixed = activeCenter || policy === 'quote-search-policy/204';
  const tails = baseMixed || policy === 'quote-search-policy/203';
  const compete = tails || policy === 'quote-search-policy/202';
  const reachable = compete || policy === 'quote-search-policy/201';
  const feeRounding = reachable || policy === 'quote-search-policy/200';
  const curveSeeded = feeRounding || policy === 'quote-search-policy/199';
  const fundableDirect = curveSeeded || policy === 'quote-search-policy/198';
  const feeSeedOrder = fundableDirect || policy === 'quote-search-policy/197';
  assert.deepEqual(quote.searchPolicyLimits?.v3ActiveSharedSplit, activeShared ? {
    scope:'SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3',
    policy:'ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND',
    maxPairs:4, maxProposalsPerPair:4,
  } : undefined);
  assert.deepEqual(quote.searchPolicyLimits?.v3ActiveRouteSplit, activeRoutes ? {
    scope:'INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR',
    policy:'ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND',
    maxRoutes:32, maxProposalsPerSubset:2,
  } : undefined);
  assert.deepEqual(quote.searchPolicyLimits?.baseMixedV3Split, baseMixed ? {
    scope:'BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR',
    policy:'ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY',
    maxLegs:32, maxPairs:32, maxBoundariesPerPair:4,
    maxProposalsPerPair:2,
  } : undefined);
  assert.deepEqual(quote.searchPolicyLimits?.v3FeeRounding, feeRounding ? {
    scope:'INDEPENDENT_SINGLE_HOP_UNISWAP_V3_PANCAKE_V3_PAIR',
    policy:'ACTIVE_LIQUIDITY_INPUT_FEE_BOUNDARIES_WITH_ORDERED_REPLAY',
    ...(activeCenter ? {
      centerPolicy:'ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND', maxActiveCentersPerPair:1,
    } : {}),
    maxBoundariesPerPair:4, maxProposalsPerPair:2,
  } : undefined);
  if (feeSeedOrder) {
    const {singleRouteCostSeedOrder, maxSplits, evmCandidateCostMaxPlans:plans} = quote.searchPolicyLimits;
    if (singleRouteCostSeedOrder === 'ALL_FULL_PATHS_PRICED_NET_LEADER_FIRST_ELSE_GROSS_THEN_FUNDABLE_DIRECT') {
      assert.ok(requestBudget && [1,2].includes(maxSplits) && Number.isSafeInteger(plans)
        && plans >= (maxSplits === 1 ? 4 : 5) && plans <= 16);
    } else {
      assert.equal(singleRouteCostSeedOrder, 'BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER');
    }
  } else {
    assert.equal(quote.searchPolicyLimits?.singleRouteCostSeedOrder, undefined);
  }
  if (fundableDirect) {
    assert.deepEqual(quote.searchPolicyLimits.sharedV2DagRefinement, {
      maxReplays:32, policy:curveSeeded ?
        'CURVE_SEEDED_ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS' : 'ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS',
    });
    assert.equal(quote.searchPolicyLimits.finalCandidateRetentionPolicy, sharedV2 ?
      'FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_CONNECTED_AND_SHARED_V2' :
      connected ? 'FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_AND_CONNECTED_INTERMEDIATE' :
      priced ? 'FULL_COST_WHEN_COMPARABLE_WITH_GROSS_AND_SPLIT_FALLBACK' :
      'KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_BEST_FUNDABLE_FULL_DIRECT');
    assert.equal(quote.searchPolicyLimits.candidatePairProbePolicy, gridEdges ?
      'BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_TAILS_AND_GRID_EDGES' :
      tails ? 'BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_AND_TAILS' : 'BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_AND_GAPS');
    const [exactInStrategy,exactOutStrategy] = supplement ? ['FORWARD_TOKEN_BEAM_V47','REVERSE_TOKEN_BEAM_V72']
      : requestBudget ? ['FORWARD_TOKEN_BEAM_V46','REVERSE_TOKEN_BEAM_V71']
      : pairSeeds ? ['FORWARD_TOKEN_BEAM_V45','REVERSE_TOKEN_BEAM_V70']
      : sharedV2 ? ['FORWARD_TOKEN_BEAM_V44','REVERSE_TOKEN_BEAM_V69']
      : connected ? ['FORWARD_TOKEN_BEAM_V43','REVERSE_TOKEN_BEAM_V68']
      : gridEdges ? ['FORWARD_TOKEN_BEAM_V42','REVERSE_TOKEN_BEAM_V67']
      : tails ? ['FORWARD_TOKEN_BEAM_V41','REVERSE_TOKEN_BEAM_V66']
      : compete ? ['FORWARD_TOKEN_BEAM_V40','REVERSE_TOKEN_BEAM_V65']
      : reachable ? ['FORWARD_TOKEN_BEAM_V39','REVERSE_TOKEN_BEAM_V64']
      : ['FORWARD_TOKEN_BEAM_V38','REVERSE_TOKEN_BEAM_V63'];
    assert.equal(quote.quality.candidateSearch.strategy, kind === 'EXACT_OUT' ? exactOutStrategy : exactInStrategy);
    assert.equal(quote.searchPolicyHash,hash({version:policy,limits:quote.searchPolicyLimits,
      economicPolicyHash:quote.economicPolicyHash,exactInStrategy,exactOutStrategy}));
  } else if (['quote-search-policy/196','quote-search-policy/197'].includes(policy)) {
    assert.equal(quote.searchPolicyLimits.finalCandidateRetentionPolicy,
      'KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_MISSING_FULL_DIRECT');
    assert.equal(quote.quality.candidateSearch.strategy,
      kind === 'EXACT_OUT' ? 'REVERSE_TOKEN_BEAM_V62' : 'FORWARD_TOKEN_BEAM_V37');
  }
  const build = await read('verified-build.json');
  const request = {kind, verification:'VERIFIED'};
  const {request: fields} = await read('unified-verification.json');
  const binding=quote.executionBinding;
  // Archived verified responses carry protocol views but no live /quote-options.
  const chain={chainKey:fields.chainKey,viewId:quote.quoteViewId,
    pools:binding.steps.map(step=>({...step,available:true})),
    protocolViews:binding.steps.map(step=>({...step,viewId:step.protocolViewId,ready:true}))};
  const matches=q=>executionBindingMatches({...fields,kind},q,chain);
  assert.ok(await matches(quote),dir);
  const depth=quote.routeKind==='SHARED_DAG' ? 4 : 3;
  assert.ok(await executionBindingMatches({...fields,kind,constraints:{maxHops:depth}},quote,chain),dir);
  for (const limits of [{slippageBps:0},{constraints:{maxHops:depth-1}}]) {
    assert.equal(await executionBindingMatches({...fields,kind,...limits},quote,chain),false,dir);
    totals.mismatchesRejected++;
  }
  for (const change of [
    {executionBindingHash:'0'.repeat(64)}, {quoteId:'0'.repeat(64)},
    {executionBinding:{...binding,recipient:'wrong'}},
    {executionBinding:{...binding,steps:binding.steps.toReversed()}},
    {routes:quote.routes.toReversed()},
    {costs:{...quote.costs,payerNetNativeDebit:'-1'}},
  ]) {
    assert.equal(await matches({...quote,...change}),false,dir);
    totals.mismatchesRejected++;
  }
  assert.ok(quoteFeesMatch({...fields, kind}, quote), dir);
  const proof = quote.verification;
  assert.ok(quoteVerificationMatches(request, quote), dir);
  for (const field of ['quoteId','quoteViewId','planHash','snapshotRef','executionSelectionHash']) {
    assert.deepEqual(build[field], quote[field], `${dir} ${field}`);
  }
  assert.equal(build.independentExecutionVerified, true);
  assert.equal(build.quoteVerificationEvidenceId, proof.evidenceId);
  assert.equal(build.nodeSimulation.executionContextBlockHash, proof.executionContextBlockHash);
  assert.equal(build.nodeSimulation.settlement.actualInputConsumed, quote.consumedIn);
  assert.equal(build.nodeSimulation.settlement.actualBuyAmount, quote.grossBuyAmount);
  assert.equal(build.ready, false);
  assert.equal(build.requiresSignature, true);
  assert.equal(build.signed, false);
  assert.equal(build.submitted, false);
  totals.quotes++;

  function reject(change) {
    assert.equal(quoteVerificationMatches(request, {...quote, ...change}), false, dir);
    totals.mismatchesRejected++;
  }
  reject({kind:kind === 'EXACT_IN' ? 'EXACT_OUT' : 'EXACT_IN'});
  reject({planHash:'different'});
  for (const change of [{level:'INDICATIVE'}, {success:false}, {planHash:'different'},
    {executionSelectionHash:'different'}, {evidenceId:undefined}, {simulatorVersion:''},
    {executionContextBlockHash:undefined}]) {
    reject({verification:{...proof,...change}});
  }
  if (quote.executionSelectionHash) {
    const rows = [...quoteFeeRows(quote), ...quoteFundingRows(quote)];
    const costs = quote.costs;
    const row = label => rows.filter(([key]) => key === label).map(([,value]) => value);
    assert.deepEqual(row('付款人网络费（本地仿真）'), [costs.payerNetNativeDebit + ' wei']);
    assert.deepEqual(row('报价排序依据'), ['计入已折算的网络费']);
    assert.deepEqual(row('付款人预计原币支出'), [costs.nativeFunding.totalNetDebitNative + ' wei']);
    for (const change of [
      ...['kind','candidateHash','sharedBasisPlanHash','bindingHash'].map(field => ({
        sourceEvidence:{...costs.sourceEvidence,[field]:'wrong'}
      })),
      {transactionEconomics:{...costs.transactionEconomics,feePayer:'wrong'}},
      {sourceEvidence:{...costs.sourceEvidence,snapshotRef:{...quote.snapshotRef,block:{...quote.snapshotRef.block,hash:'wrong'}}}},
      {executionSelectionHash:'wrong'},
    ]) {
      const changed = {...quote, costs:{...costs,...change}};
      assert.equal(quoteFeesMatch({...fields,kind},changed),false);
      assert.equal(quoteFundingRows(changed)[0][0],'资金估算');
      totals.mismatchesRejected++;
    }
    const ranking = quote.quality.costRanking;
    const selection = ranking.executionSelection;
    assert.equal(selection.bindingHash, build.bindingHash);
    const compare = q => sharedSingleRouteRows({...fields,kind}, q);
    const single = ranking.optimizer?.best_single_route;
    if ((feeSeedOrder || ['quote-search-policy/195','quote-search-policy/196'].includes(policy)) &&
        selection.scope === 'LOCAL_EVM_EXECUTION_FEES' && single) {
      const out = kind === 'EXACT_OUT';
      const baseline = BigInt(single.signed_objective_token_units);
      const objective = BigInt(selection.objectiveAtoms);
      const gain = out ? baseline-objective : objective-baseline;
      const comparison = quote.quality.sharedSingleRouteComparison;
      assert.equal(comparison?.improvementAtoms, String(gain), dir);
      const display = await compare(quote);
      assert.equal(display.length, 2, dir);
      assert.equal(display[0][1], `${baseline}（最小单位，本地仿真）`, dir);
      const change = out ? (gain > 0n ? '少付' : '多付') : (gain > 0n ? '多收' : '少收');
      assert.equal(display[1][1], gain === 0n ? '计入网络费后持平'
        : `计入网络费后${change} ${gain > 0n ? gain : -gain}（最小单位）`, dir);
      for (const edit of [
        q => delete q.quality.sharedSingleRouteComparison,
        q => q.quality.sharedSingleRouteComparison.improvementAtoms = String(gain+1n),
        q => q.quality.sharedSingleRouteComparison.singlePlan.context.recipient = 'wrong',
        q => q.quality.costRanking.candidateExecutions[comparison.singlePlanHash].outcome.refund = '1',
        q => q.quality.costRanking.executionSelection.objectiveAtoms = String(objective+1n),
        q => q.costs.sourceEvidence.sharedSingleRouteComparisonHash = 'wrong',
      ]) {
        const changed = structuredClone(quote);
        edit(changed);
        assert.deepEqual(await compare(changed), [], dir);
        totals.mismatchesRejected++;
      }
    } else if (!quote.quality.sharedSingleRouteComparison) {
      assert.deepEqual(await compare(quote), [], dir);
    }
    for (const field of ['selectionHash','basisPlanHash','executionBlockHash']) {
      const executionSelection = {...selection,[field]:'different'};
      reject({quality:{...quote.quality,costRanking:{...ranking,executionSelection}}});
    }
    const stripped = {executionSelectionHash:undefined, verification:{...proof,executionSelectionHash:undefined}};
    reject(stripped);
    const quality = {...quote.quality,costRanking:{...ranking,executionSelection:undefined}};
    reject({...stripped,quality});
    reject({...stripped,quality,costs:{}});
    reject({...stripped,quality,routeKind:undefined});
    reject({costs:{...quote.costs,executionSelectionHash:'different'}});
    totals.shared++;
  }
  return policy;
}

const batchPolicies = new Set();
for (const root of roots) {
  const exactInPolicy = await check(join(root, 'exact-in'), 'EXACT_IN');
  const exactOutPolicy = await check(join(root, 'exact-out'), 'EXACT_OUT');
  assert.equal(exactInPolicy, exactOutPolicy, `mixed search policies in ${root}`);
  batchPolicies.add(exactInPolicy);
  assert.equal(batchPolicies.size, 1, 'mixed search policies across quote directories');
}
console.log(JSON.stringify(totals));
