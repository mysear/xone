import {opQuantity,opReceiptCharges,v3OpFork} from './v3-op-fees.js';

import {fastLzLen,fjordCost} from './op-data-fees.js';
export {fastLzLen};

// The caller has verified the complete Type 2 envelope. Unlike the unsigned
// oracle estimate, this has no signature allowance. Match MAX_WIRE in Rust.
export function fjordDataFee(signedHex,r){
  if(typeof signedHex!=='string' || signedHex.length>1026 || !/^0x02(?:[0-9a-f]{2})+$/.test(signedHex)){
    throw Error('DirectV2 签名交易格式错误。');
  }
  const bytes=Uint8Array.from(signedHex.slice(2).match(/../g),pair=>parseInt(pair,16));
  const price=opQuantity(r.l1GasPrice)*16n*opQuantity(r.l1BaseFeeScalar,32)+
    opQuantity(r.l1BlobBaseFee)*opQuantity(r.l1BlobBaseFeeScalar,32);
  return fjordCost(fastLzLen(bytes),price);
}

export function directOpCharges(chainId,timestamp,signedHex,r,operatorOracleFee){
  // Go ResolveNativeSemantics pins Base through Jovian. Only OP has a
  // pinned Karst transition. Never admit the activation block itself.
  const time=opQuantity(timestamp,64);
  const fork=chainId==='0x2105' && time>1764691201n?'op-jovian':
    chainId==='0xa'?v3OpFork(10,Number(time)):null;
  if(fork!=='op-jovian' && fork!=='op-karst') throw Error('DirectV2 回执不在支持的费用分叉范围。');
  // op-geth omits both parameters when both are zero. Accept that omission
  // only with a canonical execution-block oracle observation of zero.
  const scalar=Object.hasOwn(r,'operatorFeeScalar'),constant=Object.hasOwn(r,'operatorFeeConstant');
  if(scalar!==constant || (!scalar && operatorOracleFee!==0n) ||
    ['l1Fee','l1GasUsed','l1GasPrice','l1BlobBaseFee','l1BaseFeeScalar','l1BlobBaseFeeScalar'].some(k=>!Object.hasOwn(r,k))){
    throw Error('DirectV2 回执缺少 L1 数据费或运营费证据。');
  }
  const data=fjordDataFee(signedHex,r);
  const charges=opReceiptCharges(scalar?r:{...r,operatorFeeScalar:'0x0',operatorFeeConstant:'0x0'},fork);
  if(data.l1!==charges.l1 || data.l1GasUsed!==opQuantity(r.l1GasUsed,64) || r.l1FeeScalar!=null){
    throw Error('DirectV2 签名交易与回执 L1 数据费不一致。');
  }
  return charges;
}
