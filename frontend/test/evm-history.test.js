import assert from 'node:assert/strict';
import test from 'node:test';
import {evmTrackedPageMatches,evmReceiptText} from '../src/model.js';

const base='evm:8453', avax='evm:43114';
const hash=n=>'0x'+n.repeat(64);
const address=n=>'0x'+n.repeat(40);
const row={transactionHash:hash('2'),bindingHash:'3'.repeat(64),quoteId:'xo-'+'4'.repeat(64),
  status:'REGISTERED',revision:0,reorganizations:0,refresh:null};
const next={...row,transactionHash:hash('5')};
const request={chainKey:base,limit:2,after:hash('1')};
const page={chainKey:base,items:[row,next],nextAfter:next.transactionHash,stopped:null};
function receipt(chainKey,status='SUCCESS'){
  const result={
    chainKey,genesisHash:hash('a'),quoteId:row.quoteId,transactionHash:row.transactionHash,bindingHash:row.bindingHash,
    bindingSource:'SIGNED_BUILD',authority:'NODE_OBSERVATION',submitted:false,broadcast:false,
    finalized:false,verified:false,quoteVerified:false,status,
    blockNumber:null,blockHash:null,transactionIndex:null,pending:null,settlement:null,
    journal:{revision:1,reorganizations:0,checkBalances:false,checkWitness:false,recovered:true,checkPending:true}
  };
  if(status==='NOT_OBSERVED') return result;
  if(status==='PENDING'){
    result.pending={nonce:'2',gasLimit:'99999',maxFeePerGas:'12345',maxPriorityFeePerGas:'2'};
    return result;
  }
  const paid=status==='SUCCESS';
  const settlement={status,spent:paid?'98765432101234567891':'0',received:paid?'12':'0'};
  if(chainKey===base){
    Object.assign(settlement,{sellToken:address('a'),buyToken:address('b'),recipient:address('c'),
      unspentLimit:'38',feeModel:'JOVIAN',gasUsed:50000,
      fees:{effective_gas_price:'23',execution_fee:'1150000',l1_data_fee:'31',operator_fee:'17',
        gross_charge:'1150048',total_gas_refund:'195',upfront_charge:'1150243'}});
  }else{
    Object.assign(settlement,{nonce:'2',gasUsed:'40000',effectiveGasPrice:'250000000000',
      nativeFee:'10000000000000000',intermediateDelivered:paid?'11':'0',intermediateSpent:paid?'8':'0',
      intermediateSurplus:paid?'3':'0'});
  }
  return {...result,blockNumber:'0x20',blockHash:hash('6'),transactionIndex:'0x0',settlement};
}

test('EVM summaries require ordered hashes, valid provenance and an exact next cursor',()=>{
  assert(evmTrackedPageMatches(page,request));
  for(const change of [
    {chainKey:avax},{items:[next,row]},{items:[row,row]},{items:[row]},{nextAfter:row.transactionHash},
    {stopped:'RATE_LIMITED'},{items:[{...row,settlement:{}}],nextAfter:null}
  ]) assert(!evmTrackedPageMatches({...page,...change},request));
  assert(!evmTrackedPageMatches(page,{...request,after:row.transactionHash}));
  for(const change of [{quoteId:null},{bindingHash:hash('a')},{status:'PENDING'},{revision:2},
    {transactionHash:hash('0')},{transactionHash:hash('B')},{refresh:{}},{signedTransaction:'invalid'}]){
    assert(!evmTrackedPageMatches({...page,items:[{...row,...change},next]},request));
  }
});

test('EVM partial refresh resumes after attempted rows, including an isolated failure',()=>{
  const params={...request,refresh:true};
  const current={...row,status:'SUCCESS',revision:2,reorganizations:0};
  const change={status:'NOT_OBSERVED',revision:3,reorganizations:1};
  const failed={...next,refresh:{error:'TRANSACTION_RPC_INVALID'}};
  const data={...page,items:[{...current,refresh:change},failed]};
  assert(evmTrackedPageMatches(data,params));
  for(const stopped of ['RATE_LIMITED','SIMULATION_TIMEOUT']){
    const partial={...data,items:[failed],stopped};
    assert(evmTrackedPageMatches(partial,params));
    assert(!evmTrackedPageMatches({...partial,nextAfter:null},params));
    assert(!evmTrackedPageMatches({...partial,items:[]},params));
  }
  for(const refresh of [null,{...change,revision:1},{...change,reorganizations:2},
    {...change,status:'SUCCEEDED'},{...change,error:'TRANSACTION_RPC_INVALID'},{error:'unsafe text'}])
    assert(!evmTrackedPageMatches({...data,items:[{...current,refresh},failed]},params));
});

test('single receipt pins the local registration and distinguishes missing from pending',()=>{
  for(const chain of [base,avax]){
    const pending=receipt(chain,'PENDING');
    assert.match(evmReceiptText(pending,chain,row),/待打包.*\n[\s\S]*最高单价 12345 wei/);
    assert.match(evmReceiptText(receipt(chain,'NOT_OBSERVED'),chain,row),/实际收付和费用未知/);
    for(const change of [{transactionHash:hash('1')},{bindingHash:'2'.repeat(64)},{quoteId:'5'.repeat(64)},
      {bindingSource:'CALLER_SUPPLIED'},{finalized:true},{submitted:true},{verified:true},{broadcast:true},
      {chainKey:'evm:1'},{pending:null},{blockHash:hash('a')},{status:'NOT_OBSERVED'},
      {journal:{...pending.journal,checkPending:false}},{settlement:{}}]){
      assert.throws(()=>evmReceiptText({...pending,...change},chain,row));
    }
    assert.throws(()=>evmReceiptText(pending,chain,{...row,refresh:{status:'SUCCESS',revision:2,reorganizations:0}}));
  }
});

test('EVM included amounts and refunds use exact chain-specific fee arithmetic, including rollback',()=>{
  const b=receipt(base), a=receipt(avax);
  assert.match(evmReceiptText(b,base,row),/实际支出 98765432101234567891 · 实际到账 12/);
  assert.match(evmReceiptText(b,base,row),/网络费 1150048 wei/);
  assert.match(evmReceiptText(a,avax,row),/中间币退款 3/);
  for(const field of ['gross_charge','l1_data_fee','total_gas_refund','execution_fee']){
    const changed=receipt(base);
    changed.settlement.fees[field]='0';
    assert.throws(()=>evmReceiptText(changed,base,row));
  }
  for(const field of ['spent','received','intermediateSpent','nativeFee','gasUsed']){
    const changed=receipt(avax);
    changed.settlement[field]=field==='nativeFee'?'10000000000000001':'0';
    assert.throws(()=>evmReceiptText(changed,avax,row));
  }
  for(const chain of [base,avax]){
    const rollback=receipt(chain,'REVERTED');
    assert.match(evmReceiptText(rollback,chain,row),/执行回滚/);
    rollback.settlement.received='1';
    assert.throws(()=>evmReceiptText(rollback,chain,row));
  }
});

test('dual-node checkpoint evidence is separate from declaring finality',()=>{
  const r=receipt(base);
  Object.assign(r.journal,{checkFinality:true,checkWitness:true,checkBalances:true});
  r.settlement.balances={nonceBefore:1,nonceAfter:2};
  r.witness={sources:2,matched:true};
  assert.throws(()=>evmReceiptText(r,base,row));
  r.finality={blockNumber:'0x21',blockHash:hash('8'),finalizedTagCoversReceipt:true};
  assert.match(evmReceiptText(r,base,row),/双节点 finalized 检查点覆盖收录区块/);
  r.finality.blockNumber='0x1f';
  assert.throws(()=>evmReceiptText(r,base,row));
});

test('proof summaries must share the receipt block, state root and Coreth anchor',()=>{
  for(const chain of [base,avax]){
    const r=receipt(chain);
    Object.assign(r.journal,{checkStateProof:true,checkTokenProof:true,checkBalances:true});
    r.settlement.balances={callerSellBefore:r.settlement.spent,callerSellAfter:'0'};
    r.stateProof={blockHash:r.blockHash,stateRoot:hash('c')};
    if(chain===base){
      r.journal.checkPoolBalances=true;
      r.settlement.balances.poolAudit={pools:2};
    }else{
      r.receiptCommitment={anchorHash:hash('d')};
      r.stateProof.anchorHash=r.receiptCommitment.anchorHash;
    }
    r.tokenProof={...r.stateProof,tokens:{}};
    const render=value=>evmReceiptText(value,chain,row);
    assert.match(render(r),/状态证明、代币证明/);
    for(const field of ['stateProof','tokenProof']){
      for(const key of Object.keys(r.stateProof)){
        assert.throws(()=>render({...r,[field]:{...r[field],[key]:hash('e')}}));
      }
    }
    for(const flag of ['checkBalances','checkStateProof','checkTokenProof',...(chain===base?['checkPoolBalances']:[])]){
      assert.throws(()=>render({...r,journal:{...r.journal,[flag]:false}}));
    }
    r.stateProof.stateRoot=r.tokenProof.stateRoot=hash('0');
    assert.throws(()=>render(r));
  }
});
