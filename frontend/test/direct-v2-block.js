import assert from 'node:assert/strict';

// Independent, fixed-shape oracle for the in-memory DirectV2 ledger. Its
// only trie keys are RLP(0), RLP(1), RLP(2), i.e. 80, 01, 02. Every value
// is long enough that branches reference their children by digest.
function smallRoot({RLP,keccak256},values){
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

// A single EOA occupies this synthetic state trie. The entire hashed address
// fits in the (even-length) leaf path. Freeze the bytes before mutating RPCs.
export function accountState({keccak256,RLP},address,nonce,funds){
  const storageHash=keccak256('0x80'),codeHash=keccak256('0x');
  const account=RLP.encode([bytes(nonce),bytes(funds),storageHash,codeHash]);
  const leaf=RLP.encode(['0x20'+keccak256(address).slice(2),account]);
  const proof={address,nonce,balance:'0x'+funds.toString(16),codeHash,storageHash,
    accountProof:[leaf],storageProof:[]};
  return {stateRoot:keccak256(leaf),proof};
}

function transactionBody(t){
  return {type:2,chainId:Number(t.chainId),nonce:t.nonce,gasLimit:t.gas,value:t.value,
    to:t.to,data:t.input,accessList:t.accessList,maxFeePerGas:t.maxFeePerGas,
    maxPriorityFeePerGas:t.maxPriorityFeePerGas};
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
