import test from 'node:test';
import assert from 'node:assert/strict';
import {quoteStateMessage, headPolicy, encodeQuoteRequest, parseQuoteResponse, quoteFreshnessMatches, quoteFreshnessRows} from '../src/model.js';

test('local estimates expose snapshot age without inventing an observation or execution validity',()=>{
  const chainKey='evm:1';
  const q={chainKey,snapshotRef:{block:{chain_key:chainKey,number_or_slot:10}},estimateOnly:true,
    stateAgeMs:0,observedHead:null,observedAtMs:null,stateAgeBlocks:null,finality:'UNKNOWN'};
  assert.ok(quoteFreshnessMatches({chainKey},q));
  assert.match(JSON.stringify(quoteFreshnessRows(q)),/0 毫秒.*未知.*未请求/);
  assert.ok(!quoteFreshnessMatches({chainKey},{...q,finality:'FINALIZED'}));
  assert.ok(!quoteFreshnessMatches({chainKey},{...q,validity:{maxBlock:10}}));
  assert.ok(!quoteFreshnessMatches({chainKey,statePolicy:headPolicy('0')},q));
});

test('HEAD checks bind the observed slot, allowed lag, expiry and maximum slot to the request',()=>{
  const chainKey='solana:localnet',statePolicy=headPolicy('2'),request={chainKey,statePolicy};
  const block={chain_key:chainKey,number_or_slot:296,hash:'a'};
  const q={chainKey,statePolicy,snapshotRef:{block},stateAgeMs:230,finality:'UNKNOWN',
    observedHead:{...block,number_or_slot:298,hash:'b'},observedAtMs:1700000000000,stateAgeBlocks:2,
    validity:{expiresAtMs:1700000000200,maxBlock:298}};
  assert.ok(quoteFreshnessMatches(request,q));
  assert.match(JSON.stringify(quoteFreshnessRows(q)),/槽位 298.*2 \/ 2 槽位.*2023-11-14T22:13:20.200Z.*链头上限/);
  for (const patch of [{stateAgeBlocks:1},{observedHead:{...q.observedHead,chain_key:'evm:1'}},
      {validity:{...q.validity,maxBlock:299}},{statePolicy:headPolicy('3')},{observedAtMs:null},
      {observedHead:{...q.observedHead,number_or_slot:299},stateAgeBlocks:3}]) {
    assert.ok(!quoteFreshnessMatches(request,{...q,...patch}));
  }
});

test('HEAD limit preserves zero and u64 saturation without rounding',()=>{
  assert.equal(headPolicy('0').maxAgeBlocks,0);
  for(const invalid of ['-1','1.5','1e5','18446744073709551616']) assert.throws(()=>headPolicy(invalid));
  const statePolicy=headPolicy('18446744073709551615');
  const raw=encodeQuoteRequest({statePolicy});
  assert.equal(raw,'{"statePolicy":{"consistency":"HEAD","maxAgeBlocks":18446744073709551615}}');
  const chainKey='evm:1',block={chain_key:chainKey,number_or_slot:3,hash:'a'};
  const validity=parseQuoteResponse('{"maxBlock":18446744073709551615,"expiresAtMs":1700000000100}');
  assert.equal(validity.maxBlock,18446744073709551615n);
  assert.ok(quoteFreshnessMatches({chainKey,statePolicy},{chainKey,...parseQuoteResponse(raw),validity,
    snapshotRef:{block},observedHead:block,observedAtMs:1700000000000,stateAgeBlocks:0,
    finality:'UNKNOWN',stateAgeMs:123}));
});

const chain = 'evm:1';
const mark = {
  numberOrSlot:'18446744073709551615', journalSeq:'9007199254740993',
  onlineGeneration:'0', canonicalEpoch:'12', timestampMs:'1700000000000',
  blockHash:'0x'+'a'.repeat(64),
};
const failure = {chainKey:chain,error:'CHAIN_NOT_READY',stateWatermark:mark};

test('diagnostic heads retain exact decimal counters and chain units', () => {
  const text = quoteStateMessage(chain,failure);
  for (const part of ['当前链未就绪', '区块 '+mark.numberOrSlot, '日志序号 '+mark.journalSeq,
    '2023-11-14 22:13:20 UTC', '规范链纪元 12', '在线代次 0', mark.blockHash, '可能已撤销']) {
    assert.ok(text.includes(part),part);
  }
  const solana = 'solana:localnet';
  assert.match(quoteStateMessage(solana, {
    chainKey:solana,error:'STATE_TOO_OLD',
    stateWatermark:{...mark,numberOrSlot:'296',blockHash:'1'.repeat(31)+'2'},
  }), /快照已过期.*槽位 296/);
});

test('legacy, cross-chain and malformed diagnostic heads cannot supply state facts', () => {
  const fallback = quoteStateMessage(chain,{error:failure.error});
  assert.match(fallback,/未就绪/);
  assert.equal(quoteStateMessage('evm:56',failure),fallback);
  assert.equal(quoteStateMessage(chain,{...failure,chainKey:undefined}),fallback);
  for (const stateWatermark of [null,{}, {...mark,numberOrSlot:123}, {...mark,blockHash:'<script>'},
    {...mark,canonicalEpoch:'-1'}, {...mark,journalSeq:'18446744073709551616'},
    {...mark,timestampMs:'9007199254740993'}, {...mark,onlineGeneration:undefined}]) {
    assert.equal(quoteStateMessage(chain,{...failure,stateWatermark}),fallback);
  }
  assert.equal(quoteStateMessage(chain,{...failure,error:'NO_ROUTE'}),'');
  assert.equal(quoteStateMessage(chain,null),'');
});
