// Read only the public HTTP responses emitted by the optional Rust fixture.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {evmTrackedPageMatches,evmReceiptText} from '../src/model.js';

const {page,index,refresh,receipt,proofs}=JSON.parse(readFileSync(0,'utf8'));
const {chainKey}=page;
assert(evmTrackedPageMatches(page,{chainKey,refresh}));
const row=page.items[index];
assert.equal((row.refresh || row).status,'SUCCESS');
const text=evmReceiptText(receipt,chainKey,row);
const s=receipt.settlement;
assert(text.includes('实际支出 '+s.spent+' · 实际到账 '+s.received+'（代币最小单位）'));
const fee=chainKey==='evm:8453' ? s.fees.gross_charge : s.nativeFee;
assert(text.includes('网络费 '+fee+' wei'));
if(chainKey==='evm:43114' && s.intermediateDelivered!=='0'){
  assert(text.includes('中间币退款 '+s.intermediateSurplus+'（最小单位）'));
}
assert.throws(()=>evmReceiptText({...receipt,bindingHash:''},chainKey,row));
if(proofs){
  for(const check of ['状态证明','代币证明','双节点一致','finalized 检查点',chainKey==='evm:8453'?'池余额':'授权额度']){
    assert(text.includes(check));
  }
  for(const field of ['stateProof','tokenProof']){
    for(const key of chainKey==='evm:8453'?['blockHash','stateRoot']:['blockHash','stateRoot','anchorHash']){
      const changed='0x'+(receipt[field][key]==='0x'+'1'.repeat(64)?'2':'1').repeat(64);
      const invalid={...receipt,[field]:{...receipt[field],[key]:changed}};
      assert.throws(()=>evmReceiptText(invalid,chainKey,row));
    }
  }
}
console.log('EVM history contract passed',chainKey,proofs?'with proofs':'ordinary');
