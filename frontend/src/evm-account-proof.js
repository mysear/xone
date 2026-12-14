import {keccak256} from './keccak.js';
import {rlp} from './model.js?v=v3-chain-scope';

const emptyCode=keccak256('0x');
const emptyTrie=keccak256('0x80');
const fields=['address','balance','nonce','codeHash','storageHash','accountProof','storageProof'];
function verify(ok){
  if(!ok)throw Error('账户或存储证明与区块状态根或核账记录不一致。');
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

// Decode only the RLP forms possible in a secure trie. Inline descendants
// are nested lists shorter than 32 bytes, never separate proof entries.
function decodeNode(raw){
  const header=parseInt(raw.slice(0,2),16);
  verify(header>=192 && header<=249);
  const body=raw.slice(2+2*Math.max(0,header-247));
  verify(rlp(body,192)===raw);
  const parts=[];
  for(let i=0;i<body.length;){
    const tag=parseInt(body.slice(i,i+2),16);
    verify(parts.length<17);
    if(tag>=192){
      const end=i+2*(tag-192+1);
      verify(end-i<64 && end<=body.length);
      parts.push(decodeNode(body.slice(i,end)));
      i=end;
      continue;
    }
    verify(tag<=184);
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

function validateNode(parts,remaining,storage,afterExtension){
  function child(ref,depth,extension){
    if(Array.isArray(ref)){
      verify(storage);
      validateNode(ref,depth,storage,extension);
    }else verify(ref.length===64);
  }
  if(parts.length===17){
    verify(remaining>0 && parts[16]==='' && parts.filter(Boolean).length>=2);
    for(const ref of parts)if(ref!=='')child(ref,remaining-1,false);
    return;
  }
  const [compact,value]=parts;
  verify(!afterExtension && parts.length===2 && typeof compact==='string' && compact.length>=2);
  const flag=parseInt(compact[0],16);
  verify(flag<=3 && (flag%2===1 || compact[1]==='0'));
  const segment=compact.slice(flag%2===1?1:2);
  if(flag>=2){
    verify(segment.length===remaining && typeof value==='string');
    if(storage){
      // The trie stores RLP(unsigned integer). Zero is represented by absence.
      const payload=value.length===2?value:value.slice(2);
      verify(payload.length>0 && payload.length<=64 && !payload.startsWith('00') && rlp(payload)===value);
    }
  }else{
    verify(segment.length>0 && segment.length<remaining);
    child(value,remaining-segment.length,true);
  }
  return segment;
}

function verifyPath(root,key,nodes,wanted,storage){
  let path=keccak256(key).slice(2),ref=bytes(root,32),afterExtension=false,i=0;
  // At most one step per key nibble plus a leaf. The largest branch is
  // 16 RLP-encoded hashes, an empty value and a three-byte list prefix.
  verify(Array.isArray(nodes) && nodes.length<=65);
  if(root===emptyTrie){
    verify(wanted===null && nodes.length===0);
    return;
  }
  while(ref!==''){
    let parts=ref;
    if(!Array.isArray(ref)){
      const wire=nodes[i];
      verify(Object.hasOwn(nodes,i) && typeof wire==='string' && wire.length<=2+532*2 &&
        (i===0 || wire.length>=66) && /^0x(?:[0-9a-f]{2})+$/.test(wire) && keccak256(wire).slice(2)===ref);
      parts=decodeNode(wire.slice(2));
      i++;
    }
    const segment=validateNode(parts,path.length,storage,afterExtension);
    if(parts.length===17){
      ref=parts[parseInt(path[0],16)];
      path=path.slice(1);
      afterExtension=false;
      continue;
    }
    if(!path.startsWith(segment))break;
    if(segment===path){
      verify(i===nodes.length && parts[1]===wanted);
      return;
    }
    ref=parts[1];
    path=path.slice(segment.length);
    afterExtension=true;
  }
  verify(i===nodes.length && wanted===null);
}

function verifyAccount(stateRoot,address,proof,codeHash,state,slotCount){
  bytes(address,20);
  verify(proof && Object.keys(proof).length===fields.length && fields.every(k=>Object.hasOwn(proof,k)) &&
    proof.address===address && proof.codeHash===codeHash &&
    Array.isArray(proof.storageProof) && proof.storageProof.length===slotCount);
  const account=rlp(integer(proof.nonce,state.nonce,64n)+integer(proof.balance,state.balance,256n)+
    rlp(bytes(proof.storageHash,32))+rlp(bytes(codeHash,32)),192);
  verifyPath(stateRoot,address,proof.accountProof,account,false);
}

export function verifyEvmAccountProof(stateRoot,address,proof,state){
  verifyAccount(stateRoot,address,proof,emptyCode,state,0);
  return true;
}

function quantity(value){
  verify(typeof value==='string' && /^0x(?:0|[1-9a-f][0-9a-f]{0,63})$/.test(value));
  return BigInt(value);
}

function verifyContract(stateRoot,address,proof,codeHash,count){
  verify(proof && codeHash!==emptyCode);
  verifyAccount(stateRoot,address,proof,codeHash,
    {balance:quantity(proof.balance),nonce:quantity(proof.nonce)},count);
}

export function verifyEvmContractProof(stateRoot,address,proof,codeHash){
  verifyContract(stateRoot,address,proof,codeHash,0);
  return true;
}

// FiatTokenProxy keeps the implementation in the ZeppelinOS pointer slot.
// Authenticate it and the implementation account against the very same root.
export const fiatPointer='0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
export async function proveImplementation(version,stateRoot,pinned,check){
  const {token,implementation,implementationCode,hash}=version;
  const [proof,logic]=await Promise.all([
    pinned('eth_getProof',token,[fiatPointer]),pinned('eth_getProof',implementation,[])
  ]);
  check();
  verify(verifyEvmStorageProof(stateRoot,token,proof,hash,new Map([[fiatPointer,BigInt(implementation)]])) &&
    verifyEvmContractProof(stateRoot,implementation,logic,implementationCode));
}

// Authenticate the full words before a token-specific layout decodes them.
export function verifiedStorageWords(stateRoot,address,proof,codeHash,keys){
  verify(keys instanceof Set && keys.size>0 && keys.size<=16);
  verifyContract(stateRoot,address,proof,codeHash,keys.size);
  const words=new Map();
  for(const row of proof.storageProof){
    verify(row && Object.keys(row).length===3 && ['key','value','proof'].every(k=>Object.hasOwn(row,k)));
    const key=typeof row.key==='string' && row.key.length===66?row.key:
      '0x'+quantity(row.key).toString(16).padStart(64,'0');
    bytes(key,32);
    verify(keys.has(key) && !words.has(key));
    const value=quantity(row.value);
    const encoded=integer(row.value,value,256n);
    verifyPath(proof.storageHash,key,row.proof,value===0n?null:encoded,true);
    words.set(key,value);
  }
  verify(words.size===keys.size);
  return words;
}

export function verifyEvmStorageProof(stateRoot,address,proof,codeHash,slots){
  verify(slots instanceof Map && slots.size>0 && slots.size<=16);
  const words=verifiedStorageWords(stateRoot,address,proof,codeHash,new Set(slots.keys()));
  for(const [key,value] of slots)verify(words.get(key)===value);
  return true;
}
