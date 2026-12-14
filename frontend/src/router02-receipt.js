import {keccak256} from './keccak.js';
import {verifyPreparedSigner,v3ReceiptWire,v3SigningWire} from './model.js';
import {verifyEvmSigner} from './evm-signer.js';
import {checkEvmBlockReceipts,checkEvmBlockBalances} from './evm-wallet.js';

const topic=text=>keccak256('0x'+Array.from(text,c=>c.charCodeAt(0).toString(16)).join(''));
const transfer=topic('Transfer(address,address,uint256)');
const sync=topic('Sync(uint112,uint112)');
const swap=topic('Swap(address,uint256,uint256,uint256,uint256,address)');
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const address=a=>typeof a==='string' && /^0x[0-9a-f]{40}$/.test(a) && BigInt(a)!==0n;
const digest=h=>typeof h==='string' && /^0x[0-9a-f]{64}$/.test(h) && BigInt(h)!==0n;
function verify(ok){
  if(!ok)throw Error('Router02 交易、回执或兑换金额不一致。');
}
function integer(value,bits=64){
  verify(typeof value==='string' && value.length<=bits/4+2 && /^0x(?:0|[1-9a-f][0-9a-f]*)$/.test(value));
  return BigInt(value);
}

// The caller supplies a previously verified preparation and signed hash.
// Reconstruct the signed bytes, including the access list and fee caps.
export async function checkedType2Fee(p,hash,tx,r,block,observeWire){
  return checkFee(p,hash,tx,r,block,observeWire,false);
}

export async function checkedRepricedType2Fee(p,hash,tx,r,block,observeWire){
  return checkFee(p,hash,tx,r,block,observeWire,true);
}

async function checkFee(p,hash,tx,r,block,observeWire,feeReplacement){
  const t=p.transaction;
  const index=integer(r.transactionIndex),height=integer(block.number);
  verify(digest(hash) && digest(block.hash) && height>0n && Array.isArray(block.transactions) &&
    block.transactions.length<=4096 && block.transactions.every(digest) &&
    new Set(block.transactions).size===block.transactions.length && block.transactions[Number(index)]===hash);
  verify([tx,r].every(x=>x.type==='0x2' && x.from===t.from && x.to===t.to &&
    x.blockHash===block.hash && x.blockNumber===block.number && x.transactionIndex===r.transactionIndex) &&
    r.transactionHash===hash && tx.hash===hash && r.contractAddress===null && ['0x0','0x1'].includes(r.status));
  const feesChanged=tx.maxFeePerGas!==t.maxFeePerGas || tx.maxPriorityFeePerGas!==t.maxPriorityFeePerGas;
  verify(feesChanged===feeReplacement &&
    ['type','chainId','nonce','gas','value'].every(k=>tx[k]===t[k]) &&
    tx.value==='0x0' && tx.input===t.data && (tx.data==null || tx.data===t.data) &&
    Array.isArray(tx.accessList) && !tx.accessList.length && tx.authorizationList==null &&
    tx.blobVersionedHashes==null && tx.maxFeePerBlobGas==null);
  const cap=integer(tx.maxFeePerGas,256),tip=integer(tx.maxPriorityFeePerGas,256),base=integer(block.baseFeePerGas,256);
  const effective=base+tip<cap?base+tip:cap;
  const used=integer(r.gasUsed),cumulative=integer(r.cumulativeGasUsed),total=integer(block.gasUsed);
  verify(base<=cap && tip<=cap && integer(r.effectiveGasPrice,256)===effective && integer(tx.gasPrice,256)===effective &&
    used>=21000n && used<=integer(t.gas) && used<=cumulative && cumulative<=total && total<=integer(block.gasLimit) &&
    (index===0n)===(cumulative===used) && (Number(index)===block.transactions.length-1)===(cumulative===total));
  const v=integer(tx.v);
  verify(v<=1n && (tx.yParity==null || integer(tx.yParity)===v) &&
    [tx.r,tx.s].every(x=>typeof x==='string' && /^0x[0-9a-f]{1,64}$/.test(x)));
  const envelope={transaction:t,transactionContext:{chain_id:t.chainId,nonce:t.nonce,gas_limit:t.gas,
    gas_price:tx.maxFeePerGas,max_priority_fee_per_gas:tx.maxPriorityFeePerGas}};
  const wire=v3ReceiptWire(envelope,v,tx.r,tx.s);
  if(feeReplacement){
    // Only the replacement's own signature can authorize its new fee caps.
    // Never treat it as a signature over the original preparation.
    verify(p.ready===true && keccak256(wire)===hash);
    verifyEvmSigner(v3SigningWire(envelope),t.from,v,BigInt(tx.r),BigInt(tx.s));
  }else await verifyPreparedSigner(p,hash,wire);
  if(observeWire) observeWire(wire);
  return used*effective;
}

// Standard V2 sends the first payment to the first pair. Each pair sends
// directly to the next pair (or recipient), then emits Sync followed by Swap.
function amountsFromLogs(r,router,caller,recipient,tokens,edges,exactOut){
  verify(Array.isArray(r.logs) && r.logs.length===1+3*edges.length);
  const first=integer(r.logs[0].logIndex);
  if(r.transactionIndex==='0x0')verify(first===0n);
  function event(i,contract,signature,topics,size){
    const row=r.logs[i];
    verify(row.address===contract && row.blockHash===r.blockHash && row.blockNumber===r.blockNumber &&
      row.transactionHash===r.transactionHash && row.transactionIndex===r.transactionIndex &&
      (row.removed===false || row.removed===undefined) && integer(row.logIndex)===first+BigInt(i) &&
      Array.isArray(row.topics) && row.topics.length===topics.length+1 && row.topics[0]===signature &&
      topics.every((value,j)=>row.topics[j+1]==='0x'+word(value)) &&
      typeof row.data==='string' && row.data.length===2+64*size && /^0x[0-9a-f]+$/.test(row.data));
    return row.data.slice(2).match(/.{64}/g).map(x=>BigInt('0x'+x));
  }
  const amounts=event(0,tokens[0],transfer,[caller,edges[0].pool_id],1);
  for(const [i,edge] of edges.entries()){
    const pool=edge.pool_id,to=edges[i+1]?.pool_id??recipient;
    const [out]=event(3*i+1,tokens[i+1],transfer,[pool,to],1);
    const reserves=event(3*i+2,pool,sync,[],2);
    const values=event(3*i+3,pool,swap,[router,to],4);
    const side=edge.zero_for_one?0:1,input=amounts[i];
    verify(input>0n && out>0n && values[side]===input && values[1-side]===0n &&
      values[2+side]===0n && values[3-side]===out);
    // Reconstruct reserves immediately before this hop, not the quote's
    // possibly stale snapshot. Only the standard 0.3% V2 formula applies.
    const x=reserves[side]-input,y=reserves[1-side]+out;
    verify(x>0n && reserves[1-side]>0n && reserves[side]<(1n<<112n) && y<(1n<<112n));
    verify(exactOut?input===x*out*1000n/((y-out)*997n)+1n:out===input*997n*y/(x*1000n+input*997n));
    amounts.push(out);
  }
  return amounts;
}

// Checks the signed transaction and events. Canonical chain membership and
// balance deltas must still be checked independently by the caller.
export async function reviewRouter02Receipt(p,q,hash,tx,r,block,observeWire){
  return reviewReceipt(p,q,hash,tx,r,block,observeWire,false);
}

async function reviewReceipt(p,q,hash,tx,r,block,observeWire,feeReplacement){
  const t=p.transaction,b=q.executionBinding,exactOut=q.kind==='EXACT_OUT';
  verify(p.executionAdapterVersion==='uniswap-v2-router02/1.1.0-beta.0' && p.quoteId===q.quoteId &&
    p.quoteKind===q.kind && p.planHash===q.planHash && p.executionBindingHash===q.executionBindingHash &&
    q.routes.length===1 && (exactOut || q.kind==='EXACT_IN') && t.from===b.caller &&
    t.to===p.binding.executor.target && q.chainKey==='evm:'+integer(t.chainId) &&
    [t.from,t.to,b.recipient].every(address));
  const {edges,tokens}=q.routes[0].path??q.routes[0];
  verify(edges.length>0 && edges.length<=8 && tokens.length===edges.length+1 && tokens.every(address) &&
    tokens[0]===b.sellToken && tokens.at(-1)===b.buyToken && new Set(edges.map(e=>e.pool_id)).size===edges.length &&
    p.binding.touched_pool_ids.length===edges.length && edges.every((e,i)=>address(e.pool_id) &&
      ['uniswap-v2','uniswap-v2-complete'].includes(e.protocol) && e.pool_id===p.binding.touched_pool_ids[i] &&
      e.pool_id===b.steps[i].poolId && e.to===tokens[i+1] && e.zero_for_one===(tokens[i]<tokens[i+1])));
  const limit=BigInt(p.inputLimit),minimum=BigInt(q.minBuyAmount);
  const deadline=BigInt(q.validity.expiresAtMs)/1000n;
  const args=exactOut?[q.buyAmount,limit]:[limit,minimum];
  verify(limit===BigInt(exactOut?q.maxSellAmount:q.sellAmount) && minimum>0n &&
    t.data===(exactOut?'0x8803dbee':'0x38ed1739')+[...args,160,b.recipient,deadline,tokens.length,...tokens].map(word).join(''));
  const feeWei=String(await checkFee(p,hash,tx,r,block,observeWire,feeReplacement));
  if(r.status==='0x0'){
    verify(Array.isArray(r.logs) && r.logs.length===0);
    return {status:'REVERTED',spent:'0',received:'0',unusedInput:String(limit),feeWei,amounts:[]};
  }
  verify(integer(block.timestamp)<=deadline);
  const amounts=amountsFromLogs(r,t.to,t.from,b.recipient,tokens,edges,exactOut);
  const spent=amounts[0],received=amounts.at(-1);
  verify(exactOut?spent<=limit && received===BigInt(q.buyAmount):spent===limit && received>=minimum);
  return {status:'SUCCESS',spent:String(spent),received:String(received),unusedInput:String(limit-spent),
    feeWei,amounts:amounts.map(String)};
}

// The caller supplies the ordered receipts and snapshots at the parent and
// mined block. Only the signed transaction contributes to the trade amounts.
export async function reviewRouter02Block(p,q,hash,tx,receipt,block,rows,before,after,observeWire,feeReplacement=false){
  const result=await reviewReceipt(p,q,hash,tx,receipt,block,observeWire,feeReplacement);
  const index=Number(integer(receipt.transactionIndex));
  checkEvmBlockReceipts(block,rows,receipt,index);
  verify(rows.every((r,i)=>address(r.from) && (i===index || r.from!==p.transaction.from)));
  for(const state of [before,after]){
    verify(['sell','buy','balance','nonce'].every(k=>typeof state[k]==='bigint' &&
      state[k]>=0n && state[k]<(1n<<(k==='nonce'?64n:256n))));
  }
  checkEvmBlockBalances(rows,q.executionBinding,before,after,integer(p.transaction.nonce),
    BigInt(result.feeWei),{spent:BigInt(result.spent),received:BigInt(result.received)});
  if(feeReplacement)Object.assign(result,{inputLimit:p.inputLimit,
    maxFeePerGas:String(BigInt(tx.maxFeePerGas)),maxPriorityFeePerGas:String(BigInt(tx.maxPriorityFeePerGas))});
  return {...result,transactionIndex:String(index),transactionCount:rows.length};
}
