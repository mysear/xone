import {createHash} from 'node:crypto';

export const digest=hex=>createHash('sha256').update(Buffer.from(hex.slice(2),'hex')).digest('hex');
const fixed=(n,bytes)=>BigInt(n).toString(16).padStart(bytes*2,'0');

export function attributes({baseFee=62500,feeScalar=1,blobFee=1,blobScalar=0,operator=100,
  constant=7,selector='098999be',time=1234}={}){
  if(selector==='015d8eb9') return '0x'+selector+[100,time,baseFee,3,999,4,188,feeScalar].map(n=>fixed(n,32)).join('');
  let data='0x'+selector+fixed(feeScalar,4)+fixed(blobScalar,4)+fixed(999,8)+fixed(time,8)+fixed(100,8)+
    fixed(baseFee,32)+fixed(blobFee,32)+fixed(3,32)+fixed(4,32);
  if(selector!=='440a5e20') data+=fixed(operator,4)+fixed(constant,8);
  if(selector==='3db6be2b') data+=fixed(400,2);
  return data;
}
