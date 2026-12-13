import {opQuantity,opReceiptCharges,v3OpFork} from './v3-op-fees.js';

// As in execution-preparation/src/op_packed_cost.rs, adapted from op-geth
// core/types/rollup_cost.go at 79e9d244748a1201fe686ca8a882b5fe7e173348.
// Copyright 2022 The go-ethereum Authors. SPDX-License-Identifier: LGPL-3.0-or-later
// https://www.gnu.org/licenses/lgpl-3.0.html
export function fastLzLen(input){
  const table=new Uint32Array(8192);
  const u24=i=>input[i] | input[i+1]<<8 | input[i+2]<<16;
  const slot=i=>Math.imul(2654435769,u24(i))>>>19;
  const literals=n=>n+Math.ceil(n/32);
  const limit=input.length-13;
  let anchor=0,size=0,i=2;
  while(i<limit-1){
    const key=slot(i),ref=table[key];
    table[key]=i;
    if(i-ref>8191 || u24(i)!==u24(ref)){
      i++;
      continue;
    }
    size+=literals(i-anchor);
    // The upstream comparison counts the first mismatch. The last four
    // bytes are reserved, and two dictionary updates follow each match.
    let length=0;
    do {
      length++;
    }while(i+3+length<input.length-4 && input[ref+2+length]===input[i+2+length]);
    const run=length-1;
    size+=3*Math.floor(run/262)+(run%262>=6?3:2);
    i+=length;
    table[slot(i)]=i;
    table[slot(i+1)]=i+1;
    i+=2;
    anchor=i;
  }
  return size+literals(input.length-anchor);
}

// The caller has verified the complete Type 2 envelope. Unlike the unsigned
// oracle estimate, this has no signature allowance. Match MAX_WIRE in Rust.
export function fjordDataFee(signedHex,r){
  if(typeof signedHex!=='string' || signedHex.length>1026 || !/^0x02(?:[0-9a-f]{2})+$/.test(signedHex)){
    throw Error('DirectV2 签名交易格式错误。');
  }
  const bytes=Uint8Array.from(signedHex.slice(2).match(/../g),pair=>parseInt(pair,16));
  const estimate=836500n*BigInt(fastLzLen(bytes))-42585600n;
  const scaled=estimate<100000000n?100000000n:estimate;
  const price=opQuantity(r.l1GasPrice)*16n*opQuantity(r.l1BaseFeeScalar,32)+
    opQuantity(r.l1BlobBaseFee)*opQuantity(r.l1BlobBaseFeeScalar,32);
  return {l1:scaled*price/1000000000000n,l1GasUsed:scaled*16n/1000000n};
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
