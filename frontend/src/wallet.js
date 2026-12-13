/** Wallet Standard discovery and exact-message signing. No private keys or broadcast. */
const chains={'solana:mainnet-beta':'solana:mainnet','solana:devnet':'solana:devnet','solana:testnet':'solana:testnet','solana:localnet':'solana:localnet'};
export function walletChain(chainKey) {
  if(!Object.hasOwn(chains,chainKey))throw new Error('不支持的钱包链');return chains[chainKey];
}
export function decodeBase64(encoded) {
  if(typeof encoded!=='string'||encoded.length>1644||!/^[A-Za-z0-9+/]*={0,2}$/.test(encoded))throw new Error('交易编码无效');
  const bytes=Uint8Array.from(atob(encoded),x=>x.charCodeAt(0));if(bytes.length>1232||btoa(String.fromCharCode(...bytes))!==encoded)throw new Error('交易编码无效');return bytes;
}
export function encodeBase64(bytes){return btoa(String.fromCharCode(...bytes));}
export function validateSignedMessage(unsigned,signed){
  if(!(signed instanceof Uint8Array)||signed.length!==unsigned.length||unsigned[0]!==1||unsigned.length<100||unsigned.slice(1,65).some(x=>x!==0)||signed[0]!==1||signed.slice(1,65).every(x=>x===0))throw new Error('钱包签名交易格式无效');
  for(let i=65;i<unsigned.length;i++)if(unsigned[i]!==signed[i])throw new Error('钱包修改了已模拟的交易消息，请重新报价');
}
export function createWalletRegistry(target,onChange=()=>{}){
  const wallets=new Set();
  const register=(...items)=>{for(const item of items){if(item?.version==='1.0.0'&&item.features?.['standard:connect']&&item.features?.['solana:signTransaction'])wallets.add(item);}onChange([...wallets]);return()=>{for(const item of items)wallets.delete(item);onChange([...wallets]);};};
  const api=Object.freeze({register});const listener=event=>{if(typeof event.detail==='function')event.detail(api);};
  target.addEventListener('wallet-standard:register-wallet',listener);target.dispatchEvent(new CustomEvent('wallet-standard:app-ready',{detail:api}));
  return{get:()=>[...wallets],destroy:()=>target.removeEventListener('wallet-standard:register-wallet',listener)};
}
export async function connectWallet(wallet,chainKey){
  const chain=walletChain(chainKey);if(!wallet.chains?.includes(chain))throw new Error('钱包不支持所选链');
  const result=await wallet.features['standard:connect'].connect();
  const accounts=(result?.accounts||wallet.accounts||[]).filter(account=>account.chains?.includes(chain)&&account.features?.includes('solana:signTransaction'));
  if(!accounts.length)throw new Error('钱包没有可签名的当前链账户');return{wallet,account:accounts[0],chain};
}
function base58(bytes){
  const alphabet='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
  let n=0n,zeros=0,out='';
  for(const b of bytes){
    n=(n<<8n)+BigInt(b);
    if(n===0n) zeros++;
  }
  while(n){out=alphabet[Number(n%58n)]+out;n/=58n;}
  return '1'.repeat(zeros)+out;
}

export function walletConnectionMatches(connection,chainKey,caller){
  if(!connection) return false;
  const {wallet,chain,account}=connection;
  const feature=wallet?.features?.['solana:signTransaction'];
  const supports=(list,item)=>Array.isArray(list)&&list.includes(item);
  const valid=a=>a?.address===caller && a?.publicKey instanceof Uint8Array &&
    a.publicKey.length===32 && base58(a.publicKey)===caller &&
    supports(a.chains,chain) && supports(a.features,'solana:signTransaction');
  return typeof chainKey==='string' && Object.hasOwn(chains,chainKey) &&
    chain===walletChain(chainKey) && supports(wallet?.chains,chain) && valid(account) &&
    Array.isArray(wallet.accounts) && wallet.accounts.some(valid) && feature?.version==='1.0.0' &&
    supports(feature.supportedTransactionVersions,'legacy') && typeof feature.signTransaction==='function';
}

// A legacy transaction is at most 1232 bytes. Its key count always fits
// in one canonical shortvec byte. The first key is the sole writable signer.
function legacyPayer(unsigned,caller){
  const count=unsigned[68];
  if(unsigned.length<134 || unsigned[0]!==1 || unsigned.slice(1,65).some(Boolean) ||
     unsigned[65]!==1 || unsigned[66]!==0 || unsigned[67]>=count || 69+count*32+33>unsigned.length)
    throw new Error('交易必须是未签名的 Solana 单签消息');
  const keys=new Set();
  for(let i=0;i<count;i++) keys.add(base58(unsigned.subarray(69+i*32,101+i*32)));
  const payer=unsigned.slice(69,101);
  if(keys.size!==count || base58(payer)!==caller) throw new Error('交易付款人或账户列表不匹配');
  return payer;
}

async function sha256(bytes){
  return Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',bytes)),b=>b.toString(16).padStart(2,'0')).join('');
}

export async function signPreparedTransaction(connection,context,preparation,evidence,current=()=>true){
  const {wallet,account,chain}=connection;
  const {chainKey,caller,expiresAtMs,planHash,quoteViewId}=context;
  const {unsignedTransaction,preparationHash,observedSlot,quoteId,messageBase64}=preparation;
  const evidenceHash=evidence?.evidenceHash,unsignedHash=evidence?.transactionSha256;
  let closed=false,timer;
  function check(){
    if(closed || !Number.isSafeInteger(expiresAtMs) || Date.now()>=expiresAtMs ||
      context.expiresAtMs!==expiresAtMs || current()!==true) throw new Error('交易已变化或报价已过期，请重新报价');
    if(connection.wallet!==wallet || connection.account!==account || connection.chain!==chain ||
      context.chainKey!==chainKey || context.caller!==caller || !walletConnectionMatches(connection,chainKey,caller))
      throw new Error('钱包账户、签名能力或链已改变，请重新连接');
    if(![planHash,quoteViewId,quoteId,preparationHash,evidenceHash].every(v=>typeof v==='string'&&v.length>0) ||
      !Number.isSafeInteger(observedSlot) || observedSlot<0 || preparation.ready!==true ||
      context.quoteId!==quoteId || context.planHash!==planHash || context.quoteViewId!==quoteViewId ||
      preparation.unsignedTransaction!==unsignedTransaction || preparation.messageBase64!==messageBase64 ||
      preparation.observedSlot!==observedSlot || preparation.requiredSigners?.length!==1 ||
      preparation.requiredSigners[0]!==caller || evidence.success!==true || evidence.evidenceHash!==evidenceHash ||
      evidence.signed!==false || evidence.submitted!==false || evidence.transactionSha256!==unsignedHash ||
      ![preparation,evidence].every(v=>v.preparationHash===preparationHash && v.planHash===planHash &&
        v.quoteViewId===quoteViewId && v.quoteId===quoteId)) throw new Error('缺少当前交易的独立模拟证据');
  }
  async function sign(){
    const unsigned=decodeBase64(unsignedTransaction);
    const payer=legacyPayer(unsigned,caller);
    if(encodeBase64(unsigned.subarray(65))!==messageBase64) throw new Error('交易消息与准备结果不一致');
    if(await sha256(unsigned)!==unsignedHash) throw new Error('独立模拟的未签名交易摘要不一致');
    const key=await crypto.subtle.importKey('raw',payer,'Ed25519',false,['verify']);
    check();
    let signed;
    try{
      const outputs=await wallet.features['solana:signTransaction'].signTransaction({
        account,transaction:unsigned.slice(),chain,options:{preflightCommitment:'confirmed',minContextSlot:observedSlot}
      });
      // Copy wallet-owned bytes before any further asynchronous work.
      if(Array.isArray(outputs) && outputs.length===1){
        const bytes=outputs[0]?.signedTransaction;
        if(bytes instanceof Uint8Array && bytes.length===unsigned.length) signed=new Uint8Array(bytes);
      }
    }catch{
      throw new Error('用户拒绝签名或钱包未能完成签名');
    }
    check();
    validateSignedMessage(unsigned,signed);
    const signature=signed.subarray(1,65),message=signed.subarray(65);
    const [valid,transactionSha256,messageSha256]=await Promise.all([
      crypto.subtle.verify('Ed25519',key,signature,message),sha256(signed),sha256(message)
    ]);
    check();
    if(!valid) throw new Error('钱包 Ed25519 签名与交易付款人不一致');
    return {signedTransaction:encodeBase64(signed),signature:base58(signature),transactionSha256,messageSha256,
      preparationHash,evidenceHash,planHash,quoteViewId};
  }
  check();
  try{
    return await Promise.race([sign(),new Promise((_,reject)=>{
      timer=setTimeout(()=>reject(new Error('钱包签名超时，请重新报价')),Math.min(60000,expiresAtMs-Date.now()));
    })]);
  }finally{
    closed=true;
    clearTimeout(timer);
  }
}
