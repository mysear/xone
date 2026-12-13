import {evmRegistrationPreview,evmRegistrationRequestSigned,evmPreparationMatches,v3BuildMatches,
  evmPreparationPools,evmPreparedEvidenceMatches,preparedReviewMatches,preparedSignatureRequest} from './model.js?v=v3-local-template';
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
  const pinned=pinnedReader(provider,head.hash);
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

async function v3Preflight(provider,template,quote,chain,checkCurrent,expiresAtMs){
  const {transaction:{from,to,data},transactionContext:ctx,executor,costs}=template;
  verify(await v3BuildMatches(template,quote,from,chain));
  checkCurrent();
  const snapshot=quote.snapshotRef.block,proof=costs.arbitrumFeeEstimate?.anchor;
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
  verify(rpcInteger(id)===BigInt(ctx.chain_id) && rpcInteger(origin?.number)===0n && isHash(origin.hash) &&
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
    rpcInteger(head.baseFeePerGas,256)<=BigInt(ctx.gas_price) && rpcInteger(head.gasLimit)>=BigInt(ctx.gas_limit));

  const tx={from,to,data,value:'0x0',gas:quantity(ctx.gas_limit),nonce:quantity(ctx.nonce),chainId:quantity(ctx.chain_id)};
  if(ctx.max_priority_fee_per_gas===undefined) tx.gasPrice=quantity(ctx.gas_price);
  else Object.assign(tx,{type:'0x2',maxFeePerGas:quantity(ctx.gas_price),
    maxPriorityFeePerGas:quantity(ctx.max_priority_fee_per_gas)});
  const pinned=pinnedReader(provider,head.hash);
  const pending=()=>request(provider,'eth_getTransactionCount',[from,'pending']);
  const readToken=data=>pinned('eth_call',{from,to:quote.executionBinding.sellToken,data});
  const word=address=>address.slice(2).padStart(64,'0');
  const pins=[[to,executor.code_sha256],[executor.factory,executor.factory_code_sha256],
    ...Object.entries(template.codeDependencies)];
  const [nonce,next,balance,code,funds,allowance,output]=await Promise.all([
    pinned('eth_getTransactionCount',from),pending(),pinned('eth_getBalance',from),pinned('eth_getCode',from),
    readToken('0x70a08231'+word(from)),readToken('0xdd62ed3e'+word(from)+word(to)),pinned('eth_call',tx),
    ...pins.map(async([address,digest])=>verify(await runtimeDigest(await pinned('eth_getCode',address))===digest))
  ]);
  checkCurrent();
  const limit=BigInt(template.approvalForMaximumInput.requiredInput),expected=v3ReturnData(template);
  const reserve=BigInt(ctx.gas_limit)*BigInt(ctx.gas_price)+BigInt(costs.l1DataNative??0);
  verify(code==='0x' && rpcInteger(nonce)===BigInt(ctx.nonce) && rpcInteger(next)===BigInt(ctx.nonce) &&
    rpcInteger(balance,256)>=reserve && tokenQuantity(funds)>=limit && tokenQuantity(allowance)>=limit &&
    typeof output==='string' && output.length===expected.length && output.toLowerCase()===expected);
  const [[network,genesis,reference],canonical,last]=await Promise.all([references(),block(quantity(number)),pending()]);
  checkCurrent();
  verify(network===id && genesis?.number===origin.number && genesis.hash===origin.hash &&
    fields.every(k=>reference?.[k]===anchor[k]) && [...fields,'gasLimit'].every(k=>canonical?.[k]===head[k]) &&
    rpcInteger(last)===BigInt(ctx.nonce));
  return {number:String(number),hash:head.hash};
}

// Read-only EIP-1193 check. Never request accounts or promote the downloaded
// template to a signed, ready or independently settled transaction.
export async function verifyV3WalletTemplate(provider,template,quote,chain,current){
  const expiresAtMs=Math.floor(quote.validity.expiresAtMs/1000)*1000;
  let timer,closed=false;
  function checkCurrent(){
    if(closed || current()!==true || !Number.isSafeInteger(expiresAtMs) || Date.now()>=expiresAtMs)
      throw new Error('交易已变化或过期，请重新复查。');
  }
  checkCurrent();
  const snapshot=structuredClone([template,quote,chain]);
  try{
    const result=await Promise.race([
      v3Preflight(provider,...snapshot,checkCurrent,expiresAtMs),
      new Promise((_,reject)=>{
        timer=setTimeout(()=>reject(new Error('钱包节点复查超时，请重新取价。')),Math.min(10000,expiresAtMs-Date.now()));
      })
    ]);
    checkCurrent();
    return result;
  }finally{
    closed=true;
    clearTimeout(timer);
  }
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
async function pancakePreflight(provider,prepared,quote,pool,expiresAtMs,checkCurrent,context){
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
  return {blockHash:head.hash,blockNumber:String(number)};
}

export async function signPancakeTransaction(provider,build,current,reviewSimulation){
  const {prepared,quote,fields,chain,fees,simulation}=structuredClone(build);
  const expiresAtMs=Math.floor(quote.validity.expiresAtMs/1000)*1000;
  const tx=prepared.transaction;
  let timedOut=false,timer;
  function checkCurrent(){
    if(timedOut || current()!==true || !Number.isSafeInteger(expiresAtMs) || Date.now()>=expiresAtMs ||
      build.quote.quoteId!==quote.quoteId || build.quote.validity.expiresAtMs!==quote.validity.expiresAtMs ||
      build.prepared.preparationHash!==prepared.preparationHash || build.prepared.unsignedTransaction!==prepared.unsignedTransaction)
      throw new Error('交易已变化或过期，请重新复查。');
  }
  async function checkWallet(){
    const wallet=await identity(provider,false,true);
    checkCurrent();
    verify(wallet.account===tx.from);
  }
  async function review(){
    checkCurrent();
    verify(prepared.ready===true && quote.chainKey==='evm:56' && tx.chainId==='0x38' &&
      await evmPreparationMatches(prepared,quote,fields,chain,fees));
    const pools=evmPreparationPools(quote,chain);
    verify(pools.length===1 && pools[0].protocol==='pancake-v3');
    if(simulation){
      verify(typeof reviewSimulation==='function' && ['context','discovery'].includes(simulation.mode));
      verify(await evmPreparedEvidenceMatches(quote,prepared,simulation.evidence,
        await runtimeDigest(prepared.unsignedTransaction),true,true,true,true,simulation.mode==='discovery',chain));
      checkCurrent();
    }
    await checkWallet();
    const block=await pancakePreflight(provider,prepared,quote,pools[0],expiresAtMs,checkCurrent,
      simulation?.evidence.sourceAccountProofs.executionContext);
    await checkWallet();
    if(simulation) await confirmReview();
    return block;
  }
  async function confirmReview(){
    const {simulationReviewHash}=simulation.evidence;
    const response=await reviewSimulation({simulationReviewHash});
    checkCurrent();
    verify(preparedReviewMatches(prepared,simulationReviewHash,response));
  }
  // Signing can take longer than state reads. Bound both by the calldata
  // deadline and never move from a timed-out preflight to a wallet prompt.
  async function bounded(operation,ms){
    try{
      return await Promise.race([operation(),new Promise((_,reject)=>{
        timer=setTimeout(()=>{
          timedOut=true;
          reject(new Error('钱包操作超时，请重新取价。'));
        },ms);
      })]);
    }finally{
      clearTimeout(timer);
    }
  }
  checkCurrent();
  const block=await bounded(review,Math.min(10000,expiresAtMs-Date.now()));
  checkCurrent();
  return bounded(async()=>{
    const response=await request(provider,'eth_signTransaction',[structuredClone(tx)]);
    checkCurrent();
    const signed=signedResult(response);
    await preparedSignatureRequest(prepared,signed.transactionHash,signed.signedTransaction);
    await checkWallet();
    if(simulation){
      // The wallet prompt can outlive the preparation or its successor.
      // Recheck both before allowing the signed bytes to leave this function.
      const anchor=quote.snapshotRef.block;
      const child=await request(provider,'eth_getBlockByNumber',[quantity(BigInt(anchor.number_or_slot)+1n),false]);
      checkCurrent();
      checkPancakeChild(child,simulation.evidence.sourceAccountProofs.executionContext,anchor);
      await confirmReview();
      return {...signed,...block,simulationReviewHash:simulation.evidence.simulationReviewHash};
    }
    return {...signed,...block};
  },expiresAtMs-Date.now());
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
  await evmRegistrationRequestSigned(result,chainKey,quoteId,fees,signed.transactionHash,signed.signedTransaction,false);
  checkCurrent();
  await checkWallet();
  checkCurrent();
  return {...signed,...block};
}
