import {rlp} from './model.js?v=v3-chain-scope';
import {verifyEvmBlockRoots} from './evm-block-roots.js';

// RPC transaction objects include projections (effective gas price, deposit
// nonce, etc.). Only the consensus fields belong in the ordered transaction trie.
function verify(ok){
  if(!ok)throw Error('收录区块中的交易与核账记录不一致。');
}
const list=items=>rlp(items.join(''),192);
function boundedList(items,max){
  verify(Array.isArray(items) && items.length<=max);
  for(let i=0;i<items.length;i++)verify(Object.hasOwn(items,i));
  return items;
}
function bytes(hex,size){
  verify(typeof hex==='string' && (size===undefined ? hex.length<=262146 : hex.length===2+2*size) &&
    /^0x(?:[0-9a-f]{2})*$/.test(hex));
  return rlp(hex.slice(2));
}
function number(hex,bits=256,padded=false){
  verify(typeof hex==='string' && hex.length<=2+bits/4 &&
    (padded?/^0x[0-9a-f]+$/:/^0x(?:0|[1-9a-f][0-9a-f]*)$/).test(hex));
  const digits=hex.slice(2).replace(/^0+/,'');
  return rlp(digits.length%2?'0'+digits:digits);
}
function parity(t){
  const bit=t.yParity??t.v;
  verify((bit==='0x0' || bit==='0x1') && (t.v==null || t.v===bit));
  return number(bit);
}
function signature(t){
  return [number(t.r,256,true),number(t.s,256,true)];
}
function accessList(entries){
  let keys=0;
  return list(boundedList(entries,4096).map(({address,storageKeys})=>{
    boundedList(storageKeys,4096-keys);
    keys+=storageKeys.length;
    return list([bytes(address,20),list(storageKeys.map(k=>bytes(k,32)))]);
  }));
}
export function encodeBlockTransaction(chainId,t,signing=false){
  const type=t.type;
  const recipient=t.to===null?'80':bytes(t.to,20);
  const gas=number(t.gas,64),value=number(t.value),input=bytes(t.input);
  verify(t.data==null || t.data===t.input);
  verify(type==='0x3' || (t.blobVersionedHashes==null && t.maxFeePerBlobGas==null));
  verify(type==='0x4' || t.authorizationList==null);
  if(type==='0x7e'){
    verify(!signing && ['0xa','0x2105'].includes(chainId) && (t.isSystemTx===undefined || t.isSystemTx===false) &&
      t.accessList==null && t.maxFeePerGas==null && t.maxPriorityFeePerGas==null);
    return '0x7e'+list([bytes(t.sourceHash,32),bytes(t.from,20),recipient,number(t.mint??'0x0'),
      value,gas,'80',input]);
  }
  const nonce=number(t.nonce,64);
  verify(type==='0x0' || ['0x1','0x2','0x3','0x4'].includes(type));
  if(type==='0x0' || type==='0x1')verify(t.maxPriorityFeePerGas==null && t.maxFeePerGas==null);
  if(type==='0x0'){
    const v=number(t.v);
    const unprotected=t.v==='0x1b' || t.v==='0x1c';
    verify(t.accessList==null && (unprotected ? t.chainId==null || t.chainId==='0x0' :
      (BigInt(t.v)-35n)/2n===BigInt(chainId) && (t.chainId==null || t.chainId===chainId)));
    const fields=[nonce,number(t.gasPrice),gas,recipient,value,input];
    if(signing)return '0x'+list(unprotected?fields:[...fields,number(chainId),'80','80']);
    return '0x'+list([...fields,v,...signature(t)]);
  }
  verify(t.chainId===chainId);
  const fees=type==='0x1'?[number(t.gasPrice)]:[number(t.maxPriorityFeePerGas),number(t.maxFeePerGas)];
  const fields=[number(t.chainId),nonce,...fees,gas,recipient,value,input,accessList(t.accessList)];
  if(type==='0x3'){
    const hashes=boundedList(t.blobVersionedHashes,4096);
    verify(['0x1','0x7a69','0x38'].includes(chainId) && t.to!==null && hashes.length>0 &&
      hashes.every(hash=>typeof hash==='string' && hash.startsWith('0x01')));
    fields.push(number(t.maxFeePerBlobGas),list(hashes.map(hash=>bytes(hash,32))));
  }
  if(type==='0x4'){
    const auth=boundedList(t.authorizationList,2048);
    verify(t.to!==null && auth.length>0);
    fields.push(list(auth.map(a=>list([number(a.chainId),bytes(a.address,20),number(a.nonce,64),
      parity(a),...signature(a)]))));
  }
  return '0x0'+type.slice(2)+list(signing?fields:[...fields,parity(t),...signature(t)]);
}

const headerFields=['number','hash','parentHash','sha3Uncles','miner','stateRoot','transactionsRoot',
  'receiptsRoot','logsBloom','difficulty','gasLimit','gasUsed','timestamp','extraData','mixHash',
  'nonce','baseFeePerGas','withdrawalsRoot','blobGasUsed','excessBlobGas','parentBeaconBlockRoot',
  'requestsHash','balHash','slotNumber'];
export function sameExecutionHeader(a,b){
  return headerFields.every(field=>(a[field]??null)===(b[field]??null));
}

export function encodeBlockTransactions(chainId,block,fullBlock){
  verify(['0x1','0x7a69','0x38','0xa','0x2105'].includes(chainId) && sameExecutionHeader(block,fullBlock) &&
    Array.isArray(block.transactions) && block.transactions.length>0 && block.transactions.length<=4096 &&
    Array.isArray(fullBlock.transactions) && block.transactions.length===fullBlock.transactions.length);
  const raw=[];
  let total=0;
  for(const [index,tx] of fullBlock.transactions.entries()){
    verify(tx.hash===block.transactions[index] && tx.blockHash===block.hash && tx.blockNumber===block.number &&
      tx.transactionIndex==='0x'+index.toString(16) && (tx.blockTimestamp==null || tx.blockTimestamp===block.timestamp));
    const wire=encodeBlockTransaction(chainId,tx);
    const size=(wire.length-2)/2;
    total+=size;
    verify(size<=131072 && total<=4*1024*1024);
    raw.push(wire);
  }
  return raw;
}

export function verifyDirectBlock({chainId,block,fullBlock,rows,index,signedHex}){
  const raw=encodeBlockTransactions(chainId,block,fullBlock);
  verify(raw[index]===signedHex && raw.length===rows.length);
  for(const [i,t] of fullBlock.transactions.entries()){
    const row=rows[i];
    verify(t.type===row.type && t.from===row.from && t.to===row.to);
    if(t.type==='0x7e' && t.nonce!=null)verify(t.nonce===row.depositNonce);
  }
  return verifyEvmBlockRoots(chainId,block,raw,rows);
}

export async function checkInclusion(payload,check){
  check();
  if(typeof window==='undefined'){
    verify(verifyDirectBlock(payload)===true);
    return;
  }
  // Keep the wallet UI responsive while rebuilding Keccak tries. The enclosing
  // review deadline and connection revision also govern this local work.
  const worker=new Worker(new URL('./evm-block-worker.js',import.meta.url),{type:'module'});
  let timer;
  try{
    const valid=await new Promise((resolve,reject)=>{
      worker.onmessage=({data})=>resolve(data);
      worker.onerror=event=>{event.preventDefault();resolve(false);};
      worker.onmessageerror=()=>resolve(false);
      timer=setInterval(()=>{
        try{check();}catch(error){reject(error);}
      },100);
      worker.postMessage(payload);
    });
    verify(valid===true);
  }finally{
    clearInterval(timer);
    worker.terminate();
  }
}
