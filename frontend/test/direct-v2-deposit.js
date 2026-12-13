import {keccak256} from '../src/keccak.js';

const pack=(n,width)=>BigInt(n).toString(16).padStart(2*width,'0');

// Independent wire fixture for the fixed 178-byte Jovian attributes layout.
// The deposit is unsigned and its source domain is L1 information (1).
export function opDeposit(block,rates,sourceOverride){
  const from='0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001';
  const to='0x4200000000000000000000000000000000000015';
  const origin=keccak256('0x1234'),sequence=7;
  const identity=keccak256(origin+pack(sequence,32));
  const sourceHash=sourceOverride??keccak256('0x'+pack(1,32)+identity.slice(2));
  const input='0x3db6be2b'+pack(rates.l1BaseFeeScalar,4)+pack(rates.l1BlobBaseFeeScalar,4)+
    pack(sequence,8)+pack(BigInt(block.timestamp)-12n,8)+pack(24000000,8)+
    pack(rates.l1GasPrice,32)+pack(rates.l1BlobBaseFee,32)+origin.slice(2)+pack(41,32)+
    pack(rates.operatorFeeScalar??0,4)+pack(rates.operatorFeeConstant??0,8)+
    pack(rates.daFootprintGasScalar??400,2);
  // 262-byte RLP list. Mint, value and system flag are empty scalars.
  const hash=keccak256('0x7ef90106a0'+sourceHash.slice(2)+'94'+from.slice(2)+'94'+to.slice(2)+
    '8080830f424080b8b2'+input.slice(2));
  return {hash,sourceHash,from,to,input,type:'0x7e',value:'0x0',gas:'0xf4240',gasPrice:'0x0',
    nonce:'0x10',mint:'0x0',v:'0x0',r:'0x0',s:'0x0',depositReceiptVersion:'0x1',
    blockHash:block.hash,blockNumber:block.number,transactionIndex:'0x0'};
}
