import {v3OpPayerDebit} from './model.js?v=v3-chain-scope';

// Historical SwapRouter replays use the same pinned windows as
// simulation/src/revm_backend/execute.rs. Upgrade blocks require separate
// processing. In particular the pinned Base history ends before Jovian.
export function v3OpFork(chainId,timestamp){
  const start=chainId===10?1686068903:chainId===8453?1686789347:null;
  const end=chainId===10?1799683201:1764691201;
  if(start===null || !Number.isSafeInteger(timestamp) || timestamp<start || timestamp>=end) return null;
  let fork='op-regolith';
  for(const [time,name] of [
    [1704992401,'op-canyon'],[1710374401,'op-ecotone'],[1720627201,'op-fjord'],
    [1726070401,'op-granite'],[1736445601,'op-holocene'],[1746806401,'op-isthmus'],
    [1764691201,'op-jovian'],[1783526401,'op-karst']
  ]){
    if(timestamp===time) return null;
    if(timestamp<time) break;
    fork=name;
  }
  return fork;
}

export const opFeeFields=Object.freeze(['l1Fee','operatorFee','operatorFeeScalar','operatorFeeConstant',
  'l1GasPrice','l1GasUsed','l1BlobBaseFee','l1BaseFeeScalar','l1BlobBaseFeeScalar','l1FeeScalar','daFootprintGasScalar']);

function verify(ok){
  if(!ok) throw Error('OP 回执费用、执行区块或预留金额不一致。');
}
function quantity(value,bits=256){
  verify(typeof value==='string' && value.length<=bits/4+2 && /^0x(?:0|[1-9a-f][0-9a-f]*)$/.test(value));
  return BigInt(value);
}
export {quantity as opQuantity};

// Isthmus rounds down after division. Jovian and Karst instead charge
// 100 wei per scalar unit per gas. Never infer the fork from field presence.
export function opReceiptCharges(r,fork){
  const l1=quantity(r.l1Fee);
  const modern=fork==='op-jovian' || fork==='op-karst';
  const active=modern || fork==='op-isthmus';
  let operator=0n;
  if(Object.hasOwn(r,'operatorFeeScalar') || Object.hasOwn(r,'operatorFeeConstant')){
    verify(active);
    const product=quantity(r.operatorFeeScalar,32)*quantity(r.gasUsed,64);
    operator=quantity(r.operatorFeeConstant,64)+(modern?product*100n:product/1000000n);
    if(Object.hasOwn(r,'operatorFee')) verify(quantity(r.operatorFee)===operator);
  }else if(active) operator=quantity(r.operatorFee);
  else if(Object.hasOwn(r,'operatorFee')) verify(quantity(r.operatorFee)===0n);
  return {l1,operator};
}

export function v3OpReceiptFees(template,block,receipt,row,execution){
  const {executionEnvironment:env,transactionContext:ctx,preSignatureFeeReserve:cap}=template;
  const fork=v3OpFork(ctx.chain_id,env.timestamp);
  verify(fork && fork===env.fork && block.hash===env.block_hash && block.parentHash===env.parent_hash &&
    block.miner===env.coinbase &&
    quantity(block.number,64)===BigInt(env.block_number) && quantity(block.timestamp,64)===BigInt(env.timestamp) &&
    quantity(block.baseFeePerGas)===BigInt(env.base_fee) && quantity(block.gasLimit,64)===BigInt(env.gas_limit) &&
    opFeeFields.every(k=>Object.hasOwn(receipt,k)===Object.hasOwn(row,k) && receipt[k]===row[k]));
  const {l1,operator}=opReceiptCharges(receipt,fork);
  const total=execution+l1+operator;
  verify(execution<=BigInt(cap.maximumExecutionFeeNative) && l1<=BigInt(cap.maximumL1DataFeeNative) &&
    operator<=BigInt(cap.maximumOperatorFeeNative) && total<=BigInt(cap.maximumTotalFeeNative));
  const net=v3OpPayerDebit(template,execution,quantity(receipt.gasUsed,64),l1,operator);
  return {feeWei:String(total),payerNetDebitWei:String(net),executionFeeWei:String(execution),
    l1FeeWei:String(l1),operatorFeeWei:String(operator)};
}
