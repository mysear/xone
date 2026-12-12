import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {arbitrumCommitmentMatches, quoteFeesMatch, quoteFeeRows, quoteFundingRows, sharedSingleRouteRows} from '../src/model.js';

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

const digest = value => createHash('sha256').update(JSON.stringify(value, (_, v) =>
  v && typeof v === 'object' && !Array.isArray(v)
    ? Object.fromEntries(Object.keys(v).sort().map(key=>[key,v[key]])) : v)).digest('hex');

function arbitrumSample(out) {
  const q = sample(out), c = q.costs, e = c.transactionEconomics;
  const chainKey = 'evm:42161', bindingHash = 'b'.repeat(64), payer = '0x'+'11'.repeat(20);
  const scope = 'LOCAL_EVM_WITH_ARBITRUM_L1_ESTIMATE';
  const anchor = {chain_key:chainKey,genesis_hash:'0x'+'ab'.repeat(32),block_hash:'0x'+'cd'.repeat(32),
    parent_hash:'0x'+'ef'.repeat(32),block_number:15,timestamp:at/1000,base_fee_per_gas:'2'};
  Object.assign(q.snapshotRef.block,{chain_key:chainKey,hash:anchor.block_hash,parent_hash:anchor.parent_hash,
    number_or_slot:15,timestamp_ms:at});
  Object.assign(q,{chainKey,economicPolicyHash:'a'.repeat(64)});
  q.feeAdjustedAmount.chainFeeCompleteness = c.rankingObjective.chainFeeCompleteness = scope;
  c.sourceEvidence.bindingHash = bindingHash;
  Object.assign(c,{chainKey,bindingHash,chainFeeCompleteness:scope,selectedPlanHash:q.planHash,
    executionModel:'ARBITRUM_ONE_V3_LOCAL_EVM_ESTIMATE',
    nativeKnownSubtotal:'5',l1DataNative:'6',estimatedPayerNetNativeDebit:'10',
    nativeFunding:{bindingHash,payer,totalNetDebitNative:'4',minimumOpeningBalanceNative:'20',sourceBalanceNative:'30'}});
  const {timestamp,base_fee_per_gas,...bank} = anchor;
  Object.assign(e,{bindingHash,payerNetNativeDebit:'10',grossChainFeeNative:'11',feePayer:payer,
    costBasis:'LOCAL_EVM_PAYER_NET_PLUS_ARBITRUM_L1_ESTIMATE'});
  Object.assign(e[out ? 'sellPrice' : 'buyPrice'],{tokenAtoms:'2',nativeAtoms:'3',anchor:{...bank,timestamp_ms:at}});
  const tx = {chain_key:chainKey,from:payer,to:'0x'+'22'.repeat(20),data:'0x12345678',value:'0'};
  const ctx = {chain_id:42161,gas_limit:65536,nonce:0,gas_price:'2'};
  const call = {from:payer,to:'0x'+'0'.repeat(38)+'c8',value:'0x0',gas:'0x10000',nonce:'0x0',gasPrice:'0x2',
    data:'0x77d488a2'+'0'.repeat(24)+'22'.repeat(20)+'0'.repeat(126)+'60'+'0'.repeat(63)+'4'+'12345678'+'0'.repeat(56)};
  const params = [call,{blockHash:anchor.block_hash,requireCanonical:true}];
  const proof = {source:'ARBITRUM_NODE_INTERFACE_GAS_ESTIMATE_L1_COMPONENT_V1',anchor,bindingHash,
    configHash:q.economicPolicyHash,gasEstimateForL1:'3',baseFee:'2',l1BaseFeeEstimate:'123',
    requestHash:digest({method:'eth_call',params,transaction:tx,transactionContext:ctx})};
  c.arbitrumFeeEstimate = {...proof,estimateHash:digest([proof,'6','10'])};
  Object.assign(q.quality.costRanking,{chainFeeCompleteness:scope,selectedPlanHash:q.planHash,selectedExecution:{
    bindingHash,verification:{success:true},authority:'PROVIDED_LOCAL_STATE',
    transaction:tx,transactionContext:ctx,costs:structuredClone(c)}});
  return q;
}

test('Arbitrum combines local and posting fees before rounding and binds both directions to the selected call', async () => {
  for (const out of [false,true]) {
    const q = arbitrumSample(out), request = {...fields,kind:q.kind};
    assert(quoteFeesMatch(request,q));
    assert(await arbitrumCommitmentMatches(q));
    assert(quoteFeeRows(q).some(([label,v]) => label === '执行模型' && v.includes('尚未通过 Nitro 节点验证')));
    assert(quoteFeeRows(q).some(([label,v]) => label.includes('合计估算') && v === '10 wei'));
    assert(quoteFundingRows(q).some(([label,v]) => label.includes('本地仿真') && v === '4 wei'));
    for (const mutate of [
      v => v.chainKey = 'evm:1', v => v.costs.arbitrumFeeEstimate.anchor.block_number++,
      v => v.costs.arbitrumFeeEstimate.bindingHash = 'other', v => v.costs.l1DataNative = '7',
      v => v.costs.estimatedPayerNetNativeDebit = '11', v => v.costs.payerNetNativeDebit = '10',
      v => v.costs.arbitrumFeeEstimate = null,
      v => v.quality.costRanking.selectedExecution.costs.l1DataNative = '7',
      v => { for (const c of [v.costs,v.quality.costRanking.selectedExecution.costs])
        c.transactionEconomics[out ? 'sellPrice' : 'buyPrice'].tokenAtoms = '3'; }
    ]) {
      const changed = structuredClone(q);
      mutate(changed);
      assert.equal(quoteFeesMatch(request,changed),false);
    }
    q.quality.costRanking.selectedExecution.transaction.data = '0x12345679';
    assert.equal(await arbitrumCommitmentMatches(q),false);
    const fallback = sample(out);
    fallback.chainKey = fallback.costs.chainKey = fallback.snapshotRef.block.chain_key = 'evm:42161';
    assert.equal(quoteFeesMatch(request,fallback),false);
    fallback.unavailableReason = 'ARBITRUM_L1_ESTIMATE_UNAVAILABLE';
    fallback.feeAdjustedAmount = fallback.costs.rankingObjective = fallback.costs.transactionEconomics = null;
    fallback.costs.quoteRankingApplied = fallback.quality.costRanking.costAdjustmentApplied = false;
    assert(quoteFeesMatch(request,fallback));
    assert(quoteFeeRows(fallback)[0][1].includes('缺少同块'));
  }
});

test('shared comparisons preserve signed one-atom differences and ignore the ordered winner', async () => {
  for (const out of [false,true]) for (const delta of [-1n,0n,1n]) {
    const q = sample(out);
    const request = {...fields,kind:q.kind,caller:'caller',recipient:'recipient',slippageBps:50};
    const {consumedIn:input,grossBuyAmount:output,quoteViewId,kind:mode} = q;
    const selectionHash = 'selection', priceBookHash = 'prices', publicationRevision = 1;
    const {token,signedAmountAtoms:selectedObjectiveAtoms} = q.feeAdjustedAmount;
    const feeAtoms = String(7n+delta);
    const objectiveAtoms = String(BigInt(selectedObjectiveAtoms)+(out ? delta : -delta));
    const singleBindingHash = 'a'.repeat(64), pools = ['pool'];
    const path = {edges:[{pool_id:pools[0]}]};
    const plan = {context:{chain_key:q.chainKey,caller:request.caller,recipient:request.recipient,
      sell_token:fields.sellToken,buy_token:fields.buyToken,slippage_bps:50,deadline_ms:at+1000},
      snapshot:q.snapshotRef,economic_policy_hash:'policy',allocation:{
        ...(out ? {input_budget:input} : {refund:'0'}),
        routes:[{amount_in:input,amount_out:output,...(out ? path : {path})}]}};
    const singlePlanHash = digest(plan);
    const single = {authority:'PROVIDED_LOCAL_STATE',quoteKind:mode,bindingHash:singleBindingHash,
      verification:{success:true},outcome:{matches_plan:true,actual_input_consumed:input,actual_buy_amount:output},
      costs:{transactionEconomics:{bindingHash:singleBindingHash,priceBookHash,valuationTimestampMs:at,
        feePayer:request.caller,recipient:request.recipient,[out?'sellTokenFee':'buyTokenFee']:feeAtoms}}};
    const comparison = {scope:'EVALUATED_LOCAL_EVM_SINGLE_ROUTES',mode,quoteViewId,requestHash:'request',
      selectionHash,token,priceBookHash,publicationRevision,singlePlanHash,singleBindingHash,pools,
      input,output,feeAtoms,objectiveAtoms,selectedObjectiveAtoms,improvementAtoms:String(delta),
      singleExecutionHash:digest(single),singlePlan:{...plan,plan_hash:singlePlanHash}};
    const comparisonHash = digest(comparison);
    Object.assign(q,{requestHash:'request',routeKind:'SHARED_PREFIX',executionSelectionHash:selectionHash,
      validity:{expiresAtMs:at+1000},economicPolicyHash:'policy',buyAmount:output,inputBudget:input});
    q.costs.authority = 'PROVIDED_LOCAL_STATE';
    q.costs.executionSelectionHash = selectionHash;
    const evidence = {candidateHash:'candidate',sharedBasisPlanHash:'basis',priceBookHash,publicationRevision};
    Object.assign(q.costs.sourceEvidence,evidence,{kind:'SAME_SELECTED_SHARED_LOCAL_EXECUTION',
      sharedSingleRouteComparisonHash:comparisonHash});
    Object.assign(q.quality.costRanking,{candidateExecutions:{[singlePlanHash]:single},
      optimizer:{best_single_route:{pools,cost_token_units:feeAtoms,signed_objective_token_units:objectiveAtoms,
        selected_improvement_token_units:'999'}},
      executionSelection:{...evidence,selectionHash,input,output,scope:'LOCAL_EVM_EXECUTION_FEES',
        kind:q.routeKind,basisPlanHash:q.planHash,bindingHash:'binding',payerNetNativeDebit:'4',
        objectiveAtoms:selectedObjectiveAtoms,feeAtoms:'7'}});
    assert.deepEqual(await sharedSingleRouteRows(request,q),[]);
    q.quality.sharedSingleRouteComparison = {...comparison,comparisonHash};
    const [baseline,difference] = await sharedSingleRouteRows(request,q);
    assert.equal(baseline[1],`${objectiveAtoms}（最小单位，本地仿真）`);
    const direction = out ? (delta>0n?'少付':'多付') : (delta>0n?'多收':'少收');
    assert.equal(difference[1],delta===0n?'计入网络费后持平':`计入网络费后${direction} 1（最小单位）`);
    assert.deepEqual(await sharedSingleRouteRows(request,{...q,executionSelectionHash:undefined}),[]);
    assert.deepEqual(await sharedSingleRouteRows({...request,caller:'someone else'},q),[]);
  }
});

test('busy workers preserve a priced ranking only when the quote carries its fee evidence', () => {
  for (const out of [false,true]) {
    const q = sample(out);
    const request = {...fields,kind:q.kind};
    Object.assign(q.quality.costRanking, {simulationRetryable:true, unavailableReasons:{SIMULATION_BUSY:1}});
    assert(quoteFeesMatch(request,q));
    assert.equal(Object.fromEntries(quoteFeeRows(q))['报价排序依据'], '计入已折算的网络费');
    q.feeAdjustedAmount = null;
    q.unavailableReason = 'SELECTED_EXECUTION_FEE_UNAVAILABLE';
    q.costs = {quoteRankingApplied:false};
    assert.equal(quoteFeesMatch(request,q),false);
    q.quality.costRanking.costAdjustmentApplied = false;
    assert(quoteFeesMatch(request,q));
    assert.equal(Object.fromEntries(quoteFeeRows(q))['报价排序依据'],undefined);
  }
});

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
