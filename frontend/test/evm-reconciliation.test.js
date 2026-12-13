import assert from 'node:assert/strict';
import test from 'node:test';
import {evmRegistrationPreview,evmRegistrationRecord,evmReceiptText,evmTrackedPageMatches} from '../src/model.js';
import {registrationFixture} from './evm-registration-fixture.js';

const base='evm:8453',avax='evm:43114';
function sample(chainKey,status='SUCCESS'){
  const {result,quote,quoteId,fees,transactionHash,verified}=registrationFixture(chainKey);
  const preview=evmRegistrationPreview(result,chainKey,quoteId,fees,quote);
  const row=evmRegistrationRecord({result,terms:{chainKey,quoteId,fees},quote,preview},transactionHash);
  const receipt={chainKey,quoteId,transactionHash,bindingHash:result.bindingHash,status,
    genesisHash:'0x'+'a'.repeat(64),authority:'NODE_OBSERVATION',bindingSource:'SIGNED_BUILD',
    quoteVerified:false,finalized:false,submitted:false,broadcast:false,verified:false,
    journal:{recovered:true,checkPending:true,checkBalances:false,checkWitness:false,revision:1,reorganizations:0},
    blockHash:null,blockNumber:null,transactionIndex:null,pending:null,settlement:null};
  if(status==='PENDING') receipt.pending={nonce:'9',...fees};
  if(status==='SUCCESS' || status==='REVERTED'){
    const paid=status==='SUCCESS';
    const spent=paid?'9007199254740994':'0',received=paid?'9007199254740996':'0';
    receipt.blockHash='0x'+'b'.repeat(64);
    receipt.blockNumber='0x1';
    receipt.transactionIndex='0x0';
    const {sellToken,buyToken,recipient}=quote.executionBinding;
    receipt.settlement=chainKey===base?
      {status,spent,received,sellToken,buyToken,recipient,feeModel:'JOVIAN',fees:verified.signedEnvelope.fees.cost,
        gasUsed:500000,unspentLimit:paid?'0':result.binding.max_input,
        legs:paid?quote.routes.map(({path,amount_in},i)=>({pool:path.edges[0].pool_id,spent:amount_in,
          received:i?'9007199254740995':'1'})):[]}:
      {status,spent,received,nonce:'9',gasUsed:'50000',effectiveGasPrice:'6',nativeFee:'300000',
        intermediateDelivered:'0',intermediateSpent:'0',intermediateSurplus:'0'};
  }
  return {receipt,row,render:()=>evmReceiptText(receipt,chainKey,row)};
}

test('Base Slipstream recovery rejects a substituted Uni pool or a second leg with identical totals',()=>{
  const {receipt,row}=sample(base);
  const {review,...keys}=row;
  const [uni,slip]=review.legs;
  const settlement=receipt.settlement;
  const original=settlement.legs;
  receipt.registrationReview={...review,legs:[{pool:slip.pool,amount:review.spent}]};
  const render=()=>evmReceiptText(receipt,base,keys);
  assert.throws(render);
  settlement.legs=[{pool:slip.pool,spent:settlement.spent,received:settlement.received}];
  assert.match(render(),/支出差额 0 · 到账差额 -1/);
  assert.throws(()=>evmReceiptText(receipt,base,row));
  receipt.registrationReview.legs[0].pool=uni.pool;
  settlement.legs[0].pool=uni.pool;
  assert.throws(render);
  settlement.legs=original;
  receipt.registrationReview=review;
  assert.match(render(),/Router 登记摘要/);
});

for(const chain of [base,avax]){
  test(chain+' reconciles restored registrations and distinguishes local, journal and legacy evidence',()=>{
    for(const status of ['NOT_OBSERVED','PENDING','SUCCESS','REVERTED']){
      const {receipt,row,render}=sample(chain,status);
      const {review,...listed}=row;
      const restored=()=>evmReceiptText(receipt,chain,listed);
      assert.doesNotMatch(restored(),/对账依据|差额/);
      receipt.registrationReview=structuredClone(review);
      assert.match(render(),/本页核签预览/);
      assert.match(restored(),/Router 登记摘要/);
      if(status==='SUCCESS') assert.match(restored(),/支出差额 0 · 到账差额 -1/);
      else assert.doesNotMatch(restored(),/差额/);
      // Independently valid estimates cannot replace a different local preview.
      receipt.registrationReview.received=String(BigInt(review.received)+1n);
      assert.throws(render);
      if(status==='PENDING'){
        receipt.registrationReview.nonce='11';
        assert.throws(restored);
      }
    }
  });

  test(chain+' rejects malformed journal summaries even before inclusion and on list pages',()=>{
    const {receipt,row}=sample(chain,'NOT_OBSERVED');
    const {review,...listed}=row;
    const invalid=[null,[],{}, {...review,kind:'other'}, {...review,spent:0}, {...review,minOutput:'0'},
      {...review,received:'1'}, {...review,maxInput:'1'}, {...review,nonce:String(1n<<64n)},
      {...review,gasLimit:'20999'}, {...review,maxPriorityFeePerGas:'8'}, {...review,signedTransaction:'invalid'}];
    for(const registrationReview of invalid)
      assert.throws(()=>evmReceiptText({...receipt,registrationReview},chain,listed));
    const item={...listed,refresh:{status:'PENDING',revision:1,reorganizations:0}};
    const page={chainKey:chain,items:[item],stopped:null,nextAfter:null};
    const request={chainKey:chain,refresh:true};
    assert(evmTrackedPageMatches(page,request));
    item.registrationReview=review;
    assert(!evmTrackedPageMatches(page,request));
    delete item.registrationReview;
    item.refresh.registrationReview=review;
    assert(!evmTrackedPageMatches(page,request));
  });

  test(chain+' records public limits only and reports exact signed deltas on success',()=>{
    const {row,render,receipt}=sample(chain);
    assert(!/transaction"|"data"|signed|wire|calldata|secret|tokenBalance/i.test(JSON.stringify(row)));
    assert(!evmTrackedPageMatches({items:[{...row,refresh:null}],chainKey:chain,nextAfter:null,stopped:null},{chainKey:chain}));
    assert.match(render(),/支出差额 0 · 到账差额 -1/);
    receipt.settlement.received='9007199254740994';
    if(chain===base) receipt.settlement.legs[1].received='9007199254740993';
    assert.throws(render);
    const over=sample(chain);
    over.receipt.settlement.spent='9007199254740995';
    assert.throws(over.render);
  });

  test(chain+' checks every pending parameter and never displays settlement deltas on failure or absence',()=>{
    for(const status of ['NOT_OBSERVED','PENDING','REVERTED']) assert.doesNotMatch(sample(chain,status).render(),/差额/);
    for(const key of ['nonce','gasLimit','maxFeePerGas','maxPriorityFeePerGas']){
      const {receipt,render}=sample(chain,'PENDING');
      receipt.pending[key]=String(BigInt(receipt.pending[key])+1n);
      assert.throws(render);
    }
  });
}

test('Base recovered exact output binds both receipt legs and the output target',()=>{
  const {receipt,row}=sample(base);
  const {review,...listed}=row;
  const {settlement:s}=receipt;
  const render=()=>evmReceiptText(receipt,base,listed);
  const exact={...review,kind:'EXACT_OUT',spent:'9007199254740993',minOutput:s.received,received:s.received,
    legs:s.legs.map(({pool,received})=>({pool,amount:received}))};
  receipt.registrationReview=exact;
  assert.match(render(),/支出差额 1 · 到账差额 0/);
  const [a,b]=exact.legs;
  for(const bad of [{minOutput:'1'},{recipient:review.sellToken},{legs:[b,a]},{legs:[a]},
    {legs:[a,{...b,pool:a.pool}]},{legs:[a,{...b,amount:'1'}]},{legs:[{...a,data:'0x'},b]},
    {legs:[{...a,amount:'2'},{...b,amount:String(BigInt(b.amount)-1n)}]}]){
    receipt.registrationReview={...exact,...bad};
    assert.throws(render);
  }
});

test('LFJ recovered two-hop records enforce exact input and exact output surplus rules',()=>{
  const {receipt,row}=sample(avax);
  const {review,...listed}=row;
  const render=()=>evmReceiptText(receipt,avax,listed);
  const s=receipt.settlement;
  Object.assign(s,{intermediateDelivered:'10',intermediateSpent:'10'});
  receipt.registrationReview={...review,intermediateSurplus:'0'};
  assert.match(render(),/到账差额 -1/);
  Object.assign(s,{intermediateDelivered:'12',intermediateSurplus:'2'});
  receipt.registrationReview.intermediateSurplus='2';
  assert.throws(render);
  const exact={...review,kind:'EXACT_OUT',received:s.received,midInput:'10',intermediateSurplus:'2'};
  receipt.registrationReview=exact;
  assert.match(render(),/中间币退款 2/);
  for(const bad of [{kind:'EXACT_IN'},{midInput:'0'},{midInput:'9'},{intermediateSurplus:'1'},
    {midInput:String(1n<<128n)},{received:review.received},{maxInput:String(BigInt(review.spent)+1n)}]){
    receipt.registrationReview={...exact,...bad};
    assert.throws(render);
  }
});

test('Base binds the recipient, token pair, pool order, gas reserve and remaining input',()=>{
  for(const alter of [
    s=>s.recipient=s.buyToken, s=>[s.sellToken,s.buyToken]=[s.buyToken,s.sellToken],
    s=>s.unspentLimit='1',s=>s.legs.reverse(),s=>s.legs[0].received='2',
    s=>s.fees.maximum_funding='4200014',s=>s.fees.operator_gas_limit_reserve='3',
    s=>{s.fees.base_fee_to_vault='999999';s.fees.priority_fee_to_beneficiary='2500001';}
  ]){
    const {receipt,render}=sample(base);
    alter(receipt.settlement);
    assert.throws(render);
  }
});

test('Avalanche enforces signed gas bounds and nonce even for reverted calls',()=>{
  for(const status of ['SUCCESS','REVERTED']){
    for(const change of [{nonce:'8'},{gasUsed:'600001',nativeFee:'3600006'},{effectiveGasPrice:'8',nativeFee:'400000'}]){
      const {receipt,render}=sample(avax,status);
      Object.assign(receipt.settlement,change);
      assert.throws(render);
    }
  }
});

test('list and direct observations require a previously included transaction for each loss',()=>{
  for(const chainKey of [base,avax]){
    for(const [from,to,delta,lost,valid] of [
      ['SUCCESS','REVERTED',1,0,false],
      ['REVERTED','PENDING',2,0,false],
      ['SUCCESS','NOT_OBSERVED',1,1,true],
      ['REVERTED','SUCCESS',1,1,true],
      ['SUCCESS','SUCCESS',1,0,true], // additional evidence
      ['SUCCESS','SUCCESS',1,1,true], // replacement block or LFJ anchor
      ['PENDING','SUCCESS',1,1,false],
      ['NOT_OBSERVED','PENDING',2,2,false],
      ['PENDING','NOT_OBSERVED',2,1,true], // included and lost between reads
      ['NOT_OBSERVED','NOT_OBSERVED',0,0,true]
    ]){
      const {receipt,row,render}=sample(chainKey,to);
      const previous={status:from,revision:3,reorganizations:1};
      const refresh={status:to,revision:3+delta,reorganizations:1+lost};
      const {review,...keys}=row;
      const page={chainKey,items:[{...keys,...previous,refresh}],stopped:null,nextAfter:null};
      assert.equal(evmTrackedPageMatches(page,{chainKey,refresh:true}),valid);
      row.refresh=previous;
      receipt.journal.revision=refresh.revision;
      receipt.journal.reorganizations=refresh.reorganizations;
      if(valid) assert(render().includes('版本 '+refresh.revision+' · 重组 '+refresh.reorganizations+' 次'));
      else assert.throws(render);
    }
  }
});
