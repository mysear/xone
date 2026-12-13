import {keccak256} from './keccak.js';
import {preparedSignatureRequest} from './model.js?v=direct-v2-preflight';

// SEC 2 secp256k1. Recovery only, with public inputs. These BigInt
// operations are variable-time and must never be used with private keys.
const P=0xfffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2fn;
const N=0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;
const G=[
  0x79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798n,
  0x483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8n
];
const infinity=[0n,1n,0n];
const mod=x=>((x%P)+P)%P;

function power(x,k,m){
  let result=1n;
  for(;k;k>>=1n){
    if(k&1n) result=result*x%m;
    x=x*x%m;
  }
  return result;
}

// Jacobian (X:Y:Z) represents (X/Z²,Y/Z³). Z=0 denotes infinity.
function twice([x,y,z]){
  if(!z || !y) return infinity;
  const yy=mod(y*y), s=mod(4n*x*yy), m=mod(3n*x*x);
  const u=mod(m*m-2n*s);
  return [u,mod(m*(s-u)-8n*yy*yy),mod(2n*y*z)];
}

function addAffine(point,[a,b]){
  const [x,y,z]=point;
  if(!z) return [a,b,1n];
  const zz=mod(z*z), h=mod(a*zz-x), r=mod(b*zz*z-y);
  if(!h) return r?infinity:twice(point);
  const hh=mod(h*h), hhh=mod(h*hh), v=mod(x*hh);
  const u=mod(r*r-hhh-2n*v);
  return [u,mod(r*(v-u)-y*hhh),mod(z*h)];
}

function recover(unsigned,parity,r,s){
  // Ethereum encodes only y parity, so the ephemeral point has x=r.
  const square=mod(r*r*r+7n);
  let y=power(square,(P+1n)/4n,P);
  if(mod(y*y)!==square) return null;
  if((y&1n)!==parity) y=P-y;
  const R=[r,y], inverse=power(r,N-2n,N);
  // Q = (s/r) R - (digest/r) G. The curve's cofactor is one.
  const a=s*inverse%N, b=(N-BigInt(keccak256(unsigned))%N)*inverse%N;
  let point=infinity;
  for(let bit=1n<<255n;bit;bit>>=1n){
    point=twice(point);
    if(a&bit) point=addAffine(point,R);
    if(b&bit) point=addAffine(point,G);
  }
  const [xq,yq,z]=point;
  if(!z) return null;
  const invZ=power(z,P-2n,P), zz=mod(invZ*invZ);
  const word=n=>mod(n).toString(16).padStart(64,'0');
  const digest=keccak256('0x'+word(xq*zz)+word(yq*zz*invZ));
  return '0x'+digest.slice(-40);
}

export async function verifyDirectV2Signer(prepared,transactionHash,signedTransaction){
  const unsigned=prepared.unsignedTransaction, payer=prepared.transaction?.from;
  // Validate canonical RLP, the nine unsigned fields, parity, low-s and
  // transaction hash before reading the signature from the checked suffix.
  await preparedSignatureRequest(prepared,transactionHash,signedTransaction);
  const header=wire=>wire[5]==='8'?8:10;
  let offset=header(signedTransaction)+unsigned.length-header(unsigned);
  const parity=signedTransaction.slice(offset,offset+2)==='01'?1n:0n;
  offset+=2;
  function scalar(){
    const tag=parseInt(signedTransaction.slice(offset,offset+2),16);
    if(tag<128) {
      offset+=2;
      return BigInt(tag);
    }
    offset+=2;
    const size=2*(tag-128);
    offset+=size;
    return BigInt('0x'+signedTransaction.slice(offset-size,offset));
  }
  const address=recover(unsigned,parity,scalar(),scalar());
  if(!address || address!==payer) throw new Error('钱包签名人与付款人不一致。');
  return true;
}
