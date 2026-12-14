import {evmRegistrationPreview,evmRegistrationRequestSigned,evmPreparationMatches,v3BuildMatches,v3ReceiptWire,v3SigningWire,encodeTransactionTemplate,isOpV3Chain,
  evmRegistrationRecord,evmRegistrationResult,validateEvmRegistrationRecord,
  evmPreparationPools,evmPreparedEvidenceMatches,preparedReviewMatches,preparedSignatureRequest,
  preparedSignatureMatches,pancakeRegistration,pancakeRegisteredPoolsMatch,
  directV2PreparationMatches,directV2ArchivedPreparationMatches,directV2PreparationPool,
  directV2AllowanceMatches,routerBalanceProofRequired,routerBalanceSlot,routerAllowanceLayout,ethereumUsdc,v3ApprovalAllowed,
  v3QuoteApprovalPlan,v3QuoteApprovalDigest,baseFundingPlan,baseApprovalExecutorHash,lfjFundingPlan,avalancheGenesis} from './model.js?v=direct-v2-allowance';
import {keccak256,v3WireHash} from './keccak.js?v=v3-receipt';
import {verifyEvmSigner} from './evm-signer.js';

// Share the same read-only RPC controls with the separate ERC-20 approval flow.
export {preparedAccount,timedPreflight,wholeSecondExpiry,checkSigningHead,pinnedReader,headerPins,receiptIdentity,
  runtimeDigest,rpcInteger,tokenQuantity,validHash};

export async function request(provider,method,params=[]){
  try{
    // Never echo provider diagnostics. They may contain the entire signed wire.
    return structuredClone(await provider.request({method,params}));
  }catch{
    throw new Error(method==='eth_signTransaction'
      ? '钱包拒绝或不支持仅签名。可改用外部钱包手动签名。'
      : '无法读取钱包账户或网络，请重新连接。');
  }
}

async function identity(provider,connect,pancake=false){
  const accounts=await request(provider,connect?'eth_requestAccounts':'eth_accounts');
  const account=Array.isArray(accounts) && accounts[0];
  if(typeof account!=='string' || !/^0x[0-9a-f]{40}$/i.test(account) || BigInt(account)===0n)
    throw new Error('钱包未连接有效账户。');
  const id=await request(provider,'eth_chainId');
  if(typeof id!=='string' || !(pancake?/^0x38$/i:/^0x(2105|a86a)$/i).test(id))
    throw new Error(pancake?'请在钱包中选择 BSC。':'请在钱包中选择 Base 或 Avalanche。');
  return {account:account.toLowerCase(),chainKey:'evm:'+BigInt(id)};
}

export async function connectEvmWallet(provider){
  return identity(provider,true);
}

export async function connectPancakeWallet(provider){
  return identity(provider,true,true);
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
async function requireUnknownBlock(provider,method,args,blockHash){
  try{
    await provider.request({method,params:[...structuredClone(args),{blockHash,requireCanonical:true}]});
  }catch(error){
    verify((error?.code===-32000 || error?.code===-32001) && typeof error.message==='string' &&
      /^(unknown block|header not found|block not found)$/i.test(error.message.trim()));
    return;
  }
  throw new Error('钱包节点未按指定区块哈希读取。');
}

// Pin execution and funding to the wallet head. LFJ also verifies the token
// deployments at the Router's prior observation.
async function preflight(provider,result,tx,expiresAtMs,checkCurrent,quote,before,signedMaximum){
  const snapshot=result.snapshotRef.block;
  const height=snapshot.number_or_slot;
  const {maxBlock}=quote.validity;
  const base=result.transaction.chain_key==='evm:8453';
  verify(Number.isSafeInteger(height) && height>=0);
  const lfj=base?null:await lfjWalletWindow(provider,result,quote,tx,checkCurrent,expiresAtMs);
  const [anchor,head]=lfj?[lfj.anchor,lfj.head]:await Promise.all([
    request(provider,'eth_getBlockByNumber',[quantity(height),false]),
    request(provider,'eth_getBlockByNumber',['latest',false])
  ]);
  checkCurrent();
  const number=rpcInteger(head?.number),time=rpcInteger(head.timestamp);
  verify(rpcInteger(anchor?.number)===BigInt(height) && anchor.hash===snapshot.hash &&
    validHash(head.hash) &&
    number>=BigInt(height) && (number===BigInt(height))===(head.hash===anchor.hash) &&
    time>0n && time*1000n<BigInt(expiresAtMs) && (maxBlock==null || number<=BigInt(maxBlock)) &&
    rpcInteger(head.baseFeePerGas,256)<=BigInt(tx.maxFeePerGas) && rpcInteger(head.gasLimit)>=BigInt(tx.gas));
  if(snapshot.timestamp_ms!=null){
    verify(Number.isSafeInteger(snapshot.timestamp_ms) && snapshot.timestamp_ms>=0 &&
      time>=BigInt(snapshot.timestamp_ms)/1000n);
  }
  const pinned=pinnedReader(provider,head.hash);
  const token=data=>pinned('eth_call',{from:tx.from,to:result.binding.allowance.token,data});
  const word=address=>address.slice(2).padStart(64,'0');
  const [block,funds,allowance,implementations]=await Promise.all([
    verifyEvmWalletState(provider,result,tx,head,checkCurrent,signedMaximum),
    token('0x70a08231'+word(tx.from)),token('0xdd62ed3e'+word(tx.from)+word(tx.to)),
    lfj?.accounts()
  ]);
  checkCurrent();
  const limit=BigInt(result.binding.max_input);
  verify(tokenQuantity(funds)>=limit && tokenQuantity(allowance)>=limit);
  if(lfj){
    if(before)verify(implementations===before.implementations);
    await lfj.recheck(before);
    return {hash:block.blockHash,number:block.blockNumber,implementations,header:lfj.header};
  }
  const canonical=await request(provider,'eth_getBlockByNumber',[quantity(number),false]);
  checkCurrent();
  verify(rpcInteger(canonical?.number)===number && canonical.hash===head.hash && canonical.parentHash===head.parentHash);
  await checkSigningHead(provider,before,canonical,checkCurrent);
  return {hash:block.blockHash,number:block.blockNumber};
}

// Compare a reviewed type-2 call with a selected block's execution state.
// The signing path separately checks the quote, canonical anchors and expiry.
export async function verifyEvmWalletState(provider,result,tx,head,checkCurrent,signedMaximum){
  checkCurrent();
  const number=rpcInteger(head?.number);
  verify(typeof head.hash==='string' && /^0x[0-9a-f]{64}$/.test(head.hash) && BigInt(head.hash)!==0n);
  const base=result.transaction.chain_key==='evm:8453';
  verify((base || result.transaction.chain_key==='evm:43114') && tx.chainId===(base?'0x2105':'0xa86a'));
  const simulation=base?result.baseSimulation:result.lfjSimulation;
  const pinned=pinnedReader(provider,head.hash);
  const [code,nonce,pending,balance,output]=await Promise.all([
    pinned('eth_getCode',tx.to),
    pinned('eth_getTransactionCount',tx.from),
    request(provider,'eth_getTransactionCount',[tx.from,'pending']),
    pinned('eth_getBalance',tx.from),
    pinned('eth_call',tx)
  ]);
  checkCurrent();
  // When a Base signature exists, also cover its full operator reserve and
  // L1 data fee. They may exceed the original unsigned estimate.
  let needed=BigInt(tx.gas)*BigInt(tx.maxFeePerGas);
  if(base){
    const e=result.opFees.estimate;
    needed+=BigInt(e.l1DataFee)+BigInt(e.operatorFee);
  }
  verify(rpcInteger(nonce)===BigInt(tx.nonce) && rpcInteger(pending)===BigInt(tx.nonce) &&
    await runtimeDigest(code)===result.binding.executor.code_sha256);
  checkCurrent();
  if(signedMaximum!==undefined && signedMaximum>needed) needed=signedMaximum;
  if(rpcInteger(balance,256)<needed){
    throw Object.assign(new Error('钱包原生币余额不足以覆盖交易费用。'),{code:'INSUFFICIENT_NATIVE_BALANCE'});
  }
  const expected=[simulation.spent,simulation.received];
  if(result.executionAdapterVersion==='xone-lfj-v3/1') expected.push(simulation.intermediateSurplus);
  verify(typeof output==='string' && output.length===2+64*expected.length &&
    output.toLowerCase()==='0x'+expected.map(n=>BigInt(n).toString(16).padStart(64,'0')).join(''));
  return {blockHash:head.hash,blockNumber:String(number)};
}

function pinnedReader(provider,blockHash){
  const control=blockHash.slice(0,-1)+(parseInt(blockHash.at(-1),16)^1).toString(16);
  return async(method,...args)=>{
    const [value]=await Promise.all([
      request(provider,method,[...structuredClone(args),{blockHash,requireCanonical:true}]),
      requireUnknownBlock(provider,method,args,control)
    ]);
    return value;
  };
}

function signedResult(response,template){
  const raw=typeof response==='string'?response:response?.raw;
  if(typeof raw!=='string' || raw.length>(template?262146:2050)) throw new Error('钱包未返回完整的已签名交易。');
  const signedTransaction=raw.toLowerCase();
  const transactionHash=template?checkedV3Wire(template,signedTransaction):keccak256(signedTransaction);
  for(const hash of [response?.hash,response?.transactionHash,response?.tx?.hash,response?.tx?.transactionHash]){
    if(hash!==undefined && (typeof hash!=='string' || hash.toLowerCase()!==transactionHash))
      throw new Error('钱包返回的哈希与已签名交易不一致。');
  }
  return {transactionHash,signedTransaction};
}

function tokenQuantity(value){
  verify(typeof value==='string' && /^0x[0-9a-f]{64}$/i.test(value));
  return BigInt(value);
}

// SwapRouter returns one uint256 per swap. Comparing the canonical bytes[]
// encoding also rejects aliases, gaps and trailing data in multicall results.
function v3ReturnData(template){
  const word=value=>BigInt(value).toString(16).padStart(64,'0');
  const amounts=template.legs.map(leg=>template.quoteKind==='EXACT_OUT'?leg.quoted_input:leg.quoted_output);
  if(amounts.length===1) return '0x'+word(amounts[0]);
  const offsets=amounts.map((_,i)=>32*amounts.length+64*i);
  return '0x'+[32,amounts.length,...offsets,...amounts.flatMap(amount=>[32,amount])].map(word).join('');
}

function v3WalletCall({transaction:{from,to,data},transactionContext:ctx}){
  const tx={from,to,data,value:'0x0',gas:quantity(ctx.gas_limit),nonce:quantity(ctx.nonce),chainId:quantity(ctx.chain_id)};
  if(ctx.max_priority_fee_per_gas===undefined) tx.gasPrice=quantity(ctx.gas_price);
  else Object.assign(tx,{type:'0x2',maxFeePerGas:quantity(ctx.gas_price),
    maxPriorityFeePerGas:quantity(ctx.max_priority_fee_per_gas)});
  return tx;
}

async function routerHeadCheck(chainId,anchor,head,check){
  const [{evmHeaderHash},{sameExecutionHeader}]=await Promise.all([
    import('./evm-block-roots.js'),import('./evm-block-transactions.js')
  ]);
  check();
  verify(evmHeaderHash(chainId,head)===head.hash &&
    (head.number!==anchor.number || sameExecutionHeader(anchor,head)));
  return sameExecutionHeader;
}

async function finishRouterPreflight(provider,before,check,same,anchor,head,reference,canonical,result){
  if(same) verify(same(anchor,reference) && same(head,canonical));
  const prior=await checkSigningHead(provider,before,canonical,check);
  if(same && before) verify(same(before.anchor,anchor) && same(before.head,prior));
  // Only the first internal pass of signWithReview retains the headers.
  return same && before===null ? {...result,anchor,head} : result;
}

export async function checkRouterCode(pinned,address,digest,codeHashes){
  const code=await pinned('eth_getCode',address);
  verify(await runtimeDigest(code)===digest);
  // Bind the same runtime bytes to the SHA-256 pin and the account leaf.
  if(codeHashes){
    const hash=v3WireHash(code);
    verify(!codeHashes.has(address) || codeHashes.get(address)===hash);
    codeHashes.set(address,hash);
  }
}

async function routerApprovalCall(pinned,plan,quote,head,expiresAtMs,observed,preparationHash){
  const {owner,token,spender,requiredInput}=plan.approvalForMaximumInput;
  const limit=BigInt(requiredInput);
  verify(new Set([owner,token,spender]).size===3 && limit>0n && limit<(1n<<256n)-1n);
  if(observed>=limit)return null;
  // A live allowance must first be reset in a separate transaction. Never
  // use the historical simulator's allowance to choose the operation.
  const amount=observed===0n?requiredInput:'0';
  const call={from:owner,to:token,value:'0x0',data:'0x095ea7b3'+directWord(spender)+directWord(amount)};
  verify(tokenQuantity(await pinned('eth_call',call))===1n);
  const entry={action:observed===0n?'APPROVE':'RESET',chainKey:quote.chainKey,owner,token,spender,amount,
    requiredInput,observedAllowance:String(observed),quoteId:quote.quoteId,quoteBlockHash:quote.snapshotRef.block.hash,
    preparationHash,bindingHash:plan.bindingHash,executionAdapterVersion:plan.executionAdapterVersion,
    blockHash:head.hash,blockNumber:String(rpcInteger(head.number)),expiresAtMs,
    transaction:{chainId:quantity(quote.chainKey.slice(4)),...call},
    signed:false,submitted:false};
  // Coreth wallet reads do not establish an Ethereum receipt or state proof.
  if(quote.chainKey==='evm:43114')entry.authority='WALLET_RPC_OBSERVATION';
  const {validateApprovalPackage}=await import('./evm-approval-receipt.js');
  return validateApprovalPackage(entry);
}

async function v3Preflight(provider,template,quote,chain,checkCurrent,expiresAtMs,before,approvalOnly=false){
  verify(await v3BuildMatches(template,quote,template.transaction.from,chain));
  return readV3State(provider,quote,checkCurrent,expiresAtMs,before,{template,approvalOnly});
}

async function readV3State(provider,quote,checkCurrent,expiresAtMs,before,{template,approvalOnly,plan=template}){
  const {executor,approvalForMaximumInput:{owner:from,spender:to,requiredInput}}=plan;
  const ctx=template?.transactionContext,costs=template?.costs;
  const chainId=template?ctx.chain_id:Number(quote.chainKey.slice(4));
  checkCurrent();
  const tx=template?v3WalletCall(template):{from,to,chainId:quantity(chainId)};
  if(approvalOnly){
    verify(v3ApprovalAllowed(quote.chainKey,quote.executionBinding.sellToken,to) && quote.chainKey==='evm:'+chainId);
    await preparedAccount(provider,tx,checkCurrent,expiresAtMs,!before);
  }
  const op=chainId===10 || chainId===8453;
  const snapshot=quote.snapshotRef.block,proof=template?.sourceAnchor??costs?.arbitrumFeeEstimate?.anchor;
  const isHash=h=>typeof h==='string' && /^0x[0-9a-f]{64}$/.test(h) && BigInt(h)!==0n;
  verify(snapshot.chain_key===quote.chainKey && Number.isSafeInteger(snapshot.number_or_slot) &&
    snapshot.number_or_slot>0 && Number.isSafeInteger(snapshot.timestamp_ms) && snapshot.timestamp_ms>0 &&
    isHash(snapshot.hash) && isHash(snapshot.parent_hash) && snapshot.hash!==snapshot.parent_hash);
  const height=BigInt(snapshot.number_or_slot);
  const block=tag=>request(provider,'eth_getBlockByNumber',[tag,false]);
  const references=()=>Promise.all([
    request(provider,'eth_chainId'),block('0x0'),block(quantity(height))
  ]);
  const [[id,origin,anchor],head]=await Promise.all([references(),block('latest')]);
  checkCurrent();
  verify(rpcInteger(id)===BigInt(chainId) && rpcInteger(origin?.number)===0n && isHash(origin.hash) &&
    rpcInteger(anchor?.number)===height && anchor.hash===snapshot.hash && anchor.hash!==origin.hash &&
    anchor.parentHash===snapshot.parent_hash && rpcInteger(anchor.timestamp)*1000n===BigInt(snapshot.timestamp_ms) &&
    isHash(anchor.stateRoot) && (!proof || (origin.hash===proof.genesis_hash && anchor.stateRoot===proof.state_root &&
      rpcInteger(anchor.baseFeePerGas,256)===BigInt(proof.base_fee_per_gas))));
  const number=rpcInteger(head?.number),time=rpcInteger(head.timestamp);
  const fields=['number','hash','parentHash','timestamp','stateRoot','baseFeePerGas'];
  verify([head.hash,head.parentHash,head.stateRoot].every(isHash) && head.hash!==head.parentHash &&
    head.hash!==origin.hash && number>=height && (number===height)===(head.hash===anchor.hash) &&
    (number!==height || fields.every(k=>head[k]===anchor[k])) &&
    (number!==height+1n || head.parentHash===anchor.hash) && time>=rpcInteger(anchor.timestamp) &&
    time*1000n<BigInt(expiresAtMs) && (quote.validity.maxBlock==null || number<=BigInt(quote.validity.maxBlock)) &&
    (!template || (rpcInteger(head.baseFeePerGas,256)<=BigInt(ctx.gas_price) && rpcInteger(head.gasLimit)>=BigInt(ctx.gas_limit))));

  const compare=routerBalanceProofRequired(quote.chainKey)?await routerHeadCheck(tx.chainId,anchor,head,checkCurrent):null;
  const codeHashes=compare?new Map():null;
  const pinned=pinnedReader(provider,head.hash);
  const pending=()=>request(provider,'eth_getTransactionCount',[from,'pending']);
  const readToken=data=>pinned('eth_call',{from,to:quote.executionBinding.sellToken,data});
  const word=address=>address.slice(2).padStart(64,'0');
  const pins=[[to,executor.code_sha256],[executor.factory,executor.factory_code_sha256],
    ...Object.entries(plan.codeDependencies)];
  const [nonce,next,balance,code,funds,allowance,output]=await Promise.all([
    pinned('eth_getTransactionCount',from),pending(),pinned('eth_getBalance',from),pinned('eth_getCode',from),
    readToken('0x70a08231'+word(from)),readToken('0xdd62ed3e'+word(from)+word(to)),
    approvalOnly?null:pinned('eth_call',tx),
    ...pins.map(([address,digest])=>checkRouterCode(pinned,address,digest,codeHashes))
  ]);
  checkCurrent();
  const limit=BigInt(requiredInput),observed=tokenQuantity(allowance);
  const accountNonce=rpcInteger(nonce),native=rpcInteger(balance,256);
  verify(code==='0x' && rpcInteger(next)===accountNonce && tokenQuantity(funds)>=limit);
  // Historical OP prices bind a particular H -> H+1. Never apply the old
  // funding cap to a newer head, or fall back to an execution-only budget.
  if(template){
    const reserve=op?BigInt(template.preSignatureFeeReserve.maximumTotalFeeNative):
      BigInt(ctx.gas_limit)*BigInt(ctx.gas_price)+BigInt(costs.l1DataNative??0);
    if(op) verify(number===height && template.preSignatureFeeReserve.sourceBalanceCoversUpperBound===true);
    verify(accountNonce===BigInt(ctx.nonce) && native>=reserve);
  }else{
    // A quote alone cannot estimate the external wallet's approval fee.
    verify(approvalOnly && native>0n);
  }
  if(!approvalOnly){
    const expected=v3ReturnData(template);
    verify(observed>=limit && typeof output==='string' && output.length===expected.length && output.toLowerCase()===expected);
  }
  if(compare) await verifyRouterFunding(pinned,head,quote,tx,codeHashes,nonce,balance,funds,allowance,checkCurrent,
    plan.executionAdapterVersion);
  const approval=approvalOnly?await routerApprovalCall(pinned,plan,quote,head,expiresAtMs,observed,
    template?template.buildHash:await v3QuoteApprovalDigest(quote,plan.bindingHash,accountNonce)):null;
  checkCurrent();
  const [[network,genesis,reference],canonical,last]=await Promise.all([references(),block(quantity(number)),pending()]);
  checkCurrent();
  verify(network===id && genesis?.number===origin.number && genesis.hash===origin.hash &&
    fields.every(k=>reference?.[k]===anchor[k]) && [...fields,'gasLimit'].every(k=>canonical?.[k]===head[k]) &&
    rpcInteger(last)===accountNonce);
  if(approvalOnly){
    verify(compare(anchor,reference) && compare(head,canonical));
    await checkSigningHead(provider,before,canonical,checkCurrent);
    await preparedAccount(provider,tx,checkCurrent,expiresAtMs);
    return approval;
  }
  return finishRouterPreflight(provider,before,checkCurrent,compare,anchor,head,reference,canonical,
    {number:String(number),hash:head.hash});
}

// Router02, DirectV2, standard V3 and Pancake use whole-second cutoffs.
// Base/LFJ registration instead retains the quote's exact millisecond expiry
// within the executor's inclusive final second.
const wholeSecondExpiry=quote=>Math.floor(quote.validity.expiresAtMs/1000)*1000;

async function timedPreflight(provider,preflight,args,expiresAtMs,current,limit=10000){
  let timer,closed=false;
  function checkCurrent(){
    if(closed || current()!==true || !Number.isSafeInteger(expiresAtMs) || Date.now()>=expiresAtMs)
      throw new Error('交易已变化或过期，请重新复查。');
  }
  checkCurrent();
  const snapshot=structuredClone(args);
  try{
    const result=await Promise.race([
      preflight(provider,...snapshot,checkCurrent,expiresAtMs),
      new Promise((_,reject)=>{
        timer=setTimeout(()=>reject(new Error('钱包操作超时，请重新取价。')),Math.min(limit,expiresAtMs-Date.now()));
      })
    ]);
    checkCurrent();
    return result;
  }finally{
    closed=true;
    clearTimeout(timer);
  }
}

// Read-only EIP-1193 checks. Never request accounts or promote the downloaded
// template to a signed, ready or independently settled transaction.
export async function verifyV3WalletTemplate(provider,template,quote,chain,current){
  return timedPreflight(provider,v3Preflight,[template,quote,chain],wholeSecondExpiry(quote),current);
}

export async function reviewV3Approval(provider,template,quote,chain,current,before=null){
  const inputs=[template,quote,chain,before],original=encodeTransactionTemplate(inputs);
  const review=(wallet,build,q,view,prior,check,deadline)=>v3Preflight(wallet,build,q,view,check,deadline,prior,true);
  const result=await timedPreflight(provider,review,inputs,wholeSecondExpiry(quote),current);
  verify(encodeTransactionTemplate(inputs)===original);
  return result;
}

const baseGenesis='0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd';

async function baseApprovalPreflight(provider,build,q,chain,before,check,expiresAtMs){
  const plan=await baseFundingPlan(build,q,chain);
  check();
  if(!plan)return null;
  const [{checkBaseTokenFunding,checkDirectTokenVersion},{verifyEvmContractProof},{sameExecutionHeader:same},{evmHeaderHash}]=
    await Promise.all([import('./direct-v2-receipt.js?v=direct-v2-allowance'),import('./evm-account-proof.js?v=direct-v2-proxy'),
      import('./evm-block-transactions.js'),import('./evm-block-roots.js')]);
  const {owner:from,spender:to,token,requiredInput,observedAllowance}=plan.approvalForMaximumInput;
  const {buyToken}=q.executionBinding,tx={from,to,chainId:'0x2105'};
  const snapshot=q.snapshotRef.block,height=BigInt(snapshot.number_or_slot),quotedTime=BigInt(snapshot.timestamp_ms);
  verify(height>0n && [snapshot.hash,snapshot.parent_hash].every(validHash) &&
    snapshot.hash!==snapshot.parent_hash && snapshot.hash!==baseGenesis);
  await preparedAccount(provider,tx,check,expiresAtMs,!before);
  const block=tag=>request(provider,'eth_getBlockByNumber',[tag,false]);
  const pending=()=>request(provider,'eth_getTransactionCount',[from,'pending']);
  const [origin,anchor,head,nonce]=await Promise.all([block('0x0'),block(quantity(height)),block('latest'),pending()]);
  check();
  const number=rpcInteger(head.number),time=rpcInteger(head.timestamp);
  verify(origin.number==='0x0' && origin.hash===baseGenesis && rpcInteger(anchor.number)===height &&
    anchor.hash===snapshot.hash && anchor.parentHash===snapshot.parent_hash &&
    rpcInteger(anchor.timestamp)*1000n===quotedTime && validHash(anchor.stateRoot) &&
    [head.hash,head.parentHash,head.stateRoot].every(validHash) && head.hash!==head.parentHash && head.hash!==origin.hash &&
    number>=height && (number===height)===(head.hash===anchor.hash) && (number!==height || same(head,anchor)) &&
    (number===height+1n)===(head.parentHash===anchor.hash) && quotedTime<=time*1000n &&
    time*1000n<BigInt(expiresAtMs) && (q.validity.maxBlock==null || number<=BigInt(q.validity.maxBlock)));

  async function readFunding(header){
    verify(evmHeaderHash(tx.chainId,header)===header.hash);
    const root=header.stateRoot,pinned=pinnedReader(provider,header.hash);
    const balanceCall=data=>pinned('eth_call',{from,to:token,data});
    const [executor,proof,sellCode,buyCode,buyProof,native,count,funds,approval]=await Promise.all([
      pinned('eth_getCode',to),pinned('eth_getProof',to,[]),
      pinned('eth_getCode',token),pinned('eth_getCode',buyToken),pinned('eth_getProof',buyToken,[]),
      pinned('eth_getBalance',from),pinned('eth_getTransactionCount',from),
      balanceCall('0x70a08231'+directWord(from)),balanceCall('0xdd62ed3e'+directWord(from)+directWord(to))
    ]);
    check();
    const executorHash=baseApprovalExecutorHash(plan.executionAdapterVersion);
    verify(await runtimeDigest(executor)===build.binding.executor.code_sha256 && v3WireHash(executor)===executorHash &&
      verifyEvmContractProof(root,to,proof,executorHash));
    const [sellHash,buyHash]=await Promise.all([
      checkDirectTokenVersion(tx.chainId,token,sellCode,root,pinned,check),
      checkDirectTokenVersion(tx.chainId,buyToken,buyCode,root,pinned,check)
    ]);
    check();
    verify(verifyEvmContractProof(root,buyToken,buyProof,buyHash));
    const state={nonce:rpcInteger(count),balance:rpcInteger(native,256),sell:tokenQuantity(funds),allowance:tokenQuantity(approval)};
    await checkBaseTokenFunding(tx,token,sellHash,root,state,pinned,check);
    verify(state.sell>=BigInt(requiredInput) && state.allowance===BigInt(observedAllowance) &&
      (header.hash!==anchor.hash || state.sell===BigInt(build.callerBalance.observedBalance)) &&
      (header.hash!==head.hash || state.nonce===rpcInteger(nonce)));
    check();
  }
  await readFunding(anchor);
  if(number!==height)await readFunding(head);
  const result=await routerApprovalCall(pinnedReader(provider,head.hash),plan,q,head,expiresAtMs,
    BigInt(observedAllowance),plan.preparationHash);
  check();
  const [genesis,reference,canonical,last]=await Promise.all([block('0x0'),block(quantity(height)),block(quantity(number)),pending()]);
  check();
  verify(genesis.number===origin.number && genesis.hash===origin.hash && same(reference,anchor) &&
    same(canonical,head) && last===nonce);
  await checkSigningHead(provider,before,canonical,check);
  await preparedAccount(provider,tx,check,expiresAtMs);
  return result;
}

export async function reviewBaseApproval(provider,build,quote,chain,current,before=null){
  const inputs=[build,quote,chain,before],original=encodeTransactionTemplate(inputs);
  const result=await timedPreflight(provider,baseApprovalPreflight,inputs,quote.validity.expiresAtMs,current);
  verify(encodeTransactionTemplate(inputs)===original);
  return result;
}

const lfjUsdc='0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e';
const lfjUsdt='0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7';
// Same deployments as execution-preparation/evm_rpc/lfj_single{,/mixed}.rs.
const lfjTokenDigests=new Map([
  ['0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7','cf07f3aad9dd1b07fe152671800a0e0aaf0ee5b6ff79f22e99a1bd2af30ddf7b'],
  ['0x152b9d0fdc40c096757f570a51e494bd4b943e50','04c21a87869e6bb763c7295c707de253b07065ff13d659aeff5df235b3c1147b'],
  [lfjUsdc,'ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b'],
  [lfjUsdt,'f493237b9d26fcb9d47fc3685d30e1e17c8302b5d84071394e77642cfa14cfcb']
]);

async function checkLfjToken(pinned,token,mixed){
  verify(await runtimeDigest(await pinned('eth_getCode',token))===lfjTokenDigests.get(token));
  if(token!==lfjUsdc && token!==lfjUsdt)return;
  const tether=token===lfjUsdt;
  const slot=tether?'0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc':
    '0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
  const pointer=tokenQuantity(await pinned('eth_getStorageAt',token,slot));
  const old=mixed && pointer===0xa3fa3d254bf6af295b5b22cc6730b04144314890n;
  const [address,digest]=tether?
    ['0xba2a995bd4ab9e605454ccef88169352cd5f75a6','5506ae021c4f4b3ed2329d8f1c9ebdb93e3cfffeed75f3ae617cf89839af2f70']:
    old?['0xa3fa3d254bf6af295b5b22cc6730b04144314890','9626ec2b89d40e38b61b83b02bb7e1fae360a6f714cae2f9f8256e7c0ec7273a']:
      ['0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6','95d3a9f8c3a69eb15b2ed15821608f8da86dbb0300e3df90833ee1313f11d4d1'];
  verify(pointer===BigInt(address) && await runtimeDigest(await pinned('eth_getCode',address))===digest);
  return address;
}

const graniteActivation=1_763_568_000n;
function lfjBlockTime(block){
  verify([block.hash,block.parentHash,block.stateRoot].every(validHash) && block.hash!==block.parentHash &&
    block.hash!==avalancheGenesis);
  const seconds=rpcInteger(block.timestamp);
  if(block.timestampMilliseconds===undefined){
    verify(seconds<graniteActivation);
    return seconds*1000n;
  }
  const ms=rpcInteger(block.timestampMilliseconds);
  verify(ms/1000n===seconds);
  return ms;
}

// Both approval and swap require the Router's observation to remain
// canonical, even when the wallet is already reading a newer block.
async function lfjWalletWindow(provider,build,q,tx,check,expiresAtMs){
  const mixed=build.executionAdapterVersion==='xone-lfj-v3/1';
  const snapshot=q.snapshotRef.block,latest=build.lfjSimulation.latest;
  verify(Number.isSafeInteger(snapshot.number_or_slot) && snapshot.number_or_slot>0 &&
    Number.isSafeInteger(snapshot.timestamp_ms) && snapshot.timestamp_ms>0 &&
    Number.isSafeInteger(latest?.number) && latest.number>=snapshot.number_or_slot &&
    latest.hash===build.lfjSimulation.blockHash && latest.isSnapshot===(latest.number===snapshot.number_or_slot) &&
    latest.isSnapshot===(latest.hash===snapshot.hash));
  const block=tag=>request(provider,'eth_getBlockByNumber',[tag,false]);
  const pending=()=>request(provider,'eth_getTransactionCount',[tx.from,'pending']);
  // Swap execution independently checks the pending nonce against the template.
  const [origin,anchor,observed,head,nonce]=await Promise.all([block('0x0'),block(quantity(snapshot.number_or_slot)),
    block(quantity(latest.number)),block('latest'),tx.nonce??pending()]);
  check();
  const number=rpcInteger(head.number),time=lfjBlockTime(head);
  const fields=['number','hash','parentHash','stateRoot','timestamp','timestampMilliseconds','gasLimit','baseFeePerGas'];
  const same=(a,b)=>fields.every(key=>a[key]===b[key]);
  verify(origin.number==='0x0' && origin.hash===avalancheGenesis &&
    rpcInteger(anchor.number)===BigInt(snapshot.number_or_slot) && anchor.hash===snapshot.hash &&
    anchor.parentHash===snapshot.parent_hash && lfjBlockTime(anchor)/1000n===BigInt(snapshot.timestamp_ms)/1000n &&
    observed.hash===latest.hash && rpcInteger(observed.number)===BigInt(latest.number) &&
    (latest.isSnapshot?same(anchor,observed):(observed.parentHash===anchor.hash)===(latest.number===snapshot.number_or_slot+1)) &&
    number>=BigInt(latest.number) && (number===BigInt(latest.number)?same(head,observed):
      head.hash!==observed.hash && (number===BigInt(latest.number)+1n)===(head.parentHash===observed.hash)) &&
    lfjBlockTime(anchor)<=lfjBlockTime(observed) && lfjBlockTime(observed)<=time && time<BigInt(expiresAtMs) &&
    (q.validity.maxBlock==null || number<=BigInt(q.validity.maxBlock)));
  async function accounts(){
    const assets=[q.executionBinding.sellToken,q.executionBinding.buyToken,...(mixed?[lfjUsdc]:[])];
    async function inspect(header){
      const pinned=pinnedReader(provider,header.hash);
      const [caller,...addresses]=await Promise.all([pinned('eth_getCode',tx.from),
        ...assets.map(asset=>checkLfjToken(pinned,asset,mixed))]);
      check();
      verify(caller==='0x');
      // Mixed routes support two historical USDC implementations. A switch
      // during this review still requires a fresh quote and simulation.
      return addresses.join(',');
    }
    const [first,current]=await Promise.all([inspect(observed),head.hash===observed.hash?null:inspect(head)]);
    verify(current===null || current===first);
    return first;
  }
  async function recheck(before){
    const [genesis,reference,router,canonical,current,last]=await Promise.all([block('0x0'),block(anchor.number),
      block(observed.number),block(head.number),block('latest'),pending()]);
    check();
    verify(genesis.number===origin.number && genesis.hash===origin.hash && same(reference,anchor) &&
      same(router,observed) && same(canonical,head) && same(current,head) && last===nonce);
    const prior=await checkSigningHead(provider,before,canonical,check);
    if(before?.header)verify(same(prior,before.header) && lfjBlockTime(prior)<=time);
  }
  const header=Object.fromEntries(fields.map(key=>[key,head[key]]));
  return {anchor,head,observed,nonce,accounts,recheck,header};
}

async function lfjApprovalPreflight(provider,build,q,chain,before,check,expiresAtMs){
  const plan=await lfjFundingPlan(build,q,chain);
  const {owner:from,spender:to,token,observedAllowance,requiredInput}=plan.approvalForMaximumInput;
  const tx={from,to,chainId:'0xa86a'};
  await preparedAccount(provider,tx,check,expiresAtMs,!before);
  const {head,observed,nonce,accounts,recheck}=await lfjWalletWindow(provider,build,q,tx,check,expiresAtMs);
  async function readFunding(header){
    const pinned=pinnedReader(provider,header.hash);
    const read=data=>pinned('eth_call',{from,to:token,data});
    const [runtime,count,native,funds,allowance]=await Promise.all([
      pinned('eth_getCode',to),pinned('eth_getTransactionCount',from),pinned('eth_getBalance',from),
      read('0x70a08231'+directWord(from)),read('0xdd62ed3e'+directWord(from)+directWord(to))
    ]);
    check();
    verify(await runtimeDigest(runtime)===build.binding.executor.code_sha256 &&
      tokenQuantity(allowance)===BigInt(observedAllowance) && tokenQuantity(funds)>=BigInt(requiredInput) &&
      rpcInteger(native,256)>0n && rpcInteger(count)===rpcInteger(nonce) && (header.hash!==observed.hash ||
        (tokenQuantity(funds)===BigInt(build.callerBalance.observedBalance) && rpcInteger(native,256)===BigInt(build.callerNativeBalance))));
    check();
  }
  await Promise.all([accounts(),readFunding(observed),head.hash===observed.hash?null:readFunding(head)]);
  const result=await routerApprovalCall(pinnedReader(provider,head.hash),plan,q,head,expiresAtMs,
    BigInt(observedAllowance),plan.preparationHash);
  check();
  await recheck(before);
  await preparedAccount(provider,tx,check,expiresAtMs);
  return result;
}

export async function reviewLfjApproval(provider,build,quote,chain,current,before=null){
  const inputs=[build,quote,chain,before],original=encodeTransactionTemplate(inputs);
  const result=await timedPreflight(provider,lfjApprovalPreflight,inputs,quote.validity.expiresAtMs,current);
  verify(encodeTransactionTemplate(inputs)===original);
  return result;
}

export async function reviewV3QuoteApproval(provider,quote,chain,current,before=null){
  const inputs=[quote,chain,before],original=encodeTransactionTemplate(inputs);
  const review=async(wallet,q,view,prior,check,deadline)=>{
    const plan=await v3QuoteApprovalPlan(q,view);
    verify(plan);
    return readV3State(wallet,q,check,deadline,prior,{plan,approvalOnly:true});
  };
  const result=await timedPreflight(provider,review,inputs,wholeSecondExpiry(quote),current);
  verify(encodeTransactionTemplate(inputs)===original);
  return result;
}

export async function verifyRouter02Wallet(provider,p,q,fields,chain,fees,current){
  return timedPreflight(provider,router02Preflight,[p,q,fields,chain,fees],wholeSecondExpiry(q),current);
}

export async function verifyDirectV2Wallet(provider,p,q,fields,chain,fees,current){
  return timedPreflight(provider,directV2Preflight,[p,q,fields,chain,fees],wholeSecondExpiry(q),current);
}

export async function signDirectV2Wallet(provider,p,q,fields,chain,fees,current){
  return signPreparedWallet(provider,p,q,fields,chain,fees,current,true);
}

export async function broadcastDirectV2Wallet(provider,p,q,fields,chain,fees,current,consent){
  verify(consent===true && current()===true);
  return broadcastPreparedWallet(provider,p,q,fields,chain,fees,current,
    async()=> (await import('./direct-v2-policy.js')).directV2BroadcastAllowed,
    async(snapshot,active)=>{
      const signed=await signDirectV2Wallet(provider,...snapshot,active);
      const archive=await directV2ReviewPackage(...snapshot,signed.transactionHash);
      return {archive,wire:signed.signedTransaction};
    });
}

// Router02 already has a verified download in memory. Recheck its exact
// bytes and the live funding state without requesting a second signature.
export async function broadcastRouter02Wallet(provider,p,q,fields,chain,fees,current,consent,hash,wire){
  verify(consent===true && current()===true);
  return broadcastPreparedWallet(provider,p,q,fields,chain,fees,current,
    async()=> (await import('./router02-policy.js')).router02BroadcastAllowed,
    async(snapshot,active)=>{
      await preparedSignatureRequest(snapshot[0],hash,wire);
      const archive=await router02ReviewPackage(...snapshot,hash);
      await verifyRouter02Wallet(provider,...snapshot,active);
      return {archive,wire};
    });
}

// Only an already signed template is eligible. Reconstruct the exact
// transaction from the wallet bytes before any request to its node.
export async function broadcastV3Wallet(provider,template,quote,chain,current,consent,hash,wire){
  verify(consent===true && current()===true);
  const [build,q,view]=structuredClone([template,quote,chain]);
  const expires=wholeSecondExpiry(q);
  const {v3BroadcastAllowed}=await import('./v3-policy.js');
  const active=()=>current()===true && Number.isSafeInteger(expires) && Date.now()<expires &&
    template.buildHash===build.buildHash && quote.quoteId===q.quoteId &&
    quote.validity.expiresAtMs===q.validity.expiresAtMs && v3BroadcastAllowed(build,q,view)===true;
  verify(active() && validHash(hash) && checkedV3Wire(build,wire)===hash);
  return broadcastOnce(provider,v3WalletCall(build),expires,active,async()=>{
    await verifyV3WalletTemplate(provider,build,q,view,active);
    return {archive:{template:build,quote:q,chain:view,transactionHash:hash},wire};
  });
}

async function broadcastPreparedWallet(provider,p,q,fields,chain,fees,current,loadPolicy,prepare){
  const snapshot=structuredClone([p,q,fields,chain,fees]);
  const [prepared,quote,,network]=snapshot;
  const expires=wholeSecondExpiry(quote);
  const allowed=await loadPolicy();
  const active=()=>current()===true && Number.isSafeInteger(expires) && Date.now()<expires &&
    prepared.preparationHash===p.preparationHash && prepared.unsignedTransaction===p.unsignedTransaction &&
    quote.quoteId===q.quoteId && quote.validity.expiresAtMs===q.validity.expiresAtMs &&
    allowed(prepared,quote,network)===true;
  return broadcastOnce(provider,prepared.transaction,expires,active,()=>prepare(snapshot,active));
}

async function broadcastOnce(provider,tx,expires,active,prepare){
  const {submitOnce}=await import('./direct-v2-broadcast.js');
  const check=()=>verify(active());
  check();
  return submitOnce(tx,check,async()=>{
    const {archive,wire}=await prepare();
    return {
      archive,
      recheck:()=>timedPreflight(provider,preparedAccount,[tx],expires,active),
      send:()=>request(provider,'eth_sendRawTransaction',[wire])
    };
  });
}

export async function v3BroadcastHistory(){
  const {readBroadcasts}=await import('./direct-v2-broadcast.js');
  return readBroadcasts(async archive=>{
    const {template,quote,chain,transactionHash}=archive;
    return Object.keys(archive).length===4 && validHash(transactionHash) &&
      await v3BuildMatches(template,quote,template.transaction.from,chain);
  },'uniswap-v3-swap-router/2');
}

export async function directV2BroadcastHistory(){
  const {readBroadcasts}=await import('./direct-v2-broadcast.js');
  return readBroadcasts(async archive=>{
    const {preparation:p,quote:q,fields,chain,transactionHash}=archive;
    const expected=await directV2Archive(p,q,fields,chain,p.feeContext,transactionHash,directV2ArchivedPreparationMatches);
    return encodeTransactionTemplate(expected)===encodeTransactionTemplate(archive);
  },'direct-v2/1');
}

export async function router02BroadcastHistory(){
  const {readBroadcasts}=await import('./direct-v2-broadcast.js');
  return readBroadcasts(async archive=>{
    await validateRouter02Archive(archive,archive.transactionHash);
    return true;
  },'uniswap-v2-router02/1.1.0-beta.0');
}

export async function signRouter02Wallet(provider,p,q,fields,chain,fees,current){
  return signPreparedWallet(provider,p,q,fields,chain,fees,current,false);
}

// Both preflights pin and reread their own heads. On an advance, the
// original head must still be canonical, even if the quote block survived.
async function checkSigningHead(provider,before,canonical,check){
  if(!before) return;
  const advance=rpcInteger(canonical.number)-BigInt(before.number);
  if(advance===0n){
    verify(before.hash===canonical.hash);
    return canonical;
  }
  verify(advance>0n && canonical.hash!==before.hash && (advance===1n)===(canonical.parentHash===before.hash));
  const prior=await request(provider,'eth_getBlockByNumber',[quantity(before.number),false]);
  check();
  verify(rpcInteger(prior?.number)===BigInt(before.number) && prior.hash===before.hash);
  return prior;
}

async function signWithReview(provider,review,sign,expires,current){
  const before=await timedPreflight(provider,review,[null],expires,current);
  const signed=await timedPreflight(provider,sign,[],expires,current,60000);
  const after=await timedPreflight(provider,review,[before],expires,current);
  return {signed,after};
}

async function preparedAccount(provider,tx,check,_deadline,connect=false){
  check();
  const accounts=await request(provider,connect?'eth_requestAccounts':'eth_accounts');
  check();
  verify(Array.isArray(accounts) && typeof accounts[0]==='string' && accounts[0].toLowerCase()===tx.from);
  const id=await request(provider,'eth_chainId');
  check();
  verify(rpcInteger(id)===BigInt(tx.chainId));
}

// Only the explicit sign action may request accounts. The wallet prompt can
// outlive a balance, allowance or nonce, so repeat the pinned checks before
// releasing the signature.
async function signPreparedWallet(provider,p,q,fields,chain,fees,current,direct){
  const preflight=direct?directV2Preflight:router02Preflight;
  const matches=direct?directV2PreparationMatches:evmPreparationMatches;
  const adapter=direct?'direct-v2/1':'uniswap-v2-router02/1.1.0-beta.0';
  const snapshot=structuredClone([p,q,fields,chain,fees]);
  const [prepared,quote]=snapshot,tx=prepared.transaction;
  const expires=quote.validity.expiresAtMs;
  const active=()=>current()===true && p.preparationHash===prepared.preparationHash &&
    p.unsignedTransaction===prepared.unsignedTransaction && q.quoteId===quote.quoteId &&
    q.validity.expiresAtMs===expires;
  async function review(node,before,check,deadline){
    await preparedAccount(node,tx,check,deadline,!before);
    const block=await preflight(node,...snapshot,check,deadline,before);
    await preparedAccount(node,tx,check,deadline);
    return block;
  }
  async function sign(node,check){
    check();
    const response=await request(node,'eth_signTransaction',[structuredClone(tx)]);
    check();
    const signed=signedResult(response);
    await preparedSignatureRequest(prepared,signed.transactionHash,signed.signedTransaction);
    return signed;
  }
  verify(prepared.ready===true && prepared.executionAdapterVersion===adapter &&
    tx?.type==='0x2' && active() && await matches(...snapshot));
  const {signed}=await signWithReview(provider,review,sign,wholeSecondExpiry(quote),active);
  return signed;
}

const directDeployments={
  'evm:56':['0xca143ce32fe78f1f7019d7d551a6402fc5350c73',null],
  'evm:8453':['0x420dd381b31aef6683db6b902084cb0ffece40da','0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7'],
  'evm:10':['0xf1046053aa5682b4f9a81b5481394da16be5ff5a','0x95885af5492195f0754be71ad1545fe81364e531']
};
const directOracle='0x420000000000000000000000000000000000000f';
const directWord=n=>BigInt(n).toString(16).padStart(64,'0');
function directSelector(signature){
  const encoded=Array.from(new TextEncoder().encode(signature),n=>n.toString(16).padStart(2,'0')).join('');
  return keccak256('0x'+encoded).slice(0,10);
}

// Repeat the three OP oracle reads with the *unsigned* envelope. Never
// disclose a signed transaction to the provider in an eth_call.
async function directFees(pinned,p,anchor){
  const payload=p.unsignedTransaction.slice(2),size=payload.length/2;
  const read=async(signature,args)=>{
    const data=directSelector(signature)+args;
    return tokenQuantity(await pinned('eth_call',{from:p.caller,to:directOracle,data}));
  };
  const [estimate,upper,operator]=await Promise.all([
    read('getL1Fee(bytes)',directWord(32)+directWord(size)+payload.padEnd(Math.ceil(size/32)*64,'0')),
    read('getL1FeeUpperBound(uint256)',directWord(size)),
    read('getOperatorFee(uint256)',directWord(p.transaction.gas))
  ]);
  const fees=p.opFees;
  verify(estimate<=upper && upper<=BigInt(fees.l1_fee_upper_bound) && operator<=BigInt(fees.operator_fee));
  if(anchor) verify(estimate===BigInt(fees.l1_data_fee) && upper===BigInt(fees.l1_fee_upper_bound) &&
    operator===BigInt(fees.operator_fee));
}

async function directV2Preflight(provider,p,q,fields,chain,fees,check,expiresAtMs,before){
  verify(p.ready===true && await directV2PreparationMatches(p,q,fields,chain,fees));
  const [{checkDirectTokenVersion,checkDirectFunding},{sameExecutionHeader:same},{evmHeaderHash}]=await Promise.all([
    import('./direct-v2-receipt.js?v=direct-v2-allowance'),import('./evm-block-transactions.js'),import('./evm-block-roots.js')
  ]);
  check();
  const pool=directV2PreparationPool(q,chain),meta=pool.execution.directV2Router;
  const [factory,implementation]=directDeployments[q.chainKey];
  const tx=p.transaction,{from,to}=tx,snapshot=q.snapshotRef.block;
  const height=BigInt(snapshot.number_or_slot),quotedTime=BigInt(snapshot.timestamp_ms);
  verify(height>0n && snapshot.chain_key===q.chainKey && [snapshot.hash,snapshot.parent_hash,meta.genesisHash].every(validHash) &&
    snapshot.hash!==snapshot.parent_hash && snapshot.hash!==meta.genesisHash &&
    meta.factory===factory && meta.implementation===implementation &&
    (implementation!==null || meta.implementationCodeSha256===null));
  const block=tag=>request(provider,'eth_getBlockByNumber',[tag,false]);
  const references=()=>Promise.all([request(provider,'eth_chainId'),block('0x0'),block(quantity(height))]);
  const [[id,origin,anchor],head]=await Promise.all([references(),block('latest')]);
  check();
  const number=rpcInteger(head.number),time=rpcInteger(head.timestamp);
  verify(rpcInteger(id)===BigInt(tx.chainId) && origin.number==='0x0' && origin.hash===meta.genesisHash &&
    rpcInteger(anchor.number)===height && anchor.hash===snapshot.hash && anchor.parentHash===snapshot.parent_hash &&
    rpcInteger(anchor.timestamp)*1000n===quotedTime && validHash(anchor.stateRoot) &&
    rpcInteger(anchor.baseFeePerGas,256)===BigInt(p.fundingObservation.base_fee_per_gas) &&
    rpcInteger(anchor.gasLimit)>=BigInt(tx.gas) && [head.hash,head.parentHash,head.stateRoot].every(validHash) &&
    head.hash!==head.parentHash && head.hash!==origin.hash && number>=height &&
    (number===height)===(head.hash===anchor.hash) && (number!==height || same(head,anchor)) &&
    (number===height+1n)===(head.parentHash===anchor.hash) && quotedTime<=time*1000n &&
    time*1000n<BigInt(expiresAtMs) && (q.validity.maxBlock==null || number<=BigInt(q.validity.maxBlock)) &&
    rpcInteger(head.baseFeePerGas,256)<=BigInt(tx.maxFeePerGas) && rpcInteger(head.gasLimit)>=BigInt(tx.gas));
  const pending=()=>request(provider,'eth_getTransactionCount',[from,'pending']);
  const pins=[
    [to,meta.executor.code_sha256],[factory,meta.factoryCodeSha256],[pool.poolId,meta.poolCodeSha256],
    [pool.token0,meta.tokenCodeSha256[pool.token0]],[pool.token1,meta.tokenCodeSha256[pool.token1]]
  ];
  if(implementation) pins.push([implementation,meta.implementationCodeSha256],[directOracle,meta.opOracleCodeSha256]);
  verify(new Set(pins.map(([address])=>address)).size===pins.length);
  async function review(header,quoted){
    verify(evmHeaderHash(tx.chainId,header)===header.hash);
    const pinned=pinnedReader(provider,header.hash);
    const token=data=>pinned('eth_call',{from,to:fields.sellToken,data});
    const codeHashes=new Map();
    async function checkCode([address,digest]){
      const code=await pinned('eth_getCode',address);
      verify(await runtimeDigest(code)===digest);
      check();
      if(address===pool.token0 || address===pool.token1){
        const hash=await checkDirectTokenVersion(tx.chainId,address,code,header.stateRoot,pinned,check);
        codeHashes.set(address,hash);
      }
    }
    const [code,nonce,native,funds,approval,owner]=await Promise.all([
      pinned('eth_getCode',from),pinned('eth_getTransactionCount',from),pinned('eth_getBalance',from),
      token('0x70a08231'+directWord(from)),token('0xdd62ed3e'+directWord(from)+directWord(to)),
      pinned('eth_call',{from,to:pool.poolId,data:'0xc45a0155'}),
      ...pins.map(checkCode)
    ]);
    check();
    const balance=rpcInteger(native,256),amount=tokenQuantity(funds),allowance=tokenQuantity(approval);
    verify(directV2AllowanceMatches(q.chainKey,fields.sellToken,allowance,p.allowancePolicy.mode,p.allowancePolicy.code_sha256));
    verify(code==='0x' && rpcInteger(nonce)===BigInt(tx.nonce) && tokenQuantity(owner)===BigInt(factory) &&
      balance>=BigInt(p.maxNetworkFee) && amount>=BigInt(p.requiredInput) && allowance>=BigInt(p.requiredInput));
    const f=p.fundingObservation;
    if(quoted) verify(balance===BigInt(f.native_balance) && amount===BigInt(f.token_balance) && allowance===BigInt(f.allowance));
    await checkDirectFunding(tx,fields,meta,header.stateRoot,codeHashes,
      {balance,nonce:BigInt(tx.nonce),sell:amount,allowance},pinned,check);
    if(implementation) await directFees(pinned,p,quoted);
    check();
    verify(await pinned('eth_call',tx)==='0x');
    check();
  }
  verify(rpcInteger(await pending())===BigInt(tx.nonce));
  check();
  await review(anchor,true);
  if(number!==height) await review(head,false);
  const [[network,genesis,reference],canonical,last]=await Promise.all([references(),block(quantity(number)),pending()]);
  check();
  verify(network===id && genesis.number===origin.number && genesis.hash===origin.hash &&
    same(reference,anchor) && same(canonical,head) && rpcInteger(last)===BigInt(tx.nonce));
  const prior=await checkSigningHead(provider,before,canonical,check);
  if(before)verify(same(before.anchor,anchor) && same(before.head,prior));
  // Only the internal first pass of signWithReview needs to retain headers.
  if(before===null)return {number:String(number),hash:head.hash,anchor,head};
  return {number:String(number),hash:head.hash,spent:q.consumedIn,received:q.grossBuyAmount};
}

async function router02Preflight(provider,p,q,fields,chain,fees,check,expiresAtMs,before){
  verify(p.ready===true && p.executionAdapterVersion==='uniswap-v2-router02/1.1.0-beta.0' &&
    await evmPreparationMatches(p,q,fields,chain,fees));
  check();
  const tx=p.transaction,{from,to}=tx,{executor}=p.binding;
  const snapshot=q.snapshotRef.block,height=BigInt(snapshot.number_or_slot);
  const captured=tag=>p.rpcObservations.filter(r=>r.method==='eth_getBlockByNumber' &&
    r.params.length===2 && r.params[0]===tag && r.params[1]===false).map(r=>r.result);
  const origins=captured('0x0'),[quoted]=captured(quantity(height));
  verify(height>0n && origins.length===1 && origins[0].number==='0x0' && validHash(origins[0].hash) &&
    validHash(snapshot.hash) && validHash(snapshot.parent_hash) && snapshot.hash!==snapshot.parent_hash &&
    snapshot.hash!==origins[0].hash && snapshot.chain_key===q.chainKey);
  const block=tag=>request(provider,'eth_getBlockByNumber',[tag,false]);
  const references=()=>Promise.all([request(provider,'eth_chainId'),block('0x0'),block(quantity(height))]);
  const [[id,origin,anchor],head]=await Promise.all([references(),block('latest')]);
  check();
  const same=(a,b)=>['number','hash','parentHash','timestamp','stateRoot','baseFeePerGas'].every(k=>a[k]===b[k]);
  const number=rpcInteger(head.number),time=rpcInteger(head.timestamp);
  verify(rpcInteger(id)===BigInt(tx.chainId) && origin.number==='0x0' && origin.hash===origins[0].hash &&
    same(anchor,quoted) && [head.hash,head.parentHash,head.stateRoot].every(validHash) &&
    head.hash!==head.parentHash && head.hash!==origin.hash && number>=height &&
    (number===height)===(head.hash===anchor.hash) && (number!==height || same(head,anchor)) &&
    (number===height+1n)===(head.parentHash===anchor.hash) && time>=rpcInteger(anchor.timestamp) &&
    time*1000n<BigInt(expiresAtMs) && (q.validity.maxBlock==null || number<=BigInt(q.validity.maxBlock)) &&
    rpcInteger(head.baseFeePerGas,256)<=BigInt(tx.maxFeePerGas) && rpcInteger(head.gasLimit)>=BigInt(tx.gas));

  const compare=routerBalanceProofRequired(q.chainKey)?await routerHeadCheck(tx.chainId,anchor,head,check):null;
  const codeHashes=compare?new Map():null;
  const pinned=pinnedReader(provider,head.hash);
  const pending=()=>request(provider,'eth_getTransactionCount',[from,'pending']);
  const word=n=>BigInt(n).toString(16).padStart(64,'0');
  const read=data=>pinned('eth_call',{from,to:q.executionBinding.sellToken,data});
  const pools=evmPreparationPools(q,chain);
  const dependencies=await router02Dependencies(p,q,pools);
  check();
  const pins=[[to,executor.code_sha256],[executor.factory,executor.factory_code_sha256],...Object.entries(dependencies)];
  const [nonce,next,balance,code,funds,allowance,factory]=await Promise.all([
    pinned('eth_getTransactionCount',from),pending(),pinned('eth_getBalance',from),pinned('eth_getCode',from),
    read('0x70a08231'+word(from)),read('0xdd62ed3e'+word(from)+word(to)),
    pinned('eth_call',{from,to,data:'0xc45a0155'}),
    ...pins.map(([address,digest])=>checkRouterCode(pinned,address,digest,codeHashes))
  ]);
  check();
  const limit=BigInt(p.inputLimit);
  verify(code==='0x' && rpcInteger(nonce)===BigInt(tx.nonce) && rpcInteger(next)===BigInt(tx.nonce) &&
    rpcInteger(balance,256)>=BigInt(p.maxNetworkFee) && tokenQuantity(funds)>=limit &&
    tokenQuantity(allowance)>=limit && tokenQuantity(factory)===BigInt(executor.factory));
  if(compare) await verifyRouterFunding(pinned,head,q,tx,codeHashes,nonce,balance,funds,allowance,check);

  const route=q.routes[0],{tokens}=route.path??route;
  const output=await pinned('eth_call',tx);
  check();
  verify(typeof output==='string' && output.length===2+64*(tokens.length+2) && /^0x[0-9a-f]+$/i.test(output));
  const raw=output.toLowerCase();
  verify(raw.startsWith('0x'+word(32)+word(tokens.length)+word(q.consumedIn)) && raw.endsWith(word(q.grossBuyAmount)));
  if(q.kind==='EXACT_OUT'){
    verify(route.amounts.length===tokens.length && raw==='0x'+[32,tokens.length,...route.amounts].map(word).join(''));
  }else if(tokens.length>2){
    // ExactIn binds the endpoints. Compare all intermediate amounts with
    // getAmountsOut(uint256,address[]) on the same pinned Router.
    const data='0xd06ca61f'+[q.consumedIn,64,tokens.length,...tokens].map(word).join('');
    const amounts=await pinned('eth_call',{from,to,data});
    check();
    verify(typeof amounts==='string' && amounts.length===raw.length && amounts.toLowerCase()===raw);
    for(let i=1;i<tokens.length-1;i++) verify(raw.slice(2+(i+2)*64,2+(i+3)*64)!==word(0));
  }
  const [[network,genesis,reference],canonical,last]=await Promise.all([references(),block(quantity(number)),pending()]);
  check();
  verify(network===id && genesis.number===origin.number && genesis.hash===origin.hash && same(reference,anchor) &&
    same(canonical,head) && canonical.gasLimit===head.gasLimit && rpcInteger(last)===BigInt(tx.nonce));
  return finishRouterPreflight(provider,before,check,compare,anchor,head,reference,canonical,
    {number:String(number),hash:head.hash,spent:q.consumedIn,received:q.grossBuyAmount});
}

function verifyTransactionSigner(template,v,r,s){
  const ctx=template.transactionContext;
  const parity=ctx.max_priority_fee_per_gas===undefined?v-2n*BigInt(ctx.chain_id)-35n:v;
  verifyEvmSigner(v3SigningWire(template),template.transaction.from,parity,r,s);
}

// Only extract the signature suffix. Re-encoding the entire reviewed call
// checks every field, the list length and canonical RLP before disclosure.
// Verify the signing account locally before passing bytes to the Router.
export function checkedV3Wire(template,wire){
  verify(typeof wire==='string' && wire.length<=262146 && /^0x(?:[0-9a-f]{2})+$/i.test(wire));
  wire=wire.toLowerCase();
  const ctx=template.transactionContext,typed=ctx.max_priority_fee_per_gas!==undefined;
  if(ctx.chain_id===10 || ctx.chain_id===8453){
    const cap=template.preSignatureFeeReserve;
    verify(cap?.sourceBalanceCoversUpperBound===true && (wire.length-2)/2<=cap.maximumSignedEnvelopeBytes);
  }
  const start=typed?4:2;
  function payloadOffset(data){
    const tag=parseInt(data.slice(start,start+2),16);
    verify(tag>=192 && tag<=250);
    return start+2+Math.max(0,tag-247)*2;
  }
  // Three zeroes are each a single RLP byte, regardless of the envelope.
  const empty=v3ReceiptWire(template,0,0,0);
  let cursor=payloadOffset(wire)+empty.length-payloadOffset(empty)-6;
  function scalar(){
    const tag=parseInt(wire.slice(cursor,cursor+2),16);
    cursor+=2;
    verify(tag<=160);
    if(tag<128) return BigInt(tag);
    if(tag===128) return 0n;
    const end=cursor+2*(tag-128);
    verify(end<=wire.length);
    const value=BigInt('0x'+wire.slice(cursor,end));
    cursor=end;
    return value;
  }
  const v=scalar(),r=scalar(),s=scalar();
  verify(cursor===wire.length && v3ReceiptWire(template,v,r,s)===wire);
  verifyTransactionSigner(template,v,r,s);
  return v3WireHash(wire);
}

// Called only on an explicit signing request. The reviewed snapshot never
// enters a send method, including when the provider cannot sign offline.
export async function signV3Template(provider,template,quote,chain,current){
  const snapshot=structuredClone([template,quote,chain]);
  const [build,q]=snapshot;
  const expires=wholeSecondExpiry(q);
  const active=()=>current()===true && template.buildHash===build.buildHash &&
    quote.quoteId===q.quoteId && quote.validity.expiresAtMs===q.validity.expiresAtMs;
  async function wallet(check,connect=false){
    check();
    const accounts=await request(provider,connect?'eth_requestAccounts':'eth_accounts');
    check();
    verify(Array.isArray(accounts) && typeof accounts[0]==='string' &&
      accounts[0].toLowerCase()===build.transaction.from);
    const id=await request(provider,'eth_chainId');
    check();
    verify(rpcInteger(id)===BigInt(build.transactionContext.chain_id));
  }
  async function review(node,before,check,deadline){
    await wallet(check,!before);
    const block=await v3Preflight(node,...snapshot,check,deadline,before);
    await wallet(check);
    return block;
  }
  async function sign(node,check){
    check();
    const tx=v3WalletCall(build);
    if(tx.type==='0x2') tx.accessList=[];
    else tx.type='0x0';
    const response=await request(node,'eth_signTransaction',[tx]);
    check();
    return signedResult(response,build);
  }
  const {signed,after}=await signWithReview(provider,review,sign,expires,active);
  return {...signed,...after};
}

function checkV3Transaction(template,tx,hash){
  const {transaction:t,transactionContext:c}=template;
  const typed=c.max_priority_fee_per_gas!==undefined;
  const type=typed?'0x2':'0x0',chain=BigInt(c.chain_id),price=BigInt(c.gas_price);
  const v=rpcInteger(tx.v,256);
  verify(tx.hash===hash && tx.from===t.from && tx.to===t.to &&
    tx.type===type && tx.input===t.data && (tx.data==null || tx.data===t.data) &&
    rpcInteger(tx.value,256)===0n && rpcInteger(tx.nonce)===BigInt(c.nonce) &&
    rpcInteger(tx.gas)===BigInt(c.gas_limit) && !tx.blobVersionedHashes &&
    tx.maxFeePerBlobGas==null && !tx.authorizationList);
  if(typed){
    const tip=BigInt(c.max_priority_fee_per_gas);
    verify(rpcInteger(tx.chainId)===chain && rpcInteger(tx.maxPriorityFeePerGas,256)===tip &&
      rpcInteger(tx.maxFeePerGas,256)===price && Array.isArray(tx.accessList) && !tx.accessList.length &&
      v<=1n && (tx.yParity==null || rpcInteger(tx.yParity)===v));
  }else{
    verify((tx.chainId==null || rpcInteger(tx.chainId)===chain) && tx.maxPriorityFeePerGas==null &&
      tx.maxFeePerGas==null && tx.accessList==null && (v===chain*2n+35n || v===chain*2n+36n));
  }
  verify([tx.r,tx.s].every(x=>typeof x==='string' && /^0x[0-9a-f]{1,64}$/.test(x) && BigInt(x)>0n));
  const wire=v3ReceiptWire(template,v,tx.r,tx.s);
  verify(v3WireHash(wire)===tx.hash);
  verifyTransactionSigner(template,v,BigInt(tx.r),BigInt(tx.s));
  return wire;
}

function v3ReceiptFee(template,tx,receipt,block){
  const wire=checkV3Transaction(template,tx,receipt.transactionHash);
  const c=template.transactionContext,price=BigInt(c.gas_price);
  const base=rpcInteger(block.baseFeePerGas,256),used=rpcInteger(receipt.gasUsed);
  verify(receipt.type===tx.type && price>=base && used>=21000n && used<=BigInt(c.gas_limit) &&
    used<=rpcInteger(block.gasLimit));
  let effective=price;
  if(c.max_priority_fee_per_gas!==undefined){
    const tip=BigInt(c.max_priority_fee_per_gas);
    if(base+tip<price) effective=base+tip;
  }
  verify(rpcInteger(tx.gasPrice,256)===effective && rpcInteger(receipt.effectiveGasPrice,256)===effective);
  return {execution:effective*used,wire};
}

const eventTopic=text=>keccak256('0x'+Array.from(text,c=>c.charCodeAt(0).toString(16)).join(''));
const swapTopic=eventTopic('Swap(address,address,int256,int256,uint160,uint128,int24)');
const transferTopic=eventTopic('Transfer(address,address,uint256)');
const approvalTopic=eventTopic('Approval(address,address,uint256)');
const upgradedTopic=eventTopic('Upgraded(address)');
const paddedAddress=address=>address.slice(2).padStart(64,'0');

// The pool emits after its callback, so even exact-output logs are in
// forward hop order. Intermediate outputs go to the next pool or the router.
export function v3SwapAmounts(template,recipient,logs,chain){
  const router=template.transaction.to,exactOut=template.quoteKind==='EXACT_OUT';
  const swaps=logs.filter(log=>log.topics[0]===swapTopic);
  const pools=chain && new Map(chain.pools.map(pool=>[pool.poolId,pool]));
  const expected=[];
  let at=0,spent=0n,received=0n;
  for(const leg of template.legs){
    const outputs=[],callbacks=[];
    let input,output;
    for(const [i,hop] of leg.hops.entries()){
      const log=swaps[at++],next=leg.hops[i+1];
      const to=next?(exactOut?next.pool_id:router):recipient;
      verify(log?.address===hop.pool_id && log.topics.length===3 && log.topics[1]==='0x'+paddedAddress(router) &&
        log.topics[2]==='0x'+paddedAddress(to) && /^0x[0-9a-f]{320}$/.test(log.data));
      const words=log.data.slice(2).match(/.{64}/g).map(x=>BigInt('0x'+x));
      const paid=BigInt.asIntN(256,words[hop.zero_for_one?0:1]);
      const got=-BigInt.asIntN(256,words[hop.zero_for_one?1:0]);
      const tick=BigInt.asIntN(256,words[4]);
      verify(paid>0n && got>0n && words[2]>=4295128739n &&
        words[2]<1461446703485210103287273052203988822378723970342n &&
        words[3]<(1n<<128n) && tick>=-887272n && tick<=887272n);
      if(i===0) input=paid;
      else verify(paid===output);
      if(pools){
        const {token0,token1}=pools.get(hop.pool_id);
        const [sell,buy]=hop.zero_for_one?[token0,token1]:[token1,token0];
        const payout=[buy,hop.pool_id,to,got];
        // ExactOut sends the final payout first through nested callbacks. The
        // intermediate tokens pass directly between pools, never the router.
        const payment=[sell,i?router:template.transaction.from,hop.pool_id,paid];
        if(exactOut){
          outputs.push(payout);
          if(!i) callbacks.push(payment);
          callbacks.push(log);
        }else expected.push(payout,payment,log);
      }
      output=got;
    }
    if(outputs.length) expected.push(...outputs.reverse(),...callbacks);
    verify(exactOut?input<=BigInt(leg.input_limit) && output===BigInt(leg.min_output):
      input===BigInt(leg.input_limit) && output>=BigInt(leg.min_output));
    spent+=input;
    received+=output;
  }
  verify(at===swaps.length);
  if(pools){
    const actual=logs.filter(log=>log.topics[0]===transferTopic || log.topics[0]===swapTopic);
    verify(actual.length===expected.length);
    expected.forEach((entry,i)=>{
      const log=actual[i];
      if(!Array.isArray(entry)) return verify(log===entry);
      const [token,from,to,value]=entry;
      verify(log.topics[0]===transferTopic && log.address===token && log.topics.length===3 && log.topics[1]==='0x'+paddedAddress(from) &&
        log.topics[2]==='0x'+paddedAddress(to) && tokenQuantity(log.data)===value);
    });
  }
  return {spent,received};
}

export async function verifyRouterProxy(chainKey,token,codeHash,root,pinned,check){
  verify(chainKey===ethereumUsdc.chain && token===ethereumUsdc.token && codeHash===ethereumUsdc.hash);
  const {proveImplementation}=await import('./evm-account-proof.js?v=direct-v2-proxy');
  check();
  await proveImplementation(ethereumUsdc,root,pinned,check);
  return true;
}

export function checkRouterUpgrades(chainKey,tokens,rows){
  // Block-end proofs cannot detect a temporary upgrade followed by rollback.
  if(chainKey===ethereumUsdc.chain && tokens.includes(ethereumUsdc.token))
    verify(!rows.some(row=>row.logs.some(log=>log.address===ethereumUsdc.token && log.topics[0]===upgradedTopic)));
  return true;
}

export function verifyRouterBalance(chainKey,token,codeHash,value,adapter){
  verify(routerBalanceSlot(chainKey,token,codeHash,adapter)!==undefined && validHash(codeHash) &&
    typeof value==='bigint' && value>=0n && value<(1n<<256n));
  // Bit 255 is the FiatTokenV2_2 blacklist flag. Never mask it out when
  // matching the raw storage word against a spendable balance.
  if(chainKey===ethereumUsdc.chain && token===ethereumUsdc.token)verify(value<(1n<<255n));
  return true;
}

export function routerBalanceKey(chainKey,token,codeHash,owner,adapter){
  const slot=routerBalanceSlot(chainKey,token,codeHash,adapter);
  verify(slot!==undefined && validHash(codeHash) && typeof owner==='string' && /^0x[0-9a-f]{40}$/.test(owner));
  return keccak256('0x'+paddedAddress(owner)+directWord(slot));
}

export function routerAllowanceKey(chainKey,token,codeHash,owner,spender,adapter){
  const layout=routerAllowanceLayout(chainKey,token,codeHash,adapter);
  verify(layout && [owner,spender].every(address=>typeof address==='string' && /^0x[0-9a-f]{40}$/.test(address)));
  const inner=keccak256('0x'+paddedAddress(owner)+directWord(layout.slot));
  return keccak256('0x'+paddedAddress(spender)+inner.slice(2));
}

// The audited transferFrom implementations never emit Approval. A permit
// or another debit from this owner can mask a change between block ends.
// Transfer lacks a spender, so an adjacent debit is ambiguous even when
// the observed allowance delta happens to equal the target swap's spend.
export function verifyRouterAllowance(chainKey,token,codeHash,owner,spender,rows,index,before,after,spent,adapter){
  const layout=routerAllowanceLayout(chainKey,token,codeHash,adapter);
  const max=(1n<<256n)-1n;
  verify(layout && ['DECREMENT','PRESERVE_MAX'].includes(layout.mode) &&
    [before,after,spent].every(value=>typeof value==='bigint' && value>=0n && value<=max) &&
    spent<=before && rows[index].status===(spent===0n?'0x0':'0x1'));
  const payer='0x'+paddedAddress(owner),router='0x'+paddedAddress(spender);
  for(const [i,row] of rows.entries()){
    for(const log of row.logs){
      if(log.address!==token || log.topics[1]!==payer) continue;
      if(log.topics[0]===approvalTopic) verify(log.topics.length===3 && log.topics[2]!==router);
      if(log.topics[0]===transferTopic) verify(i===index);
    }
  }
  verify(after===(layout.mode==='PRESERVE_MAX' && before===max?max:before-spent));
  return true;
}

export async function verifyRouterFunding(pinned,head,quote,tx,codeHashes,nonce,balance,funds,allowance,check,adapter){
  const state={nonce:rpcInteger(nonce),balance:rpcInteger(balance,256),sell:tokenQuantity(funds),
    allowance:tokenQuantity(allowance)};
  await verifyRouterAccounts(pinned,head.stateRoot,quote.chainKey,tx.from,tx.to,quote.executionBinding,
    state,codeHashes,check,true,adapter);
  check();
}

// Limit each block to three concurrent proof reads, including the payer.
// Preflight proves the sell-side funding and checks the destination layout;
// only settlement needs the recipient's actual buy-side balances.
async function verifyRouterAccounts(pinned,root,chainKey,from,to,binding,state,codeHashes,check,fundingOnly,adapter){
  const {verifyEvmAccountProof,verifyEvmContractProof,verifyEvmStorageProof}=await import('./evm-account-proof.js?v=direct-v2-proxy');
  const {sellToken,buyToken,recipient}=binding;
  verify(validHash(root) && !codeHashes.has(from) && sellToken!==buyToken);
  if(chainKey===ethereumUsdc.chain && codeHashes.has(ethereumUsdc.token)){
    await verifyRouterProxy(chainKey,ethereumUsdc.token,codeHashes.get(ethereumUsdc.token),root,pinned,check);
    if(fundingOnly && buyToken===ethereumUsdc.token){
      state.buy=tokenQuantity(await pinned('eth_call',{from,to:buyToken,data:'0x70a08231'+paddedAddress(recipient)}));
      check();
    }
  }
  const balances=new Map();
  for(const [token,owner,value] of [[sellToken,from,state.sell],[buyToken,recipient,state.buy]]){
    const key=routerBalanceKey(chainKey,token,codeHashes.get(token),owner,adapter);
    if(fundingOnly && token===buyToken && value===undefined) continue;
    verifyRouterBalance(chainKey,token,codeHashes.get(token),value,adapter);
    balances.set(token,new Map([[key,value]]));
  }
  const allowanceKey=routerAllowanceKey(chainKey,sellToken,codeHashes.get(sellToken),from,to,adapter);
  const sellSlots=balances.get(sellToken);
  verify(!sellSlots.has(allowanceKey));
  sellSlots.set(allowanceKey,state.allowance);
  const addresses=[from,...codeHashes.keys()];
  for(let i=0;i<addresses.length;i+=3){
    check();
    await Promise.all(addresses.slice(i,i+3).map(async address=>{
      const slots=balances.get(address);
      const proof=await pinned('eth_getProof',address,slots?[...slots.keys()]:[]);
      check();
      if(address===from) verify(verifyEvmAccountProof(root,address,proof,state));
      else if(slots) verify(verifyEvmStorageProof(root,address,proof,codeHashes.get(address),slots));
      else verify(verifyEvmContractProof(root,address,proof,codeHashes.get(address)));
    }));
  }
}

async function v3BlockBalances(provider,template,binding,block,proofChain,check){
  const {executor,transaction:{from,to}}=template;
  const pinned=pinnedReader(provider,block.hash);
  const funds=(token,owner)=>pinned('eth_call',{from,to:token,data:'0x70a08231'+paddedAddress(owner)});
  const pins=[[to,executor.code_sha256],[executor.factory,executor.factory_code_sha256],
    ...Object.entries(template.codeDependencies)];
  const codeHashes=new Map();
  function checkCode([address,digest]){
    const prove=proofChain || (template.directV2 && (address===binding.sellToken || address===binding.buyToken));
    return checkRouterCode(pinned,address,digest,prove?codeHashes:null);
  }
  const [nonce,balance,sell,buy,caller,approval]=await Promise.all([
    pinned('eth_getTransactionCount',from),pinned('eth_getBalance',from),
    funds(binding.sellToken,from),funds(binding.buyToken,binding.recipient),pinned('eth_getCode',from),
    proofChain?pinned('eth_call',{from,to:binding.sellToken,data:'0xdd62ed3e'+directWord(from)+directWord(to)}):null,
    ...pins.map(checkCode)
  ]);
  verify(caller==='0x');
  const state={nonce:rpcInteger(nonce),balance:rpcInteger(balance,256),sell:tokenQuantity(sell),buy:tokenQuantity(buy)};
  if(proofChain){
    state.sellCodeHash=codeHashes.get(binding.sellToken);
    state.allowance=tokenQuantity(approval);
    await verifyRouterAccounts(pinned,block.stateRoot,proofChain,from,to,binding,state,codeHashes,check,false,
      template.executionAdapterVersion);
  }
  if(!template.directV2) return state;
  const {poolId,opFees}=template.directV2,{sellToken,buyToken}=binding;
  state.sellCodeHash=codeHashes.get(sellToken);
  state.buyCodeHash=codeHashes.get(buyToken);
  const call=(target,data)=>pinned('eth_call',{from,to:target,data}).then(tokenQuantity);
  const [allowance,heldIn,heldOut,poolIn,poolOut,factory]=await Promise.all([
    call(sellToken,'0xdd62ed3e'+directWord(from)+directWord(to)),
    funds(sellToken,to).then(tokenQuantity),funds(buyToken,to).then(tokenQuantity),
    funds(sellToken,poolId).then(tokenQuantity),funds(buyToken,poolId).then(tokenQuantity),
    call(poolId,directSelector('factory()'))
  ]);
  verify(factory===BigInt(executor.factory));
  Object.assign(state,{allowance,heldIn,heldOut,poolIn,poolOut});
  if(opFees){
    const [address,feeBps]=await Promise.all([
      call(poolId,directSelector('poolFees()')),
      call(executor.factory,directSelector('getFee(address,bool)')+directWord(poolId)+directWord(0))
    ]);
    verify(address>0n && address<2n**160n);
    const feeRecipient='0x'+address.toString(16).padStart(40,'0');
    const feeBalance=tokenQuantity(await funds(sellToken,feeRecipient));
    Object.assign(state,{feeRecipient,feeBalance,feeBps});
  }
  return state;
}

export async function readV3BlockReceipts(provider,block,check){
  try{
    return structuredClone(await provider.request({method:'eth_getBlockReceipts',params:[block.hash]}));
  }catch(error){
    // A missing bulk method or unsupported hash parameter can use individual
    // receipts. Never retry a malformed or incomplete response via this path.
    verify([-32601,-32602,-32004,4200].includes(error?.code));
  }
  const rows=[];
  for(let i=0;i<block.transactions.length;i+=6){
    check();
    rows.push(...await Promise.all(block.transactions.slice(i,i+6).map(hash=>
      request(provider,'eth_getTransactionReceipt',[hash]))));
  }
  return rows;
}

// Both Router02 and V3 use the same block-wide EVM receipt ordering rules.
export function checkEvmBlockReceipts(block,rows,receipt,index){
  verify(Array.isArray(rows) && rows.length===block.transactions.length);
  let gas=0n,logIndex=0;
  for(const [i,row] of rows.entries()){
    const belongs=item=>item.blockHash===block.hash && item.blockNumber===block.number &&
      item.transactionHash===block.transactions[i] && item.transactionIndex===quantity(i);
    verify(belongs(row) && ['0x0','0x1'].includes(row.status) &&
      Array.isArray(row.logs) && (row.status==='0x1' || !row.logs.length));
    gas+=rpcInteger(row.gasUsed);
    verify(gas===rpcInteger(row.cumulativeGasUsed));
    for(const log of row.logs){
      verify(belongs(log) && log.logIndex===quantity(logIndex++) &&
        (log.removed===false || !Object.hasOwn(log,'removed')) &&
        typeof log.address==='string' && /^0x[0-9a-f]{40}$/.test(log.address) &&
        typeof log.data==='string' && /^0x(?:[0-9a-f]{2})*$/.test(log.data) &&
        Array.isArray(log.topics) && log.topics.length<=4 &&
        log.topics.every(t=>typeof t==='string' && /^0x[0-9a-f]{64}$/.test(t)));
    }
  }
  verify(gas===rpcInteger(block.gasUsed) && gas<=rpcInteger(block.gasLimit));
  const target=rows[index];
  verify(['transactionHash','transactionIndex','blockHash','blockNumber','from','to','contractAddress',
    'type','status','gasUsed','cumulativeGasUsed','effectiveGasPrice'].every(k=>receipt[k]===target[k]) &&
    Array.isArray(receipt.logs) && receipt.logs.length===target.logs.length);
  for(const [i,log] of receipt.logs.entries()){
    const other=target.logs[i];
    verify(['address','data','transactionHash','transactionIndex','blockHash','blockNumber','logIndex'].every(k=>
      log[k]===other[k]) && (log.removed===false || !Object.hasOwn(log,'removed')) &&
      Array.isArray(log.topics) && log.topics.length===other.topics.length &&
      log.topics.every((topic,n)=>topic===other.topics[n]));
  }
}

// Only the target's logs describe its swap. Other transfers in this block
// affect the two historical balance reads, not the reported trade amounts.
export function checkEvmBlockBalances(rows,binding,before,after,nonce,fee,amounts){
  verify(before.nonce===nonce && after.nonce===before.nonce+1n && before.balance-after.balance===fee);
  const {sellToken,buyToken,caller,recipient}=binding;
  if(rows.length===1){
    verify(before.sell-after.sell===amounts.spent && after.buy-before.buy===amounts.received);
    return;
  }
  const balance={sell:before.sell,buy:before.buy};
  for(const row of rows){
    for(const log of row.logs){
      if(log.topics[0]!==transferTopic || (log.address!==sellToken && log.address!==buyToken)) continue;
      verify(log.topics.length===3 && log.topics.slice(1).every(t=>/^0x0{24}[0-9a-f]{40}$/.test(t)));
      const amount=tokenQuantity(log.data);
      const selling=log.address===sellToken;
      const account='0x'+paddedAddress(selling?caller:recipient),key=selling?'sell':'buy';
      if(log.topics[1]===account) balance[key]-=amount;
      verify(balance[key]>=0n);
      if(log.topics[2]===account) balance[key]+=amount;
      verify(balance[key]<(1n<<256n));
    }
  }
  verify(balance.sell===after.sell && balance.buy===after.buy);
}

const validHash=x=>typeof x==='string' && /^0x[0-9a-f]{64}$/.test(x) && BigInt(x)!==0n;

function checkSameV3Header(first,header){
  verify(['number','hash','parentHash','timestamp','stateRoot','baseFeePerGas','gasUsed','gasLimit','miner',
    'transactionsRoot','receiptsRoot','withdrawalsRoot','blobGasUsed','excessBlobGas','parentBeaconBlockRoot']
    .every(k=>header[k]===first[k]));
  if(first.transactions!==undefined || header.transactions!==undefined)
    verify(Array.isArray(first.transactions) && Array.isArray(header.transactions) &&
      first.transactions.length===header.transactions.length &&
      first.transactions.every((tx,i)=>tx===header.transactions[i]));
}

// No receipt is a point-in-time observation. Bound both head movement and
// peer skew so every intervening canonical header can be checked.
const maxPendingAdvance=16n;
// A nonce increase alone cannot identify a replacement. Search at most the
// last 16 candidate blocks and their parents, without crossing the quote.
const maxReplacementBlocks=16n;
async function inspectMissingEvmReceipt(provider,template,hash,check,observe,anchor,origin,anchors,block,proofChain,{review,point}){
  const {transaction:t,transactionContext:c}=template;
  const [roots,accounts,transactions]=proofChain?await Promise.all([
    import('./evm-block-roots.js'),import('./evm-account-proof.js'),import('./evm-block-transactions.js')
  ]):[];
  check();
  const latest=()=>request(provider,'eth_getBlockByNumber',['latest',false]);
  const head=await latest();
  check();
  const height=rpcInteger(anchor.number),start=rpcInteger(head.number);
  function validate(header,number){
    verify(number>=height && rpcInteger(header.number)===number && validHash(header.hash) && validHash(header.parentHash) &&
      header.hash!==header.parentHash && header.hash!==origin.hash && (number===height)===(header.hash===anchor.hash) &&
      (number===height+1n)===(header.parentHash===anchor.hash) && rpcInteger(header.timestamp)>=rpcInteger(anchor.timestamp) &&
      Array.isArray(header.transactions) && header.transactions.length<=4096 &&
      header.transactions.every(validHash) && !header.transactions.includes(hash));
    if(proofChain)verify(roots.evmHeaderHash(proofChain,header)===header.hash &&
      new Set(header.transactions).size===header.transactions.length);
    if(number===height){
      checkSameV3Header(anchor,header);
      if(proofChain)verify(transactions.sameExecutionHeader(anchor,header));
    }
  }
  validate(head,start);
  if(observe) observe(head);
  const expected=BigInt(c.nonce);
  async function readNonce(header){
    const pinned=pinnedReader(provider,header.hash);
    const [value,proof]=await Promise.all([pinned('eth_getTransactionCount',t.from),
      proofChain?pinned('eth_getProof',t.from,[]):null]);
    check();
    const nonce=rpcInteger(value);
    verify(nonce>=expected);
    if(proofChain){
      verify(header.hash!==anchor.hash || nonce===expected);
      verify(accounts.verifyEvmAccountProof(header.stateRoot,t.from,proof,
        {nonce,balance:rpcInteger(proof.balance,256)}));
    }
    return nonce;
  }
  const sample=async header=>{
    const [tx,nonce]=await Promise.all([request(provider,'eth_getTransactionByHash',[hash]),readNonce(header)]);
    check();
    if(tx!==null){
      verify(nonce===expected && tx.blockHash===null && tx.blockNumber===null && tx.transactionIndex===null &&
        rpcInteger(tx.gasPrice,256)===BigInt(c.gas_price));
      checkV3Transaction(template,tx,hash);
    }
    return {nonce,observation:tx!==null?'SEEN_PENDING':nonce>expected?'NONCE_CONSUMED':'UNKNOWN'};
  };
  const first=await sample(head);
  async function replacement(){
    // A saved point is only a lookup hint. Authenticate the indicated
    // block and both account states, without scanning back from the tip.
    let child=head,nonce=first.nonce,top=start;
    if(point){
      top=BigInt(point.blockNumber);
      verify(top<=start);
      child=await block(top);
      check();
      validate(child,top);
      verify(child.hash===point.blockHash && rpcInteger(child.timestamp)<=rpcInteger(head.timestamp));
      nonce=await readNonce(child);
      verify(nonce>expected && nonce<=first.nonce);
    }
    const limit=point?1n:maxReplacementBlocks;
    for(let n=top;n>height && top-n<limit;n--){
      check();
      const parent=await block(n-1n);
      check();
      validate(parent,n-1n);
      verify(child.parentHash===parent.hash && rpcInteger(child.timestamp)>=rpcInteger(parent.timestamp));
      const prior=await readNonce(parent);
      verify(prior<=nonce);
      if(prior===expected){
        const {findReplacementCall}=await import('./direct-v2-replacement.js');
        check();
        const payer={chainId:proofChain,from:t.from,nonce:quantity(expected)};
        return findReplacementCall(provider,child,payer,hash,check,t);
      }
      child=parent;
      nonce=prior;
    }
    return null;
  }
  const other=proofChain && first.nonce>expected?await replacement():null;
  check();
  if(point)verify(other?.repriced);
  const repriced=other?.repriced?await review(other.reference):null;
  let previous=head;
  async function follow(last,low){
    check();
    const end=rpcInteger(last.number);
    verify(end>=rpcInteger(previous.number) && end-low<=maxPendingAdvance);
    validate(last,end);
    if(observe) observe(last);
    const second=await sample(last);
    verify(first.observation===second.observation && first.nonce===second.nonce);
    // Re-read even the starting header by number after sampling the new
    // pinned state. In witness mode both nodes cover the shared prefix.
    const seen=new Set();
    let parent;
    for(let from=low;from<=end;from+=4n){
      check();
      const batch=[];
      for(let n=from;n<=end && n<from+4n;n++) batch.push(block(n));
      const headers=await Promise.all(batch);
      check();
      for(const [i,header] of headers.entries()){
        const n=from+BigInt(i);
        validate(header,n);
        if(n===low) seen.add(header.parentHash);
        verify(!seen.has(header.hash));
        seen.add(header.hash);
        if(parent) verify(header.parentHash===parent.hash && rpcInteger(header.timestamp)>=rpcInteger(parent.timestamp));
        if(n===start) checkSameV3Header(head,header);
        if(n===rpcInteger(previous.number)) checkSameV3Header(previous,header);
        parent=header;
      }
    }
    checkSameV3Header(last,parent);
    if(repriced){
      const {transactionHash,blockNumber}=other.reference;
      const fields=repriced.receiptFields;
      const [canonical,receipt,tx]=await Promise.all([block(BigInt(blockNumber)),
        request(provider,'eth_getTransactionReceipt',[transactionHash]),
        request(provider,'eth_getTransactionByHash',[transactionHash])]);
      check();
      verify(transactions.sameExecutionHeader(repriced.mined,canonical) &&
        encodeTransactionTemplate(canonical.transactions)===encodeTransactionTemplate(repriced.mined.transactions) &&
        receiptIdentity(receipt,fields)===receiptIdentity(repriced.receipt,fields) &&
        encodeTransactionTemplate(tx)===encodeTransactionTemplate(repriced.tx));
    }
    previous=last;
  }
  await follow(await latest(),start);
  const [[network,genesis,reference],receipt]=await Promise.all([anchors(),request(provider,'eth_getTransactionReceipt',[hash])]);
  check();
  verify(receipt===null && rpcInteger(network)===BigInt(c.chain_id));
  checkSameV3Header(origin,genesis);
  checkSameV3Header(anchor,reference);
  if(proofChain)verify(transactions.sameExecutionHeader(anchor,reference));
  const result={status:'PENDING',hash,observation:first.observation};
  if(other)result.replacement=other.reference;
  if(repriced)result.replacementReceipt=repriced.result;
  return {result,receipt,start,follow,nonce:first.nonce,repriced};
}

// The header at height H also commits to the hash at H-1. Pin both so a
// transaction at quote height + 2 can only follow a child of the quote.
function headerPins(){
  const byHeight=new Map(),byHash=new Map();
  function pin(number,digest){
    verify(validHash(digest) && (!byHeight.has(number) || byHeight.get(number)===digest) &&
      (!byHash.has(digest) || byHash.get(digest)===number));
    byHeight.set(number,digest);
    byHash.set(digest,number);
  }
  function pinHeader(header){
    const number=rpcInteger(header.number);
    pin(number,header.hash);
    if(number>0n) pin(number-1n,header.parentHash);
    return number;
  }
  return {byHeight,byHash,pin,pinHeader};
}

// The local Shanghai fixtures use Ethereum's execution header and trie formats.
// DirectV2 additionally checks state proofs in its own inclusion audit.
function ethereumRouter(template,quote){
  return !template.directV2 && routerBalanceProofRequired(quote.chainKey);
}

// Both swap routers need the same canonical chain checks. Keep the execution
// audit between the first read and the final canonicality check.
async function inspectEvmReceipt(provider,template,quote,hash,check,observe,proof,audit,replacement){
  const {transaction:t,transactionContext:c}=template;
  verify(validHash(hash));
  check();
  const snapshot=quote.snapshotRef.block;
  const height=BigInt(snapshot.number_or_slot);
  const block=async n=>{
    const header=await request(provider,'eth_getBlockByNumber',[quantity(n),false]);
    if(observe) verify(observe(header)===BigInt(n));
    return header;
  };
  const anchors=()=>Promise.all([request(provider,'eth_chainId'),block(0),block(height)]);
  const [id,origin,anchor]=await anchors();
  verify(height>0n && rpcInteger(id)===BigInt(c.chain_id) && snapshot.chain_key===quote.chainKey &&
    rpcInteger(origin.number)===0n && validHash(origin.hash) && rpcInteger(anchor.number)===height &&
    validHash(anchor.hash) && anchor.hash===snapshot.hash && anchor.hash!==origin.hash &&
    anchor.parentHash===snapshot.parent_hash && rpcInteger(anchor.timestamp)*1000n===BigInt(snapshot.timestamp_ms) &&
    (!proof || (origin.hash===proof.genesis_hash &&
      (template.directV2?validHash(anchor.stateRoot):anchor.stateRoot===proof.state_root) &&
      rpcInteger(anchor.baseFeePerGas,256)===BigInt(proof.base_fee_per_gas))));
  check();
  const receipt=await request(provider,'eth_getTransactionReceipt',[hash]);
  check();
  const ethereum=ethereumRouter(template,quote);
  if(receipt===null){
    // A replacement must already be mined in the authenticated nonce
    // crossing block. Never recursively look for another replacement.
    verify(replacement!==null);
    // Standard V3 carries the chain ID in its verified signing context.
    const proofChain=template.directV2 || ethereum?quantity(c.chain_id):null;
    return inspectMissingEvmReceipt(provider,template,hash,check,observe,anchor,origin,anchors,block,proofChain,replacement);
  }
  verify(!replacement?.point);
  const number=rpcInteger(receipt.blockNumber);
  verify(number>height && validHash(receipt.blockHash) && receipt.transactionHash===hash &&
    receipt.contractAddress===null && ['0x0','0x1'].includes(receipt.status));
  check();
  const [tx,mined,parent]=await Promise.all([request(provider,'eth_getTransactionByHash',[hash]),block(number),block(number-1n)]);
  const index=Number(rpcInteger(receipt.transactionIndex));
  verify(Array.isArray(mined.transactions) && mined.transactions.length<=4096 &&
    mined.transactions.every(validHash) && new Set(mined.transactions).size===mined.transactions.length &&
    mined.transactions[index]===hash &&
    mined.hash===receipt.blockHash && mined.hash!==anchor.hash && validHash(parent.hash) &&
    mined.parentHash===parent.hash && mined.hash!==parent.hash && rpcInteger(mined.number)===number &&
    rpcInteger(parent.number)===number-1n && (number===height+1n)===(parent.hash===anchor.hash) &&
    rpcInteger(mined.timestamp)>=rpcInteger(parent.timestamp) && rpcInteger(parent.timestamp)>=rpcInteger(anchor.timestamp));
  if((template.directV2 || ethereum) && !observe){
    const {pinHeader}=headerPins();
    for(const header of [origin,anchor,parent,mined]) pinHeader(header);
  }
  const belongs=row=>row.blockHash===mined.hash && row.blockNumber===mined.number && row.transactionIndex===quantity(index);
  verify(belongs(tx) && belongs(receipt) && receipt.from===t.from && receipt.to===t.to);
  if(receipt.status==='0x1') verify(quote.validity.maxBlock==null || number<=BigInt(quote.validity.maxBlock));
  check();
  const multiple=mined.transactions.length>1;
  const rows=multiple?await readV3BlockReceipts(provider,mined,check):[receipt];
  check();
  const [before,after]=await Promise.all([parent,mined].map(b=>
    v3BlockBalances(provider,template,quote.executionBinding,b,ethereum?quote.chainKey:null,check)));
  check();
  // Keep the verified wire local to this provider and out of the result.
  let signedHex;
  const settlement=await audit({tx,receipt,parent,mined,rows,index,before,after},wire=>{signedHex=wire;});
  check();
  if(ethereum){
    const chainId=quantity(c.chain_id);
    const [{evmHeaderHash},{checkInclusion}]=await Promise.all([
      import('./evm-block-roots.js'),import('./evm-block-transactions.js')
    ]);
    check();
    verify(evmHeaderHash(chainId,parent)===parent.hash && receipt.logsBloom===rows[index].logsBloom);
    const fullBlock=await request(provider,'eth_getBlockByHash',[mined.hash,true]);
    await checkInclusion({chainId,block:mined,fullBlock,rows,index,signedHex},check);
    check();
    checkRouterUpgrades(quote.chainKey,Object.keys(template.codeDependencies),rows);
    verify(before.sellCodeHash===after.sellCodeHash);
    verifyRouterAllowance(quote.chainKey,quote.executionBinding.sellToken,before.sellCodeHash,t.from,t.to,
      rows,index,before.allowance,after.allowance,BigInt(settlement.spent),template.executionAdapterVersion);
    settlement.allowanceBefore=String(before.allowance);
    settlement.allowanceAfter=String(after.allowance);
  }
  const [[network,genesis,reference],previous,canonical]=await Promise.all([anchors(),block(number-1n),block(number)]);
  if(template.directV2 || ethereum){
    const {sameExecutionHeader}=await import('./evm-block-transactions.js');
    verify(sameExecutionHeader(mined,canonical) && sameExecutionHeader(parent,previous) && sameExecutionHeader(anchor,reference));
    if(number===height+1n) verify(sameExecutionHeader(anchor,parent));
  }
  verify(network===id && genesis.hash===origin.hash && genesis.number===origin.number &&
    [[reference,anchor],[previous,parent],[canonical,mined]].every(([a,b])=>
      ['hash','number','timestamp','parentHash','stateRoot','baseFeePerGas','gasUsed','gasLimit','miner'].every(k=>a[k]===b[k])) &&
    Array.isArray(canonical.transactions) && canonical.transactions.length===mined.transactions.length &&
    mined.transactions.every((id,i)=>canonical.transactions[i]===id));
  const result={...settlement,hash,blockHash:mined.hash,blockNumber:String(number),
    transactionIndex:String(index),transactionCount:mined.transactions.length};
  return {result,receipt,mined,rows,before,after,tx};
}

// Only an authenticated nonce crossing can enter the fee-only audit. Bind
// its full accounting to that exact inclusion, separate from the original.
function inspectSwapReceipt(provider,template,quote,hash,check,observe,proof,audit,point=null,receiptFields=['logsBloom']){
  if(point!==null){
    verify(observe && (template.directV2 || ethereumRouter(template,quote)) &&
      typeof point.blockNumber==='string' && /^[1-9][0-9]{0,19}$/.test(point.blockNumber) &&
      BigInt(point.blockNumber)>BigInt(quote.snapshotRef.block.number_or_slot) &&
      BigInt(point.blockNumber)<(1n<<64n) && validHash(point.blockHash));
  }
  const review=async reference=>{
    const id=reference.transactionHash;
    const matched=await inspectEvmReceipt(provider,template,quote,id,check,observe,proof,audit(id,true),null);
    verify(matched.result.blockHash===reference.blockHash && matched.result.blockNumber===reference.blockNumber);
    return {...matched,receiptFields};
  };
  return inspectEvmReceipt(provider,template,quote,hash,check,observe,proof,audit(hash,false),{review,point});
}

// Reconstruct only the price fields of the observed signature. The original
// verified build remains the authority for the chain, nonce and entire call.
function repricedV3Terms(template,tx){
  const c=template.transactionContext;
  const typed=c.max_priority_fee_per_gas!==undefined;
  const cap=rpcInteger(typed?tx.maxFeePerGas:tx.gasPrice,256);
  const context={...c,gas_price:String(cap)};
  const terms={originalGasBudgetWei:String(BigInt(c.gas_price)*BigInt(c.gas_limit)),
    inputLimit:String(template.approvalForMaximumInput.requiredInput)};
  if(typed){
    const tip=rpcInteger(tx.maxPriorityFeePerGas,256);
    verify(tip<=cap && (cap!==BigInt(c.gas_price) || tip!==BigInt(c.max_priority_fee_per_gas)));
    context.max_priority_fee_per_gas=String(tip);
    terms.maxFeePerGas=String(cap);
    terms.maxPriorityFeePerGas=String(tip);
  }else{
    verify(cap!==BigInt(c.gas_price));
    terms.gasPrice=String(cap);
  }
  return {signing:{transaction:template.transaction,transactionContext:context},terms};
}

async function inspectV3Receipt(provider,template,quote,chain,hash,check,observe,point){
  verify(validHash(hash) && await v3BuildMatches(template,quote,template.transaction.from,chain));
  const op=isOpV3Chain(quote.chainKey)?await import('./v3-op-fees.js'):null;
  const proof=template.sourceAnchor??template.costs?.arbitrumFeeEstimate?.anchor;
  const audit=(_id,repriced)=>async ({tx,receipt,mined,rows,index,before,after},observeWire)=>{
    const {signing,terms}=repriced?repricedV3Terms(template,tx):{signing:template};
    const {execution,wire}=v3ReceiptFee(signing,tx,receipt,mined);
    observeWire(wire);
    const success=receipt.status==='0x1',binding=quote.executionBinding;
    checkEvmBlockReceipts(mined,rows,receipt,index);
    const charges=op?await op.v3OpReceiptFees(template,mined,receipt,rows[index],execution,wire):{feeWei:String(execution)};
    if(ethereumRouter(template,quote) || ['evm:137','evm:43114'].includes(quote.chainKey)){
      verify(typeof mined.miner==='string' && /^0x[0-9a-f]{40}$/.test(mined.miner));
      if(mined.miner===binding.caller){
        // A beneficiary receives the priority component even on a revert.
        // Other transactions can also pay it, so the block delta alone is
        // attributable only when this transaction is the entire block.
        verify(rows.length===1);
        charges.payerNetDebitWei=String(rpcInteger(mined.baseFeePerGas,256)*rpcInteger(receipt.gasUsed));
      }
    }
    if(success) verify(rpcInteger(mined.timestamp)<=BigInt(Math.floor(template.expiresAtMs/1000)));
    const amounts=success?v3SwapAmounts(template,binding.recipient,receipt.logs,rows.length>1?chain:null):{spent:0n,received:0n};
    const debit=BigInt(charges.payerNetDebitWei??charges.feeWei);
    checkEvmBlockBalances(rows,binding,before,after,BigInt(template.transactionContext.nonce),debit,amounts);
    const {spent,received}=amounts;
    return {status:success?'SUCCESS':'REVERTED',spent:String(spent),received:String(received),...charges,...terms,
      unusedInput:String(BigInt(template.approvalForMaximumInput.requiredInput)-spent)};
  };
  // The V3 build keeps gas and nonce in the signing context, unlike the
  // RPC-shaped Router02 and DirectV2 calls used by the replacement matcher.
  const transaction={type:'0x0',...v3WalletCall(template)};
  return inspectSwapReceipt(provider,{...template,transaction},quote,hash,check,observe,proof,audit,point);
}

async function timedV3Review(current,inspect){
  let closed=false,timer;
  const check=()=>verify(!closed && current()===true);
  check();
  try{
    const result=await Promise.race([
      inspect(check),
      new Promise((_,reject)=>{timer=setTimeout(()=>reject(new Error('回执核账超时。')),15000);})
    ]);
    check();
    return result;
  }finally{
    closed=true;
    clearTimeout(timer);
  }
}

// Historical inspection accepts expired quotes. The execution timestamp,
// not the time of this read, governs whether a successful swap was timely.
export async function reviewV3Receipt(provider,template,quote,chain,hash,current){
  const {result}=await timedV3Review(current,check=>
    inspectV3Receipt(provider,...structuredClone([template,quote,chain]),hash,check));
  return result;
}

// Keep only the metadata needed to recheck this path after discovery has
// advanced. Never include the provider, connection settings or signed bytes.
function archiveChain({chainKey,viewId,snapshotRef,evmPoolStateHash,protocolViews,pools},quote,direct=false){
  const ids=new Set(quote.executionBinding.touchedPoolIds);
  const views=protocolViews.filter(v=>Object.hasOwn(quote.protocolViewIds,v.protocol+'@'+v.adapterVersion))
    .map(({protocol,adapterVersion,ready,viewId})=>({protocol,adapterVersion,ready,viewId}));
  const selected=pools.filter(p=>ids.has(p.poolId)).map(p=>{
    const {poolId,protocol,adapterVersion,protocolViewId,available,token0,token1}=p;
    if(direct){
      const {directV2Preparation,directV2PreparationEndpoint,directV2Router}=p.execution;
      return {poolId,protocol,adapterVersion,protocolViewId,available,token0,token1,
        execution:{directV2Preparation,directV2PreparationEndpoint,directV2Router}};
    }
    const {executor,feeNumerator,tokenCodeSha256:codes}=p.execution.evmRouter;
    const evmRouter={executor,feeNumerator,tokenCodeSha256:{[token0]:codes[token0],[token1]:codes[token1]}};
    if(protocol==='pancake-v3'){
      const {pancakePoolHash,pancakeGetterHash,pancakePoolCodeSha256}=p.execution.evmRouter;
      Object.assign(evmRouter,{pancakePoolHash,pancakeGetterHash,pancakePoolCodeSha256});
    }
    return {poolId,protocol,adapterVersion,protocolViewId,available,token0,token1,
      execution:{evmPreparation:p.execution.evmPreparation,evmRouter}};
  });
  verify(selected.length===ids.size && views.length===Object.keys(quote.protocolViewIds).length);
  const useStateHash=!direct && selected[0]?.protocol!=='pancake-v3';
  return {chainKey,viewId,snapshotRef,...(useStateHash?{evmPoolStateHash}:{}),protocolViews:views,pools:selected};
}

async function directV2Archive(p,q,fields,chain,fees,hash,matches){
  const {caller,recipient,sellToken,buyToken,kind,chainKey,slippageBps}=fields;
  const amounts=kind==='EXACT_IN'?{sellAmount:fields.sellAmount}:{buyAmount:fields.buyAmount,maxSellAmount:fields.maxSellAmount};
  const constraints=fields.constraints?.maxHops==null?{}:{constraints:{maxHops:fields.constraints.maxHops}};
  const archive=structuredClone({version:1,preparation:p,quote:q,chain:archiveChain(chain,q,true),transactionHash:hash,
    fields:{caller,recipient,sellToken,buyToken,kind,chainKey,slippageBps,...amounts,...constraints}});
  const [factory,implementation]=directDeployments[q.chainKey];
  const meta=archive.chain.pools[0].execution.directV2Router;
  verify(validHash(hash) && p.ready===true && archive.chain.pools.length===1 && validHash(meta.genesisHash) &&
    meta.factory===factory && meta.implementation===implementation &&
    (implementation?/^[0-9a-f]{64}$/.test(meta.implementationCodeSha256):meta.implementationCodeSha256===null) &&
    await matches(archive.preparation,archive.quote,archive.fields,archive.chain,structuredClone(fees)));
  return archive;
}

export async function directV2ReviewPackage(p,q,fields,chain,fees,hash){
  return directV2Archive(p,q,fields,chain,fees,hash,directV2PreparationMatches);
}

function reviewDirectV2Providers(providers,archive,hash,current,previous,trusted=null,replacementPoint=null){
  return timedV3Review(current,async check=>{
    const [saved,prior,checkpoint,point]=structuredClone([archive,previous,trusted,replacementPoint]);
    verify(checkpoint===null || point===null);
    const {preparation:p,quote:q,chain,fields}=saved;
    const expected=await directV2Archive(p,q,fields,chain,p.feeContext,hash,directV2ArchivedPreparationMatches);
    verify(encodeTransactionTemplate(expected)===encodeTransactionTemplate(saved));
    check();
    const meta=chain.pools[0].execution.directV2Router;
    const codeDependencies={...meta.tokenCodeSha256,[p.poolId]:meta.poolCodeSha256};
    if(meta.implementation) Object.assign(codeDependencies,{
      [meta.implementation]:meta.implementationCodeSha256,[directOracle]:meta.opOracleCodeSha256
    });
    const template={directV2:p,transaction:p.transaction,codeDependencies,
      executor:{...meta.executor,factory:meta.factory,factory_code_sha256:meta.factoryCodeSha256},
      transactionContext:{...p.feeContext,gas_price:p.feeContext.max_fee_per_gas}};
    const proof={genesis_hash:meta.genesisHash,base_fee_per_gas:p.fundingObservation.base_fee_per_gas};
    const {reviewDirectV2Block,reviewRepricedDirectV2Block,directReceiptFields,checkTokenStorage}=
      await import('./direct-v2-receipt.js?v=direct-v2-allowance');
    const audit=provider=>(id,repriced)=>async observation=>{
      const {parent,mined,index,receipt,before,after}=observation;
      const account=async(block,state)=>{
        const pinned=pinnedReader(provider,block.hash);
        const getProof=(address,keys)=>pinned('eth_getProof',address,keys);
        const [payer]=await Promise.all([
          getProof(p.caller,[]),checkTokenStorage(p,q.executionBinding,meta,block.stateRoot,state,getProof,check)
        ]);
        return payer;
      };
      const [fullBlock,parentProof,minedProof]=await Promise.all([
        request(provider,'eth_getBlockByHash',[mined.hash,true]),account(parent,before),account(mined,after)
      ]);
      check();
      let deposit;
      if(p.opFees){
        // The L1 information transaction precedes all user transactions.
        // Pin the lookup to this inclusion hash, even for a reverted swap.
        verify(index>0);
        deposit=await request(provider,'eth_getTransactionByBlockHashAndIndex',[mined.hash,'0x0']);
        check();
      }
      if(p.opFees && !Object.hasOwn(receipt,'operatorFeeScalar') && !Object.hasOwn(receipt,'operatorFeeConstant')){
        // v3BlockBalances already checked the oracle runtime against the
        // archived pin. Only send the actual gas count, never signed bytes.
        const pinned=pinnedReader(provider,mined.hash);
        const data=directSelector('getOperatorFee(uint256)')+directWord(rpcInteger(receipt.gasUsed));
        after.operatorOracleFee=tokenQuantity(await pinned('eth_call',{from:p.caller,to:directOracle,data}));
        check();
      }
      const review=repriced?reviewRepricedDirectV2Block:reviewDirectV2Block;
      return review(p,q,id,{...observation,deposit,fullBlock,parentProof,minedProof},check);
    };
    const inspect=(provider,observe)=>
      inspectSwapReceipt(provider,template,q,hash,check,observe,proof,audit(provider),point,directReceiptFields);
    if(providers.length===1) return (await inspect(providers[0])).result;
    return inspectEvmWitness(providers,template,q,hash,prior,check,inspect,directReceiptFields,checkpoint);
  });
}

export async function reviewDirectV2WalletReceipt(provider,archive,hash,current){
  return reviewDirectV2Providers([provider],archive,hash,current,null);
}

export async function reviewDirectV2Witness(primary,witness,archive,hash,current,previous=null,trusted=null,replacementPoint=null){
  verify(primary!==witness && [primary,witness].every(p=>typeof p?.request==='function'));
  return reviewDirectV2Providers([primary,witness],archive,hash,current,previous,trusted,replacementPoint);
}

export async function router02ReviewPackage(p,q,fields,chain,fees,hash){
  const archive=structuredClone({version:1,preparation:p,quote:q,chain:archiveChain(chain,q),transactionHash:hash});
  verify(validHash(hash) && p.ready===true && p.executionAdapterVersion==='uniswap-v2-router02/1.1.0-beta.0' &&
    await evmPreparationMatches(archive.preparation,archive.quote,structuredClone(fields),archive.chain,structuredClone(fees)));
  return archive;
}

// Both local history and manually loaded files must reproduce the original
// review package independently of the current quote or wallet.
function archivedPreparationInputs(p,q,context){
  const {caller,recipient,sellToken,buyToken}=q.executionBinding;
  const fields={caller,recipient,sellToken,buyToken,kind:q.kind,chainKey:q.chainKey,
    sellAmount:q.sellAmount,buyAmount:q.buyAmount,maxSellAmount:q.inputBudget,
    slippageBps:context.slippage_bps};
  const {gas_limit,max_fee_per_gas,max_priority_fee_per_gas,max_network_fee}=p.feeContext;
  const fees={gas_limit,max_fee_per_gas,max_priority_fee_per_gas,max_network_fee};
  return {fields,fees};
}

async function validateRouter02Archive(saved,hash){
  const {preparation:p,quote:q,chain}=saved;
  const {fields,fees}=archivedPreparationInputs(p,q,p.binding.plan.context);
  const expected=await router02ReviewPackage(p,q,fields,chain,fees,hash);
  verify(encodeTransactionTemplate(expected)===encodeTransactionTemplate(saved));
}

// Matches xone-domain v2_swap::PAIR_CODE_SHA256. Only route pairs can add
// dependencies: a caller-supplied RPC transcript must not select addresses.
const router02PairCode='8b5db55fa9ab3b9527508d4abe0b39eb588bf310270c8e04b3f38214e8ba63b4';
export async function router02Dependencies(p,q,pools){
  const dependencies={};
  for(const pool of pools){
    for(const token of [pool.token0,pool.token1]) dependencies[token]=pool.execution.evmRouter.tokenCodeSha256[token];
  }
  if(routerBalanceProofRequired(q.chainKey)) await bindRouter02Pairs(p,q,pools,dependencies);
  return dependencies;
}

async function bindRouter02Pairs(p,q,pools,dependencies){
  verify(pools.length>0);
  const anchor=q.snapshotRef.block.hash;
  const reads=p.rpcObservations.filter(row=>row.method==='eth_getCode');
  // A blocked preparation has no swap transaction. Its caller approval
  // binds the payer and router through evmPreparationMatches.
  const {owner:from,spender:to}=p.callerApproval;
  const {factory}=p.binding.executor;
  for(const {poolId} of pools){
    verify(poolId!==from && poolId!==to && poolId!==factory && !Object.hasOwn(dependencies,poolId));
    const rows=reads.filter(row=>row.params[0]===poolId);
    verify(rows.length===1 && rows[0].params.length===2 &&
      rows[0].params[1].blockHash===anchor && rows[0].params[1].requireCanonical===true &&
      Object.keys(rows[0].params[1]).length===2 && await runtimeDigest(rows[0].result)===router02PairCode);
    dependencies[poolId]=router02PairCode;
  }
  // The existing archive verifier checks each caller, router, factory and
  // token read at the anchor. Allow only the additional negative control.
  const control=reads.filter(row=>row.params[1]?.blockHash!==anchor);
  verify(control.length===1 && control[0].params.length===2 && control[0].params[0]===to &&
    validHash(control[0].params[1].blockHash) && control[0].params[1].requireCanonical===true &&
    control[0].result?.rpcError===true && reads.length===new Set([from,to,factory,...Object.keys(dependencies)]).size+1);
}

function reviewRouter02Providers(providers,archive,hash,current,previous,replacementPoint=null){
  return timedV3Review(current,async check=>{
    const [saved,prior,point]=structuredClone([archive,previous,replacementPoint]);
    const {preparation:p,quote:q,chain}=saved;
    const {max_fee_per_gas}=p.feeContext;
    await validateRouter02Archive(saved,hash);
    check();
    const genesis=p.rpcObservations.filter(r=>r.method==='eth_getBlockByNumber' &&
      r.params.length===2 && r.params[0]==='0x0' && r.params[1]===false);
    verify(genesis.length===1 && genesis[0].result.number==='0x0' && validHash(genesis[0].result.hash));
    const header=p.rpcObservations.find(r=>r.method==='eth_getBlockByNumber' &&
      r.params.length===2 && r.params[0]===quantity(q.snapshotRef.block.number_or_slot) && r.params[1]===false).result;
    const proof={genesis_hash:genesis[0].result.hash,state_root:header.stateRoot,base_fee_per_gas:header.baseFeePerGas};
    const codeDependencies={};
    for(const pool of chain.pools) Object.assign(codeDependencies,pool.execution.evmRouter.tokenCodeSha256);
    const template={transaction:p.transaction,executor:p.binding.executor,codeDependencies,
      transactionContext:{...p.feeContext,gas_price:max_fee_per_gas}};
    if(ethereumRouter(template,q)){
      const pools=evmPreparationPools(q,chain);
      verify(pools.length===chain.pools.length);
      await bindRouter02Pairs(p,q,pools,codeDependencies);
    }
    check();
    const {reviewRouter02Block}=await import('./router02-receipt.js');
    const audit=(id,repriced)=>({tx,receipt,mined,rows,before,after},observeWire)=>
      reviewRouter02Block(p,q,id,tx,receipt,mined,rows,before,after,observeWire,repriced);
    const inspect=(provider,observe)=>inspectSwapReceipt(provider,template,q,hash,check,observe,proof,audit,point);
    if(providers.length===1) return (await inspect(providers[0])).result;
    return inspectEvmWitness(providers,template,q,hash,prior,check,inspect);
  });
}

export async function reviewRouter02WalletReceipt(provider,archive,hash,current){
  return reviewRouter02Providers([provider],archive,hash,current,null);
}

export async function reviewRouter02Witness(primary,witness,archive,hash,current,previous=null,replacementPoint=null){
  verify(primary!==witness && [primary,witness].every(p=>typeof p?.request==='function'));
  return reviewRouter02Providers([primary,witness],archive,hash,current,previous,replacementPoint);
}

// Equal totals can hide changed OP fee inputs, including on the last receipt
// read after sampling finalized tags. Keep missing fields distinct from null.
function receiptIdentity(r,extraFields){
  return r && JSON.stringify([r.transactionHash,r.transactionIndex,r.blockHash,r.blockNumber,r.from,r.to,
    r.contractAddress,r.type,r.status,r.gasUsed,r.cumulativeGasUsed,r.effectiveGasPrice,
    extraFields.filter(k=>Object.hasOwn(r,k)).map(k=>[k,r[k]]),
    r.logs.map(log=>[log.address,log.topics,log.data,log.logIndex,log.transactionHash,log.transactionIndex,
      log.blockHash,log.blockNumber,log.removed??false])]);
}

const maxCheckpointLinks=128n;

// Parent links prove ancestry up to an observed or supplied execution hash.
// The consensus finality of that hash is outside the execution RPC proof.
export async function checkDirectAncestry(chainId,provider,mined,end,canonical,check){
  const inclusion=rpcInteger(mined.number);
  verify(typeof end==='bigint' && end>=inclusion && end<(1n<<64n) && end-inclusion<=maxCheckpointLinks);
  const {evmHeaderHash}=await import('./evm-block-roots.js');
  check();
  const time=h=>rpcInteger(h.timestamp)*1000n+(chainId==='0x38'?BigInt(h.mixHash):0n);
  let parent=mined;
  verify(evmHeaderHash(chainId,parent)===parent.hash);
  for(let start=inclusion+1n;start<=end;start+=4n){
    check();
    const batch=[];
    for(let n=start;n<start+4n && n<=end;n++)batch.push(canonical(provider,n));
    const headers=await Promise.all(batch);
    check();
    for(const header of headers){
      verify(rpcInteger(header.number)===rpcInteger(parent.number)+1n && header.parentHash===parent.hash &&
        evmHeaderHash(chainId,header)===header.hash);
      // Base can produce multiple blocks per second. Its RPC timestampMs
      // projection is optional and is not committed by the execution header.
      verify(chainId==='0x2105'?time(header)>=time(parent):time(header)>time(parent));
      parent=header;
    }
  }
  return parent.hash;
}

async function inspectEvmWitness(providers,template,quote,hash,previous,check,inspect,extraFields=[],trusted=null){
  const anchorHeight=BigInt(quote.snapshotRef.block.number_or_slot);
  if(trusted!==null){
    verify(template.directV2 && typeof trusted.blockNumber==='string' && /^[1-9][0-9]{0,19}$/.test(trusted.blockNumber) &&
      BigInt(trusted.blockNumber)>anchorHeight && BigInt(trusted.blockNumber)<(1n<<64n) && validHash(trusted.blockHash));
  }
  if(previous!==null){
    verify(typeof previous.blockNumber==='string' && /^[1-9][0-9]{0,19}$/.test(previous.blockNumber) &&
      BigInt(previous.blockNumber)>anchorHeight && BigInt(previous.blockNumber)<(1n<<64n) &&
      validHash(previous.blockHash) && previous.blockHash!==quote.snapshotRef.block.hash);
  }
  const oldHeight=previous===null?null:BigInt(previous.blockNumber);
  const {byHeight,byHash,pinHeader}=headerPins(),headers=new Map();
  const ethereum=ethereumRouter(template,quote);
  const compareExecutionHeader=template.directV2 || ethereum
    ?(await import('./evm-block-transactions.js')).sameExecutionHeader:null;
  check();
  function observe(header){
    const number=pinHeader(header);
    // Tags and numbered reads must agree with the first observation, even
    // if a provider repeats the same hash alongside altered header fields.
    const first=headers.get(number);
    if(!first) headers.set(number,header);
    else{
      checkSameV3Header(first,header);
      if(compareExecutionHeader) verify(compareExecutionHeader(first,header));
    }
    return number;
  }
  const [left,right]=await Promise.all(providers.map(p=>inspect(p,observe)));
  check();
  const {result,mined}=left;
  const fields=ethereum?[...extraFields,'logsBloom']:extraFields;
  const identify=row=>receiptIdentity(row,fields);
  const identity=identify(left.receipt);
  // Compare ordered hop amounts as well as totals. Equal deltas can mask
  // disagreement about both absolute balances or the surrounding transfers.
  verify(encodeTransactionTemplate(result)===encodeTransactionTemplate(right.result) &&
    identify(right.receipt)===identity);
  if(!mined)verify(left.nonce===right.nonce);
  if(mined || left.repriced){
    // A matched replacement has its own receipts and balances. Its inclusion
    // must never be used as a finalized checkpoint for the missing original.
    const a=left.repriced??left,b=right.repriced??right;
    verify(['before','after'].every(phase=>Object.keys(a[phase]).every(k=>a[phase][k]===b[phase][k])) &&
      a.rows.length===b.rows.length &&
      a.rows.every((row,i)=>identify(row)===identify(b.rows[i])));
  }
  const block=(provider,tag)=>request(provider,'eth_getBlockByNumber',[tag,false]);
  const canonical=async(provider,height)=>{
    const header=await block(provider,quantity(height));
    verify(observe(header)===height);
    return header;
  };
  // Follow the included transaction's own block. An earlier observation
  // or a caller-supplied checkpoint still refers to the original hash.
  const settled=mined??left.repriced?.mined;
  let checkpoint=null,coverage=null,prior=null,ancestry;
  const inclusion=settled?rpcInteger(settled.number):null;
  const trustedHeight=trusted===null?null:BigInt(trusted.blockNumber);
  if(trusted!==null)verify(mined && trustedHeight>=inclusion && trustedHeight-inclusion<=maxCheckpointLinks);
  let tags,low;
  if(settled){
    const first=await Promise.all(providers.map(p=>block(p,'finalized')));
    check();
    tags=first.map(observe);
    low=tags[0]<=tags[1]?tags[0]:tags[1];
    checkpoint={number:String(low),hash:byHeight.get(low)};
    coverage=low>=inclusion?'COVERED':'NOT_COVERED';
    await Promise.all(providers.map((p,i)=>canonical(p,tags[i])));
    check();
    if(trusted!==null){
      verify(trustedHeight<=low);
      checkpoint={number:trusted.blockNumber,hash:trusted.blockHash};
    }
    if((template.directV2 || ethereum) && coverage==='COVERED'){
      // In RPC mode walk each provider to its own first finalized tag.
      // An external hash instead fixes the common endpoint for both walks.
      const ends=tags.map(tag=>trustedHeight??tag);
      if(ends.some(end=>end-inclusion>maxCheckpointLinks))coverage='HEIGHT_ONLY';
      else{
        await Promise.all(providers.map(async(p,i)=>{
          const last=await checkDirectAncestry(quantity(template.transactionContext.chain_id),p,settled,ends[i],canonical,check);
          verify(last===(trusted===null?first[i].hash:trusted.blockHash));
        }));
        check();
        ancestry={source:trusted===null?'RPC':'TRUSTED',links:Number(BigInt(checkpoint.number)-inclusion)};
      }
    }
  }
  await Promise.all(providers.map(async(p,i)=>{
    const tag=settled?observe(await block(p,'finalized')):null;
    check();
    if(settled) verify(tag>=tags[i]);
    const head=await block(p,'latest');
    check();
    const latest=observe(head);
    verify(!previous || latest>=oldHeight);
    if(settled) verify(latest>=tag && latest>=inclusion);
    if(!mined) await (i===0?left:right).follow(head,left.start<right.start?left.start:right.start);
    const heights=new Set([0n,anchorHeight]);
    if(previous) heights.add(oldHeight);
    if(settled) for(const n of [tags[i],tag,low,BigInt(checkpoint.number),inclusion]) heights.add(n);
    await Promise.all([...heights].map(async n=>{
      const header=await canonical(p,n);
      if(n===oldHeight && (!mined || n!==inclusion) && Array.isArray(header.transactions))
        verify(!header.transactions.includes(hash));
    }));
    check();
    const [id,receipt]=await Promise.all([request(p,'eth_chainId'),request(p,'eth_getTransactionReceipt',[hash])]);
    verify(rpcInteger(id)===BigInt(template.transactionContext.chain_id) && identify(receipt)===identity);
  }));
  if(previous){
    const unchanged=byHeight.get(oldHeight)===previous.blockHash;
    verify((!unchanged || (mined && inclusion===oldHeight)) &&
      (!byHash.has(previous.blockHash) || byHash.get(previous.blockHash)===oldHeight));
    prior=unchanged?'UNCHANGED':'ORPHANED';
  }
  const evidence={coverage,checkpoint,...(ancestry?{ancestry}:{})};
  if(left.repriced)return {...result,coverage:null,checkpoint:null,prior,
    replacementReceipt:{...result.replacementReceipt,...evidence}};
  return {...result,...evidence,prior};
}

export async function reviewV3Witness(primary,witness,template,quote,chain,hash,current,previous=null,replacementPoint=null){
  verify(primary!==witness && [primary,witness].every(p=>typeof p?.request==='function'));
  return timedV3Review(current,async check=>{
    const [build,q,view,prior,point]=structuredClone([template,quote,chain,previous,replacementPoint]);
    return inspectEvmWitness([primary,witness],build,q,hash,prior,check,
      (provider,observe)=>inspectV3Receipt(provider,build,q,view,hash,check,observe,point),
      isOpV3Chain(q.chainKey)?(await import('./v3-op-fees.js')).opFeeFields:[]);
  });
}

// The LM hook and factory mappings can change without changing bytecode.
// Reconfirm the supported pool at the same wallet block as the swap call.
async function checkPancakePool(pinned,from,pool){
  const {poolId,token0,token1}=pool;
  const {executor,feeNumerator}=pool.execution.evmRouter;
  const word=value=>BigInt(value).toString(16).padStart(64,'0');
  const getPool=(a,b)=>pinned('eth_call',{
    from,to:executor.factory,data:'0x1698ee82'+[a,b,feeNumerator].map(word).join('')
  });
  const [hook,slot,forward,reverse]=await Promise.all([
    pinned('eth_call',{from,to:poolId,data:'0x540d4918'}),
    pinned('eth_getStorageAt',poolId,'0x10008'),
    getPool(token0,token1),getPool(token1,token0)
  ]);
  verify(hook==='0x'+word(0) && slot===hook && forward==='0x'+word(poolId) && reverse===forward);
}

function checkPancakeChild(child,context,anchor){
  verify(rpcInteger(child?.number)===BigInt(anchor.number_or_slot)+1n && child.hash===context.blockHash &&
    child.parentHash===anchor.hash && child.miner===context.coinbase && child.mixHash===context.prevrandao &&
    rpcInteger(child.timestamp)===BigInt(context.timestamp) && rpcInteger(child.gasLimit)===BigInt(context.gasLimit) &&
    rpcInteger(child.baseFeePerGas,256)===BigInt(context.baseFee));
}

// The Router preparation binds the quote block. Use the wallet's canonical
// tip for spendability and the swap result, then re-read both heights.
async function pancakePreflight(provider,prepared,quote,pool,expiresAtMs,checkCurrent,context,before){
  const tx=prepared.transaction,snapshot=quote.snapshotRef.block;
  const {executor,tokenCodeSha256,pancakePoolCodeSha256}=pool.execution.evmRouter;
  const height=BigInt(snapshot.number_or_slot);
  const block=tag=>request(provider,'eth_getBlockByNumber',[tag,false]);
  const genesis=prepared.rpcObservations.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]==='0x0').result;
  const reference=prepared.rpcObservations.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]===quantity(height)).result;
  const headerFields=['number','hash','timestamp','parentHash','stateRoot','baseFeePerGas'];
  function checkAnchor(origin,anchor){
    verify(origin?.number==='0x0' && origin.hash===genesis.hash &&
      headerFields.every(k=>anchor?.[k]===reference[k]));
  }
  const [origin,anchor,head]=await Promise.all([block('0x0'),block(quantity(height)),block('latest')]);
  checkCurrent();
  checkAnchor(origin,anchor);
  const number=rpcInteger(head?.number),time=rpcInteger(head.timestamp);
  const checkChild=child=>checkPancakeChild(child,context,snapshot);
  if(context){
    verify(number>=height+1n && time>=BigInt(context.timestamp));
    checkChild(await block(quantity(height+1n)));
    if(number===height+1n) checkChild(head);
    if(number===height+2n) verify(head.parentHash===context.blockHash);
    checkCurrent();
  }
  verify([head.hash,head.parentHash,head.stateRoot].every(v=>typeof v==='string' && /^0x[0-9a-f]{64}$/.test(v) && BigInt(v)!==0n) &&
    head.hash!==head.parentHash && (number!==height || headerFields.every(k=>head[k]===reference[k])) &&
    head.hash!==genesis.hash && number>=height && (number===height)===(head.hash===anchor.hash) &&
    (number!==height+1n || head.parentHash===anchor.hash) &&
    time>=rpcInteger(anchor.timestamp) && time*1000n<BigInt(expiresAtMs) &&
    (quote.validity.maxBlock==null || number<=BigInt(quote.validity.maxBlock)) &&
    rpcInteger(head.baseFeePerGas,256)<=BigInt(tx.maxFeePerGas) && rpcInteger(head.gasLimit)>=BigInt(tx.gas));
  const pinned=pinnedReader(provider,head.hash);
  const pins=[[tx.to,executor.code_sha256],[executor.factory,executor.factory_code_sha256],
    [pool.poolId,pancakePoolCodeSha256],[pool.token0,tokenCodeSha256[pool.token0]],
    [pool.token1,tokenCodeSha256[pool.token1]]];
  const token=prepared.fundingObservation.sell_token;
  const readToken=data=>pinned('eth_call',{from:tx.from,to:token,data});
  const word=address=>address.slice(2).padStart(64,'0');
  const pending=()=>request(provider,'eth_getTransactionCount',[tx.from,'pending']);
  const [nonce,next,balance,code,funds,allowance,routerBalance,output]=await Promise.all([
    pinned('eth_getTransactionCount',tx.from),pending(),pinned('eth_getBalance',tx.from),pinned('eth_getCode',tx.from),
    readToken('0x70a08231'+word(tx.from)),readToken('0xdd62ed3e'+word(tx.from)+word(tx.to)),
    token==='0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c'?pinned('eth_getBalance',tx.to):'0x0',
    pinned('eth_call',tx),
    checkPancakePool(pinned,tx.from,pool),
    ...pins.map(async([address,digest])=>verify(await runtimeDigest(await pinned('eth_getCode',address))===digest))
  ]);
  checkCurrent();
  const expected=quote.kind==='EXACT_OUT'?quote.consumedIn:quote.grossBuyAmount;
  verify(code==='0x' && rpcInteger(nonce)===BigInt(tx.nonce) && rpcInteger(next)===BigInt(tx.nonce) &&
    rpcInteger(balance,256)>=BigInt(prepared.maxNetworkFee) && rpcInteger(routerBalance,256)===0n &&
    tokenQuantity(funds)>=BigInt(prepared.inputLimit) && tokenQuantity(allowance)>=BigInt(prepared.inputLimit) &&
    tokenQuantity(output)===BigInt(expected));
  const [originAgain,anchorAgain,canonical,pendingAgain]=await Promise.all([
    block('0x0'),block(quantity(height)),block(quantity(number)),pending()
  ]);
  checkCurrent();
  checkAnchor(originAgain,anchorAgain);
  if(context){
    checkChild(number===height+1n?canonical:await block(quantity(height+1n)));
    checkCurrent();
  }
  verify([...headerFields,'gasLimit']
    .every(k=>canonical?.[k]===head[k]) && rpcInteger(pendingAgain)===BigInt(tx.nonce));
  await checkSigningHead(provider,before,canonical,checkCurrent);
  return {hash:head.hash,number:String(number)};
}

function pancakeWalletReview(provider,build,current,reviewSimulation){
  const {prepared,quote,fields,chain,fees,simulation}=structuredClone(build);
  const expiresAtMs=wholeSecondExpiry(quote);
  const tx=prepared.transaction;
  const active=()=>current()===true && build.quote.quoteId===quote.quoteId &&
    build.quote.validity.expiresAtMs===quote.validity.expiresAtMs &&
    build.prepared.preparationHash===prepared.preparationHash &&
    build.prepared.unsignedTransaction===prepared.unsignedTransaction &&
    build.simulation?.evidence.simulationReviewHash===simulation?.evidence.simulationReviewHash;
  async function checkWallet(check){
    check();
    const wallet=await identity(provider,false,true);
    check();
    verify(wallet.account===tx.from);
  }
  async function review(node,before,check,deadline){
    check();
    verify(prepared.ready===true && quote.chainKey==='evm:56' && tx.chainId==='0x38' &&
      await evmPreparationMatches(prepared,quote,fields,chain,fees));
    const pools=evmPreparationPools(quote,chain);
    verify(pools.length===1 && pools[0].protocol==='pancake-v3');
    if(simulation){
      verify(typeof reviewSimulation==='function' && ['context','discovery'].includes(simulation.mode));
      verify(await evmPreparedEvidenceMatches(quote,prepared,simulation.evidence,
        await runtimeDigest(prepared.unsignedTransaction),true,true,true,true,simulation.mode==='discovery',chain));
    }
    await checkWallet(check);
    const block=await pancakePreflight(node,prepared,quote,pools[0],deadline,check,
      simulation?.evidence.sourceAccountProofs.executionContext,before);
    await checkWallet(check);
    if(simulation){
      const {simulationReviewHash}=simulation.evidence;
      const response=await reviewSimulation({simulationReviewHash});
      check();
      verify(preparedReviewMatches(prepared,simulationReviewHash,response));
    }
    return block;
  }
  return {prepared,quote,chain,simulation,expiresAtMs,active,review};
}

export async function signPancakeTransaction(provider,build,current,reviewSimulation){
  const {prepared,simulation,expiresAtMs,active,review}=pancakeWalletReview(provider,build,current,reviewSimulation);
  const tx=prepared.transaction;
  async function sign(node,check){
    check();
    const response=await request(node,'eth_signTransaction',[structuredClone(tx)]);
    check();
    const signed=signedResult(response);
    await preparedSignatureRequest(prepared,signed.transactionHash,signed.signedTransaction);
    return signed;
  }
  const {signed,after}=await signWithReview(provider,review,sign,expiresAtMs,active);
  const result={...signed,blockHash:after.hash,blockNumber:after.number};
  if(simulation) result.simulationReviewHash=simulation.evidence.simulationReviewHash;
  return result;
}

const pancakeAdapter='pancake-v3/bsc-official-swap-router-single-1';

// Reconstruct the public registration without retaining the signed wire,
// the user's Router connection or the simulation's account proof bundle.
async function pancakeArchive(p,q,chain,hash,response,reviewHash){
  const view=archiveChain(chain,q);
  const registration=pancakeRegistration(q,p,view,reviewHash);
  const {fields,fees}=archivedPreparationInputs(p,q,p.binding.context);
  verify(p.executionAdapterVersion===pancakeAdapter && registration && reviewHash!==undefined &&
    preparedSignatureMatches(p,hash,response,registration,reviewHash) && response.tracking.status==='REGISTERED' &&
    await pancakeRegisteredPoolsMatch({items:[response.tracking]}) &&
    await evmPreparationMatches(p,q,fields,view,fees));
  return {version:1,preparation:p,quote:q,chain:view,transactionHash:hash,registrationResponse:response};
}

export async function pancakeBroadcastHistory(){
  const {readBroadcasts}=await import('./direct-v2-broadcast.js');
  return readBroadcasts(async saved=>{
    const {preparation:p,quote:q,chain,transactionHash,registrationResponse:response}=saved;
    const expected=await pancakeArchive(p,q,chain,transactionHash,response,response.simulationReviewHash);
    return encodeTransactionTemplate(expected)===encodeTransactionTemplate(saved);
  },pancakeAdapter);
}

export async function broadcastPancakeWallet(provider,build,current,consent,hash,wire,registrationResponse,reviewSimulation){
  verify(consent===true && current()===true);
  const {prepared,quote,chain,simulation,expiresAtMs,active,review}=
    pancakeWalletReview(provider,build,current,reviewSimulation);
  const response=structuredClone(registrationResponse);
  const reviewHash=simulation?.evidence?.simulationReviewHash;
  verify(reviewHash && ['context','discovery'].includes(simulation.mode));
  const {pancakeBroadcastAllowed}=await import('./pancake-policy.js');
  const allowed=()=>active() && Date.now()<expiresAtMs && pancakeBroadcastAllowed(prepared,quote,chain)===true;
  return broadcastOnce(provider,prepared.transaction,expiresAtMs,allowed,async()=>{
    await preparedSignatureRequest(prepared,hash,wire,true,reviewHash);
    const archive=await pancakeArchive(prepared,quote,chain,hash,response,reviewHash);
    await timedPreflight(provider,review,[null],expiresAtMs,allowed);
    return {archive,wire};
  });
}

// The sign and submit actions independently check the pinned execution state.
function evmWalletReview(provider,build,current,signedMaximum){
  const snapshot=structuredClone({
    result:build.result,quote:build.quote,terms:build.terms,preview:build.preview,expiresAtMs:build.expiresAtMs
  });
  const {result,quote,terms:{chainKey,fees},preview,expiresAtMs}=snapshot;
  const {from,to,data}=result.transaction;
  function active(){
    if(!build.quote || current()!==true || expiresAtMs!==build.expiresAtMs) return false;
    const checked=evmRegistrationPreview(build.result,build.terms.chainKey,build.terms.quoteId,build.terms.fees,build.quote);
    if(checked.unsignedTransaction!==preview.unsignedTransaction || checked.bindingHash!==preview.bindingHash ||
        build.preview.unsignedTransaction!==preview.unsignedTransaction || build.preview.bindingHash!==preview.bindingHash ||
        expiresAtMs>checked.expiresAtMs || expiresAtMs>build.quote.validity.expiresAtMs)
      throw new Error('钱包签名模板与复查结果不一致。');
    return true;
  }
  async function checkWallet(check){
    check();
    const wallet=await identity(provider,false);
    check();
    if(wallet.account!==from || wallet.chainKey!==chainKey)
      throw new Error('钱包账户或网络与交易不一致。');
  }
  const estimate=chainKey==='evm:8453'?result.opFees.estimate:result.lfjFees;
  const tx={type:'0x2',chainId:quantity(chainKey.slice(4)),from,to,data,value:'0x0',accessList:[],
    nonce:quantity(estimate.nonce),gas:quantity(fees.gasLimit),
    maxFeePerGas:quantity(fees.maxFeePerGas),maxPriorityFeePerGas:quantity(fees.maxPriorityFeePerGas)};
  async function review(node,before,check,deadline){
    await checkWallet(check);
    const block=await preflight(node,result,tx,deadline,check,quote,before,signedMaximum);
    await checkWallet(check);
    return block;
  }
  return {snapshot,tx,active,review};
}

export async function signEvmTransaction(provider,build,current){
  const {snapshot,active,tx,review}=evmWalletReview(provider,build,current);
  const {result,quote,terms:{chainKey,quoteId,fees},expiresAtMs}=snapshot;
  async function sign(node,check){
    check();
    const response=await request(node,'eth_signTransaction',[structuredClone(tx)]);
    check();
    const signed=signedResult(response);
    // Only the unsigned call goes back to the provider for the second review.
    await evmRegistrationRequestSigned(result,chainKey,quoteId,fees,signed.transactionHash,signed.signedTransaction,false,quote);
    return signed;
  }
  const {signed,after}=await signWithReview(provider,review,sign,expiresAtMs,active);
  return {...signed,blockHash:after.hash,blockNumber:after.number};
}

// Only the public fields needed to recover the Router journal survive.
// In particular, do not persist the Router response or wallet connection.
export async function evmBroadcastHistory(){
  const {readBroadcasts}=await import('./direct-v2-broadcast.js');
  return readBroadcasts(({version,from,row,transactionHash,...extra})=>{
    if(version!==1 || !row || transactionHash!==row.transactionHash || Object.keys(extra).length ||
      typeof from!=='string' || !/^0x[0-9a-f]{40}$/.test(from)) return false;
    validateEvmRegistrationRecord(row);
    return true;
  });
}

export async function broadcastEvmWallet(provider,build,current,consent,hash,wire,registrationResponse){
  verify(consent===true && current()===true);
  const {chainKey,quoteId,fees}=build.terms;
  evmRegistrationResult(registrationResponse,build.result,chainKey,quoteId,fees,hash,true);
  let signedMaximum;
  if(chainKey==='evm:8453'){
    const signedFees=registrationResponse.signedEnvelope.fees;
    verify(signedFees.nativeBalanceCoversMaximum===true);
    signedMaximum=BigInt(signedFees.cost.maximum_funding);
  }
  const {snapshot,tx,active,review}=evmWalletReview(provider,build,current,signedMaximum);
  const {result,quote,expiresAtMs}=snapshot;
  const row=evmRegistrationRecord(snapshot,hash);
  validateEvmRegistrationRecord(row);
  const {evmBroadcastAllowed}=await import('./registration-policy.js');
  const allowed=()=>active() && Date.now()<expiresAtMs && evmBroadcastAllowed(result,quote)===true;
  return broadcastOnce(provider,tx,expiresAtMs,allowed,async()=>{
    await evmRegistrationRequestSigned(result,chainKey,quoteId,snapshot.terms.fees,hash,wire,true,quote);
    await timedPreflight(provider,review,[null],expiresAtMs,allowed);
    return {archive:{version:1,from:tx.from,row,transactionHash:hash},wire};
  });
}
