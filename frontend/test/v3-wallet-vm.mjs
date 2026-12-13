// Run only inside the isolated Arbitrum harness. The adapter maps fixture
// heights and header metadata, never the results of state reads or eth_call.
import assert from 'node:assert/strict';
import {verifyV3WalletTemplate,reviewV3Receipt} from '../src/evm-wallet.js';

const hex=n=>'0x'+BigInt(n).toString(16);
const methods=new Set(['eth_getBalance','eth_getCode','eth_getTransactionCount','eth_call']);

// The only submitter here is the isolated Ganache test account. Both outcomes
// use the identical transaction, on separate branches restored after each run.
async function settle(provider,template,quote,chain,[sell,buy],offset,original,fail){
  const rpc=(method,...params)=>provider.send(method,params);
  const {transaction:{from,to,data},transactionContext:ctx}=template;
  const {recipient}=quote.executionBinding;
  const anchor=template.costs.arbitrumFeeEstimate.anchor;
  const shifted=n=>hex(BigInt(n)+offset);
  const snap=await rpc('evm_snapshot');
  const requests=[];
  try{
    // Saturating the mock token's destination forces its transfer overflow
    // guard to revert, leaving the payer's nonce and authorization intact.
    if(fail){
      assert((await buy.balanceOf(recipient)).isZero());
      const mint=await buy.connect(provider.getSigner(1)).mint(recipient,(1n<<256n)-1n);
      assert.equal((await mint.wait()).status,1);
    }
    const balances=async()=>Promise.all([sell.balanceOf(from),buy.balanceOf(recipient),provider.getBalance(from)]);
    const before=await balances();
    const parent=await rpc('eth_getBlockByNumber','latest',false);
    const hash=await rpc('eth_sendTransaction',{from,to,data,value:'0x0',gas:hex(ctx.gas_limit),
      gasPrice:hex(ctx.gas_price),nonce:hex(ctx.nonce),chainId:hex(ctx.chain_id)});
    const receipt=await rpc('eth_getTransactionReceipt',hash);
    assert.equal(receipt.status,fail?'0x0':'0x1');
    const after=await balances();
    const spent=before[0].sub(after[0]).toString(),received=after[1].sub(before[1]).toString();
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
      if(method==='eth_getTransactionByHash'||method==='eth_getTransactionReceipt'){
        assert.deepEqual(params,[hash]);
        const item=await rpc(method,hash);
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
      blockNumber:String(BigInt(receipt.blockNumber)+offset),spent,received,feeWei,
      unusedInput:String(BigInt(template.approvalForMaximumInput.requiredInput)-BigInt(spent))});
    assert.deepEqual(controls,methods);
    assert.deepEqual(reads,methods);
    let minedReads=0;
    const mutations={
      input:(m,r)=>{if(m==='eth_getTransactionByHash')r.input='0x';},
      gas:(m,r)=>{if(m==='eth_getTransactionReceipt')r.gasUsed='0x1';},
      status:(m,r)=>{if(m==='eth_getTransactionReceipt')r.status=fail?'0x1':'0x0';},
      busyBlock:(m,r)=>{
        if(m==='eth_getBlockByNumber'&&r.hash===receipt.blockHash)r.transactions.push('0x'+'aa'.repeat(32));
      },
      parentBalance:(m,r,params)=>{
        if(m==='eth_call'&&params[1].blockHash===parent.hash&&params[0].to===quote.executionBinding.sellToken)
          return '0x'+(BigInt(r)+1n).toString(16).padStart(64,'0');
      },
      reorg:(m,r)=>{
        if(m==='eth_getBlockByNumber'&&r.hash===receipt.blockHash&&++minedReads===2)r.hash='0x'+'ff'.repeat(32);
      },
      ...(fail?{}:{swap:(m,r)=>{if(m==='eth_getTransactionReceipt')r.logs[0].data='0x';}})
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
    return {result,gasUsed:receipt.gasUsed,negativeControls:[...controls].sort(),rejected:Object.keys(mutations)};
  }finally{
    await Promise.allSettled(requests);
    assert(await rpc('evm_revert',snap));
  }
}

export async function reviewV3InVm(provider,template,quote,chain,tokens){
  const rpc=(method,...params)=>provider.send(method,params);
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
    let output;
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
        assert.equal(output,undefined);
        output=result;
      }
      return result;
    }
    const wallet={request(payload){
      const result=request(payload);
      requests.push(result);
      return result;
    }};
    const checked=await verifyV3WalletTemplate(wallet,template,quote,chain,()=>true);
    assert.deepEqual(checked,{number:String(height),hash:head.hash});
    assert.deepEqual(controls,methods);
    assert.deepEqual(reads,methods);
    assert.match(output,/^0x[0-9a-f]+$/);
    const success=await settle(provider,template,quote,chain,tokens,offset,request,false);
    const reverted=await settle(provider,template,quote,chain,tokens,offset,request,true);
    return {checked,output,success,reverted,negativeControls:[...controls].sort(),mined,ganacheHeight:head.number,
      synthetic:['genesis','heightOffset','anchorBaseFee'],hashPinning:'GANACHE_CANONICAL_HEIGHT_ADAPTER'};
  }finally{
    await Promise.allSettled(requests);
    assert(await rpc('evm_revert',snap));
    assert.equal((await header('latest')).hash,source.hash);
  }
}
