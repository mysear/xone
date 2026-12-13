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

for(const chain of [base,avax]){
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
