// Read only the public HTTP responses emitted by the optional Rust fixture.
import assert from 'node:assert/strict';
import {readFileSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {isDeepStrictEqual} from 'node:util';
import {evmTrackedPageMatches,evmReceiptText} from '../src/model.js';

const {page,index,refresh,receipt,proofs,direct}=JSON.parse(readFileSync(0,'utf8'));
const dir=process.env.XONE_EVM_RECONCILIATION_DIR;
if(dir){
  const {transactionHash,bindingHash,chainKey,status,journal}=receipt;
  assert(/^0x[0-9a-f]{64}$/.test(transactionHash) && /^[0-9a-f]{64}$/.test(bindingHash));
  const file=join(dir,transactionHash+'-'+bindingHash);
  const original=JSON.parse(readFileSync(file+'.json','utf8'));
  assert(original.chainKey===chainKey && original.status==='REGISTERED');
  // Replay both observations in order. The independent list/proof runs
  // use fresh journals and must not inherit this sequence's revision.
  if(direct && status==='SUCCESS'){
    original.refresh=JSON.parse(readFileSync(file+'.pending.json','utf8'));
    assert.equal(original.refresh.status,'PENDING');
  }
  // An independent client has just the recovery keys and observation.
  // Never use the original review as a fallback when exercising this path.
  const {review,...keys}=original;
  assert(review && isDeepStrictEqual(review,receipt.registrationReview));
  const local=evmReceiptText(receipt,chainKey,original);
  const detail=evmReceiptText(receipt,chainKey,keys);
  assert(local.includes('本页核签预览') && detail.includes('Router 登记摘要'));
  const changed={...review,nonce:review.nonce==='0'?'1':'0'};
  assert.throws(()=>evmReceiptText({...receipt,registrationReview:changed},chainKey,original));
  assert.throws(()=>evmReceiptText({...receipt,registrationReview:{...review,gasLimit:'0'}},chainKey,keys));
  if(direct && status==='PENDING'){
    assert(detail.includes('待打包') && !detail.includes('到账差额'));
    const {revision,reorganizations}=journal;
    writeFileSync(file+'.pending.json',JSON.stringify({status,revision,reorganizations}),{flag:'wx'});
  }else{
    assert.equal(status,'SUCCESS');
    const {spent,received}=review;
    const debit=BigInt(receipt.settlement.spent)-BigInt(spent);
    const credit=BigInt(receipt.settlement.received)-BigInt(received);
    assert(detail.includes('预计支出 '+spent+' · 预计到账 '+received+'（代币最小单位）') &&
      detail.includes('支出差额 '+debit+' · 到账差额 '+credit+'（'));
  }
  console.log('EVM restored review passed',chainKey,direct?'direct':proofs?'proofs':'ordinary',status);
  console.log('EVM reconciliation passed',chainKey,direct?'direct':proofs?'proofs':'ordinary',status);
}
if(!direct)checkPage();

function checkPage(){
  const {chainKey}=page;
  assert(evmTrackedPageMatches(page,{chainKey,refresh}));
  assert(!JSON.stringify(page).includes('"registrationReview"'));
  const row=page.items[index];
  assert.equal((row.refresh || row).status,'SUCCESS');
  const text=evmReceiptText(receipt,chainKey,row);
  assert(text.includes('Router 登记摘要') && text.includes('支出差额') && text.includes('到账差额'));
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
}
