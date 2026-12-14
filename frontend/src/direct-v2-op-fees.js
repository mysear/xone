import {decodeOpAttributes,opQuantity,opReceiptCharges,v3OpFork} from './v3-op-fees.js';
import {rlp} from './model.js?v=v3-chain-scope';
import {keccak256,v3WireHash} from './keccak.js';
import {fastLzLen,fjordCost} from './op-data-fees.js';
export {fastLzLen};

// The caller has verified the complete Type 2 envelope. Unlike the unsigned
// oracle estimate, this has no signature allowance. Match MAX_WIRE in Rust.
export function fjordDataFee(signedHex,r){
  return signedDataFee(signedHex,r,512);
}

function signedDataFee(signedHex,r,maxBytes){
  if(typeof signedHex!=='string' || signedHex.length>2+2*maxBytes || !/^0x02(?:[0-9a-f]{2})+$/.test(signedHex)){
    throw Error('DirectV2 签名交易格式错误。');
  }
  const bytes=Uint8Array.from(signedHex.slice(2).match(/../g),pair=>parseInt(pair,16));
  const price=opQuantity(r.l1GasPrice)*16n*opQuantity(r.l1BaseFeeScalar,32)+
    opQuantity(r.l1BlobBaseFee)*opQuantity(r.l1BlobBaseFeeScalar,32);
  return fjordCost(fastLzLen(bytes),price);
}

function verify(ok){
  if(!ok) throw Error('DirectV2 收录区块的 L1 属性与交易或回执不一致。');
}

// Match parseOPOrigin and opL1InfoSourceHash. RPC nonce and signature
// decorations are not fields of the 0x7e deposit wire.
export function verifyDirectOpAttributes(chainId,block,deposit,r){
  // Go ResolveNativeSemantics pins Base through Jovian. Only OP has a
  // pinned Karst transition. Never admit the activation block itself.
  const time=opQuantity(block.timestamp,64);
  const fork=chainId==='0x2105' && time>1764691201n?'op-jovian':
    chainId==='0xa'?v3OpFork(10,Number(time)):null;
  if(fork!=='op-jovian' && fork!=='op-karst') throw Error('DirectV2 回执不在支持的费用分叉范围。');
  const index=opQuantity(r.transactionIndex,64);
  verify(typeof block.hash==='string' && /^0x[0-9a-f]{64}$/.test(block.hash) &&
    opQuantity(block.number,64)>0n && Array.isArray(block.transactions) &&
    index>0n && index<BigInt(block.transactions.length) &&
    r.blockHash===block.hash && r.blockNumber===block.number &&
    typeof r.transactionHash==='string' && /^0x[0-9a-f]{64}$/.test(r.transactionHash) &&
    block.transactions[Number(index)]===r.transactionHash && r.transactionHash!==block.transactions[0] &&
    deposit?.blockHash===block.hash && deposit.blockNumber===block.number &&
    deposit.transactionIndex==='0x0' && deposit.hash===block.transactions[0] &&
    deposit.type==='0x7e' && deposit.from==='0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001' &&
    deposit.to==='0x4200000000000000000000000000000000000015' &&
    deposit.gas==='0xf4240' && deposit.value==='0x0' && (deposit.mint==null || deposit.mint==='0x0') &&
    (!Object.hasOwn(deposit,'isSystemTx') || deposit.isSystemTx===false) &&
    (!Object.hasOwn(deposit,'blockTimestamp') || deposit.blockTimestamp===block.timestamp));
  const fields=decodeOpAttributes(deposit.input,fork,time);
  const data=deposit.input.slice(2);
  const sequence=data.slice(12*2,20*2).padStart(64,'0');
  const origin=data.slice(100*2,132*2);
  const identity=keccak256('0x'+origin+sequence);
  const sourceHash=keccak256('0x'+'1'.padStart(64,'0')+identity.slice(2));
  verify(deposit.sourceHash===sourceHash);
  const encoded=[sourceHash.slice(2),deposit.from.slice(2),deposit.to.slice(2),'','','0f4240','',data]
    .map(field=>rlp(field)).join('');
  verify(deposit.hash===keccak256('0x7e'+rlp(encoded,192)));
  for(const k of ['l1GasPrice','l1BlobBaseFee','l1BaseFeeScalar','l1BlobBaseFeeScalar']){
    verify(opQuantity(r[k])===fields[k]);
  }
  for(const k of ['operatorFeeScalar','operatorFeeConstant']){
    verify((Object.hasOwn(r,k)?opQuantity(r[k]):0n)===fields[k]);
  }
  if(Object.hasOwn(r,'daFootprintGasScalar')){
    verify(opQuantity(r.daFootprintGasScalar,16)===fields.daFootprintGasScalar);
  }
  return fork;
}

export function directOpCharges(chainId,timestamp,signedHex,r,operatorOracleFee,block,deposit){
  verify(timestamp===block?.timestamp);
  const fork=verifyDirectOpAttributes(chainId,block,deposit,r);
  // op-geth omits both parameters when both are zero. Accept that omission
  // only with a canonical execution-block oracle observation of zero.
  return receiptCharges(fork,r,deposit,fjordDataFee(signedHex,r),operatorOracleFee===0n);
}

// Both callers verify the block roots and recover the signer before pricing
// the exact Type 2 envelope. The attributes deposit binds omitted zeros.
function includedOpCharges(chainId,block,deposit,wire,r){
  const fork=verifyDirectOpAttributes(chainId,block,deposit,r);
  verify(r.type==='0x2' && v3WireHash(wire)===r.transactionHash);
  return receiptCharges(fork,r,deposit,signedDataFee(wire,r,131072),true);
}

export {includedOpCharges as approvalOpCharges};

// Offline archives require zero operator parameters even when the receipt
// explicitly discloses both fields.
export function historicalOpCharges(chainId,block,deposit,wire,r){
  for(const field of ['operatorFeeScalar','operatorFeeConstant']){
    verify(!Object.hasOwn(r,field) || opQuantity(r[field])===0n);
  }
  return includedOpCharges(chainId,block,deposit,wire,r);
}

function receiptCharges(fork,r,deposit,data,allowOmittedZero){
  const scalar=Object.hasOwn(r,'operatorFeeScalar'),constant=Object.hasOwn(r,'operatorFeeConstant');
  if(scalar!==constant || (!scalar && !allowOmittedZero) ||
    ['l1Fee','l1GasUsed','l1GasPrice','l1BlobBaseFee','l1BaseFeeScalar','l1BlobBaseFeeScalar'].some(k=>!Object.hasOwn(r,k))){
    throw Error('DirectV2 回执缺少 L1 数据费或运营费证据。');
  }
  const charges=opReceiptCharges(scalar?r:{...r,operatorFeeScalar:'0x0',operatorFeeConstant:'0x0'},fork);
  if(data.l1!==charges.l1 || data.l1GasUsed!==opQuantity(r.l1GasUsed,64) || r.l1FeeScalar!=null){
    throw Error('DirectV2 签名交易与回执 L1 数据费不一致。');
  }
  return {...charges,attributesTransactionHash:deposit.hash};
}
