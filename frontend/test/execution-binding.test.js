import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {executionBindingMatches,executionBindingRows,orderedSingleRouteRows,parseQuoteResponse} from '../src/model.js';

function hash(value) {
  const sorted=JSON.stringify(value,(_,v)=>v && typeof v==='object' && !Array.isArray(v)
    ? Object.fromEntries(Object.keys(v).sort().map(k=>[k,v[k]])) : v);
  return createHash('sha256').update(sorted.replace(/[<>&\u2028\u2029]/g,
    c=>'\\u'+c.charCodeAt().toString(16).padStart(4,'0'))).digest('hex');
}

function sample() {
  const fields={chainKey:'evm:1',kind:'EXACT_IN',caller:'alice',recipient:'bob',sellToken:'A',buyToken:'B',sellAmount:'10',slippageBps:50};
  const pool={poolId:'a&b',protocol:'pair',adapterVersion:'2',protocolViewId:'child',available:true};
  const chain={chainKey:fields.chainKey,viewId:'head',pools:[pool],
    protocolViews:[{protocol:'pair',adapterVersion:'2',viewId:'child',ready:true}]};
  const routes=['4','6'].map(amount=>({amount_in:amount,path:{edges:[{pool_id:'a&b',protocol:'pair',to:'B'}]}}));
  const costs={note:'<no price>\u2028',gasUnits:42};
  const amounts={chainKey:fields.chainKey,consumedIn:'10',grossBuyAmount:'9',refund:'0',minBuyAmount:'8',
    quoteViewId:'head',planHash:'plan',requestHash:'request'};
  const executionBinding={...amounts,version:'xone-execution-binding/1',mode:'EXACT_IN',executionSelectionHash:null,
    caller:'alice',recipient:'bob',sellToken:'A',buyToken:'B',expiresAtMs:1234,maxSellAmount:null,
    routesHash:hash(routes),costsHash:hash(costs),touchedPoolIds:['a&b'],allowedProtocols:['pair'],
    steps:routes.map((_,routeIndex)=>({routeIndex,hopIndex:0,poolId:'a&b',protocol:'pair',adapterVersion:'2',protocolViewId:'child'}))};
  const executionBindingHash=hash(executionBinding);
  const quoteId=hash({request_hash:'request',plan_hash:'plan',expires:1234,execution_binding_hash:executionBindingHash});
  const q={...amounts,kind:'EXACT_IN',sellAmount:'10',validity:{expiresAtMs:1234},routes,costs,executionBinding,
    executionBindingHash,quoteId,protocolViewIds:{'pair@2':'child'}};
  return {fields,q,chain};
}

function orderedPair(out) {
  const {fields,q,chain}=sample();
  const b=q.executionBinding;
  if (out) {
    q.kind=fields.kind=b.mode='EXACT_OUT';
    fields.buyAmount=q.buyAmount=q.minBuyAmount=b.minBuyAmount='9';
    q.requiredSellAmount=q.maxSellAmount=b.maxSellAmount='10';
    fields.maxSellAmount=q.inputBudget='20';
    q.routes=q.routes.map(({amount_in,path})=>({amount_in,...path}));
    q.routeSettlements=[{},{}];
    q.routeSettlementHash=hash(['exact-out-route-settlement/v1',q.planHash,q.routeSettlements]);
  }
  q.snapshotRef={block:{chain_key:q.chainKey,hash:'block'}};
  q.economicPolicyHash='policy';
  q.unavailableReason='COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE';
  q[out?'netSellAmountEstimate':'netBuyAmountEstimate']=null;
  const token=out?'A':'B', priceBookHash='prices', publicationRevision=1;
  const prices={priceBookHash,publicationRevision}, valuationTimestampMs=1000;
  const {consumedIn:input,grossBuyAmount:output,quoteViewId,requestHash,planHash}=q;
  const {caller,recipient}=fields;
  const path={edges:[{pool_id:'pool'}]};
  const plan={context:{caller,recipient,chain_key:q.chainKey,slippage_bps:50,deadline_ms:1234,
    sell_token:'A',buy_token:'B'},snapshot:q.snapshotRef,economic_policy_hash:q.economicPolicyHash,
    allocation:{...(out?{input_budget:'20',required_input:input,target_output:output}:
      {sell_amount:input,gross_buy_amount:output,refund:'0'}),
      routes:[{amount_in:input,amount_out:output,...(out?path:{path})}]}};
  const singlePlanHash=hash(plan), bundleHash='bundle', chainFeeCompleteness='LOCAL_EVM_ONLY';
  const execution=(bindingHash,fee)=>({
    authority:'PROVIDED_LOCAL_STATE',quoteKind:q.kind,verification:{success:true},transaction:{from:caller},
    bindingHash,bundleHash,outcome:{execution:{status:'SUCCESS'},matches_plan:true,
      actual_input_consumed:input,actual_buy_amount:output},
    costs:{scope:'DECLARED_LOCAL_EVM_TRANSACTION',chainKey:q.chainKey,bindingHash,chainFeeCompleteness,
      nativeUnit:'EVM_NATIVE_ATOMS',deductedFromQuoteOutput:false,payerNetNativeDebit:fee,
      transactionEconomics:{...prices,bindingHash,feePayer:caller,recipient,actualInput:input,actualOutput:output,
        valuationTimestampMs,payerNetNativeDebit:fee,deductedFromQuoteOutput:false,
        [out?'sellPrice':'buyPrice']:{token,nativeAtoms:'1',tokenAtoms:'1'},
        [out?'sellTokenFee':'buyTokenFee']:fee}}});
  const single=execution('a'.repeat(64),'11'), selected=execution('b'.repeat(64),'10');
  const selectedObjectiveAtoms=out?'20':'-1', objectiveAtoms=out?'21':'-2', pools=['pool'];
  const comparison={scope:'EVALUATED_ORDERED_EVM_SINGLE_ROUTES',mode:q.kind,quoteViewId,requestHash,token,...prices,
    selectedPlanHash:planHash,selectedExecutionHash:hash(selected),singlePlanHash,singleBindingHash:single.bindingHash,
    singlePlan:{...plan,plan_hash:singlePlanHash},singleExecutionHash:hash(single),pools,input,output,feeAtoms:'11',
    selectedObjectiveAtoms,objectiveAtoms,improvementAtoms:'1'};
  comparison.comparisonHash=hash(comparison);
  q.quality={orderedSingleRouteComparison:comparison,costRanking:{...prices,costAdjustmentApplied:true,
    scope:'LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY',selectedPlanHash:planHash,selectedExecution:selected,
    candidateExecutions:{[planHash]:selected,[singlePlanHash]:single},
    optimizer:{selected_cost_token_units:'10',signed_objective_token_units:selectedObjectiveAtoms,
      best_single_route:{cost_token_units:'11',pools,signed_objective_token_units:objectiveAtoms,
        selected_improvement_token_units:'1'}}}};
  const rankingObjective={token,signedAmountAtoms:selectedObjectiveAtoms,feeAtoms:'10',chainFeeCompleteness};
  q.feeAdjustedAmount={...rankingObjective,baseAtoms:out?input:output,valuationTimestampMs,rankingApplied:true};
  q.costs={...selected.costs,quoteRankingApplied:true,rankingObjective,sourceEvidence:{...prices,
    kind:'SAME_SELECTED_PLAN_LOCAL_EXECUTION',snapshotRef:q.snapshotRef,planHash,quoteViewId,bundleHash,
    bindingHash:selected.bindingHash,orderedSingleRouteComparisonHash:comparison.comparisonHash}};
  b.routesHash=hash(q.routes);
  b.costsHash=hash(q.costs);
  q.executionBindingHash=hash(b);
  q.quoteId=(out?'xo-':'')+hash({request_hash:requestHash,plan_hash:planHash,expires:1234,
    execution_binding_hash:q.executionBindingHash,...(out?{route_settlement_hash:q.routeSettlementHash}:{})});
  return {q,fields,chain};
}

test('ordered splits bind the priced single execution and the final signed difference',async()=>{
  for (const out of [false,true]) {
    const {fields,q,chain}=orderedPair(out);
    assert(await executionBindingMatches(fields,q,chain));
    const rows=await orderedSingleRouteRows(fields,q);
    assert(rows[0][1].startsWith(out?'21（':'-2（'));
    assert(rows[1][1].includes(out?'少付 1':'多收 1'));
    for (const edit of [
      c=>delete c.orderedSingleRouteComparison,
      c=>c.orderedSingleRouteComparison.improvementAtoms='2',
      c=>c.orderedSingleRouteComparison.singlePlan.context.recipient='other',
      c=>c.costRanking.selectedExecution.outcome.actual_buy_amount='10',
      c=>c.costRanking.optimizer.best_single_route.selected_improvement_token_units='2',
      c=>c.costRanking.candidateExecutions[c.orderedSingleRouteComparison.singlePlanHash].costs.payerNetNativeDebit='0',
      c=>c.costRanking.publicationRevision=2,
    ]) {
      const mutated=structuredClone(q);
      edit(mutated.quality);
      assert.equal(await executionBindingMatches(fields,mutated,chain),false);
      assert.deepEqual(await orderedSingleRouteRows(fields,mutated),[]);
    }
  }
});

test('the first-use pool list does not collapse repeated steps',async()=>{
  const {fields,q,chain}=sample();
  assert(await executionBindingMatches(fields,q,chain));
  assert.equal(executionBindingRows(q)[0][1],'1.1 a&b → 2.1 a&b');
  for (const key of ['caller','recipient','sellToken','buyToken','sellAmount']) {
    assert.equal(await executionBindingMatches({...fields,[key]:'other'},q,chain),false,key);
  }
  for (const key of ['protocol','adapterVersion','protocolViewId','poolId']) {
    const altered={...chain,pools:[{...chain.pools[0],[key]:'wrong'}]};
    assert.equal(await executionBindingMatches(fields,q,altered),false,key);
  }
});

test('an intact quote cannot relax the current slippage or hop limit',async()=>{
  const {fields,q,chain}=sample();
  assert.equal(await executionBindingMatches({...fields,slippageBps:0},q,chain),false);
  assert(await executionBindingMatches({...fields,slippageBps:10000,constraints:{maxHops:1}},q,chain));
  q.routes[0].path.edges.push({...q.routes[0].path.edges[0]});
  q.executionBinding.steps.splice(1,0,{...q.executionBinding.steps[0],hopIndex:1});
  q.executionBinding.routesHash=hash(q.routes);
  q.executionBindingHash=hash(q.executionBinding);
  q.quoteId=hash({request_hash:'request',plan_hash:'plan',expires:1234,execution_binding_hash:q.executionBindingHash});
  assert(await executionBindingMatches({...fields,constraints:{maxHops:2}},q,chain));
  assert.equal(await executionBindingMatches({...fields,constraints:{maxHops:1}},q,chain),false);
});

test('ExactOut rounds up wide inputs and respects a stricter execution cap',async()=>{
  const {fields,q,chain}=sample();
  const input=(1n<<200n)+1n;
  const cap=(input*10001n+9999n)/10000n;
  delete fields.sellAmount;
  delete q.sellAmount;
  Object.assign(fields,{kind:'EXACT_OUT',slippageBps:1,buyAmount:'8',maxSellAmount:String(cap+1n)});
  Object.assign(q,{kind:fields.kind,buyAmount:'8',consumedIn:String(input),requiredSellAmount:String(input),
    inputBudget:fields.maxSellAmount,maxSellAmount:String(cap),routeSettlements:[]});
  q.routeSettlementHash=hash(['exact-out-route-settlement/v1',q.planHash,q.routeSettlements]);
  Object.assign(q.executionBinding,{mode:q.kind,consumedIn:q.consumedIn,maxSellAmount:q.maxSellAmount});
  q.executionBindingHash=hash(q.executionBinding);
  q.quoteId='xo-'+hash({request_hash:'request',plan_hash:'plan',expires:1234,
    route_settlement_hash:q.routeSettlementHash,execution_binding_hash:q.executionBindingHash});
  assert(await executionBindingMatches(fields,q,chain));
  assert(await executionBindingMatches({...fields,slippageBps:2},q,chain));
  assert.equal(await executionBindingMatches({...fields,slippageBps:0},q,chain),false);
  assert.equal(await executionBindingMatches({...fields,buyAmount:'9'},{...q,buyAmount:'9'},chain),false);
});

test('binding commits every ordered step, fee and deadline to the quote ID',async()=>{
  const {fields,q,chain}=sample(), b=q.executionBinding;
  for (const change of [
    {quoteId:'other'}, {validity:{expiresAtMs:1235}}, {costs:{...q.costs,gasUnits:43}},
    {routes:q.routes.toReversed()}, {executionBinding:undefined}, {executionBindingHash:'other'},
  ]) assert.equal(await executionBindingMatches(fields,{...q,...change},chain),false);
  for (const steps of [b.steps.slice(0,1),b.steps.toReversed(),[...b.steps,b.steps[1]]]) {
    const executionBinding={...b,steps},executionBindingHash=hash(executionBinding);
    const quoteId=hash({request_hash:'request',plan_hash:'plan',expires:1234,execution_binding_hash:executionBindingHash});
    assert.equal(await executionBindingMatches(fields,{...q,executionBinding,executionBindingHash,quoteId},chain),false);
  }
  assert.equal(parseQuoteResponse('{"costs":{"gasUnits":18446744073709551615}}').costs.gasUnits,18446744073709551615n);
  assert(await executionBindingMatches({},{estimateOnly:true}));
  assert.equal(await executionBindingMatches({},{estimateOnly:true,executionBinding:b}),false);
});
