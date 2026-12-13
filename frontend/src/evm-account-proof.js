import {keccak256} from './keccak.js';
import {rlp} from './model.js?v=v3-chain-scope';

const emptyCode=keccak256('0x');
const fields=['address','balance','nonce','codeHash','storageHash','accountProof','storageProof'];
function verify(ok){
  if(!ok)throw Error('付款人账户证明与区块状态根或核账余额不一致。');
}
function bytes(value,size){
  verify(typeof value==='string' && value.length===2+size*2 && /^0x[0-9a-f]+$/.test(value));
  return value.slice(2);
}
function integer(value,observed,bits){
  verify(typeof observed==='bigint' && observed>=0n && observed<(1n<<bits) &&
    value==='0x'+observed.toString(16));
  const hex=value.slice(2);
  return rlp(hex==='0'?'':hex.padStart(hex.length+hex.length%2,'0'));
}

// A world-state leaf contains two 32-byte hashes, so even the shortest
// descendant is referenced by hash. Only a flat list of strings is valid.
function decodeNode(raw){
  const header=parseInt(raw.slice(0,2),16);
  verify(header>=192 && header<=249);
  const body=raw.slice(2+2*Math.max(0,header-247));
  verify(rlp(body,192)===raw);
  const parts=[];
  for(let i=0;i<body.length;){
    const tag=parseInt(body.slice(i,i+2),16);
    verify(parts.length<17 && tag<=184);
    const start=i+(tag<128?0:tag<184?2:4);
    const size=tag<128?1:tag<184?tag-128:parseInt(body.slice(i+2,i+4),16);
    const end=start+size*2;
    const value=body.slice(start,end);
    verify(end<=body.length && rlp(value)===body.slice(i,end));
    parts.push(value);
    i=end;
  }
  return parts;
}

export function verifyEvmAccountProof(stateRoot,address,proof,state){
  bytes(address,20);
  verify(proof && Object.keys(proof).length===fields.length && fields.every(k=>Object.hasOwn(proof,k)) &&
    proof.address===address && proof.codeHash===emptyCode &&
    Array.isArray(proof.storageProof) && proof.storageProof.length===0);
  const account=rlp(integer(proof.nonce,state.nonce,64n)+integer(proof.balance,state.balance,256n)+
    rlp(bytes(proof.storageHash,32))+rlp(emptyCode.slice(2)),192);
  const nodes=proof.accountProof;
  let path=keccak256(address).slice(2),expected=bytes(stateRoot,32),afterExtension=false;
  // At most one step per key nibble plus a leaf. The largest branch is
  // 16 RLP-encoded hashes, an empty value and a three-byte list prefix.
  verify(Array.isArray(nodes) && nodes.length>0 && nodes.length<=65);
  for(let i=0;i<nodes.length;i++){
    const wire=nodes[i];
    verify(Object.hasOwn(nodes,i) && typeof wire==='string' && wire.length<=2+532*2 &&
      /^0x(?:[0-9a-f]{2})+$/.test(wire) && keccak256(wire).slice(2)===expected);
    const parts=decodeNode(wire.slice(2));
    if(parts.length===17){
      verify(path.length>0 && parts[16]==='' && parts.every(p=>!p || p.length===64) &&
        parts.filter(Boolean).length>=2);
      expected=parts[parseInt(path[0],16)];
      verify(expected!=='');
      path=path.slice(1);
      afterExtension=false;
      continue;
    }
    verify(!afterExtension && parts.length===2 && parts[0].length>=2);
    const [compact,value]=parts,flag=parseInt(compact[0],16);
    verify(flag<=3 && (flag%2===1 || compact[1]==='0'));
    const segment=compact.slice(flag%2===1?1:2);
    if(flag>=2){
      verify(i===nodes.length-1 && segment===path && value===account);
      return true;
    }
    verify(segment.length>0 && segment.length<path.length && path.startsWith(segment) && value.length===64);
    expected=value;
    path=path.slice(segment.length);
    afterExtension=true;
  }
  verify(false);
}
