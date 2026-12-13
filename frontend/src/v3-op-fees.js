import {v3OpPayerDebit,v3SignedWireDigest} from './model.js?v=v3-chain-scope';
import {fastLzLen,fjordCost} from './op-data-fees.js';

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
  if(!ok) throw new TypeError('OP 回执费用、执行区块或预留金额不一致。');
}
function quantity(value,bits=256){
  verify(typeof value==='string' && value.length<=bits/4+2 && /^0x(?:0|[1-9a-f][0-9a-f]*)$/.test(value));
  return BigInt(value);
}
export {quantity as opQuantity};

// Match historical_op_attributes. The selector alone does not select a
// fork, and a digest of these bytes does not prove consensus or finality.
function attributes({executionEnvironment:env,transactionContext:ctx,rollupAttributesCalldata:raw}){
  const fork=v3OpFork(ctx.chain_id,env.timestamp);
  verify(fork && fork===env.fork);
  return decodeOpAttributes(raw,fork,env.timestamp);
}

// The caller selects the chain's pinned fork from the inclusion timestamp.
export function decodeOpAttributes(raw,fork,timestamp){
  verify(typeof raw==='string' && raw.length<=522 && /^0x[0-9a-f]+$/.test(raw));
  const read=(start,end)=>BigInt('0x'+raw.slice(2+start*2,2+end*2));
  if(fork==='op-regolith' || fork==='op-canyon'){
    verify(raw.length===522 && raw.startsWith('0x015d8eb9') && read(4,36)<1n<<64n &&
      read(36,68)<=BigInt(timestamp) && read(132,164)<1n<<64n);
    return {fork,l1GasPrice:read(68,100),overhead:read(196,228),scalar:read(228,260)};
  }
  const modern=fork==='op-jovian' || fork==='op-karst';
  const [selector,length]=modern?['0x3db6be2b',178]:fork==='op-isthmus'?['0x098999be',176]:['0x440a5e20',164];
  verify(raw.length===2+2*length && raw.startsWith(selector) && read(20,28)<=BigInt(timestamp) &&
    (read(68,100)!==0n || read(4,12)!==0n));
  return {fork,l1GasPrice:read(36,68),l1BlobBaseFee:read(68,100),l1BaseFeeScalar:read(4,8),
    l1BlobBaseFeeScalar:read(8,12),
    ...(length>=176?{operatorFeeScalar:read(164,168),operatorFeeConstant:read(168,176)}:{}),
    ...(modern?{daFootprintGasScalar:read(176,178)}:{})};
}

export async function verifyOpAttributes(build){
  attributes(build);
  verify(await v3SignedWireDigest(build.rollupAttributesCalldata)===build.preSignatureFeeReserve.rollupAttributesSha256);
}

function operatorCharge(fork,gas,scalar,constant){
  const product=gas*scalar;
  return constant+(fork==='op-isthmus'?product/1000000n:product*100n);
}

// The unsigned bound assumes all nonzero literal bytes. A signed envelope
// includes the exact RLP signature, plus the type byte for EIP-1559.
function costs(p,length,gas,bytes){
  const operator=p.operatorFeeScalar===undefined?0n:
    operatorCharge(p.fork,gas,p.operatorFeeScalar,p.operatorFeeConstant);
  if(p.scalar!==undefined || p.fork==='op-ecotone'){
    const gasUnits=bytes?bytes.reduce((n,b)=>n+(b===0?4:16),0):16*length;
    const l1GasUsed=BigInt(gasUnits)+(p.overhead??0n);
    const l1=p.scalar!==undefined?l1GasUsed*p.l1GasPrice*p.scalar/1000000n:
      l1GasUsed*packedPrice(p)/16000000n;
    return {l1,l1GasUsed,operator};
  }
  const compressed=bytes?fastLzLen(bytes):length+Math.ceil(length/32);
  return {...fjordCost(compressed,packedPrice(p)),operator};
}

function packedPrice(p){
  return 16n*p.l1GasPrice*p.l1BaseFeeScalar+p.l1BlobBaseFee*p.l1BlobBaseFeeScalar;
}

export function v3OpFeeReserve(build,length){
  verify(Number.isSafeInteger(length) && length>0 && length<=131072);
  const {l1,operator}=costs(attributes(build),length,BigInt(build.transactionContext.gas_limit));
  return {l1,operator};
}

export function v3OpFeeAmounts(build,wire,gasUsed){
  verify(typeof wire==='string' && wire.length<=262146 && /^0x(?:[0-9a-fA-F]{2})+$/.test(wire));
  const bytes=Uint8Array.from(wire.slice(2).match(/../g),pair=>parseInt(pair,16));
  verify(build.transactionContext.max_priority_fee_per_gas===undefined?bytes[0]>=192:bytes[0]===2);
  return costs(attributes(build),bytes.length,BigInt(gasUsed),bytes);
}

// Isthmus rounds down after division. Jovian and Karst instead charge
// 100 wei per scalar unit per gas. Never infer the fork from field presence.
export function opReceiptCharges(r,fork){
  const l1=quantity(r.l1Fee);
  const modern=fork==='op-jovian' || fork==='op-karst';
  const active=modern || fork==='op-isthmus';
  let operator=0n;
  if(Object.hasOwn(r,'operatorFeeScalar') || Object.hasOwn(r,'operatorFeeConstant')){
    verify(active);
    operator=operatorCharge(fork,quantity(r.gasUsed,64),quantity(r.operatorFeeScalar,32),quantity(r.operatorFeeConstant,64));
    if(Object.hasOwn(r,'operatorFee')) verify(quantity(r.operatorFee)===operator);
  }else if(active) operator=quantity(r.operatorFee);
  else if(Object.hasOwn(r,'operatorFee')) verify(quantity(r.operatorFee)===0n);
  return {l1,operator};
}

// Pre-Ecotone op-geth reports a decimal string, potentially in scientific
// notation. Compare the scaled integer exactly instead of using a float.
function decimalScalar(text){
  verify(typeof text==='string' && text.length<=96);
  const parts=/^(0|[1-9][0-9]*)(?:\.([0-9]+))?(?:e([+-]?[0-9]{1,2}))?$/.exec(text);
  verify(parts);
  const [,integer,fraction='',exponent='0']=parts;
  const digits=BigInt(integer+fraction),shift=6+Number(exponent)-fraction.length;
  if(shift>=0) return digits*10n**BigInt(shift);
  const divisor=10n**BigInt(-shift);
  verify(digits%divisor===0n);
  return digits/divisor;
}

export async function v3OpReceiptFees(template,block,receipt,row,execution,wire){
  const {executionEnvironment:env,transactionContext:ctx,preSignatureFeeReserve:cap}=template;
  const fork=v3OpFork(ctx.chain_id,env.timestamp);
  verify(fork && fork===env.fork && block.hash===env.block_hash && block.parentHash===env.parent_hash &&
    block.miner===env.coinbase &&
    quantity(block.number,64)===BigInt(env.block_number) && quantity(block.timestamp,64)===BigInt(env.timestamp) &&
    quantity(block.baseFeePerGas)===BigInt(env.base_fee) && quantity(block.gasLimit,64)===BigInt(env.gas_limit) &&
    opFeeFields.every(k=>Object.hasOwn(receipt,k)===Object.hasOwn(row,k) && receipt[k]===row[k]));
  await verifyOpAttributes(template);
  const p=attributes(template);
  const {l1,l1GasUsed,operator}=v3OpFeeAmounts(template,wire,quantity(receipt.gasUsed,64));
  verify(quantity(receipt.l1Fee)===l1);
  for(const k of ['l1GasPrice','l1BlobBaseFee','l1BaseFeeScalar','l1BlobBaseFeeScalar',
    'operatorFeeScalar','operatorFeeConstant','daFootprintGasScalar']){
    if(Object.hasOwn(receipt,k)) verify(quantity(receipt[k])===p[k]);
  }
  if(Object.hasOwn(receipt,'l1FeeScalar')) verify(decimalScalar(receipt.l1FeeScalar)===p.scalar);
  if(Object.hasOwn(receipt,'l1GasUsed')) verify(quantity(receipt.l1GasUsed)===l1GasUsed);
  const params=Object.hasOwn(receipt,'operatorFeeScalar');
  verify(params===Object.hasOwn(receipt,'operatorFeeConstant'));
  if(Object.hasOwn(receipt,'operatorFee')) verify(quantity(receipt.operatorFee)===operator);
  else verify(params || operator===0n);
  const total=execution+l1+operator;
  verify(execution<=BigInt(cap.maximumExecutionFeeNative) && l1<=BigInt(cap.maximumL1DataFeeNative) &&
    operator<=BigInt(cap.maximumOperatorFeeNative) && total<=BigInt(cap.maximumTotalFeeNative));
  const net=v3OpPayerDebit(template,execution,quantity(receipt.gasUsed,64),l1,operator);
  return {feeWei:String(total),payerNetDebitWei:String(net),executionFeeWei:String(execution),
    l1FeeWei:String(l1),operatorFeeWei:String(operator)};
}
