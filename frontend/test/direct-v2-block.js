import assert from 'node:assert/strict';

// Independent, fixed-shape oracle for the in-memory DirectV2 ledger. Its
// only trie keys are RLP(0), RLP(1), RLP(2), i.e. 80, 01, 02. Every value
// is long enough that branches reference their children by digest.
export function smallRoot({RLP,keccak256},values){
  assert(values.length>=1 && values.length<=3 && values.every(v=>v.length>66));
  const hash=node=>keccak256(RLP.encode(node));
  if(values.length===1)return hash(['0x2080',values[0]]);
  const root=Array(17).fill('0x');
  root[8]=hash(['0x30',values[0]]);
  if(values.length===2){
    root[0]=hash(['0x31',values[1]]);
  }else{
    const inner=Array(17).fill('0x');
    inner[1]=hash(['0x20',values[1]]);
    inner[2]=hash(['0x20',values[2]]);
    root[0]=hash(inner);
  }
  return hash(root);
}

const word=n=>'0x'+BigInt(n).toString(16).padStart(64,'0');
function bytes(n){
  const hex=BigInt(n).toString(16);
  return hex==='0'?'0x':'0x'+hex.padStart(hex.length+hex.length%2,'0');
}

// Build a small secure trie with ethers. A missing key follows the same path
// as existing keys until the first empty branch or divergent compact path.
function secureTrie({keccak256,RLP},entries){
  const nodes=new Map();
  function build(rows,depth){
    if(!rows.length)return '0x';
    const first=rows[0][0];
    let end=depth;
    while(end<64 && rows.every(([key])=>key[end]===first[end]))end++;
    let node;
    if(rows.length===1 || end>depth){
      const leaf=rows.length===1,path=first.slice(depth,end);
      const flag=(leaf?2:0)+path.length%2;
      node=['0x'+flag+(path.length%2?'':'0')+path,leaf?rows[0][1]:build(rows,end)];
    }else{
      node=Array(17).fill('0x');
      for(const nibble of new Set(rows.map(([key])=>key[depth]))){
        node[parseInt(nibble,16)]=build(rows.filter(([key])=>key[depth]===nibble),depth+1);
      }
    }
    const wire=RLP.encode(node),hash=keccak256(wire);
    if(depth && wire.length<66)return node;
    nodes.set(hash,{node,wire});
    return hash;
  }
  const path=k=>keccak256(k).slice(2);
  const root=build(entries.map(([k,v])=>[path(k),v]),0);
  function proof(key){
    const out=[];
    let ref=root,rest=path(key);
    while(ref!=='0x'){
      let node=ref;
      if(!Array.isArray(ref)){
        const item=nodes.get(ref);
        out.push(item.wire);
        node=item.node;
      }
      if(node.length===17){
        ref=node[parseInt(rest[0],16)];
        rest=rest.slice(1);
      }else{
        const flag=Number(node[0][2]),prefix=node[0].slice(flag%2?3:4);
        if(flag>=2 || !rest.startsWith(prefix))break;
        rest=rest.slice(prefix.length);
        ref=node[1];
      }
    }
    return out;
  }
  return {root:root==='0x'?keccak256('0x80'):root,proof};
}

export function accountState(utils,address,nonce,funds,tokens){
  const {keccak256,RLP}=utils;
  const accounts=[{address,nonce,balance:'0x'+funds.toString(16),codeHash:keccak256('0x'),
    storageHash:keccak256('0x80'),storageProof:[]}];
  for(const [token,slots,runtime,codeHash=keccak256(runtime)] of tokens){
    const tree=secureTrie(utils,slots.filter(([,n])=>n!==0n).map(([k,n])=>[k,RLP.encode(bytes(n))]));
    const storageProof=slots.map(([key,n])=>({key,value:'0x'+n.toString(16),proof:tree.proof(key)}));
    accounts.push({address:token,nonce:'0x1',balance:'0x0',codeHash,
      storageHash:tree.root,storageProof});
  }
  const state=secureTrie(utils,accounts.map(a=>[a.address,
    RLP.encode([bytes(a.nonce),bytes(a.balance),a.storageHash,a.codeHash])]));
  for(const a of accounts)a.accountProof=state.proof(a.address);
  return {stateRoot:state.root,accounts,proof:accounts[0],sell:accounts[1],buy:accounts[2],logic:accounts[3]};
}

function transactionBody(t){
  return {type:2,chainId:Number(t.chainId),nonce:t.nonce,gasLimit:t.gas,value:t.value,
    to:t.to,data:t.input,accessList:t.accessList,maxFeePerGas:t.maxFeePerGas,
    maxPriorityFeePerGas:t.maxPriorityFeePerGas};
}

// A separate signature for the same nonce. Keep the access list nonempty
// so that a verifier cannot accidentally recover over the original payload.
export function replacementTransaction(u,t,variant){
  const key=variant==='other'||variant==='forged'?'neighbor':'local';
  const signer=new u.SigningKey(u.id('xone-direct-v2-'+key+'-fixture-only'));
  const from=u.computeAddress(signer.publicKey).toLowerCase();
  if(key==='local')assert.equal(from,t.from);
  const tx={...t,from:variant==='forged'?t.from:from,to:from,input:'0x',data:'0x',
    accessList:[{address:from,storageKeys:[word(1)]}]};
  const body=transactionBody(tx);
  const sig=signer.signDigest(u.keccak256(u.serializeTransaction(body)));
  return {...tx,v:'0x'+sig.recoveryParam,r:sig.r,s:sig.s,
    hash:u.keccak256(u.serializeTransaction(body,sig))};
}

// Unrelated, independently signed transfer after the swap. No private or
// serialized transaction material is included in exported test reports.
export function neighborTransaction(u,t,token,price){
  const signer=new u.SigningKey(u.id('xone-direct-v2-neighbor-fixture-only'));
  const input=u.id('transfer(address,uint256)').slice(0,10)+word(t.from).slice(2)+word(7).slice(2);
  const tx={...t,from:u.computeAddress(signer.publicKey).toLowerCase(),to:token,
    input,data:input,nonce:'0x1',gas:'0x186a0',gasPrice:price};
  const body=transactionBody(tx);
  const sig=signer.signDigest(u.keccak256(u.serializeTransaction(body)));
  return {...tx,v:'0x'+sig.recoveryParam,r:sig.r,s:sig.s,
    hash:u.keccak256(u.serializeTransaction(body,sig))};
}

function rawTransaction(u,t){
  if(t.type==='0x7e')return '0x7e'+u.RLP.encode([
    t.sourceHash,t.from,t.to,bytes(t.mint),bytes(t.value),bytes(t.gas),'0x',t.input
  ]).slice(2);
  if(t.type==='0x0'||t.type==='0x1')return u.serializeTransaction({
    type:Number(t.type),chainId:Number(t.chainId),nonce:t.nonce,gasLimit:t.gas,value:t.value,
    to:t.to,data:t.input,gasPrice:t.gasPrice,...(t.type==='0x1'?{accessList:t.accessList}:{})
  },{v:Number(t.v),r:t.r,s:t.s});
  return u.serializeTransaction(transactionBody(t),{v:Number(t.v),r:t.r,s:t.s});
}

function bloom(u,logs){
  const buf=new Uint8Array(256);
  for(const log of logs){
    for(const item of [log.address,...log.topics]){
      const hash=u.arrayify(u.keccak256(item));
      for(const i of [0,2,4]){
        const bit=((hash[i]<<8)|hash[i+1])&2047;
        buf[255-(bit>>3)]|=1<<(bit&7);
      }
    }
  }
  return u.hexlify(buf);
}

function rawReceipt(u,row){
  const logs=row.logs.map(l=>[l.address,l.topics,l.data]);
  const fields=[bytes(row.status),bytes(row.cumulativeGasUsed),row.logsBloom,logs];
  if(row.type==='0x7e')fields.push(bytes(row.depositNonce),bytes(row.depositReceiptVersion));
  return bytes(row.type)+u.RLP.encode(fields).slice(2);
}

export function sealBlock(u,b,transactions,rows,op){
  const wires=transactions.map(tx=>rawTransaction(u,tx));
  assert(wires.every((wire,i)=>u.keccak256(wire)===b.transactions[i]));
  const root=values=>values.length?smallRoot(u,values):u.keccak256('0x80');
  for(const row of rows)row.logsBloom=bloom(u,row.logs);
  Object.assign(b,{
    sha3Uncles:u.keccak256('0xc0'),miner:'0x'+'ce'.repeat(20),
    transactionsRoot:root(wires),receiptsRoot:root(rows.map(r=>rawReceipt(u,r))),
    logsBloom:bloom(u,rows.flatMap(r=>r.logs)),difficulty:op?'0x0':'0x2',
    extraData:op?'0x01000000fa000000020000000000000000':'0x'+'11'.repeat(97),
    mixHash:word(op?88:0),nonce:'0x0000000000000000',withdrawalsRoot:word(61),
    blobGasUsed:'0x0',excessBlobGas:'0x0',parentBeaconBlockRoot:word(op?62:0),
    requestsHash:u.sha256('0x')
  });
  b.hash=u.keccak256(u.RLP.encode([
    b.parentHash,b.sha3Uncles,b.miner,b.stateRoot,b.transactionsRoot,b.receiptsRoot,b.logsBloom,
    bytes(b.difficulty),bytes(b.number),bytes(b.gasLimit),bytes(b.gasUsed),bytes(b.timestamp),
    b.extraData,b.mixHash,b.nonce,bytes(b.baseFeePerGas),b.withdrawalsRoot,bytes(b.blobGasUsed),
    bytes(b.excessBlobGas),b.parentBeaconBlockRoot,b.requestsHash
  ]));
  for(const item of [...transactions,...rows,...rows.flatMap(r=>r.logs)])item.blockHash=b.hash;
}
