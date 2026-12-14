import {keccak256,v3WireHash} from './keccak.js';
import {directTokenVersion,directV2AllowanceMatches} from './model.js?v=direct-v2-allowance';
import {checkEvmBlockReceipts} from './evm-wallet.js';
import {checkedType2Fee,checkedRepricedType2Fee} from './router02-receipt.js';
import {opFeeFields} from './v3-op-fees.js';
import {directOpCharges} from './direct-v2-op-fees.js';
import {evmHeaderHash} from './evm-block-roots.js';
import {checkInclusion} from './evm-block-transactions.js';
import {verifyEvmAccountProof,verifyEvmContractProof,verifyEvmStorageProof,verifiedStorageWords,
  fiatPointer as pointer,proveImplementation} from './evm-account-proof.js?v=direct-v2-proxy';

const topic=text=>keccak256('0x'+Array.from(text,c=>c.charCodeAt(0).toString(16)).join(''));
const transfer=topic('Transfer(address,address,uint256)');
const approval=topic('Approval(address,address,uint256)');
const fees=topic('Fees(address,uint256,uint256)');
const upgraded=topic('Upgraded(address)');
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const indexed=a=>'0x'+word(a);
const address=a=>typeof a==='string' && /^0x[0-9a-f]{40}$/.test(a) && BigInt(a)!==0n;
const max=(1n<<256n)-1n;
function verify(ok){
  if(!ok)throw Error('DirectV2 交易、回执、费用或余额不一致。');
}
function integer(value,bits=256){
  verify(typeof value==='string' && value.length<=bits/4+2 && /^0x(?:0|[1-9a-f][0-9a-f]*)$/.test(value));
  return BigInt(value);
}

function checkTokenRuntime(chainId,token,codeHash){
  const version=directTokenVersion('evm:'+integer(chainId,64),token,codeHash);
  verify(version!==null);
  return version;
}

export async function checkDirectTokenVersion(chainId,token,code,stateRoot,pinned,check){
  const codeHash=v3WireHash(code);
  const version=checkTokenRuntime(chainId,token,codeHash);
  if(!version?.implementation)return codeHash;
  const [runtime]=await Promise.all([
    pinned('eth_getCode',version.implementation),proveImplementation(version,stateRoot,pinned,check)
  ]);
  check();
  verify(v3WireHash(runtime)===version.implementationCode);
  return codeHash;
}

// eth_getProof takes physical keys; the storage trie hashes those keys again.
const mappingSlot=(owner,slot)=>keccak256('0x'+word(owner)+word(slot));

// Standalone approval files carry no trusted pool configuration. Only a
// recorded deployment can identify the allowance slot on these networks.
export async function directApprovalKey(pkg,codeHash,stateRoot,pinned,check){
  const {chainKey,token,owner,spender}=pkg;
  const version=directTokenVersion(chainKey,token,codeHash);
  verify(version && version.hash===codeHash);
  if(version.implementation)await proveImplementation(version,stateRoot,pinned,check);
  return mappingSlot(spender,mappingSlot(owner,version.allowanceSlot));
}

function tokenLayout(chainId,token,meta,codeHash){
  const layouts=meta.tokenStorageLayouts,layout=layouts?.[token];
  verify(layout && Object.keys(layouts).length===2 && Object.keys(layout).length===3 &&
    layout.codeSha256===meta.tokenCodeSha256[token]);
  const {balanceSlot,allowanceSlot}=layout;
  verify(balanceSlot!==allowanceSlot && [balanceSlot,allowanceSlot].every(n=>
    Number.isInteger(n) && n>=0 && n<=0xffffffff));
  const version=checkTokenRuntime(chainId,token,codeHash);
  verify(version===directTokenVersion('evm:'+integer(chainId,64),token,layout.codeSha256));
  if(version)verify(balanceSlot===version.balanceSlot && allowanceSlot===version.allowanceSlot);
  return {balanceSlot,allowanceSlot,version};
}

// Preflight needs only the two funding slots. The proxy pointer and its
// implementation are proved separately by checkDirectTokenVersion at this root.
export async function checkDirectFunding(tx,fields,meta,root,codeHashes,state,pinned,check){
  const {chainId}=tx,{sellToken,buyToken}=fields;
  const sellHash=codeHashes.get(sellToken);
  const layout=tokenLayout(chainId,sellToken,meta,sellHash);
  tokenLayout(chainId,buyToken,meta,codeHashes.get(buyToken));
  return proveFunding(tx,sellToken,sellHash,layout,root,state,pinned,check);
}

export function checkBaseTokenFunding(tx,sellToken,sellHash,root,state,pinned,check){
  const version=checkTokenRuntime(tx.chainId,sellToken,sellHash);
  verify(tx.chainId==='0x2105' && version && version.hash===sellHash);
  const {balanceSlot,allowanceSlot}=version;
  return proveFunding(tx,sellToken,sellHash,{balanceSlot,allowanceSlot,version},root,state,pinned,check);
}

async function proveFunding({from,to},sellToken,sellHash,layout,root,state,pinned,check){
  const {balanceSlot,allowanceSlot,version}=layout;
  const balanceKey=mappingSlot(from,balanceSlot);
  const allowanceKey=mappingSlot(to,mappingSlot(from,allowanceSlot));
  const [payer,token]=await Promise.all([
    pinned('eth_getProof',from,[]),
    pinned('eth_getProof',sellToken,[balanceKey,allowanceKey])
  ]);
  check();
  verify(verifyEvmAccountProof(root,from,payer,state));
  // A blacklisted FiatTokenV2_2 payer cannot transfer. Its high balance bit
  // must be clear, so compare the full word, including that bit.
  if(version?.implementation)verify(state.sell<1n<<255n);
  verify(verifyEvmStorageProof(root,sellToken,token,sellHash,
    new Map([[balanceKey,state.sell],[allowanceKey,state.allowance]])));
}

export async function checkTokenStorage(p,binding,meta,stateRoot,state,getProof,check){
  const {sellToken,buyToken,caller,recipient}=binding;
  const executor=p.executor.target;
  await Promise.all([sellToken,buyToken].map(async token=>{
    const sell=token===sellToken,slots=new Map(),balances=new Set();
    const codeHash=sell?state.sellCodeHash:state.buyCodeHash;
    const {balanceSlot,allowanceSlot,version}=tokenLayout(p.transaction.chainId,token,meta,codeHash);
    const {implementation,implementationCode}=version??{};
    function expect(key,value){
      verify(!slots.has(key) || slots.get(key)===value);
      slots.set(key,value);
    }
    function balance(owner,value){
      const key=mappingSlot(owner,balanceSlot);
      expect(key,value);
      balances.add(key);
    }
    balance(sell?caller:recipient,sell?state.sell:state.buy);
    balance(executor,sell?state.heldIn:state.heldOut);
    balance(p.poolId,sell?state.poolIn:state.poolOut);
    if(sell){
      expect(mappingSlot(executor,mappingSlot(caller,allowanceSlot)),state.allowance);
      if(p.opFees)balance(state.feeRecipient,state.feeBalance);
    }
    if(implementation)expect(pointer,BigInt(implementation));
    const [proof,logic]=await Promise.all([
      getProof(token,[...slots.keys()]),implementation?getProof(implementation,[]):null
    ]);
    check();
    if(!implementation){
      verify(verifyEvmStorageProof(stateRoot,token,proof,codeHash,slots)===true);
      return;
    }
    verify(verifyEvmContractProof(stateRoot,implementation,logic,implementationCode)===true);
    const words=verifiedStorageWords(stateRoot,token,proof,codeHash,new Set(slots.keys()));
    for(const [key,raw] of words){
      // FiatTokenV2_2 reserves bit 255 for the blacklist flag only in balances.
      verify((balances.has(key)?BigInt.asUintN(255,raw):raw)===slots.get(key));
    }
  }));
}

export const directReceiptFields=Object.freeze([...opFeeFields,'logsBloom']);

// Compare the receipt against the inclusion block's L1 information before
// checking the payer's native balance delta and the separate reserves.
function networkFees(p,r,target,execution,before,after,pancake,block,signedHex,deposit,replacement){
  verify(directReceiptFields.every(k=>Object.hasOwn(r,k)===Object.hasOwn(target,k) && r[k]===target[k]));
  // Repricing changes the signed execution reserve only. Keep both OP
  // limits and recompute the data charge from the actual included bytes.
  let reserve=replacement?BigInt(replacement.gas)*BigInt(replacement.maxFeePerGas):BigInt(p.maxNetworkFee);
  let l1=0n,operator=0n;
  if(pancake){
    verify(p.opFees===null && opFeeFields.every(k=>!Object.hasOwn(r,k)));
  }else{
    const charges=directOpCharges(p.transaction.chainId,block.timestamp,signedHex,r,after.operatorOracleFee,block,deposit);
    verify(charges.attributesTransactionHash===deposit.hash);
    ({l1,operator}=charges);
    const l1Limit=BigInt(p.opFees.l1_fee_upper_bound),operatorLimit=BigInt(p.opFees.operator_fee);
    verify(l1<=l1Limit && operator<=operatorLimit);
    if(replacement) reserve+=l1Limit+operatorLimit;
  }
  const total=execution+l1+operator;
  verify(total<=reserve && before.balance-after.balance===total);
  return {feeWei:String(total),executionFeeWei:String(execution),l1FeeWei:String(l1),operatorFeeWei:String(operator)};
}

function checkEvents(logs,p,b,trade,balances,allowance){
  const {sellToken,buyToken,caller,recipient}=b;
  const pair=p.poolId,executor=p.executor.target;
  const {spent,received,poolFee,pancake,forward,feeRecipient}=trade;
  const ordered=(a,b)=>forward?[a,b]:[b,a];
  let i=0;
  function event(contract,signature,accounts,values){
    const log=logs[i++];
    verify(log?.address===contract && log.topics.length===accounts.length+1 && log.topics[0]===signature &&
      accounts.every((a,j)=>log.topics[j+1]===indexed(a)) && log.data==='0x'+values.map(word).join(''));
  }
  const version=checkTokenRuntime(p.transaction.chainId,sellToken,p.allowancePolicy.code_sha256);
  if(!version && logs[0]?.topics[0]===approval){
    event(sellToken,approval,[caller,executor],[allowance]);
  }
  event(sellToken,transfer,[caller,pair],[spent]);
  if(version?.approvalAfterTransfer)event(sellToken,approval,[caller,executor],[allowance]);
  event(buyToken,transfer,[pair,recipient],[received]);
  if(poolFee>0n){
    event(sellToken,transfer,[pair,feeRecipient],[poolFee]);
    event(pair,fees,[executor],ordered(poolFee,0n));
  }
  const {poolIn,poolOut}=balances;
  verify(poolOut>0n && poolIn>spent-poolFee);
  const prior=(poolIn-spent+poolFee)*(poolOut+received);
  if(pancake){
    verify(poolIn<1n<<112n && poolOut<1n<<112n && (poolIn*10000n-spent*25n)*poolOut>=prior*10000n);
  }else verify(poolIn*poolOut>=prior);
  event(pair,topic(pancake?'Sync(uint112,uint112)':'Sync(uint256,uint256)'),[],ordered(poolIn,poolOut));
  const swap=pancake?'Swap(address,uint256,uint256,uint256,uint256,address)':
    'Swap(address,address,uint256,uint256,uint256,uint256)';
  event(pair,topic(swap),[executor,recipient],[...ordered(spent,0n),...ordered(0n,received)]);
  verify(i===logs.length);
}

// Replay only the relevant ERC-20 balances, in block order. Sync refers
// to the target transaction's post-state, not the end of the block.
function checkBalances(p,b,trade,rows,index,before,after){
  const {sellToken,buyToken,caller,recipient}=b;
  const pair=p.poolId,executor=p.executor.target;
  const accounts=[[sellToken,caller,'sell'],[buyToken,recipient,'buy'],
    [sellToken,executor,'heldIn'],[buyToken,executor,'heldOut'],[sellToken,pair,'poolIn'],[buyToken,pair,'poolOut']];
  if(!trade.pancake)accounts.push([sellToken,trade.feeRecipient,'feeBalance']);
  const tracked=new Map(accounts.map(([token,a,key])=>[token+indexed(a),key]));
  verify(tracked.size===accounts.length);
  const balances={...before};
  function update(key,delta){
    if(key===undefined)return;
    balances[key]+=delta;
    verify(balances[key]>=0n && balances[key]<=max);
  }
  for(const [i,row] of rows.entries()){
    verify(address(row.from) && (i===index || row.from!==caller));
    for(const {address:token,topics,data} of row.logs){
      if(token!==sellToken && token!==buyToken)continue;
      if(i!==index && token===sellToken && topics[0]===approval){
        verify(topics.length===3 && !(topics[1]===indexed(caller) && topics[2]===indexed(executor)));
      }
      if(topics[0]!==transfer)continue;
      verify(topics.length===3 && topics.slice(1).every(t=>/^0x0{24}[0-9a-f]{40}$/.test(t)) &&
        /^0x[0-9a-f]{64}$/.test(data));
      update(tracked.get(token+topics[1]),-BigInt(data));
      update(tracked.get(token+topics[2]),BigInt(data));
    }
    if(i===index && row.status==='0x1')checkEvents(row.logs,p,b,trade,balances,after.allowance);
  }
  verify(accounts.every(([,,key])=>balances[key]===after[key]));
}

// The caller supplies a locally verified preparation, the canonical block
// as observed by its RPC and two snapshots pinned to the adjacent hashes.
export async function reviewDirectV2Block(p,q,hash,observation,check){
  return reviewBlock(p,q,hash,observation,check,false);
}

export async function reviewRepricedDirectV2Block(p,q,hash,observation,check){
  return reviewBlock(p,q,hash,observation,check,true);
}

async function reviewBlock(p,q,hash,observation,check,repriced){
  const {tx,receipt,parent,mined:block,rows,before,after,deposit,fullBlock,parentProof,minedProof}=observation;
  const t=p.transaction,b=q.executionBinding,exactOut=q.kind==='EXACT_OUT',pancake=q.chainKey==='evm:56';
  const {sellToken,buyToken,caller,recipient}=b;
  const {tokens,edges}=q.routes[0].path??q.routes[0],edge=edges[0];
  const protocol={'evm:56':'pancake-v2','evm:10':'velodrome-v2-volatile','evm:8453':'aerodrome-v2-volatile'}[q.chainKey];
  verify(p.executionAdapterVersion==='direct-v2/1' && p.quoteId===q.quoteId && p.planHash===q.planHash &&
    p.executionBindingHash===q.executionBindingHash && p.quoteKind===q.kind && (exactOut || q.kind==='EXACT_IN') &&
    q.chainKey==='evm:'+integer(t.chainId,64) && protocol && edge.protocol===protocol &&
    q.routes.length===1 && edges.length===1 && edge.pool_id===p.poolId && typeof edge.zero_for_one==='boolean' &&
    tokens.length===2 && tokens[0]===sellToken && tokens[1]===buyToken && edge.to===buyToken &&
    t.from===caller && t.to===p.executor.target && p.caller===caller && p.recipient===recipient &&
    [caller,recipient,sellToken,buyToken,p.poolId,t.to].every(address));
  const budget=BigInt(p.inputBudget),limit=BigInt(p.inputLimit),input=BigInt(p.requiredInput),output=BigInt(p.grossBuyAmount);
  const deadline=(BigInt(q.validity.expiresAtMs)-1n)/1000n;
  verify(input>0n && output>0n && input<=limit && input<=budget && p.requiredInput===q.consumedIn &&
    p.grossBuyAmount===q.grossBuyAmount && p.inputBudget===(exactOut?q.inputBudget:q.sellAmount) &&
    p.inputLimit===(exactOut?q.maxSellAmount:q.sellAmount) && (exactOut?output===BigInt(q.buyAmount):output>=BigInt(q.minBuyAmount)) &&
    t.data==='0x8fa8cf48'+[p.poolId,sellToken,buyToken,recipient,input,output,deadline].map(word).join(''));
  let signedHex;
  const verifyFee=repriced?checkedRepricedType2Fee:checkedType2Fee;
  const execution=await verifyFee(p,hash,tx,receipt,block,wire=>{signedHex=wire;});
  const index=Number(integer(receipt.transactionIndex,64));
  checkEvmBlockReceipts(block,rows,receipt,index);
  // The inclusion header commits to the previous state through its parent
  // hash. Bind both native balances even when the swap itself reverted.
  verify(parent.hash===block.parentHash && evmHeaderHash(t.chainId,parent)===parent.hash);
  verify(verifyEvmAccountProof(parent.stateRoot,caller,parentProof,before)===true &&
    verifyEvmAccountProof(block.stateRoot,caller,minedProof,after)===true);
  await checkInclusion({chainId:t.chainId,block,fullBlock,rows,index,signedHex},check);
  check();
  // A temporary upgrade followed by a rollback can leave both endpoint
  // proofs unchanged. Check the authenticated receipts of all transactions.
  for(const token of tokens){
    const hash=token===sellToken?before.sellCodeHash:before.buyCodeHash;
    if(checkTokenRuntime(t.chainId,token,hash)?.implementation)
      verify(!rows.some(row=>row.logs.some(log=>log.address===token && log.topics[0]===upgraded)));
  }
  if(!pancake){
    // checkEvmBlockReceipts binds all receipt positions to block.transactions.
    const first=rows[0];
    verify(index>0 && first.status==='0x1' && first.type==='0x7e' && first.contractAddress===null &&
      first.transactionHash===deposit?.hash && first.from===deposit.from && first.to===deposit.to);
  }
  const fields=['balance','nonce','allowance','sell','buy','poolIn','poolOut','heldIn','heldOut'];
  const {feeRecipient,feeBps}=before;
  if(!pancake){
    fields.push('feeBalance','feeBps');
    verify(address(feeRecipient) && ![caller,recipient,sellToken,buyToken,p.poolId,t.to].includes(feeRecipient) &&
      feeRecipient===after.feeRecipient && feeBps===after.feeBps && feeBps<10000n);
  }
  for(const state of [before,after]){
    verify(fields.every(k=>typeof state[k]==='bigint' && state[k]>=0n && state[k]<=max) && state.nonce<1n<<64n);
  }
  verify(before.nonce===integer(t.nonce,64) && after.nonce===before.nonce+1n);
  const charges=networkFees(p,receipt,rows[index],execution,before,after,pancake,block,signedHex,deposit,repriced?tx:null);
  const success=receipt.status==='0x1',spent=success?input:0n,received=success?output:0n;
  if(success)verify(integer(block.timestamp,64)<=deadline);
  const preserve=p.allowancePolicy.mode==='PRESERVE_MAX' && before.allowance===max;
  verify(['DECREMENT','PRESERVE_MAX'].includes(p.allowancePolicy.mode) &&
    directV2AllowanceMatches(q.chainKey,sellToken,before.allowance,p.allowancePolicy.mode,p.allowancePolicy.code_sha256) &&
    after.allowance===(preserve?max:before.allowance-spent));
  const poolFee=pancake?0n:spent*feeBps/10000n;
  checkBalances(p,b,{spent,received,poolFee,pancake,forward:edge.zero_for_one,feeRecipient},rows,index,before,after);
  return {status:success?'SUCCESS':'REVERTED',spent:String(spent),received:String(received),unusedInput:String(budget-spent),
    transactionsRoot:block.transactionsRoot,receiptsRoot:block.receiptsRoot,
    parentStateRoot:parent.stateRoot,stateRoot:block.stateRoot,
    ...(repriced && {inputLimit:p.inputLimit,originalMaxNetworkFee:p.maxNetworkFee,
      maxFeePerGas:String(BigInt(tx.maxFeePerGas)),maxPriorityFeePerGas:String(BigInt(tx.maxPriorityFeePerGas))}),
    ...(!pancake && {attributesTransactionHash:deposit.hash,attributesSourceHash:deposit.sourceHash}),
    ...charges,poolFee:String(poolFee),remainingAllowance:String(after.allowance),amounts:success?[String(spent),String(received)]:[],
    transactionIndex:String(index),transactionCount:rows.length};
}
