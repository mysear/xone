// Replay a competing local signature without changing the archived preparation.
import assert from 'node:assert/strict';
import {reviewRouter02WalletReceipt,reviewRouter02Witness} from '../src/evm-wallet.js';
import {canonicalGanacheBlock} from './ganache-receipts.mjs';

// Ganache encodes the failed status as a literal zero. Use a canonical
// test block for that branch only, retaining its state and signed bytes.
function replay(node,raw,{block,fullBlock,rows},damage=false){
  const [tx]=fullBlock.transactions;
  return {async request(req){
    const {method,params=[]}=req;
    const [arg]=params;
    if(method==='eth_getBlockByNumber' && (arg==='latest'||arg==='finalized'||arg===block.number)){
      assert.equal(params[1],false);
      return block;
    }
    if(method==='eth_getBlockByHash' && arg===block.hash && params[1]===true)return fullBlock;
    if(method==='eth_getBlockReceipts' && arg===block.hash)return rows;
    if(method==='eth_getTransactionByHash' && arg===tx.hash)return tx;
    if(method==='eth_getTransactionReceipt' && arg===tx.hash)
      return damage?{...rows[0],effectiveGasPrice:'0x1'}:rows[0];
    const pin=params.at(-1);
    if(pin?.blockHash===block.hash)
      return node.request({method,params:[...params.slice(0,-1),{...pin,blockHash:raw.hash}]});
    return node.request(req);
  }};
}

export async function reviewRepricedSwap({rpc,reader,archive,balances,approved,display,expired}){
  const {preparation:p,transactionHash:original,quote:q}=archive;
  const snapshot=await rpc('evm_snapshot');
  try{
    if(expired)await rpc('evm_mine',Math.floor(q.validity.expiresAtMs/1000)+1);
    const [sell,buy,native]=await balances();
    const call={...p.transaction,maxFeePerGas:'0xb2d05e00',maxPriorityFeePerGas:'0x3b9aca00'};
    const signedHex=await rpc('eth_signTransaction',call);
    const hash=await rpc('eth_sendRawTransaction',signedHex);
    assert.notEqual(hash,original);
    const block=await rpc('eth_getBlockByNumber','latest',false);
    assert.deepEqual(block.transactions,[hash]);
    const fullBlock=await rpc('eth_getBlockByHash',block.hash,true);
    const receipt=await rpc('eth_getTransactionReceipt',hash);
    assert.equal(receipt.status,expired?'0x0':'0x1');
    const canonical=canonicalGanacheBlock({chainId:'0x7a69',block,fullBlock,rows:[receipt],index:0,signedHex});
    const view=bad=>replay(reader(),block,canonical,bad);
    const single=node=>reviewRouter02WalletReceipt(node,archive,original,()=>true);
    const dual=(peer,point=null)=>reviewRouter02Witness(view(),peer,archive,original,()=>true,null,point);
    if(expired)await assert.rejects(single(reader()));
    const result=await single(view());
    assert.equal(result.hash,original);
    assert.equal(result.status,'PENDING');
    assert.equal(result.observation,'NONCE_CONSUMED');
    assert.equal(result.replacement.transactionHash,hash);
    const r=result.replacementReceipt;
    assert.equal(r.coverage,undefined);
    assert.equal(r.checkpoint,undefined);
    assert.equal(r.status,expired?'REVERTED':'SUCCESS');
    assert.equal(r.hash,hash);
    assert.equal(r.blockHash,canonical.block.hash);
    assert.equal(r.inputLimit,p.inputLimit);
    assert.equal(r.maxFeePerGas,String(BigInt(call.maxFeePerGas)));
    assert.equal(r.maxPriorityFeePerGas,String(BigInt(call.maxPriorityFeePerGas)));
    const [left,right,remaining]=await balances();
    assert.equal(sell-left,expired?0n:BigInt(q.consumedIn));
    assert.equal(right-buy,expired?0n:BigInt(q.grossBuyAmount));
    assert.equal(r.spent,String(sell-left));
    assert.equal(r.received,String(right-buy));
    assert.equal(r.allowanceBefore,p.inputLimit);
    assert.equal(r.allowanceAfter,await approved());
    assert.equal(r.allowanceAfter,String(BigInt(p.inputLimit)-BigInt(r.spent)));
    assert.equal(native-remaining,BigInt(receipt.effectiveGasPrice)*BigInt(receipt.gasUsed));
    assert.equal(r.feeWei,String(native-remaining));
    const pair=await dual(view());
    assert.equal(pair.status,'PENDING');
    assert.equal(pair.coverage,null);
    assert.equal(pair.checkpoint,null);
    assert.equal(pair.ancestry,undefined);
    assert.deepEqual(pair.replacementReceipt,{...r,coverage:'COVERED',
      checkpoint:{number:r.blockNumber,hash:r.blockHash},ancestry:{source:'RPC',links:0}});
    const point={blockNumber:r.blockNumber,blockHash:r.blockHash};
    assert.deepEqual(await dual(view(),point),pair);
    await assert.rejects(dual(view(),{...point,blockHash:canonical.block.parentHash}));
    const parent=await rpc('eth_getBlockByHash',canonical.block.parentHash,false);
    const peer=view();
    const behind=await dual({request:req=>req.method==='eth_getBlockByNumber' && req.params[0]==='finalized'
      ?Promise.resolve(parent):peer.request(req)});
    assert.deepEqual(behind.replacementReceipt,{...r,coverage:'NOT_COVERED',
      checkpoint:{number:String(BigInt(parent.number)),hash:parent.hash}});
    await assert.rejects(dual(view(true)));
    if(display)await display(view(),archive,r,view());
    return {...r,vmBlockHash:block.hash};
  }finally{
    assert(await rpc('evm_revert',snapshot));
  }
}
