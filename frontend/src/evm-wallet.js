import {evmRegistrationPreview,evmRegistrationRequestSigned} from './model.js?v=evm-registration';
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
  function checkCurrent(){
    if(!build.quote || current()!==true || !Number.isSafeInteger(expiresAtMs) || Date.now()>=expiresAtMs)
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
  await checkWallet();
  checkCurrent();
  const estimate=chainKey==='evm:8453'?result.opFees.estimate:result.lfjFees;
  const tx={type:'0x2',chainId:quantity(chainKey.slice(4)),from,to,data,value:'0x0',accessList:[],
    nonce:quantity(estimate.nonce),gas:quantity(fees.gasLimit),
    maxFeePerGas:quantity(fees.maxFeePerGas),maxPriorityFeePerGas:quantity(fees.maxPriorityFeePerGas)};
  const response=await request(provider,'eth_signTransaction',[tx]);
  checkCurrent();
  const signed=signedResult(response);
  // Reuse the registration checks for all nine type-2 fields and canonical
  // signature encoding. Router still recovers the signer before registration.
  evmRegistrationRequestSigned(result,chainKey,quoteId,fees,signed.transactionHash,signed.signedTransaction,false);
  await checkWallet();
  checkCurrent();
  return signed;
}
