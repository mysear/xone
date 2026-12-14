import {request,timedPreflight,pinnedReader,tokenQuantity,rpcInteger,validHash,headerPins,receiptIdentity,checkDirectAncestry,
  readV3BlockReceipts,checkEvmBlockReceipts,routerAllowanceKey,verifyRouterProxy,
  checkRouterUpgrades} from './evm-wallet.js?v=direct-v2-allowance';
import {encodeBlockTransaction,sameExecutionHeader,checkInclusion} from './evm-block-transactions.js';
import {evmHeaderHash} from './evm-block-roots.js';
import {directReceiptFields,directApprovalKey} from './direct-v2-receipt.js?v=direct-v2-allowance';
import {verifyEvmAccountProof,verifyEvmContractProof,verifyEvmStorageProof} from './evm-account-proof.js?v=direct-v2-proxy';
import {approvalOpCharges} from './direct-v2-op-fees.js';
import {opFeeFields} from './v3-op-fees.js';
import {verifyEvmSigner} from './evm-signer.js';
import {keccak256,v3WireHash} from './keccak.js';
import {encodeTransactionTemplate,routerBalanceProofRequired,ethereumUsdc,v3ApprovalAllowed,
  baseApprovalExecutorHash,baseApprovalAllowed,lfjApprovalAllowed} from './model.js?v=direct-v2-allowance';

const word=n=>BigInt(n).toString(16).padStart(64,'0');
const topic=keccak256('0x'+Array.from('Approval(address,address,uint256)',c=>c.charCodeAt(0).toString(16)).join(''));
const same=(a,b)=>encodeTransactionTemplate(a)===encodeTransactionTemplate(b);
const address=a=>typeof a==='string' && /^0x[0-9a-f]{40}$/.test(a) && BigInt(a)!==0n;
const rollup=chainId=>chainId==='0x2105' || chainId==='0xa';
const digest=h=>typeof h==='string' && /^[0-9a-f]{64}$/.test(h) && validHash('0x'+h);
const decimal=n=>typeof n==='string' && /^(0|[1-9][0-9]{0,77})$/.test(n);
function verify(ok){
  if(!ok)throw Error('授权文件、交易或区块回执不一致，请核对网络及原始记录。');
}

// The public download describes the intended call. It contains neither
// the original quote nor wallet-selected fees. Never authorize a swap from it.
export function validateApprovalPackage(pkg){
  const {chainKey,owner,token,spender,observedAllowance,requiredInput,quoteId,quoteBlockHash,
    preparationHash,bindingHash,executionAdapterVersion,blockHash,blockNumber,expiresAtMs}=pkg;
  const direct=executionAdapterVersion==='direct-v2/1';
  const router=executionAdapterVersion==='uniswap-v2-router02/1.1.0-beta.0';
  const v3=executionAdapterVersion==='uniswap-v3-swap-router/2';
  const base=baseApprovalExecutorHash(executionAdapterVersion);
  const lfj=chainKey==='evm:43114';
  verify(lfj?lfjApprovalAllowed(executionAdapterVersion,token,owner,spender):
    direct?['evm:56','evm:10','evm:8453'].includes(chainKey):
    router?['evm:1','evm:31337'].includes(chainKey):
    v3?v3ApprovalAllowed(chainKey,token,spender):
    base?baseApprovalAllowed(chainKey,token,spender,owner):
      executionAdapterVersion==='pancake-v3/bsc-official-swap-router-single-1' && chainKey==='evm:56' &&
      spender==='0x1b81d678ffb9c0263b24a97847620c99d213eb14');
  verify([owner,token,spender].every(address) && new Set([owner,token,spender]).size===3 &&
    typeof quoteId==='string' && digest(quoteId.replace(/^xo-/,'')) && digest(preparationHash) && digest(bindingHash) &&
    [quoteBlockHash,blockHash].every(validHash) &&
    decimal(blockNumber) && BigInt(blockNumber)>0n && BigInt(blockNumber)<1n<<64n &&
    Number.isSafeInteger(expiresAtMs) && expiresAtMs>0 && (base || lfj || expiresAtMs%1000===0) &&
    decimal(observedAllowance) && decimal(requiredInput) && BigInt(observedAllowance)<BigInt(requiredInput) &&
    BigInt(requiredInput)<(lfj?1n<<128n:(1n<<256n)-1n));
  const amount=observedAllowance==='0'?requiredInput:'0';
  const transaction={chainId:'0x'+BigInt(chainKey.slice(4)).toString(16),from:owner,to:token,
    value:'0x0',data:'0x095ea7b3'+word(spender)+word(amount)};
  verify(same(pkg,{action:amount==='0'?'RESET':'APPROVE',chainKey,owner,token,spender,amount,requiredInput,
    observedAllowance,quoteId,quoteBlockHash,preparationHash,bindingHash,executionAdapterVersion,
    blockHash,blockNumber,expiresAtMs,transaction,signed:false,submitted:false,
    ...(lfj?{authority:'WALLET_RPC_OBSERVATION'}:{})}));
  return pkg;
}

export function lfjApprovalReceiptRequest(pkg,transactionHash,{checkWitness,checkFinality,checkTokenProof,checkPending=false}){
  const {chainKey,owner,token,spender,amount,executionAdapterVersion}=validateApprovalPackage(pkg);
  verify(chainKey==='evm:43114' && validHash(transactionHash) &&
    [checkWitness,checkFinality,checkTokenProof,checkPending].every(v=>typeof v==='boolean'));
  return {transactionHash,owner,token,spender,amount,executionAdapterVersion,
    checkWitness:checkWitness||checkFinality,checkFinality,checkTokenProof,...(checkPending?{checkPending}:{})};
}

function signedCall(tx,expected,hash){
  const {chainId,from,to,data}=expected;
  verify(tx.hash===hash && tx.from===from && tx.to===to && tx.input===data && tx.value==='0x0' &&
    ['0x0','0x1','0x2'].includes(tx.type) && (!rollup(chainId) || tx.type==='0x2') && rpcInteger(tx.gas)>=21000n);
  const wire=encodeBlockTransaction(chainId,tx);
  verify(v3WireHash(wire)===hash);
  const parity=tx.type==='0x0'?BigInt(tx.v)-35n-2n*BigInt(chainId):BigInt(tx.yParity??tx.v);
  verifyEvmSigner(encodeBlockTransaction(chainId,tx,true),from,parity,BigInt(tx.r),BigInt(tx.s));
  if(tx.type==='0x2')verify(rpcInteger(tx.maxPriorityFeePerGas,256)<=rpcInteger(tx.maxFeePerGas,256));
  return wire;
}

function fees(tx,r,block,deposit,wire,chainId){
  const base=rpcInteger(block.baseFeePerGas,256),used=rpcInteger(r.gasUsed);
  const cap=rpcInteger(tx.type==='0x2'?tx.maxFeePerGas:tx.gasPrice,256);
  const bid=tx.type==='0x2'?base+rpcInteger(tx.maxPriorityFeePerGas,256):cap;
  const price=bid<cap?bid:cap;
  verify(cap>=base && price===rpcInteger(r.effectiveGasPrice,256) &&
    (tx.gasPrice==null || price===rpcInteger(tx.gasPrice,256)) &&
    used>=21000n && used<=rpcInteger(tx.gas) && rpcInteger(tx.gas)<=rpcInteger(block.gasLimit));
  let l1=0n,operator=0n;
  if(rollup(chainId)){
    const charges=approvalOpCharges(chainId,block,deposit,wire,r);
    verify(charges.attributesTransactionHash===deposit.hash);
    ({l1,operator}=charges);
  }else verify(opFeeFields.every(k=>!Object.hasOwn(r,k)));
  return {gasUsed:String(used),effectiveGasPrice:String(price),executionFeeWei:String(used*price),
    l1FeeWei:String(l1),operatorFeeWei:String(operator),feeWei:String(used*price+l1+operator)};
}

// An index miss does not establish a reorg. Revisit the original height by
// number and compare its canonical header and transaction list across reads.
async function priorBlock(blockAt,previous,pkg,hash){
  const {blockNumber,blockHash,transactionIndex}=previous;
  verify(previous.transactionHash===hash && previous.chainKey===pkg.chainKey && validHash(blockHash) &&
    decimal(blockNumber) && BigInt(blockNumber)>BigInt(pkg.blockNumber) && BigInt(blockNumber)<1n<<64n &&
    decimal(transactionIndex) && BigInt(transactionIndex)<4096n);
  const tag='0x'+BigInt(blockNumber).toString(16),block=await blockAt(tag);
  verify(block?.number===tag && validHash(block.hash) && evmHeaderHash(pkg.transaction.chainId,block)===block.hash &&
    Array.isArray(block.transactions) && block.transactions.length<=4096 && block.transactions.every(validHash) &&
    new Set(block.transactions).size===block.transactions.length);
  if(block.hash===blockHash)verify(block.transactions[Number(transactionIndex)]===hash);
  return block;
}

async function allowance(provider,pkg,header,check){
  const {chainKey,token,owner,spender}=pkg,{stateRoot}=header;
  const pinned=pinnedReader(provider,header.hash);
  const [result,account]=await Promise.all([
    pinned('eth_call',{to:token,data:'0xdd62ed3e'+word(owner)+word(spender)}),
    pinned('eth_getProof',token,[])
  ]);
  check();
  const value=tokenQuantity(result),codeHash=account.codeHash;
  verify(verifyEvmContractProof(stateRoot,token,account,codeHash));
  const executorHash=baseApprovalExecutorHash(pkg.executionAdapterVersion);
  if(executorHash){
    const executor=await pinned('eth_getProof',spender,[]);
    check();
    verify(verifyEvmContractProof(stateRoot,spender,executor,executorHash));
  }
  if(chainKey===ethereumUsdc.chain && token===ethereumUsdc.token)
    await verifyRouterProxy(chainKey,token,codeHash,stateRoot,pinned,check);
  const key=routerBalanceProofRequired(chainKey)?routerAllowanceKey(chainKey,token,codeHash,owner,spender,pkg.executionAdapterVersion):
    await directApprovalKey({chainKey,token,owner,spender},codeHash,stateRoot,pinned,check);
  const proof=await pinned('eth_getProof',token,[key]);
  check();
  verify(verifyEvmStorageProof(stateRoot,token,proof,codeHash,new Map([[key,value]])));
  return String(value);
}

// An external wallet chooses the nonce. Carry it only from a signed pending
// observation returned by this module, never from a file or caller-supplied field.
const pendingReviews=new WeakMap();
async function review(provider,pkg,hash,current,previous,dual,finalized,replacementPoint=null){
  validateApprovalPackage(pkg);
  verify(pkg.chainKey!=='evm:43114' && validHash(hash));
  const key=encodeTransactionTemplate(pkg);
  const saved=pendingReviews.get(previous);
  if(saved){
    verify(saved.key===key && saved.hash===hash && saved.nonce===previous.pendingNonce &&
      previous.transactionHash===hash && previous.chainKey===pkg.chainKey);
  }else verify(!previous || previous.pendingNonce===undefined && previous.status!=='PENDING');
  const history={previous:saved?null:previous,pending:saved?.nonce,remembered:saved?.point};
  if(replacementPoint!==null){
    const {blockNumber,blockHash}=replacementPoint;
    verify(dual && saved && decimal(blockNumber) && BigInt(blockNumber)>BigInt(pkg.blockNumber) &&
      BigInt(blockNumber)<1n<<64n && validHash(blockHash) && blockHash!==pkg.blockHash);
    history.requested={blockNumber,blockHash};
  }
  const result=await timedPreflight(provider,dual?inspectPair:inspect,
    [pkg,hash,history,dual?finalized:null],Date.now()+30000,current,30000);
  if(result.pendingNonce!==undefined){
    // Never read a location back from a mutable result object. Only a
    // previously verified, matching approval earns a private lookup hint.
    const point=result.replacementReceipt?{...result.replacement}:undefined;
    pendingReviews.set(result,{key,hash,nonce:result.pendingNonce,point});
  }
  return result;
}

// A missing transaction may simply have dropped out of a node's pending
// index. Only a proved nonce crossing identifies a block worth inspecting.
async function inspectDropped(provider,pkg,result,pair,check,requested,remembered){
  const {owner,transaction:{chainId}}=pkg;
  const floor=BigInt(pkg.blockNumber),expected=BigInt(result.pendingNonce);
  const {pin,pinHeader}=headerPins();
  pin(floor,pkg.blockHash);
  const read=async tag=>{
    check();
    const h=await request(provider,'eth_getBlockByNumber',[tag,false]);
    check();
    verify(evmHeaderHash(chainId,h)===h.hash && pinHeader(h)>=floor &&
      (tag==='latest' || h.number===tag) && Array.isArray(h.transactions) &&
      h.transactions.length<=4096 && h.transactions.every(validHash) &&
      new Set(h.transactions).size===h.transactions.length && !h.transactions.includes(result.transactionHash));
    pair?.observe(h);
    return h;
  };
  const canonical=(_,height)=>read('0x'+height.toString(16));
  const nonceAt=async h=>{
    const pinned=pinnedReader(provider,h.hash);
    const [value,proof]=await Promise.all([
      pinned('eth_getTransactionCount',owner),pinned('eth_getProof',owner,[])
    ]);
    check();
    const nonce=rpcInteger(value);
    verify(verifyEvmAccountProof(h.stateRoot,owner,proof,{nonce,balance:rpcInteger(proof.balance,256)}));
    return nonce;
  };
  const anchor=async()=>{
    const header=await request(provider,'eth_getBlockByNumber',['0x'+floor.toString(16),false]);
    check();
    verify(rpcInteger(header.number)===floor && header.hash===pkg.blockHash);
  };
  await anchor();
  const head=await read(pair?.common.number??'latest');
  const height=BigInt(head.number),nonce=await nonceAt(head);
  Object.assign(result,{headNumber:String(height),headHash:head.hash,
    accountNonce:String(nonce),nonceConsumed:nonce>expected});
  const point=requested??remembered;
  let child=head,count=nonce,matched,located,crossingParent;
  if(point){
    const at=BigInt(point.blockNumber);
    verify(at<=height);
    located=await canonical(provider,at);
    if(located.hash!==point.blockHash){
      // A remembered block can be orphaned. Start a fresh bounded search;
      // a user-specified mismatch must never silently choose another block.
      verify(!requested);
      result.replacementOrphaned=true;
    }else{
      child=located;
      count=await nonceAt(child);
      verify(count>expected && count<=nonce && rpcInteger(child.timestamp)<=rpcInteger(head.timestamp));
    }
  }
  const targeted=!!point && !result.replacementOrphaned,top=BigInt(child.number);
  for(let n=top;count>expected && n>floor && top-n<(targeted?1n:16n);n--){
    const parent=await canonical(provider,n-1n);
    verify(child.parentHash===parent.hash && rpcInteger(child.timestamp)>=rpcInteger(parent.timestamp));
    const before=await nonceAt(parent);
    verify(before<=count);
    if(before<=expected){
      crossingParent=parent;
      const {findReplacementCall}=await import('./direct-v2-replacement.js');
      const other=await findReplacementCall(provider,child,
        {chainId,from:owner,nonce:'0x'+expected.toString(16)},result.transactionHash,check);
      if(!other)break;
      result.replacement=other.reference;
      const {to,value,data}=pkg.transaction;
      result.replacementMatches=other.to===to && other.value===value && other.input===data;
      if(result.replacementMatches){
        // Use the ordinary mined-approval verifier at the same observation
        // height. No pending history is passed, so a missing receipt cannot
        // start another replacement search or be mistaken for success.
        matched=await inspect(provider,pkg,other.reference.transactionHash,{},
          pair??{common:head,observe:pinHeader},check);
        verify(matched.mined && matched.result.blockHash===other.reference.blockHash &&
          matched.result.blockNumber===other.reference.blockNumber);
        result.replacementReceipt=matched.result;
      }
      break;
    }
    child=parent;
    count=before;
  }
  if(targeted){
    verify(matched && (requested!==undefined || result.replacement.transactionHash===remembered.transactionHash));
  }
  async function recheck(){
    if(matched)await matched.recheck();
    const latest=await read('latest'),end=BigInt(latest.number);
    verify(end>=height && end-height<=16n);
    if(end>height){
      verify(await checkDirectAncestry(chainId,provider,head,end,canonical,check)===latest.hash);
      verify(await nonceAt(latest)===nonce);
      if(matched)verify(await allowance(provider,pkg,latest,check)===matched.result.currentAllowance);
    }
    for(const block of new Set([child,head,located,crossingParent].filter(Boolean))){
      const again=await read(block.number);
      verify(sameExecutionHeader(block,again) && same(block.transactions,again.transactions));
    }
    await anchor();
  }
  return {matched,recheck};
}

async function inspect(provider,pkg,transactionHash,{previous,pending,requested,remembered},pair,check){
  const {chainKey,transaction,owner,spender,token,amount}=pkg,{chainId}=transaction;
  const network=async()=>verify(await request(provider,'eth_chainId')===chainId);
  const read=()=>Promise.all([request(provider,'eth_getTransactionByHash',[transactionHash]),
    request(provider,'eth_getTransactionReceipt',[transactionHash])]);
  const blockAt=(tag,full=false)=>request(provider,'eth_getBlockByNumber',[tag,full]);
  await network();
  check();
  const [tx,r]=await read();
  check();
  if(requested)verify(pending!==undefined && tx===null && r===null);
  const wire=tx===null?null:signedCall(tx,transaction,transactionHash);
  const prior=previous?await priorBlock(blockAt,previous,pkg,transactionHash):null;
  if(pair && prior)pair.observe(prior);
  const reorg=!!prior && prior.hash!==previous.blockHash;
  if(prior){
    check();
    if(r?.blockNumber===prior.number){
      verify(r.blockHash===prior.hash && prior.transactions[Number(rpcInteger(r.transactionIndex))]===transactionHash);
    }else if(reorg){
      verify(!prior.transactions.includes(transactionHash));
    }else verify(r===null);
  }
  const result={transactionHash,chainKey,reorg};
  let mined=null,dropped;
  if(r===null){
    verify(tx===null || (tx.blockHash===null && tx.blockNumber===null && tx.transactionIndex===null));
    result.status=reorg?'REORGED':tx===null?'UNSEEN':'PENDING';
    if(!previous && tx!==null) result.pendingNonce=String(rpcInteger(tx.nonce));
    if(pending!==undefined && tx===null){
      result.pendingNonce=pending;
      dropped=await inspectDropped(provider,pkg,result,pair,check,requested,remembered);
    }
  }else{
    verify(tx && r.transactionHash===transactionHash && r.contractAddress===null &&
      r.from===owner && r.to===token && r.type===tx.type && validHash(r.blockHash) &&
      ['blockHash','blockNumber','transactionIndex'].every(k=>r[k]===tx[k]));
    const height=rpcInteger(r.blockNumber),index=Number(rpcInteger(r.transactionIndex));
    const reviewed=BigInt(pkg.blockNumber);
    verify(height>reviewed && index<4096);
    const block=await blockAt(r.blockNumber);
    if(pair)pair.observe(block);
    mined=block;
    verify(block.number===r.blockNumber && block.hash===r.blockHash &&
      (height===reviewed+1n)===(block.parentHash===pkg.blockHash) && Array.isArray(block.transactions) &&
      block.transactions.length<=4096 && block.transactions[index]===transactionHash);
    if(prior){
      const oldHeight=BigInt(prior.number);
      verify((height===oldHeight+1n)===(block.parentHash===prior.hash) &&
        (oldHeight===height+1n)===(prior.parentHash===block.hash));
    }
    check();
    const [fullBlock,rows]=await Promise.all([blockAt(block.number,true),readV3BlockReceipts(provider,block,check)]);
    checkEvmBlockReceipts(block,rows,r,index);
    verify(directReceiptFields.every(k=>Object.hasOwn(r,k)===Object.hasOwn(rows[index],k) && r[k]===rows[index][k]));
    await checkInclusion({chainId,block,fullBlock,rows,index,signedHex:wire},check);
    check();
    checkRouterUpgrades(chainKey,[token],rows);
    const success=r.status==='0x1';
    if(success){
      const [event]=r.logs;
      verify(r.logs.length===1 && event.address===token && event.data==='0x'+word(amount) &&
        same(event.topics,[topic,'0x'+word(owner),'0x'+word(spender)]));
    }else verify(r.status==='0x0' && r.logs.length===0);

    // A later transaction can consume or replace this allowance, even in
    // the same block. Keep actual state separate from the Approval event.
    const head=pair?.common??await blockAt('latest'),number=rpcInteger(head.number);
    verify(number>=height && (!prior || number>=BigInt(prior.number)) &&
      validHash(head.hash) && evmHeaderHash(chainId,head)===head.hash &&
      (number===height)===(head.hash===block.hash) && (number===height+1n)===(head.parentHash===block.hash));
    check();
    const blockAllowance=await allowance(provider,pkg,block,check);
    const currentAllowance=number===height?blockAllowance:await allowance(provider,pkg,head,check);
    const canonical=await blockAt(block.number);
    verify(sameExecutionHeader(block,canonical));
    if(number!==height)verify(sameExecutionHeader(head,await blockAt(head.number)));
    Object.assign(result,{status:success?'SUCCESS':'REVERTED',blockNumber:String(height),blockHash:block.hash,
      transactionIndex:String(index),
      headNumber:String(number),headHash:head.hash,blockAllowance,currentAllowance,
      allowanceChanged:blockAllowance!==amount || currentAllowance!==amount,
      ...fees(tx,r,block,fullBlock.transactions[0],wire,chainId)});
  }
  async function recheck(){
    check();
    if(dropped)await dropped.recheck();
    const [lastTx,lastReceipt]=await read();
    verify(same(tx,lastTx) && same(r,lastReceipt));
    if(prior){
      check();
      const last=await priorBlock(blockAt,previous,pkg,transactionHash);
      verify(sameExecutionHeader(prior,last) && same(prior.transactions,last.transactions));
    }
    await network();
  }
  if(pair)return {result,mined:dropped?.matched?.mined??mined,recheck,seen:tx!==null,prior:prior?.transactions,
    receipt:dropped?.matched?.receipt??receiptIdentity(r,directReceiptFields)};
  await recheck();
  return result;
}

export async function reviewApprovalReceipt(provider,pkg,hash,current,previous=null){
  return review(provider,pkg,hash,current,previous,false);
}

// Each node proves inclusion and reads allowance at the same pinned head.
// Never combine an execution result from one fork with allowance from another.
async function inspectPair(providers,pkg,hash,history,finalized,check){
  const {previous}=history;
  const chainId=pkg.transaction.chainId;
  const {pinHeader,pin}=headerPins();
  const anchorHeight=BigInt(pkg.blockNumber);
  // Genesis predates modern execution headers. Compare its identity, not
  // its fork-specific RLP. The saved review hash must also remain canonical.
  async function references(p){
    check();
    const [chain,origin,anchor]=await Promise.all([
      request(p,'eth_chainId'),request(p,'eth_getBlockByNumber',['0x0',false]),
      request(p,'eth_getBlockByNumber',['0x'+anchorHeight.toString(16),false])
    ]);
    check();
    verify(chain===chainId && origin.number==='0x0' && validHash(origin.hash) &&
      rpcInteger(anchor.number)===anchorHeight && anchor.hash===pkg.blockHash &&
      origin.hash!==anchor.hash && origin.hash!==pkg.quoteBlockHash);
    pin(0n,origin.hash);
    pin(anchorHeight,anchor.hash);
  }
  function observe(header){
    verify(evmHeaderHash(chainId,header)===header.hash);
    return pinHeader(header);
  }
  async function header(provider,tag){
    check();
    const block=await request(provider,'eth_getBlockByNumber',[tag,false]);
    check();
    observe(block);
    return block;
  }
  async function canonical(provider,n){
    const block=await header(provider,'0x'+n.toString(16));
    verify(BigInt(block.number)===n);
    return block;
  }
  const lower=([a,b])=>BigInt(a.number)<=BigInt(b.number)?a:b;
  const heads=await Promise.all(providers.map(async p=>{
    await references(p);
    return header(p,'latest');
  }));
  const common=lower(heads),low=BigInt(common.number);
  verify(low>=anchorHeight && (!previous || low>=BigInt(previous.blockNumber)) &&
    heads.every(h=>BigInt(h.number)-low<=16n));
  const pair={common,observe};
  const [left,right]=await Promise.all(providers.map(async p=>{
    await canonical(p,low);
    return inspect(p,pkg,hash,history,pair,check);
  }));
  check();
  verify(left.seen===right.seen && left.receipt===right.receipt &&
    (!previous || same(left.prior,right.prior)) && same(left.result,right.result));
  const {result,mined}=left;
  const tags=mined && finalized?await Promise.all(providers.map(p=>header(p,'finalized'))):null;
  const checkpoint=tags?lower(tags):null;
  const inclusion=mined?BigInt(mined.number):null;
  // Verify all links in both directions, including when the lower reported
  // finalized tag predates inclusion. Height alone never establishes coverage.
  async function walk(p,a,b,limit){
    const first=lower([a,b]),last=first===a?b:a,end=BigInt(last.number);
    verify(end-BigInt(first.number)<=limit);
    verify(await checkDirectAncestry(chainId,p,first,end,canonical,check)===last.hash);
  }
  await Promise.all(providers.map(async(p,i)=>{
    let lastTag=null;
    if(tags){
      await walk(p,mined,tags[i],32n);
      await canonical(p,BigInt(checkpoint.number));
      lastTag=await header(p,'finalized');
      verify(BigInt(lastTag.number)>=BigInt(tags[i].number) && BigInt(lastTag.number)<=inclusion+32n);
      await walk(p,tags[i],lastTag,32n);
      await canonical(p,BigInt(tags[i].number));
    }
    const latest=await header(p,'latest'),end=BigInt(latest.number);
    verify(end>=BigInt(heads[i].number) && (!lastTag || end>=BigInt(lastTag.number)));
    await walk(p,common,latest,16n);
    if(mined){
      // A newer head may already have consumed the shared allowance.
      if(end>low)verify(await allowance(p,pkg,latest,check)===(result.replacementReceipt??result).currentAllowance);
      await canonical(p,inclusion);
    }
    await canonical(p,low);
    await references(p);
    await (i===0?left:right).recheck();
  }));
  return {...result,witness:true,headNumber:String(low),headHash:common.hash,
    coverage:checkpoint?(BigInt(checkpoint.number)>=inclusion?'COVERED':'NOT_COVERED'):null,
    checkpoint:checkpoint?{number:String(BigInt(checkpoint.number)),hash:checkpoint.hash}:null};
}

export async function reviewApprovalWitness(primary,witness,pkg,hash,current,previous=null,finalized=false,replacementPoint=null){
  verify(typeof finalized==='boolean' && primary!==witness &&
    [primary,witness].every(p=>typeof p?.request==='function'));
  return review([primary,witness],pkg,hash,current,previous,true,finalized,replacementPoint);
}
