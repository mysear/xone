import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {parseQuoteResponse,router02FailureText} from '../src/model.js';
import {hash} from './build-fixture.js';
import {router02Evidence} from './router02-evidence.js';
import {poolCombinationText, poolSnapshotMatches, poolSnapshotPath, quoteRequest, quoteVerificationMatches} from '../src/model.js';
import {positiveInteger,boundedInteger,routeView,estimateCandidatePools,snapshotView,snapshotHistoryGaps,snapshotTimestamp,escapeHtml,protocolBindingsMatch,singlePreparationPool,evmPreparationPools,evmPreparedSimulationAvailable,evmPreparedEvidenceMatches,evmFeeRequest} from '../src/model.js';
test('only addressed quotes use mode and the unified endpoint, preserving atomic amounts', () => {
  const amount='9007199254740993123456';
  for (const kind of ['EXACT_IN','EXACT_OUT']) {
    const args=kind==='EXACT_IN' ? {sellAmount:amount} : {buyAmount:'123',maxSellAmount:amount};
    const estimate={kind,...args,verification:'FAST'};
    assert.deepEqual(quoteRequest(estimate),{
      path:kind==='EXACT_IN'?'/v1/quote':'/v1/quote-exact-out',body:estimate
    });
    for (const verification of ['FAST','VERIFIED']) {
      const addressed={...args,caller:'from',recipient:'to',verification,slippageBps:50,constraints:{maxHops:3}};
      assert.deepEqual(quoteRequest({...addressed,kind}),{path:'/v1/quotes',body:{...addressed,mode:kind}});
    }
    for (const change of [{verification:'VERIFIED'},{caller:'from'},{recipient:'to'},{mode:kind},
      {kind:'UNKNOWN'},{caller:'from',recipient:' ',verification:'VERIFIED'},
      {caller:'from',recipient:'to',verification:'unknown'}]) {
      assert.throws(()=>quoteRequest({...estimate,...change}));
    }
  }
});
test('transaction quotes cannot change mode, downgrade verification or replace the selected plan', () => {
  const request={kind:'EXACT_OUT',verification:'VERIFIED'};
  const proof={level:'VERIFIED',success:true,planHash:'p',evidenceId:'e',executionContextBlockHash:'b',
    simulatorVersion:'s',executionSelectionHash:'shared'};
  const selection={kind:'SHARED_PREFIX',selectionHash:'shared',basisPlanHash:'p',executionBlockHash:'b'};
  const quote={kind:request.kind,planHash:'p',executionSelectionHash:'shared',verification:proof,
    routeKind:selection.kind,costs:{executionSelectionHash:'shared'},
    quality:{costRanking:{executionSelection:selection}}};
  assert.ok(quoteVerificationMatches(request,quote));
  for (const key of Object.keys(selection)) {
    const quality={costRanking:{executionSelection:{...selection,[key]:'other'}}};
    assert.equal(quoteVerificationMatches(request,{...quote,quality}),false,key);
  }
  const stripped={...quote,executionSelectionHash:undefined,verification:{...proof,executionSelectionHash:undefined},
    quality:{}};
  assert.equal(quoteVerificationMatches(request,stripped),false);
  assert.equal(quoteVerificationMatches(request,{...stripped,costs:{}}),false);
  assert.equal(quoteVerificationMatches(request,{...stripped,routeKind:undefined}),false);
  assert.equal(quoteVerificationMatches(request,{...quote,costs:{executionSelectionHash:'other'}}),false);
  assert.equal(quoteVerificationMatches(request,{...quote,routeKind:'SHARED_DAG'}),false);
  assert.equal(quoteVerificationMatches(request,{...quote,quality:{}}),false);
  const ordinary={...stripped,costs:{},routeKind:undefined};
  assert.ok(quoteVerificationMatches(request,ordinary));
  assert.equal(quoteVerificationMatches(request,{...ordinary,quality:quote.quality}),false);
  for (const key of Object.keys(proof)) {
    assert.equal(quoteVerificationMatches(request,{...quote,verification:{...proof,[key]:null}}),false,key);
  }
  assert.equal(quoteVerificationMatches(request,{...quote,kind:'EXACT_IN'}),false);
  assert.equal(quoteVerificationMatches(request,{...quote,planHash:'other'}),false);
  const fast={...request,verification:'FAST'};
  const indicative={kind:request.kind,verification:{level:'INDICATIVE',success:false}};
  assert.equal(quoteVerificationMatches(request,indicative),false);
  assert.equal(quoteVerificationMatches(fast,quote),false);
  assert.ok(quoteVerificationMatches(fast,indicative));
});

test('pool lookups include explicit chain and view pins even for non-quotable pools', () => {
  const chain = {chainKey:'evm:56', ready:true, viewId:'parent'};
  const pool = {poolId:'a/b?c#d', protocolViewId:'model', available:false};
  assert.equal(poolSnapshotPath(chain, pool),
    '/v1/pools/a%2Fb%3Fc%23d?chainKey=evm%3A56&viewId=parent&protocolViewId=model');
  assert.equal(poolSnapshotPath({...chain,ready:false},pool),null);
  assert.equal(poolSnapshotPath(chain,{...pool,protocolViewId:null}),null);
  assert.equal(poolSnapshotPath(chain,{...pool,poolId:'..'}),null);
});

test('pool response matches the selected pool, adapter, graph and committed block', () => {
  const chain = {chainKey:'solana:localnet',ready:true,viewId:'parent',graphVersion:4,
    snapshotRef:{block:{chain_key:'solana:localnet',number_or_slot:296,hash:'slot296'}}};
  const pool = {poolId:'pair',protocolViewId:'child',protocol:'orca-whirlpools-static',adapterVersion:'v1'};
  const body = {chainKey:chain.chainKey,poolId:pool.poolId,viewId:chain.viewId,
    protocolViewId:pool.protocolViewId,graphVersion:4,snapshotRef:chain.snapshotRef,stateHash:'a'.repeat(64),
    pool:{pool_id:pool.poolId,chain_key:chain.chainKey,protocol:pool.protocol,adapter_version:pool.adapterVersion}};
  assert.ok(poolSnapshotMatches(body,chain,pool));
  for (const field of ['chainKey','viewId','protocolViewId','graphVersion','snapshotRef','poolId','stateHash','pool']) {
    assert.equal(poolSnapshotMatches({...body,[field]:null},chain,pool),false,field);
  }
  for (const field of Object.keys(body.pool)) {
    assert.equal(poolSnapshotMatches({...body,pool:{...body.pool,[field]:'other'}},chain,pool),false,field);
  }
  for (const field of ['hash','number_or_slot','chain_key']) {
    const snapshotRef = {block:{...chain.snapshotRef.block,[field]:'other'}};
    assert.equal(poolSnapshotMatches({...body,snapshotRef},chain,pool),false,field);
  }
});

test('raw amounts retain precision above Number.MAX_SAFE_INTEGER and reject decimal/exponent/overflow',()=>{
  assert.equal(positiveInteger('9007199254740993123456','数量'),'9007199254740993123456');assert.equal(positiveInteger('000123','数量'),'123');
  for(const v of ['0','-1','1e18','0.1','NaN','Infinity',' 10','1'.repeat(1000),(1n<<256n).toString()])assert.throws(()=>positiveInteger(v,'数量'));
});
test('hop and slippage limits are bounded integers',()=>{assert.equal(boundedInteger('4',1,4,'跳数'),4);for(const v of ['5','0','1.5','1e1'])assert.throws(()=>boundedInteger(v,1,4,'跳数'));});
test('ExactIn path and ExactOut snake_case routes preserve protocol/pool/amount',()=>{
  const path={edges:[{protocol:'meteora-dlmm-orders',pool_id:'pool1'}],tokens:['A','B']};
  assert.deepEqual(routeView({path,amount_in:'699',amount_out:'1000'}),routeView({...path,amount_in:'699',amount_out:'1000',target_output:'999'}));assert.deepEqual(routeView({path,amount_in:'699',amount_out:'1000'}).pools,['pool1']);
});
test('estimate candidates count distinct quoted pools by protocol', () => {
  const chain = {pools: [
    {poolId: 'a', protocol: 'orca'},
    {poolId: 'b', protocol: 'raydium'},
    {poolId: 'c', protocol: 'raydium'},
    {poolId: 'd', protocol: 'orca'},
  ]};
  const quote = {quality: {candidatePoolIds: ['b', 'a', 'b', 'c', 'unknown']}};
  assert.deepEqual(estimateCandidatePools(quote, chain), [['orca', 1], ['raydium', 2]]);
  assert.deepEqual(estimateCandidatePools({}, chain), []);
});
test('snapshot uses the public snake_case block identity and markup is escaped',()=>{assert.equal(snapshotView({snapshotRef:{block:{chain_key:'solana:mainnet-beta',number_or_slot:300000000}}}),'solana:mainnet-beta / 300000000');assert.equal(escapeHtml('<script a="1">&'), '&lt;script a=&quot;1&quot;&gt;&amp;');});

test('quote history gaps show the snapshot range and chain unit when present', () => {
  const quality = {historyGaps: [{from: 10, to: 10}, {from: 15, to: 18}]};
  assert.equal(snapshotHistoryGaps({chainKey: 'solana:mainnet', quality}), '槽位 10、15–18');
  assert.equal(snapshotHistoryGaps({chainKey: 'evm:1', quality}), '区块 10、15–18');
  assert.equal(snapshotHistoryGaps({quality: {historyGaps: []}}), null);
  const historyGapArchive = {through: 3, sha256: 'a'.repeat(64)};
  assert.equal(snapshotHistoryGaps({quality: {historyGaps: [], historyGapArchive}}), '历史归档至第 3 条');
  assert.equal(snapshotHistoryGaps({chainKey: 'solana:mainnet', quality: {...quality, historyGapArchive}}),
    '槽位 10、15–18，历史归档至第 3 条');
  assert.equal(snapshotHistoryGaps({}), null);
});

test('pool snapshot shows the Router block timestamp in UTC',()=>{
  assert.equal(snapshotTimestamp({block:{timestamp_ms:Date.UTC(2026,10,28,9,8,7)}}),'2026-11-28 09:08:07 UTC');
  for(const timestamp_ms of [undefined,0,-1,Number.MAX_SAFE_INTEGER]) {
    assert.equal(snapshotTimestamp({block:{timestamp_ms}}),null);
  }
  assert.equal(snapshotTimestamp(null),null);
});

test('protocol bindings reject changed capability views even when the parent view is unchanged',()=>{
 const q={protocolViewIds:{'proto@adapter':'old'}};
 const chain={viewId:'same',protocolViews:[{protocol:'proto',adapterVersion:'adapter',viewId:'old',ready:true}]};
 assert.equal(protocolBindingsMatch(q,chain),true);
 assert.equal(protocolBindingsMatch(q,{...chain,protocolViews:[{...chain.protocolViews[0],viewId:'new'}]}),false);
 assert.equal(protocolBindingsMatch(q,{...chain,protocolViews:[{...chain.protocolViews[0],ready:false}]}),false);
 assert.equal(protocolBindingsMatch(q,{...chain,protocolViews:[]}),false);
 assert.equal(protocolBindingsMatch({},chain),true);
});

test('preparation uses the exact singleton route and protocol, never a supported edge inside a split or multi-hop',()=>{
 const pool={poolId:'p',protocol:'pump-amm-classic-wsol',available:true,execution:{preparation:true}};
 const chain={pools:[pool]};const edge={pool_id:'p',protocol:pool.protocol};
 assert.equal(singlePreparationPool({routes:[{edges:[edge]}]},chain),pool);
 assert.equal(singlePreparationPool({routes:[{path:{edges:[edge]}}]},chain),pool);
 for(const quote of [{routes:[]},{routes:[{edges:[edge]},{edges:[edge]}]},{routes:[{edges:[edge,{pool_id:'other',protocol:'other'}]}]},{routes:[{edges:[{...edge,protocol:'other'}]}]}])assert.equal(singlePreparationPool(quote,chain),null);
 assert.equal(singlePreparationPool({routes:[{edges:[edge]}]},{pools:[{...pool,available:false}]}),null);
});


test('EVM preparation requires every exact route pool and keeps fee budgets in strings',()=>{
 const edge={pool_id:'a',protocol:'uniswap-v2-complete'};const pool={poolId:'a',protocol:edge.protocol,available:true,execution:{evmPreparation:true}};
 const chain={chainKey:'evm:1',pools:[pool]};const quote={chainKey:'evm:1',routes:[{edges:[edge]}]};
 assert.deepEqual(evmPreparationPools(quote,chain),[pool]);
 assert.deepEqual(evmPreparationPools({...quote,routes:[{edges:[edge,edge]}]},chain),[]);
 assert.deepEqual(evmPreparationPools({...quote,chainKey:'evm:2'},chain),[]);
 assert.deepEqual(evmPreparationPools(quote,{...chain,pools:[{...pool,execution:{}}]}),[]);
 const second={...pool,poolId:'b'};const multi={...quote,routes:[{edges:[edge,{...edge,pool_id:'b'}]}]};
 assert.deepEqual(evmPreparationPools(multi,{...chain,pools:[pool,second]}),[pool,second]);
 assert.deepEqual(evmPreparationPools({...multi,kind:'EXACT_OUT'},{...chain,pools:[pool,second]}),[pool,second]);
 assert.deepEqual(evmFeeRequest('500000','3000000000','1000000000','1500000000000000'),{gas_limit:'500000',max_fee_per_gas:'3000000000',max_priority_fee_per_gas:'1000000000',max_network_fee:'1500000000000000'});
 assert.deepEqual(evmFeeRequest('21000','0','0','0'),{gas_limit:'21000',max_fee_per_gas:'0',max_priority_fee_per_gas:'0',max_network_fee:'0'});
 for(const args of [['20999','0','0','0'],['21000','1','2','42000'],['21000','2','1','1'],['21000','1e10','0','1000000000000']]) assert.throws(()=>evmFeeRequest(...args));
});

test('EVM independent simulation requires every selected pool runtime and retains authority boundaries',async()=>{
 const pool={poolId:'pool',protocol:'uniswap-v2-complete',available:true,execution:{evmPreparation:true,evmIndependentLocalSimulation:true}};
 const q={chainKey:'evm:1',kind:'EXACT_IN',quoteId:'q',planHash:'plan',quoteViewId:'view',grossBuyAmount:'9',routes:[{edges:[{pool_id:'pool',protocol:pool.protocol}]}]};
 const chain={chainKey:'evm:1',pools:[pool]};
 assert.equal(evmPreparedSimulationAvailable(q,chain),true);
 assert.equal(evmPreparedSimulationAvailable(q,{...chain,pools:[{...pool,execution:{evmPreparation:true}}]}),false);
});
function changeRouterMeasurement(evidence,change){
 const edited=structuredClone(evidence),prep=edited.preparedExecution;
 change(prep.simulation);
 edited.outcome=structuredClone(prep.simulation);
 delete prep.commitment_hash;
 prep.commitment_hash=hash(prep);
 return edited;
}
for(const kind of ['in','out']) test('Router02 exact-'+kind+' requires complete worker evidence and funding',async()=>{
 const form=parseQuoteResponse(await readFile(new URL('./evm-preparation/exact-'+kind+'.json',import.meta.url),'utf8'));
 const {prepared:p,quote}=form;
 const evidence=router02Evidence(form);
 const digest=evidence.preparedExecution.unsigned_transaction_hash;
 const matches=e=>evmPreparedEvidenceMatches(quote,p,e,digest);
 assert.equal(await matches(evidence),true);
 assert.equal(await router02FailureText(quote,p,evidence,digest),'');
 assert.equal(await evmPreparedEvidenceMatches(quote,{...p,inputLimit:'5'},evidence,digest),false);
 assert.equal(await evmPreparedEvidenceMatches(quote,p,evidence,'00'.repeat(32)),false);
 for(const key of ['quoteId','quoteViewId','apiPreparationHash','rpcPreparationHash','bindingHash','planHash']){
  assert.equal(await matches({...evidence,[key]:'other'}),false,key);
 }
 for(const key of Object.keys(evidence)){
  const partial={...evidence};
  delete partial[key];
  assert.equal(await matches(partial),false,key);
 }
 for(const change of [
  e=>e.verified=true,
  e=>e.authority='PUBLIC_VERIFIED',
  e=>e.outcome.actual_input_consumed='4',
  e=>e.preparedExecution.simulation.actual_buy_amount='10',
  e=>e.costs.approvalNative=null,
  e=>e.costs.callerApproval.authority='UNAVAILABLE',
  e=>e.costs.callerApproval.requiredInput='0',
  e=>e.costs.nativeFunding.sourceBalanceNative='0',
  e=>e.costs.feeBreakdown[0].parts.priorityFeeNative='0'
 ]){
  const edited=structuredClone(evidence);
  change(edited);
  assert.equal(await matches(edited),false,String(change));
 }
 // Recompute the outer commitment so rejection must depend on the measurements.
 for(const change of [
  s=>s.balances.recipient_buy_after='0',
  s=>s.native_fees.caller_after='0',
  s=>s.observations.find(o=>o.phase==='caller_allowance_before').output='0x'+'0'.repeat(64),
  s=>s.observations.push(s.observations[0]),
  s=>s.observations.shift(),
  s=>s.execution.sender_nonce_after++,
  s=>s.unused_input_budget='1'
 ]){
  assert.equal(await matches(changeRouterMeasurement(evidence,change)),false,String(change));
 }
});
for(const kind of ['in','out']) test('Router02 exact-'+kind+' reconciles failed execution separately from success',async()=>{
 const form=parseQuoteResponse(await readFile(new URL('./evm-preparation/exact-'+kind+'.json',import.meta.url),'utf8'));
 const {prepared:p,quote:q}=form;
 for(const [failure,reason] of [['REVERT','交易回滚'],['HALT','执行中止'],['MISMATCH','执行结果与计划不符']]){
  const evidence=router02Evidence(form,failure);
  const digest=evidence.preparedExecution.unsigned_transaction_hash;
  const explain=e=>router02FailureText(q,p,e,digest);
  const text=await explain(evidence);
  const debit=failure==='MISMATCH'?BigInt(q.consumedIn)-1n:0n;
  const credit=failure==='MISMATCH'?BigInt(q.grossBuyAmount)-1n:0n;
  const gas=evidence.outcome.execution.gas_used,fee=BigInt(gas)*BigInt(evidence.fees.gasPriceWei);
  for(const part of [reason,`实际输入 ${debit} / 到账 ${credit}`,`Gas ${gas}`,`执行费 ${fee} wei`,
      `付款人原生币净支出 ${fee} wei`,'未广播']){
   assert(text.includes(part),failure+' missing '+part);
  }
  if(kind==='out') assert(text.includes(`未用输入预算 ${BigInt(q.maxSellAmount)-debit}`));
  else assert(!text.includes('未用输入预算'));
  assert(!text.includes('OutOfGas'));
  assert.equal(await evmPreparedEvidenceMatches(q,p,evidence,digest),false);
  assert.equal(await router02FailureText(q,p,evidence,'00'.repeat(32)),'');
  if(failure==='MISMATCH'){
   // The measured transfers reconcile, but could not survive a revert.
   const reverted=changeRouterMeasurement(evidence,s=>Object.assign(s.execution,
    {status:'REVERT',output:'0x',return_classification:'EMPTY',gas_refunded:0}));
   assert.equal(await explain(reverted),'');
  }
  for(const change of [
   e=>e.verification.success=true,
   e=>e.productionReady=true,
   e=>e.apiPreparationHash='00'.repeat(32),
   e=>e.costs.callerApproval.observedAllowance='0',
   e=>e.costs.payerNetNativeDebit='0',
   e=>e.fees.evmFeeWei='0',
   e=>e.outcome.execution.gas_used++
  ]){
   const edited=structuredClone(evidence);
   change(edited);
   assert.equal(await explain(edited),'',String(change));
  }
  // Even a consistent public commitment cannot justify contradictory measurements.
  for(const change of [
   s=>s.matches_plan=true,
   s=>s.execution.status='OTHER',
   s=>s.execution.halt_reason=failure==='HALT'?null:'untrusted',
   s=>s.execution.return_classification='OPAQUE',
   s=>s.execution.sender_nonce_after++,
   s=>s.native_fees.caller_after='0',
   s=>s.observations.find(o=>o.phase==='caller_allowance_before').output='0x'+'0'.repeat(64),
   s=>s.balances.caller_sell_after='0',
   s=>s.balances.recipient_buy_after='1',
   s=>s.unused_input_budget='1',
   s=>s.refund='1'
  ]) assert.equal(await explain(changeRouterMeasurement(evidence,change)),'',String(change));
 }
});
test('Router02 reports a measured ExactIn overcharge only as a failure diagnostic',async()=>{
 for(const kind of ['in','out']){
  const form=parseQuoteResponse(await readFile(new URL('./evm-preparation/exact-'+kind+'.json',import.meta.url),'utf8'));
  const {prepared:p,quote:q}=form;
  const debit=BigInt(p.inputLimit)+1n;
  // The nominal ABI amounts are unchanged. The caller's balance proves an extra debit.
  const failed=changeRouterMeasurement(router02Evidence(form),s=>{
   s.matches_plan=false;
   s.actual_input_consumed=String(debit);
   const after=BigInt(s.balances.caller_sell_before)-debit;
   s.balances.caller_sell_after=String(after);
   s.observations.find(o=>o.phase==='caller_sell_after').output='0x'+after.toString(16).padStart(64,'0');
   if(kind==='out') s.unused_input_budget='-1';
  });
  failed.verification.success=false;
  const digest=failed.preparedExecution.unsigned_transaction_hash;
  assert.equal(await evmPreparedEvidenceMatches(q,p,failed,digest),false);
  const text=await router02FailureText(q,p,failed,digest);
  if(kind==='out'){
   assert.equal(text,'');
   continue;
  }
  assert(text.includes('执行结果与计划不符') && text.includes('超出输入上限 1（最小单位）'));
  assert(text.includes(`实际输入 ${debit} / 到账 ${q.grossBuyAmount}`));
  const inconsistent=changeRouterMeasurement(failed,s=>{
   s.observations.find(o=>o.phase==='caller_sell_after').output='0x'+'0'.repeat(64);
  });
  assert.equal(await router02FailureText(q,p,inconsistent,digest),'');
 }
});
test('addressed ExactOut candidates require the matching chain, protocol and pool result', () => {
  const chainKey = 'evm:8453';
  const protocol = 'aerodrome-v2-volatile';
  const capabilities = {exactOutCombinations: [{chainKey, protocols: [protocol, 'uniswap-v3']}]};
  const eligible = {scope: 'POOL_ONLY', multiHop: true, orderedSplit: true, reason: null};
  const pool = {protocol, capabilities, exactOutCombinationEligibility: eligible};
  const text = overrides => poolCombinationText({...pool, exactOutCombinationEligibility: {...eligible, ...overrides}}, chainKey);
  assert.equal(text({}), '双地址 ExactOut 候选 · 多跳、有序拆单');
  assert.equal(text({multiHop: false}), '双地址 ExactOut 候选 · 有序拆单');
  assert.equal(text({orderedSplit: false}), '双地址 ExactOut 候选 · 多跳');
  assert.equal(text({scope: 'UNKNOWN'}), '');
  assert.equal(text({orderedSplit: 'false'}), '');
  assert.equal(poolCombinationText(pool, 'evm:10'), '');
  assert.equal(poolCombinationText({...pool, protocol: 'aerodrome-v2-stable'}, chainKey), '');
  assert.equal(poolCombinationText({protocol, capabilities}, chainKey), '');
  assert.equal(poolCombinationText({...pool, capabilities: {}}, chainKey), '');
  const unavailable = reason => text({multiHop: false, orderedSplit: false, reason});
  assert.match(unavailable('MISSING_V2_SWAP_STATE'), /缺少 V2 交换状态/);
  assert.match(unavailable('MISSING_RAW_BALANCES'), /缺少池内实际余额/);
  assert.match(unavailable('ROUTING_LIMITS'), /路由配置限制/);
});
