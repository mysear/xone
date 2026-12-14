import {encodeTransactionTemplate,parseQuoteResponse} from './model.js?v=direct-v2-allowance';

// Preserve earlier DirectV2 reservations. All adapters compete for the
// same account nonce even when their execution targets differ.
const prefix='xone:direct-v2:broadcast:v1:';
const keyFor=({chainId,from,nonce})=>prefix+'evm:'+BigInt(chainId)+':'+from.toLowerCase()+':'+BigInt(nonce);

function archiveKey(archive){
  if(Object.hasOwn(archive,'row')){
    if(Object.hasOwn(archive,'template') || Object.hasOwn(archive,'preparation')) return null;
    const {chainKey,review}=archive.row;
    return keyFor({chainId:chainKey.slice(4),nonce:review.nonce,from:archive.from});
  }
  if(Object.hasOwn(archive,'template')){
    if(Object.hasOwn(archive,'preparation')) return null;
    const {transaction,transactionContext}=archive.template;
    return keyFor({chainId:transactionContext.chain_id,nonce:transactionContext.nonce,from:transaction.from});
  }
  return keyFor(archive.preparation.transaction);
}

async function digestOf(archive){
  const bytes=new TextEncoder().encode(encodeTransactionTemplate(archive));
  if(bytes.length>8*1024*1024) throw new Error('核账包过大，未广播。');
  const digest=await crypto.subtle.digest('SHA-256',bytes);
  return Array.from(new Uint8Array(digest),b=>b.toString(16).padStart(2,'0')).join('');
}

// Keep the raw signature inside the wallet callback. Only the review package
// and local transaction hash survive a reload or an uncertain RPC response.
export async function submitOnce(tx,check,prepare,timeoutMs=30000){
  const key=keyFor(tx);
  const locks=globalThis.navigator?.locks;
  if(!locks?.request) throw new Error('浏览器无法锁定此笔交易，未广播。');
  return locks.request(key,{ifAvailable:true},async lock=>{
    if(!lock || localStorage.getItem(key)!==null)
      throw new Error('该账户的此 nonce 正在处理或已有提交记录，请按原交易哈希复查。');
    check();
    const {archive,recheck,send}=await prepare();
    const transactionHash=archive.transactionHash;
    const record={status:'UNKNOWN',transactionHash,digest:await digestOf(archive),archive};
    const raw=encodeTransactionTemplate(record);
    await recheck();
    check();
    if(archiveKey(archive)!==key || localStorage.getItem(key)!==null)
      throw new Error('交易已变化或已有提交记录，未广播。');
    localStorage.setItem(key,raw);
    if(localStorage.getItem(key)!==raw) throw new Error('无法保存交易记录，未广播。');
    try{
      check();
    }catch(error){
      // Still under the nonce lock, and send has not been called yet.
      if(localStorage.getItem(key)===raw) localStorage.removeItem(key);
      throw error;
    }

    // The provider may complete after the timeout. Never repeat a send or
    // replace the locally computed hash with a provider-supplied value.
    let timer;
    try{
      const response=await Promise.race([send(),new Promise(resolve=>{
        timer=setTimeout(()=>resolve(null),timeoutMs);
      })]);
      if(typeof response==='string' && response.toLowerCase()===transactionHash &&
        localStorage.getItem(key)===raw){
        const submitted={...record,status:'SUBMITTED'};
        localStorage.setItem(key,encodeTransactionTemplate(submitted));
        return submitted;
      }
    }catch{
      // An RPC rejection or a failed status write cannot prove non-delivery.
    }finally{
      clearTimeout(timer);
    }
    return record;
  });
}

export async function readBroadcasts(validate,adapter){
  const keys=[];
  for(let i=0;i<localStorage.length;i++){
    const key=localStorage.key(i);
    if(key?.startsWith(prefix)) keys.push(key);
  }
  const records=[];
  for(const key of keys){
    const raw=localStorage.getItem(key);
    if(raw===null) continue;
    try{
      const {status,transactionHash,digest,archive}=parseQuoteResponse(raw);
      if(adapter && (archive.template??archive.preparation).executionAdapterVersion!==adapter) continue;
      if(!['SUBMITTED','UNKNOWN'].includes(status) || archiveKey(archive)!==key ||
        archive.transactionHash!==transactionHash || digest!==await digestOf(archive) ||
        !await validate(archive)) continue;
      records.push({status,transactionHash,digest,archive});
    }catch{
      // A corrupt entry cannot hide other transactions or free its nonce.
    }
  }
  return records;
}
