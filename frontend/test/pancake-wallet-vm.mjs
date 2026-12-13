// Called only by pancake_prepared_vm.cjs. No network provider or signing key.
import assert from 'node:assert/strict';
import {connectPancakeWallet,signPancakeTransaction} from '../src/evm-wallet.js';
import {keccak256} from '../src/keccak.js';

const word=n=>'0x'+BigInt(n).toString(16).padStart(64,'0');
const slot=(key,pos)=>keccak256(word(key)+word(pos).slice(2));
const methods=new Set(['eth_getTransactionCount','eth_getBalance','eth_getCode','eth_call','eth_getStorageAt']);

async function review(row,rpc,head,expected){
  const {prepared,quote,request:fields,fees,chain}=row;
  const tx=prepared.transaction;
  const control=word(BigInt(head.hash)^1n);
  const controls=new Set(),reads=new Set(),requests=[];
  const missing=Object.assign(Error('unknown block'),{code:-32000});
  let signs=0,swap,failedSwap;
  async function request({method,params=[]}){
    const arg=params[0],tag=params.at(-1);
    switch(method){
      case 'eth_requestAccounts':
      case 'eth_accounts':return [tx.from];
      case 'eth_chainId':return rpc(method);
      case 'eth_signTransaction':
        signs++;
        assert.equal(expected,'success');
        // Rust already verified this disposable signature. The VM independently
        // decoded it and compared the entire transaction with this template.
        assert.deepEqual(params,[tx]);
        return row.signedTransaction;
      case 'eth_getBlockByNumber':{
        assert.equal(tag,false);
        // Only genesis and the historical quote header are synthetic. The
        // wallet's latest header and its canonical recheck come from Ganache.
        const anchor='0x'+BigInt(quote.snapshotRef.block.number_or_slot).toString(16);
        if(arg==='0x0'||arg===anchor)
          return prepared.rpcObservations.find(r=>r.method===method && r.params[0]===arg).result;
        assert(arg==='latest'||arg===head.number);
        return rpc(method,...params);
      }
    }
    assert(methods.has(method));
    if(method==='eth_getTransactionCount' && tag==='pending') return rpc(method,...params);
    // Ganache takes heights. Resolve EIP-1898 against the isolated chain and
    // reject the unknown-hash probes only after looking up each requested hash.
    const unknown=tag.blockHash===control;
    assert.deepEqual(tag,{blockHash:unknown?control:head.hash,requireCanonical:true});
    const block=await rpc('eth_getBlockByHash',tag.blockHash,false);
    if(unknown){
      assert.equal(block,null);
      controls.add(method);
      throw missing;
    }
    assert.equal(block.hash,head.hash);
    assert.equal(block.number,head.number);
    assert.equal((await rpc('eth_getBlockByNumber',block.number,false)).hash,head.hash);
    const isSwap=method==='eth_call' && arg.data===tx.data;
    if(isSwap) assert.deepEqual(arg,tx);
    reads.add(method);
    try{
      const value=await rpc(method,...params.slice(0,-1),block.number);
      if(isSwap) swap=value;
      return method==='eth_getStorageAt' && value==='0x'?word(0):value;
    }catch(error){
      if(isSwap && error.code===-32000 && /revert/i.test(error.message)) failedSwap=error;
      throw error;
    }
  }
  const provider={request(payload){
    const pending=request(payload);
    requests.push(pending);
    return pending;
  }};
  assert.deepEqual(await connectPancakeWallet(provider),{account:tx.from,chainKey:'evm:56'});
  let signed,failure;
  try{
    signed=await signPancakeTransaction(provider,{prepared,quote,fields,fees,chain},()=>true);
  }catch(error){
    failure=error;
  }
  // The wallet may reject before sibling requests settle. Finish the reads
  // before the caller restores the snapshot or mines a transaction.
  for(const result of await Promise.allSettled(requests)){
    if(result.status==='rejected' && result.reason!==missing)
      assert(expected==='allowance' && failedSwap && result.reason===failedSwap);
  }
  assert.deepEqual(controls,methods);
  assert.deepEqual(reads,methods);
  assert.equal(signs,expected==='success'?1:0);
  if(expected==='allowance'){
    assert(failedSwap && failure instanceof Error);
    return;
  }
  assert.equal(swap,word(quote.kind==='EXACT_OUT'?quote.consumedIn:quote.grossBuyAmount));
  if(expected!=='success'){
    assert.match(failure?.message,/钱包节点复查未通过/);
    return;
  }
  assert(!failure && signed.signedTransaction===row.signedTransaction);
  assert.equal(signed.transactionHash,row.transactionHash);
  assert.equal(signed.blockHash,head.hash);
  assert.equal(signed.blockNumber,BigInt(head.number).toString());
  return signed;
}

export async function preflight({row,rpc,success,parent}){
  const {token0,token1,poolId,execution}=row.chain.pools[0];
  const {feeNumerator,executor}=execution.evmRouter;
  const {from,nonce}=row.prepared.transaction;
  let rejected=0;
  async function reject(change){
    const snapshot=await rpc('evm_snapshot');
    try{
      await change();
      const head=await rpc('eth_getBlockByNumber','latest',false);
      assert.notEqual(head.stateRoot,parent.stateRoot);
      await review(row,rpc,head,'changed');
      rejected++;
    }finally{
      assert(await rpc('evm_revert',snapshot));
      assert.equal((await rpc('eth_getBlockByNumber','latest',false)).hash,parent.hash);
    }
  }
  const now=Date.now;
  // The API export has a short validity window unrelated to replay wall time.
  Date.now=()=>row.quote.validity.expiresAtMs-2500;
  try{
    if(!success) return await review(row,rpc,parent,'allowance');
    await reject(()=>rpc('evm_setAccountNonce',from,'0x'+(BigInt(nonce)+1n).toString(16)));
    if(row.quote.kind==='EXACT_OUT'){
      // The current swap still executes, but the committed maximum input
      // must be fully covered by both allowance and balance before signing.
      const limit=BigInt(row.prepared.inputLimit),short=limit-1n;
      assert(short>=BigInt(row.quote.consumedIn));
      const token=row.prepared.fundingObservation.sell_token;
      const keys=[slot(row.prepared.transaction.to,slot(from,1)),slot(from,0)];
      for(const key of keys){
        await reject(async()=>{
          await rpc('evm_setAccountStorageAt',token,key,word(short));
          for(const entry of keys){
            const actual=await rpc('eth_getStorageAt',token,entry,'latest');
            assert.equal(BigInt(actual),entry===key?short:limit);
          }
        });
      }
    }
    for(const [a,b] of [[token0,token1],[token1,token0]]){
      const key=slot(feeNumerator,slot(b,slot(a,2)));
      await reject(()=>rpc('evm_setAccountStorageAt',executor.factory,key,word(0)));
    }
    await reject(async()=>{
      // A STOP-only LM hook leaves the swap quote unchanged. A successful
      // eth_call alone would therefore miss the newly installed hook.
      const hook='0x'+'ab'.repeat(20);
      await rpc('evm_setAccountCode',hook,'0x00');
      await rpc('evm_setAccountStorageAt',poolId,word(0x10008),word(hook));
    });
    return {...await review(row,rpc,parent,'success'),rejected};
  }finally{
    Date.now=now;
  }
}
