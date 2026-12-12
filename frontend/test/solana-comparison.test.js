import test from 'node:test';
import assert from 'node:assert/strict';
import {hash} from './build-fixture.js';
import {parseQuoteResponse,solanaSingleRouteRows} from '../src/model.js';

const wsol='So11111111111111111111111111111111111111112';
const protocol='raydium-cpmm-creator';
const single='a'.repeat(64), other='b'.repeat(64), selected='c'.repeat(64);
const seal=e=>{delete e.bindingHash;e.bindingHash=hash(e);return e;};

function sample(out,converted=false) {
  const token=converted?'mint':wsol;
  const fields={chainKey:'solana:test',kind:out?'EXACT_OUT':'EXACT_IN',caller:'payer',recipient:'receiver',
    sellToken:out?token:'asset',buyToken:out?'asset':token};
  const block={chain_key:fields.chainKey,number_or_slot:9007199254740993n,hash:'root',parent_hash:'previous',timestamp_ms:10};
  const snapshotRef={block};
  const priceBookHash='f'.repeat(64), publicationRevision=3;
  const fee=converted?'7502':'5001';
  const common={snapshotRef,quoteViewId:'view',genesisHash:'origin',caller:fields.caller,recipient:fields.recipient,
    sellToken:fields.sellToken,buyToken:fields.buyToken,targetOutput:out?'800':null,
    feeBank:{slot:block.number_or_slot,blockhash:block.hash,networkFeeLamports:'5001'},
    sourceTokenProgram:'TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA',destinationTokenProgram:'TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA',
    quoteBankCoverage:{authority:'OWNER_VERSIONED_QUOTE_ACCOUNTS'},feeAtoms:'5001'};
  if (converted) common.tokenValuation={priceBookHash,publicationRevision,pricedAtMs:15,feeTokenAtoms:fee,
    ratios:{token,tokenAtoms:'3',nativeAtoms:'2',publicationRevision,observedAtMs:9,validUntilMs:50,
      authority:'CONFIGURED_ORACLE_SIGNER_QUORUM',priceTimePolicy:'QUOTE_TIME_WITH_FINALIZED_BANK_ANCHOR',
      anchor:{chain_key:fields.chainKey,genesis_hash:'origin',block_number:block.number_or_slot,
        block_hash:block.hash,parent_hash:block.parent_hash,timestamp_ms:block.timestamp_ms}}};
  const leg=(poolId,sellToken,buyToken,input,output)=>({poolId,protocol,sellToken,buyToken,input,output});
  const split=seal({...common,planHash:selected,actualInput:'1000',actualOutput:'800',routePathEnds:[1,2],
    routeIntermediateBalancesReconciled:true,routeLegs:['one','two'].map(id=>leg(id,fields.sellToken,fields.buyToken,'500','400'))});
  const direct=seal({...common,planHash:other,actualInput:out?'1001':'1000',actualOutput:out?'800':'799'});
  const path=seal({...direct,planHash:single,routePathEnds:[2],routeIntermediateBalancesReconciled:true,
    routeLegs:[leg('three',fields.sellToken,'mid',direct.actualInput,'404'),leg('four','mid',fields.buyToken,'404',direct.actualOutput)]});
  const objective=out?1000n+BigInt(fee):800n-BigInt(fee);
  const comparison={scope:'EVALUATED_SAME_BANK_SOLANA_SINGLE_ROUTES',token,selectedPlanHash:selected,
    selectedEvidenceHash:split.bindingHash,singlePlanHash:single,singleEvidenceHash:path.bindingHash,
    singleObjectiveAtoms:String(out?objective+1n:objective-1n),selectedObjectiveAtoms:String(objective),improvementAtoms:'1'};
  const ranking={version:'xone-solana-candidate-execution-costs/1',costAdjustmentApplied:true,
    selectedExecution:split,selectedPlanHash:selected,solanaSingleRouteComparison:comparison,
    candidateExecutions:{[other]:direct,[selected]:split,[single]:path},priceBookHash,publicationRevision};
  const economics={token,signedAmountAtoms:String(objective),feeAtoms:fee,chainFeeCompleteness:'PREPARED_MESSAGE_SBF_NETWORK_FEE'};
  const q={kind:fields.kind,chainKey:fields.chainKey,quality:{costRanking:ranking},quoteViewId:'view',planHash:selected,
    snapshotRef,executionBinding:{...fields,mode:fields.kind},executionBindingHash:'binding',requestHash:'request',
    consumedIn:'1000',grossBuyAmount:'800',validity:{expiresAtMs:25},netBuyAmountEstimate:null,netSellAmountEstimate:null,
    unavailableReason:'COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE',routeSettlements:[],
    routes:split.routeLegs.map(l=>({amount_in:l.input,amount_out:l.output,edges:[{pool_id:l.poolId,protocol}]})),
    feeAdjustedAmount:{...economics,rankingApplied:true,baseAtoms:out?'1000':'800',valuationTimestampMs:converted?15:null},
    costs:{sourceEvidence:split,quoteRankingApplied:true,rankingObjective:economics,deductedFromQuoteOutput:false,
      nativeUnit:'LAMPORTS',networkFeeNative:'5001',chainFeeCompleteness:economics.chainFeeCompleteness,
      tokenValuationStatus:converted?'AUTHORIZED_SAME_BANK_ORACLE_RATIO':'NATIVE_UNIT_IDENTITY'}};
  if (out) q.buyAmount='800';
  q.routeSettlementHash=hash([out?'exact-out-route-settlement/v1':'exact-in-route-settlement/v1',selected,[]]);
  const identity={request_hash:'request',plan_hash:selected,expires:25,execution_binding_hash:'binding',
    route_settlement_hash:q.routeSettlementHash,solana_fee_binding:{evidence_hash:split.bindingHash,
      cost_adjustment_applied:true,single_route_comparison_hash:hash(comparison)}};
  q.quoteId=(out?'xo-':'')+hash(identity);
  const raw=JSON.stringify(q,(_,v)=>typeof v==='bigint'?'slotMarker':v).replaceAll('"slotMarker"',String(block.number_or_slot));
  return {fields,q:parseQuoteResponse(raw),identity};
}

test('Solana compares a split to a single multi-hop path, including ties and ceil-converted fees',async()=>{
  for (const out of [false,true]) for (const converted of [false,true]) {
    const {fields,q}=sample(out,converted);
    const rows=await solanaSingleRouteRows(fields,q);
    assert.equal(rows.length,2);
    assert.match(rows[0][0],/本次已计价单路径/);
    assert.ok(rows[0][1].startsWith(String(out?(converted?8503:6002):(converted?-6703:-4202))));
    assert.match(rows[1][1],out?/少付 1/:/多收 1/);
    assert.deepEqual(await solanaSingleRouteRows({...fields,recipient:'someone else'},q),[]);
  }
});

test('Solana rejects changed comparisons, unbound candidates and rehashed contradictory executions',async()=>{
  for (const out of [false,true]) for (const mutate of [
    (r,q)=>q.quoteId='old',
    r=>delete r.solanaSingleRouteComparison,
    r=>r.solanaSingleRouteComparison.improvementAtoms='2',
    r=>r.solanaSingleRouteComparison.singlePlanHash=other,
    r=>r.candidateExecutions[other].bindingHash='bad',
    (r,q,e)=>{e.feeBank.slot=3;seal(e);},
    (r,q,e)=>{e.recipient='wrong';seal(e);},
    (r,q,e)=>{e.tokenValuation.feeTokenAtoms='7501';seal(e);},
    (r,q,e)=>{e.rejection={sourceBankUnchanged:true};seal(e);},
    (r,q,e)=>{e.routePathEnds=[2];seal(e);},
    (r,q,e)=>{e[out?'actualInput':'actualOutput']=out?'999':'801';seal(e);},
    (r,q,e)=>{e[out?'targetOutput':'actualInput']='111';seal(e);},
  ]) {
    const {fields,q,identity}=sample(out,true);
    const r=q.quality.costRanking;
    mutate(r,q,r.candidateExecutions[other]);
    if (r.solanaSingleRouteComparison && q.quoteId!=='old') {
      identity.solana_fee_binding.single_route_comparison_hash=hash(r.solanaSingleRouteComparison);
      q.quoteId=(out?'xo-':'')+hash(identity);
    }
    assert.deepEqual(await solanaSingleRouteRows(fields,q),[],String(mutate));
  }
});

test('Solana valuation must cover the quote validity and use the approved Bank price policy',async()=>{
  for (const edit of [{authority:'other'},{priceTimePolicy:'other'},{observedAtMs:11},{validUntilMs:25}]) {
    const {fields,q,identity}=sample(false,true);
    const r=q.quality.costRanking;
    for (const e of Object.values(r.candidateExecutions)) {
      Object.assign(e.tokenValuation.ratios,edit);
      seal(e);
    }
    q.costs.sourceEvidence=r.selectedExecution=r.candidateExecutions[selected];
    const comparison=r.solanaSingleRouteComparison;
    comparison.selectedEvidenceHash=identity.solana_fee_binding.evidence_hash=r.selectedExecution.bindingHash;
    comparison.singleEvidenceHash=r.candidateExecutions[single].bindingHash;
    identity.solana_fee_binding.single_route_comparison_hash=hash(comparison);
    q.quoteId=hash(identity);
    assert.deepEqual(await solanaSingleRouteRows(fields,q),[]);
  }
});
