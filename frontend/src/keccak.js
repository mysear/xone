// Keccak-f[1600] lanes are little-endian, indexed by x + 5*y.
const rotation=[
  0n,1n,62n,28n,27n, 36n,44n,6n,55n,20n, 3n,10n,43n,25n,39n,
  41n,45n,15n,21n,8n, 18n,2n,61n,56n,14n
];
const rounds=[
  0x0000000000000001n,0x0000000000008082n,0x800000000000808an,0x8000000080008000n,
  0x000000000000808bn,0x0000000080000001n,0x8000000080008081n,0x8000000000008009n,
  0x000000000000008an,0x0000000000000088n,0x0000000080008009n,0x000000008000000an,
  0x000000008000808bn,0x800000000000008bn,0x8000000000008089n,0x8000000000008003n,
  0x8000000000008002n,0x8000000000000080n,0x000000000000800an,0x800000008000000an,
  0x8000000080008081n,0x8000000000008080n,0x0000000080000001n,0x8000000080008008n
];
const rotate=(lane,n)=>BigInt.asUintN(64,(lane<<n)|(lane>>(64n-n)));

function permute(a){
  const column=[],b=[];
  for(const rc of rounds){
    for(let x=0;x<5;x++) column[x]=a[x]^a[x+5]^a[x+10]^a[x+15]^a[x+20];
    for(let x=0;x<5;x++){
      const d=column[(x+4)%5]^rotate(column[(x+1)%5],1n);
      for(let y=0;y<5;y++){
        const i=x+5*y;
        b[y+5*((2*x+3*y)%5)]=rotate(a[i]^d,rotation[i]);
      }
    }
    for(let row=0;row<25;row+=5){
      for(let x=0;x<5;x++) a[row+x]=b[row+x]^(~b[row+(x+1)%5]&b[row+(x+2)%5]);
    }
    a[0]^=rc;
  }
}

// Ethereum transaction hash. Keccak uses suffix 0x01, SHA3 uses 0x06.
export function keccak256(hex){
  return hashBytes(hex,1024);
}

// A SwapRouter multicall can exceed the single-transaction wallet limit.
export function v3WireHash(hex){
  return hashBytes(hex,131072);
}

// A block trie leaf may hold a full receipt and its compact path.
// Keep this separate from the tighter wallet and multicall limits.
export function blockNodeHash(hex){
  return hashBytes(hex,1024*1024+64);
}

function hashBytes(hex,maxBytes){
  if(typeof hex!=='string' || hex.length>2+2*maxBytes || hex.length%2 || !/^0x[0-9a-fA-F]*$/.test(hex))
    throw new Error('交易字节无效');
  const length=hex.length/2-1,rate=136;
  const bytes=new Uint8Array(length+rate-length%rate);
  for(let i=0;i<length;i++) bytes[i]=parseInt(hex.slice(2+2*i,4+2*i),16);
  bytes[length]=1;
  bytes[bytes.length-1]|=128;
  const view=new DataView(bytes.buffer),state=Array(25).fill(0n);
  for(let offset=0;offset<bytes.length;offset+=rate){
    for(let i=0;i<rate/8;i++) state[i]^=view.getBigUint64(offset+i*8,true);
    permute(state);
  }
  for(let i=0;i<4;i++) view.setBigUint64(i*8,state[i],true);
  return '0x'+Array.from(bytes.subarray(0,32),byte=>byte.toString(16).padStart(2,'0')).join('');
}
