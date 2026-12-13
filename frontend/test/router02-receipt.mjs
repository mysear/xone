import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {reviewRouter02Block} from '../src/router02-receipt.js';

const {ethers}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const flip=s=>s.slice(0,-1)+(s.endsWith('0')?'1':'0');
const increment=s=>'0x'+(BigInt(s)+1n).toString(16);

export async function foreignRouter02Wire(p){
  const other=ethers.Wallet.createRandom();
  const {type,chainId,to,value,data,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,accessList}=
    ethers.utils.parseTransaction(p.unsignedTransaction);
  const call={type,chainId,to,value,data,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,accessList};
  assert(ethers.utils.serializeTransaction(call)===p.unsignedTransaction);
  const wire=await other.signTransaction(call);
  assert(ethers.utils.parseTransaction(wire).from.toLowerCase()!==p.transaction.from);
  return wire;
}

// Use fresh copies so even the negative controls cannot alter the receipt
// used for the independent balance checks in the settlement VM.
export async function checkRouter02Receipt(p,q,hash,tx,receipt,block,rows,before,after){
  const result=await reviewRouter02Block(p,q,hash,tx,receipt,block,rows,before,after);
  const index=Number(BigInt(receipt.transactionIndex));
  assert.equal(result.transactionIndex,String(index));
  assert.equal(result.transactionCount,rows.length);
  const rejected=[];
  // Keep the reported sender and every transaction reference consistent.
  // Only recovering the key from the signed envelope exposes the mismatch.
  const foreign=ethers.utils.parseTransaction(await foreignRouter02Wire(p));
  const forged=structuredClone({tx,receipt,block,rows});
  assert(foreign.from.toLowerCase()!==forged.tx.from);
  Object.assign(forged.tx,{hash:foreign.hash,v:'0x'+foreign.v.toString(16),r:foreign.r,s:foreign.s});
  if(forged.tx.yParity!=null)forged.tx.yParity=forged.tx.v;
  forged.block.transactions[index]=foreign.hash;
  for(const row of [forged.receipt,forged.rows[index]]){
    row.transactionHash=foreign.hash;
    for(const log of row.logs)log.transactionHash=foreign.hash;
  }
  await assert.rejects(reviewRouter02Block(p,q,foreign.hash,forged.tx,forged.receipt,forged.block,
    forged.rows,before,after),/签名人/);
  rejected.push('forgedPayer');
  async function reject(name,change,independentRow=false){
    const copy=structuredClone({tx,receipt,block,before,after});
    copy.rows=structuredClone(rows);
    // Keep both copies consistent when tampering with a target event so
    // the event checks still run. Also test a divergent block response.
    if(!independentRow)copy.rows[index]=copy.receipt;
    change(copy,copy.receipt.logs);
    await assert.rejects(reviewRouter02Block(p,q,hash,copy.tx,copy.receipt,copy.block,
      copy.rows,copy.before,copy.after),name);
    rejected.push(name);
  }
  await reject('wrongSigner',({tx})=>tx.from=flip(tx.from));
  await reject('wrongNonce',({tx})=>tx.nonce=increment(tx.nonce));
  await reject('wrongCalldata',({tx})=>tx.input=flip(tx.input));
  await reject('wrongSignature',({tx})=>tx.r=flip(tx.r));
  await reject('wrongReceipt',({receipt:r})=>r.transactionHash=flip(hash));
  await reject('wrongBlock',({block:b})=>b.transactions[index]=flip(hash));
  await reject('wrongFee',({receipt:r})=>r.effectiveGasPrice=increment(r.effectiveGasPrice));
  await reject('wrongCumulativeGas',({receipt:r})=>r.cumulativeGasUsed=increment(r.cumulativeGasUsed));
  await reject('wrongStatus',({receipt:r})=>r.status=r.status==='0x1'?'0x0':'0x1');
  await reject('targetRowFee',({rows:r})=>r[index].effectiveGasPrice=increment(r[index].effectiveGasPrice),true);
  await reject('blockGas',({block:b})=>b.gasUsed=increment(b.gasUsed));
  for(const key of ['sell','buy','balance','nonce']){
    await reject('after_'+key,({after:a})=>a[key]++);
  }
  if(rows.length>1){
    assert.equal(rows.length,3);
    assert.equal(index,1);
    const {caller,recipient,sellToken,buyToken}=q.executionBinding;
    const spent=BigInt(result.spent),received=BigInt(result.received);
    for(const [i,token,owner,amount] of [[0,sellToken,caller,7n],[2,buyToken,recipient,11n]]){
      const row=rows[i];
      assert.equal(row.status,'0x1');
      assert.equal(row.logs.length,1);
      const [log]=row.logs;
      assert.equal(log.address,token);
      assert.equal(log.topics[0],'0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef');
      assert.equal(log.topics[2],'0x'+owner.slice(2).padStart(64,'0'));
      assert.equal(BigInt(log.data),amount);
      await reject('giftAmount'+i,({rows:r})=>r[i].logs[0].data=flip(log.data));
      await reject('giftRecipient'+i,({rows:r})=>r[i].logs[0].topics[2]=flip(log.topics[2]));
      await reject('giftRemoved'+i,({rows:r})=>r[i].logs[0].removed=true);
      await reject('giftLogIndex'+i,({rows:r})=>r[i].logs[0].logIndex=increment(log.logIndex));
      await reject('giftGas'+i,({rows:r})=>r[i].gasUsed=increment(row.gasUsed));
    }
    assert.equal(before.sell+7n-after.sell,spent);
    assert.equal(after.buy-before.buy-11n,received);
    await reject('ignoreGifts',({after:a})=>{a.sell-=7n;a.buy-=11n;});
    await reject('missingReceipt',({rows:r})=>r.pop());
    await reject('reorderedReceipts',({rows:r})=>r.reverse());
    await reject('duplicateReceipt',({rows:r})=>r[2]=r[0]);
  }
  if(result.status==='SUCCESS'){
    await reject('expired',({block:b})=>b.timestamp=increment(BigInt(q.validity.expiresAtMs)/1000n));
    await reject('removed',(_,logs)=>logs[0].removed=true);
    await reject('wrongLogHash',(_,logs)=>logs[0].transactionHash=flip(hash));
    await reject('wrongIndex',(_,logs)=>logs[1].logIndex=logs[0].logIndex);
    await reject('wrongInput',(_,logs)=>logs[0].data=flip(logs[0].data));
    await reject('extraTransfer',(_,logs)=>logs.push(logs[0]));
    await reject('wrongRecipient',(_,logs)=>logs.at(-3).topics[2]=flip(logs.at(-3).topics[2]));
    for(let i=0;i<result.amounts.length-1;i++){
      const at=1+3*i;
      await reject('transfer'+i,(_,logs)=>logs[at].data=flip(logs[at].data));
      await reject('pool'+i,(_,logs)=>logs[at+2].address=flip(logs[at+2].address));
      await reject('router'+i,(_,logs)=>logs[at+2].topics[1]=flip(logs[at+2].topics[1]));
      await reject('reserves'+i,(_,logs)=>logs[at+1].data='0x'+'0'.repeat(128));
      await reject('amount'+i,(_,logs)=>logs[at+2].data=flip(logs[at+2].data));
      await reject('order'+i,(_,logs)=>{
        [logs[at],logs[at+1]]=[logs[at+1],logs[at]];
        [logs[at].logIndex,logs[at+1].logIndex]=[logs[at+1].logIndex,logs[at].logIndex];
      });
    }
  }else await reject('revertedWithLog',(_,logs)=>logs.push({}));
  return {...result,rejected};
}
