import test from 'node:test';
import assert from 'node:assert/strict';
import {quoteStateMessage} from '../src/model.js';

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
