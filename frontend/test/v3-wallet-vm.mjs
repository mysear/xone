// Run only inside the isolated Arbitrum harness. The adapter maps fixture
// heights and header metadata, never the results of state reads or eth_call.
import assert from 'node:assert/strict';
import {verifyV3WalletTemplate} from '../src/evm-wallet.js';

const hex=n=>'0x'+BigInt(n).toString(16);
const methods=new Set(['eth_getBalance','eth_getCode','eth_getTransactionCount','eth_call']);

export async function reviewV3InVm(provider,template,quote,chain){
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
    return {checked,output,negativeControls:[...controls].sort(),mined,ganacheHeight:head.number,
      synthetic:['genesis','heightOffset','anchorBaseFee'],hashPinning:'GANACHE_CANONICAL_HEIGHT_ADAPTER'};
  }finally{
    await Promise.allSettled(requests);
    assert(await rpc('evm_revert',snap));
    assert.equal((await header('latest')).hash,source.hash);
  }
}
