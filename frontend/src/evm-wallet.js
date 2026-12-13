import {evmRegistrationPreview,evmRegistrationRequestSigned} from './model.js?v=evm-journal-review';
import {keccak256} from './keccak.js';

async function request(provider,method,params=[]){
  try{
    // Never echo provider diagnostics. They may contain the entire signed wire.
    return structuredClone(await provider.request({method,params}));
  }catch{
    throw new Error(method==='eth_signTransaction'
      ? '钱包拒绝或不支持仅签名。可改用外部钱包手动签名。'
      : '无法读取钱包账户或网络，请重新连接。');
  }
}

async function identity(provider,connect){
  const accounts=await request(provider,connect?'eth_requestAccounts':'eth_accounts');
  const account=Array.isArray(accounts) && accounts[0];
  if(typeof account!=='string' || !/^0x[0-9a-f]{40}$/i.test(account) || BigInt(account)===0n)
    throw new Error('钱包未连接有效账户。');
  const id=await request(provider,'eth_chainId');
  if(typeof id!=='string' || !/^0x(2105|a86a)$/i.test(id))
    throw new Error('请在钱包中选择 Base 或 Avalanche。');
  return {account:account.toLowerCase(),chainKey:'evm:'+BigInt(id)};
}

export async function connectEvmWallet(provider){
  return identity(provider,true);
}

const quantity=value=>'0x'+BigInt(value).toString(16);

function verify(ok){
  if(!ok) throw new Error('钱包节点复查未通过，请重新取价并检查网络及余额。');
}

function rpcInteger(value,bits=64){
  verify(typeof value==='string' && value.length<=bits/4+2 && /^0x(?:0|[1-9a-f][0-9a-f]*)$/i.test(value));
  return BigInt(value);
}

async function runtimeDigest(code){
  verify(typeof code==='string' && code.length<=2+24576*2 && /^0x(?:[0-9a-f]{2})+$/i.test(code));
  const bytes=Uint8Array.from(code.slice(2).match(/../g),pair=>parseInt(pair,16));
  const digest=await crypto.subtle.digest('SHA-256',bytes);
  return Array.from(new Uint8Array(digest),byte=>byte.toString(16).padStart(2,'0')).join('');
}

// A provider ignoring EIP-1898 can return plausible results for any hash.
// Match the Router's negative control for each method, not just eth_call.
async function requireUnknownBlock(provider,method,argument,blockHash){
  try{
    await provider.request({method,params:[structuredClone(argument),{blockHash,requireCanonical:true}]});
  }catch(error){
    verify((error?.code===-32000 || error?.code===-32001) && typeof error.message==='string' &&
      /^(unknown block|header not found|block not found)$/i.test(error.message.trim()));
    return;
  }
  throw new Error('钱包节点未按指定区块哈希读取。');
}

// Read the quote anchor and the wallet node's head separately. Every state
// read below is pinned to this head except the pending nonce by definition.
async function preflight(provider,result,tx,expiresAtMs,checkCurrent){
  const snapshot=result.snapshotRef.block;
  const height=snapshot.number_or_slot;
  verify(Number.isSafeInteger(height) && height>=0);
  const [anchor,head]=await Promise.all([
    request(provider,'eth_getBlockByNumber',[quantity(height),false]),
    request(provider,'eth_getBlockByNumber',['latest',false])
  ]);
  checkCurrent();
  const number=rpcInteger(head?.number),time=rpcInteger(head.timestamp);
  verify(rpcInteger(anchor?.number)===BigInt(height) && anchor.hash===snapshot.hash &&
    typeof head.hash==='string' && /^0x[0-9a-f]{64}$/.test(head.hash) && BigInt(head.hash)!==0n &&
    number>=BigInt(height) && (number===BigInt(height))===(head.hash===anchor.hash) &&
    time>0n && time*1000n<BigInt(expiresAtMs) &&
    rpcInteger(head.baseFeePerGas,256)<=BigInt(tx.maxFeePerGas) && rpcInteger(head.gasLimit)>=BigInt(tx.gas));
  if(snapshot.timestamp_ms!=null){
    verify(Number.isSafeInteger(snapshot.timestamp_ms) && snapshot.timestamp_ms>=0 &&
      time>=BigInt(snapshot.timestamp_ms)/1000n);
  }
  const base=result.transaction.chain_key==='evm:8453';
  const simulation=base?result.baseSimulation:result.lfjSimulation;
  const latest=simulation.latest;
  if(!base){
    verify(Number.isSafeInteger(latest?.number) && latest.number>=height && latest.hash===simulation.blockHash &&
      (latest.number===height)===(latest.hash===anchor.hash) && number>=BigInt(latest.number) &&
      (number===BigInt(latest.number))===(head.hash===latest.hash));
  }
  const checkIntermediate=!base && latest.number>height && BigInt(latest.number)<number;
  const [block,intermediate]=await Promise.all([
    verifyEvmWalletState(provider,result,tx,head,checkCurrent),
    checkIntermediate?request(provider,'eth_getBlockByNumber',[quantity(latest.number),false]):null
  ]);
  checkCurrent();
  if(checkIntermediate){
    verify(rpcInteger(intermediate?.number)===BigInt(latest.number) && intermediate.hash===latest.hash);
  }
  return block;
}

// Compare a reviewed type-2 call with a selected block's execution state.
// The signing path separately checks the quote, canonical anchors and expiry.
export async function verifyEvmWalletState(provider,result,tx,head,checkCurrent){
  checkCurrent();
  const number=rpcInteger(head?.number);
  verify(typeof head.hash==='string' && /^0x[0-9a-f]{64}$/.test(head.hash) && BigInt(head.hash)!==0n);
  const base=result.transaction.chain_key==='evm:8453';
  verify((base || result.transaction.chain_key==='evm:43114') && tx.chainId===(base?'0x2105':'0xa86a'));
  const simulation=base?result.baseSimulation:result.lfjSimulation;
  const control=head.hash.slice(0,-1)+(parseInt(head.hash.at(-1),16)^1).toString(16);
  async function pinned(method,argument){
    const [value]=await Promise.all([
      request(provider,method,[structuredClone(argument),{blockHash:head.hash,requireCanonical:true}]),
      requireUnknownBlock(provider,method,argument,control)
    ]);
    return value;
  }
  const [code,nonce,pending,balance,output]=await Promise.all([
    pinned('eth_getCode',tx.to),
    pinned('eth_getTransactionCount',tx.from),
    request(provider,'eth_getTransactionCount',[tx.from,'pending']),
    pinned('eth_getBalance',tx.from),
    pinned('eth_call',tx)
  ]);
  checkCurrent();
  // The signed Base envelope has its own L1 data price. Only the unsigned
  // estimate and the operator fee for estimated gas are available here.
  let needed=BigInt(tx.gas)*BigInt(tx.maxFeePerGas);
  if(base){
    const e=result.opFees.estimate;
    needed+=BigInt(e.l1DataFee)+BigInt(e.operatorFee);
  }
  verify(rpcInteger(nonce)===BigInt(tx.nonce) && rpcInteger(pending)===BigInt(tx.nonce) &&
    await runtimeDigest(code)===result.binding.executor.code_sha256);
  checkCurrent();
  if(rpcInteger(balance,256)<needed){
    throw Object.assign(new Error('钱包原生币余额不足以覆盖交易费用。'),{code:'INSUFFICIENT_NATIVE_BALANCE'});
  }
  const expected=[simulation.spent,simulation.received];
  if(result.executionAdapterVersion==='xone-lfj-v3/1') expected.push(simulation.intermediateSurplus);
  verify(typeof output==='string' && output.length===2+64*expected.length &&
    output.toLowerCase()==='0x'+expected.map(n=>BigInt(n).toString(16).padStart(64,'0')).join(''));
  return {blockHash:head.hash,blockNumber:String(number)};
}

function signedResult(response){
  const raw=typeof response==='string'?response:response?.raw;
  if(typeof raw!=='string' || raw.length>2050) throw new Error('钱包未返回完整的已签名交易。');
  const signedTransaction=raw.toLowerCase(),transactionHash=keccak256(signedTransaction);
  for(const hash of [response?.hash,response?.transactionHash,response?.tx?.hash,response?.tx?.transactionHash]){
    if(hash!==undefined && (typeof hash!=='string' || hash.toLowerCase()!==transactionHash))
      throw new Error('钱包返回的哈希与已签名交易不一致。');
  }
  return {transactionHash,signedTransaction};
}

// Called only after the user reviews a build and explicitly requests a signature.
// Never substitute a send method, even if the wallet cannot return raw bytes.
export async function signEvmTransaction(provider,build,current){
  const {result,terms:{chainKey,quoteId,fees},preview,expiresAtMs}=build;
  const {from,to,data}=result.transaction;
  let timedOut=false;
  function checkCurrent(){
    if(timedOut || !build.quote || current()!==true || !Number.isSafeInteger(expiresAtMs) ||
        expiresAtMs!==build.expiresAtMs || Date.now()>=expiresAtMs)
      throw new Error('交易已变化或过期，请重新复查。');
    const checked=evmRegistrationPreview(result,chainKey,quoteId,fees,build.quote);
    if(checked.unsignedTransaction!==preview.unsignedTransaction || checked.bindingHash!==preview.bindingHash ||
        expiresAtMs>checked.expiresAtMs || expiresAtMs>build.quote.validity.expiresAtMs)
      throw new Error('钱包签名模板与复查结果不一致。');
  }
  async function checkWallet(){
    const wallet=await identity(provider,false);
    if(wallet.account!==from || wallet.chainKey!==chainKey)
      throw new Error('钱包账户或网络与交易不一致。');
  }
  checkCurrent();
  const estimate=chainKey==='evm:8453'?result.opFees.estimate:result.lfjFees;
  const tx={type:'0x2',chainId:quantity(chainKey.slice(4)),from,to,data,value:'0x0',accessList:[],
    nonce:quantity(estimate.nonce),gas:quantity(fees.gasLimit),
    maxFeePerGas:quantity(fees.maxFeePerGas),maxPriorityFeePerGas:quantity(fees.maxPriorityFeePerGas)};
  async function review(){
    await checkWallet();
    checkCurrent();
    const block=await preflight(provider,result,tx,expiresAtMs,checkCurrent);
    checkCurrent();
    await checkWallet();
    return block;
  }
  // A late read can never trigger the wallet dialog after a timeout.
  let timer,block;
  try{
    block=await Promise.race([review(),new Promise((_,reject)=>{
      timer=setTimeout(()=>{
        timedOut=true;
        reject(new Error('钱包节点复查超时。'));
      },10000);
    })]);
  }finally{
    clearTimeout(timer);
  }
  checkCurrent();
  const response=await request(provider,'eth_signTransaction',[tx]);
  checkCurrent();
  const signed=signedResult(response);
  // Reuse the registration checks for all nine type-2 fields and canonical
  // signature encoding. Router still recovers the signer before registration.
  evmRegistrationRequestSigned(result,chainKey,quoteId,fees,signed.transactionHash,signed.signedTransaction,false);
  await checkWallet();
  checkCurrent();
  return {...signed,...block};
}
