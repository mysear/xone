// Run only inside the isolated Arbitrum harness. The adapter maps fixture
// heights and header metadata, never the results of state reads or eth_call.
import assert from 'node:assert/strict';
import {checkedV3Wire,verifyV3WalletTemplate,reviewV3Receipt} from '../src/evm-wallet.js';

const hex=n=>'0x'+BigInt(n).toString(16);
const methods=new Set(['eth_getBalance','eth_getCode','eth_getTransactionCount','eth_call']);

// Only isolated Ganache accounts submit. Higher and lower gas prices place
// unrelated transfers on opposite sides of the exact same swap transaction.
async function mineBatch(rpc,swap,[sell,buy],recipient,donors,submit){
  const send=(token,from,to,amount,price)=>rpc('eth_sendTransaction',{
    from,to:token.address,data:token.interface.encodeFunctionData('transfer',[to,amount]),
    gas:hex(100000),gasPrice:hex(price)
  });
  const price=BigInt(swap.gasPrice);
  await rpc('miner_stop');
  try{
    const first=await send(sell,donors[0],swap.from,7,price+1n);
    const hash=await submit();
    const last=await send(buy,donors[1],recipient,11,price-1n);
    await rpc('evm_mine');
    const block=await rpc('eth_getBlockByNumber','latest',false);
    assert.deepEqual(block.transactions,[first,hash,last]);
    return block.transactions;
  }finally{
    await rpc('miner_start',1);
  }
}

async function settle(provider,template,quote,chain,[sell,buy],offset,original,fail,samples,download){
  const rpc=(method,...params)=>provider.send(method,params);
  const {transaction:{from,to,data},transactionContext:ctx}=template;
  const {recipient}=quote.executionBinding;
  const anchor=template.costs.arbitrumFeeEstimate.anchor;
  const shifted=n=>hex(BigInt(n)+offset);
  const snap=await rpc('evm_snapshot');
  const requests=[];
  const multi=Boolean(samples),giftIn=multi?7:0,giftOut=multi?11:0;
  let mined;
  try{
    // Leave room only for the unrelated transfer, not the swap output.
    if(fail){
      assert((await buy.balanceOf(recipient)).isZero());
      const mint=await buy.connect(provider.getSigner(1)).mint(recipient,(1n<<256n)-1n-BigInt(giftOut));
      assert.equal((await mint.wait()).status,1);
    }
    const donors=multi?(await provider.listAccounts()).slice(3,5):[];
    if(multi){
      for(const [token,donor,n] of [[sell,donors[0],giftIn],[buy,donors[1],giftOut]]){
        const mint=await token.connect(provider.getSigner(1)).mint(donor,n);
        assert.equal((await mint.wait()).status,1);
      }
    }
    const balances=async()=>Promise.all([sell.balanceOf(from),buy.balanceOf(recipient),provider.getBalance(from)]);
    const before=await balances();
    const parent=await rpc('eth_getBlockByNumber','latest',false);
    const swap={from,to,data,value:'0x0',gas:hex(ctx.gas_limit),
      gasPrice:hex(ctx.gas_price),nonce:hex(ctx.nonce),chainId:hex(ctx.chain_id)};
    // Only this isolated executor can submit. A second execution attempt
    // must stop before dispatch when the hash or nonce has been consumed.
    const nonce=async tag=>BigInt(await rpc('eth_getTransactionCount',from,tag));
    let dispatched=0;
    const submit=async()=>{
      if(!download)return rpc('eth_sendTransaction',swap);
      assert.equal(await rpc('eth_chainId'),hex(ctx.chain_id));
      const expected=BigInt(ctx.nonce);
      if(await nonce('pending')!==expected||await nonce('latest')!==expected)
        throw new Error('Already submitted or stale nonce');
      const found=await rpc('eth_getTransactionByHash',download.transactionHash);
      // Ganache's pending nonce excludes transactions waiting for evm_mine.
      const {pending,queued}=await rpc('txpool_content');
      for(const pool of [pending,queued]){
        for(const [account,txs] of Object.entries(pool)){
          if(account.toLowerCase()===from||Object.values(txs).some(tx=>tx.hash===download.transactionHash))
            throw new Error('Already submitted or stale nonce');
        }
      }
      if(found!==null){
        // After reverting a batch Ganache can still return a pending-looking
        // hash. Require proof of our own reverted block, not just empty pools.
        const prior=download.revertedBlock;
        if(!prior||found.hash!==download.transactionHash||found.blockHash!==null||found.blockNumber!==null||
          await rpc('eth_getTransactionReceipt',download.transactionHash)!==null)
          throw new Error('Already submitted or stale nonce');
        const block=await rpc('eth_getBlockByNumber',prior.number,false);
        if(block===null?BigInt(prior.number)<=BigInt(parent.number):
          block.hash===prior.hash||block.transactions.includes(download.transactionHash))
          throw new Error('Already submitted or stale nonce');
      }
      assert.equal(checkedV3Wire(template,download.wire),download.transactionHash);
      dispatched++;
      try{
        return await rpc('eth_sendRawTransaction',download.wire);
      }catch{
        // RPC exceptions can contain the signed payload.
        throw new Error('Isolated V3 submission failed');
      }
    };
    const hashes=multi?await mineBatch(rpc,swap,[sell,buy],recipient,donors,submit):[await submit()];
    const index=multi?1:0,hash=hashes[index];
    const receipt=await rpc('eth_getTransactionReceipt',hash);
    assert.equal(receipt.status,fail?'0x0':'0x1');
    let rawSubmission;
    if(download){
      assert.equal(hash,download.transactionHash);
      await assert.rejects(submit(),/Already submitted or stale nonce/);
      assert.equal(dispatched,1);
      const afterNonce=await nonce('latest');
      assert.equal(afterNonce,BigInt(ctx.nonce)+1n);
      assert.equal(await nonce('pending'),afterNonce);
      assert.equal((await rpc('eth_getTransactionReceipt',hash)).blockHash,receipt.blockHash);
      mined={number:receipt.blockNumber,hash:receipt.blockHash};
      rawSubmission={transactionHash:hash,nonceBefore:String(ctx.nonce),nonceAfter:String(afterNonce),duplicateBlocked:true};
    }
    // Ganache serializes individual receipt logs with transaction-local
    // indices. Its block log query carries the canonical global indices.
    const blockLogs=multi?await rpc('eth_getLogs',{fromBlock:receipt.blockNumber,toBlock:receipt.blockNumber}):[];
    const indexPairs=[];
    for(const [i,log] of blockLogs.entries()){
      assert.equal(log.blockHash,receipt.blockHash);
      assert.equal(log.logIndex,hex(i));
    }
    const after=await balances();
    const spent=before[0].add(giftIn).sub(after[0]).toString(),received=after[1].sub(before[1]).sub(giftOut).toString();
    const feeWei=before[2].sub(after[2]).toString();
    assert.equal(feeWei,String(BigInt(receipt.gasUsed)*BigInt(ctx.gas_price)));
    assert.equal(spent,fail?'0':quote.consumedIn);
    assert.equal(received,fail?'0':quote.grossBuyAmount);
    const controls=new Set(),reads=new Set();
    const cache=new Map();
    async function request({method,params=[]}){
      const arg=params[0],tag=params.at(-1);
      if(method==='eth_chainId')return rpc(method);
      if(method==='eth_getBlockByNumber'){
        assert.equal(tag,false);
        if(arg==='0x0'||arg===hex(anchor.block_number))return original({method,params});
        const number=hex(BigInt(arg)-offset);
        assert([parent.number,receipt.blockNumber].includes(number));
        const block=await rpc(method,number,false);
        return {...block,number:arg};
      }
      if(method==='eth_getBlockReceipts'){
        assert(multi);
        assert.deepEqual(params,[receipt.blockHash]);
        return Promise.all(hashes.map(h=>request({method:'eth_getTransactionReceipt',params:[h]})));
      }
      if(method==='eth_getTransactionByHash'||method==='eth_getTransactionReceipt'){
        assert(params.length===1 && (method==='eth_getTransactionByHash'?arg===hash:hashes.includes(arg)));
        const item=await rpc(method,arg);
        if(multi && item.logs){
          const logs=blockLogs.filter(log=>log.transactionHash===arg);
          assert.equal(logs.length,item.logs.length);
          for(const [i,log] of item.logs.entries()){
            assert(log.logIndex===hex(i) || log.logIndex===logs[i].logIndex);
            assert.deepEqual({...log,logIndex:logs[i].logIndex},logs[i]);
            indexPairs[Number(logs[i].logIndex)]=[log.logIndex,logs[i].logIndex];
            log.logIndex=logs[i].logIndex;
          }
        }
        item.blockNumber=shifted(item.blockNumber);
        for(const log of item.logs??[]) log.blockNumber=shifted(log.blockNumber);
        return item;
      }
      assert(methods.has(method),method);
      assert.equal(tag.requireCanonical,true);
      const block=await rpc('eth_getBlockByHash',tag.blockHash,false);
      if(!block){
        controls.add(method);
        throw Object.assign(new Error('unknown block'),{code:-32000});
      }
      assert([parent.hash,receipt.blockHash].includes(block.hash));
      assert.equal((await rpc('eth_getBlockByNumber',block.number,false)).hash,tag.blockHash);
      reads.add(method);
      return rpc(method,...params.slice(0,-1),block.number);
    }
    const wallet={request(payload){
      const response=request(payload);
      requests.push(response);
      cache.set(JSON.stringify(payload),response);
      return response;
    }};
    const review=w=>reviewV3Receipt(w,template,quote,chain,hash,()=>true);
    const result=await review(wallet);
    assert.deepEqual(result,{status:fail?'REVERTED':'SUCCESS',hash,blockHash:receipt.blockHash,
      transactionIndex:String(index),transactionCount:hashes.length,
      blockNumber:String(BigInt(receipt.blockNumber)+offset),spent,received,feeWei,
      unusedInput:String(BigInt(template.approvalForMaximumInput.requiredInput)-BigInt(spent))});
    assert.deepEqual(controls,methods);
    assert.deepEqual(reads,methods);
    if(multi){
      const records=[];
      for(const [key,value] of cache){
        const payload=JSON.parse(key);
        if(payload.method==='eth_getCode')continue;
        const [response]=await Promise.allSettled([value]);
        if(response.status==='fulfilled')records.push({...payload,result:response.value});
        else assert.equal(response.reason.code,-32000);
      }
      const receipts=records.find(r=>r.method==='eth_getBlockReceipts').result;
      assert.deepEqual(receipts.flatMap(r=>r.logs.map(log=>log.logIndex)),blockLogs.map(log=>log.logIndex));
      assert.equal(receipts[0].status,'0x1');
      assert.equal(receipts[2].status,'0x1');
      samples[fail?'reverted':'success']={hash,records};
      const fetched=new Set();
      const fallback=await review({request(payload){
        if(payload.method==='eth_getBlockReceipts')
          return Promise.reject(Object.assign(new Error('Method not found'),{code:-32601}));
        if(payload.method==='eth_getTransactionReceipt')fetched.add(payload.params[0]);
        const response=request(payload);
        requests.push(response);
        return response;
      }});
      assert.deepEqual(fallback,result);
      assert.deepEqual(fetched,new Set(hashes));
    }
    let minedReads=0;
    const mutations={
      input:(m,r)=>{if(m==='eth_getTransactionByHash')r.input='0x';},
      gas:(m,r)=>{if(m==='eth_getTransactionReceipt')r.gasUsed='0x1';},
      status:(m,r)=>{if(m==='eth_getTransactionReceipt')r.status=fail?'0x1':'0x0';},
      busyBlock:(m,r)=>{
        if(m==='eth_getBlockByNumber'&&r.hash===receipt.blockHash)r.transactions.push(hash);
      },
      parentBalance:(m,r,params)=>{
        if(m==='eth_call'&&params[1].blockHash===parent.hash&&params[0].to===quote.executionBinding.sellToken)
          return '0x'+(BigInt(r)+1n).toString(16).padStart(64,'0');
      },
      reorg:(m,r)=>{
        if(m==='eth_getBlockByNumber'&&r.hash===receipt.blockHash&&++minedReads===2)r.hash='0x'+'ff'.repeat(32);
      },
      ...(multi?{
        missingReceipt:(m,r)=>{if(m==='eth_getBlockReceipts')r.pop();},
        reordered:(m,r)=>{if(m==='eth_getBlockReceipts')r.reverse();},
        cumulative:(m,r)=>{if(m==='eth_getBlockReceipts')r[0].cumulativeGasUsed='0x1';},
        unrelatedAmount:(m,r)=>{if(m==='eth_getBlockReceipts')r[0].logs[0].data='0x'+('0'.repeat(63))+'8';},
        duplicateIndex:(m,r)=>{if(m==='eth_getBlockReceipts')r[2].logs[0].logIndex='0x0';}
      }:{}),
      ...(fail?{}:{swap:(m,r)=>{
        if(m==='eth_getTransactionReceipt')r.logs.find(log=>log.data.length===322).data='0x';
      }})
    };
    for(const mutate of Object.values(mutations)){
      let changed=false,missing=false;
      await assert.rejects(review({async request(payload){
        const response=cache.get(JSON.stringify(payload));
        if(!response)missing=true;
        const value=structuredClone(await response),before=JSON.stringify(value);
        const altered=mutate(payload.method,value,payload.params)??value;
        if(before!==JSON.stringify(altered))changed=true;
        return altered;
      }}));
      assert(changed&&!missing);
    }
    return {result,gasUsed:receipt.gasUsed,negativeControls:[...controls].sort(),rejected:Object.keys(mutations),
      ...(rawSubmission?{rawSubmission}:{}),
      ...(multi?{giftIn,giftOut,fallbackMatched:true,globalLogIndexSource:'eth_getLogs',indexPairs}: {})};
  }finally{
    await Promise.allSettled(requests);
    assert(await rpc('evm_revert',snap));
    if(mined)download.revertedBlock=mined;
  }
}

// Advance the real isolated VM between latest reads, before any submission.
// The nested snapshot leaves the four settlement branches at the signed head.
async function reviewBeforeSubmission(rpc,original,template,quote,chain,hash,head,offset){
  const {transaction:{from},transactionContext:ctx}=template;
  const anchor=hex(template.costs.arbitrumFeeEstimate.anchor.block_number);
  const snap=await rpc('evm_snapshot');
  const requests=[],heads=[],numbered=new Set(),nonces=new Set(),controls=new Set();
  async function request({method,params=[]}){
    const [arg,pin]=params;
    if(method==='eth_chainId')return rpc(method);
    if(method==='eth_getTransactionReceipt'||method==='eth_getTransactionByHash'){
      assert.deepEqual(params,[hash]);
      const value=await rpc(method,hash);
      assert.equal(value,null);
      return value;
    }
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0'||arg===anchor)return original({method,params});
      assert.equal(pin,false);
      if(arg==='latest'&&heads.length===1){
        await rpc('evm_mine');
        await rpc('evm_mine');
      }
      const block=await rpc(method,arg==='latest'?arg:hex(BigInt(arg)-offset),false);
      const number=BigInt(block.number)+offset;
      if(arg==='latest')heads.push({number:String(number),hash:block.hash});
      else numbered.add(number);
      return {...block,number:hex(number)};
    }
    assert.equal(method,'eth_getTransactionCount');
    assert.equal(arg,from);
    assert.equal(pin.requireCanonical,true);
    const block=await rpc('eth_getBlockByHash',pin.blockHash,false);
    if(!block){
      controls.add(pin.blockHash);
      throw Object.assign(Error('unknown block'),{code:-32000});
    }
    assert.equal((await rpc('eth_getBlockByNumber',block.number,false)).hash,pin.blockHash);
    const nonce=await rpc(method,from,block.number);
    assert.equal(nonce,hex(ctx.nonce));
    nonces.add(block.hash);
    return nonce;
  }
  try{
    const wallet={request(payload){
      const response=request(payload);
      requests.push(response);
      return response;
    }};
    const result=await reviewV3Receipt(wallet,template,quote,chain,hash,()=>true);
    assert.deepEqual(result,{status:'PENDING',hash,observation:'UNKNOWN'});
    assert.equal(heads.length,2);
    assert.equal(heads[0].hash,head.hash);
    assert.equal(BigInt(heads[1].number)-BigInt(heads[0].number),2n);
    for(const h of heads)assert(nonces.has(h.hash));
    assert(controls.size>=2);
    for(let i=0n;i<=2n;i++)assert(numbered.has(BigInt(heads[0].number)+i));
    return {heads,observation:result.observation,nonce:String(ctx.nonce),minedBlocks:2};
  }finally{
    await Promise.allSettled(requests);
    assert(await rpc('evm_revert',snap));
    assert.equal((await rpc('eth_getBlockByNumber','latest',false)).hash,head.hash);
  }
}

export async function reviewV3InVm(provider,template,quote,chain,tokens,saveSamples,live){
  const rpc=(method,...params)=>provider.send(method,params);
  if(live){
    assert.equal(typeof provider.provider?.getOptions,'function');
    assert.match(await rpc('web3_clientVersion'),/^Ganache\//i);
    assert.equal(template.transactionContext.chain_id,42161);
  }
  const header=tag=>rpc('eth_getBlockByNumber',tag,false);
  const anchor=template.costs.arbitrumFeeEstimate.anchor;
  const source=await header('latest');
  assert.equal(source.hash,anchor.block_hash);
  assert.equal(source.stateRoot,anchor.state_root);
  const offset=BigInt(anchor.block_number)-BigInt(source.number);
  const ctx=template.transactionContext;
  const {from,to,data}=template.transaction;
  const snap=await rpc('evm_snapshot');
  const requests=[];
  try{
    // Lower the local base fee without changing the token balances or nonce.
    let head=source,mined=0;
    do{
      assert(++mined<=64);
      await rpc('evm_mine');
      head=await header('latest');
    }while(BigInt(head.baseFeePerGas)>BigInt(ctx.gas_price));
    const height=BigInt(head.number)+offset;
    const control='0x'+(BigInt(head.hash)^1n).toString(16).padStart(64,'0');
    const controls=new Set(),reads=new Set();
    let output,swapReads=0;
    async function request({method,params=[]}){
      const arg=params[0],tag=params.at(-1);
      if(method==='eth_chainId') return rpc(method);
      if(method==='eth_getBlockByNumber'){
        assert.equal(tag,false);
        if(arg==='0x0') return {number:arg,hash:anchor.genesis_hash};
        if(arg===hex(anchor.block_number)){
          const block=await header(source.number);
          assert.equal(block.hash,source.hash);
          return {...block,number:arg,baseFeePerGas:hex(anchor.base_fee_per_gas)};
        }
        assert(arg==='latest'||arg===hex(height));
        const block=await header(arg==='latest'?arg:head.number);
        assert.equal(block.hash,head.hash);
        return {...block,number:hex(height)};
      }
      assert(methods.has(method),method);
      if(method==='eth_getTransactionCount' && tag==='pending') return rpc(method,...params);
      const unknown=tag.blockHash===control;
      assert.deepEqual(tag,{blockHash:unknown?control:head.hash,requireCanonical:true});
      const pinned=await rpc('eth_getBlockByHash',tag.blockHash,false);
      if(unknown){
        assert.equal(pinned,null);
        controls.add(method);
        throw Object.assign(new Error('unknown block'),{code:-32000});
      }
      assert.equal(pinned.hash,head.hash);
      assert.equal((await header(pinned.number)).hash,head.hash);
      reads.add(method);
      const result=await rpc(method,...params.slice(0,-1),pinned.number);
      if(method==='eth_call' && arg.data===data){
        assert.deepEqual(arg,{from,to,data,value:'0x0',gas:hex(ctx.gas_limit),gasPrice:hex(ctx.gas_price),
          nonce:hex(ctx.nonce),chainId:hex(ctx.chain_id)});
        // The live browser repeats its preflight after signing. Both
        // simulations must return the same bytes at this pinned head.
        if(++swapReads>1)assert.equal(result,output);
        output=result;
      }
      return result;
    }
    const wallet={request(payload){
      const result=request(payload);
      requests.push(result);
      return result;
    }};
    let checked,download,handoff;
    if(live){
      const {liveWalletHandoff}=await import('./v3-live-wallet.mjs');
      let accountRequests=0,signatures=0,signed;
      const browserWallet={async request({method,params=[]}){
        if(method==='eth_requestAccounts'||method==='eth_accounts'){
          assert.equal(params.length,0);
          if(method==='eth_requestAccounts')assert.equal(++accountRequests,1);
          assert.equal(accountRequests,1);
          assert.equal((await rpc('eth_accounts'))[0].toLowerCase(),from);
          return [from];
        }
        if(method==='eth_signTransaction'){
          assert.equal(++signatures,1);
          assert.equal(accountRequests,1);
          assert.equal(swapReads,1);
          assert.match(output,/^0x[0-9a-f]+$/);
          assert.deepEqual(controls,methods);
          assert.deepEqual(reads,methods);
          assert.deepEqual(params,[{type:'0x0',from,to,data,value:'0x0',gas:hex(ctx.gas_limit),
            gasPrice:hex(ctx.gas_price),nonce:hex(ctx.nonce),chainId:hex(ctx.chain_id)}]);
          try{
            signed=await rpc(method,...params);
          }catch{
            throw new Error('Isolated V3 signing failed');
          }
          return signed;
        }
        return wallet.request({method,params});
      }};
      download=await liveWalletHandoff({...live,template,quote,wallet:browserWallet});
      assert.equal(accountRequests,1);
      assert.equal(signatures,1);
      assert(typeof signed==='string' && signed===download.wire);
      assert.equal(checkedV3Wire(template,download.wire),download.transactionHash);
      assert.equal(await rpc('eth_chainId'),hex(ctx.chain_id));
      assert.equal(await rpc('eth_getTransactionCount',from,'pending'),hex(ctx.nonce));
      assert.equal(await rpc('eth_getTransactionByHash',download.transactionHash),null);
      assert.equal((await header('latest')).hash,head.hash);
      const advancingHead=await reviewBeforeSubmission(rpc,request,template,quote,chain,download.transactionHash,head,offset);
      handoff={transactionHash:download.transactionHash,accountRequests,signatures,downloads:1,advancingHead,
        unsubmittedBeforeHandoff:true,downloadMatched:true};
      checked={number:String(height),hash:head.hash};
    }else{
      checked=await verifyV3WalletTemplate(wallet,template,quote,chain,()=>true);
    }
    assert.equal(swapReads,live?2:1);
    assert.deepEqual(checked,{number:String(height),hash:head.hash});
    assert.deepEqual(controls,methods);
    assert.deepEqual(reads,methods);
    assert.match(output,/^0x[0-9a-f]+$/);
    const success=await settle(provider,template,quote,chain,tokens,offset,request,false,null,download);
    const reverted=await settle(provider,template,quote,chain,tokens,offset,request,true,null,download);
    const samples={};
    const multiSuccess=await settle(provider,template,quote,chain,tokens,offset,request,false,samples,download);
    const multiReverted=await settle(provider,template,quote,chain,tokens,offset,request,true,samples,download);
    saveSamples(samples);
    return {checked,output,success,reverted,multiSuccess,multiReverted,...(handoff?{handoff}:{}),
      negativeControls:[...controls].sort(),mined,ganacheHeight:head.number,
      synthetic:['genesis','heightOffset','anchorBaseFee'],hashPinning:'GANACHE_CANONICAL_HEIGHT_ADAPTER'};
  }finally{
    await Promise.allSettled(requests);
    assert(await rpc('evm_revert',snap));
    assert.equal((await header('latest')).hash,source.hash);
  }
}
