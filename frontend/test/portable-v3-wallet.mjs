// Only an in-process Ganache test ledger may sign or mine here. The two
// read-only adapters share that ledger. The finalized tag is controlled.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {reviewV3Receipt,reviewV3Witness,signV3Template} from '../src/evm-wallet.js';
import {v3BuildMatches} from '../src/model.js';
import {hash} from './build-fixture.js';

const {utils}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const current=()=>true;
const hex=n=>'0x'+BigInt(n).toString(16);
const pinned=new Set(['eth_getBalance','eth_getCode','eth_getTransactionCount','eth_call']);

export async function checkPortableV3Wallet({g,build,quote,chain,mine}){
  const rpc=(method,...params)=>g.request({method,params});
  const {from,to}=build.transaction;
  const {chain_id:id}=build.transactionContext;
  assert([1,137,43114].includes(id));
  assert.equal(typeof g.getOptions,'function');
  assert.match(await rpc('web3_clientVersion'),/^Ganache\//i);
  assert.equal(await rpc('eth_chainId'),hex(id));
  assert(await v3BuildMatches(build,quote,from,chain));
  const reject=async mutate=>{
    const {buildHash,...body}=structuredClone(build);
    mutate(body);
    assert.equal(await v3BuildMatches({...body,buildHash:hash(body)},quote,from,chain),false);
  };
  await reject(b=>{b.transactionContext.chain_id=id===1?137:1;});
  await reject(b=>{b.simulatorVersion=id===1?'provided-local-state/polygon-v3-local-shanghai-subset-v1':
    'provided-local-state/uniswap-v3-swap-router-v4';});
  await reject(b=>{b.transaction.to=from;});
  if(id!==1){
    await reject(b=>{b.executionEnvironment.fork='cancun';});
    await reject(b=>{b.executionEnvironment.parent_beacon_block_root=b.sourceAnchor.state_root;});
    await reject(b=>{b.executionEnvironment.block_number++;});
    await reject(b=>{b.executionEnvironment.block_hash=b.sourceAnchor.genesis_hash;});
    await reject(b=>{b.sourceAnchor.block_hash=b.sourceAnchor.parent_hash;});
    const view=structuredClone(chain);
    for(const pool of view.pools) delete pool.execution.localSimulationModel;
    assert.equal(await v3BuildMatches(build,quote,from,view),false);
  }

  const block=tag=>rpc('eth_getBlockByNumber',tag,false);
  let prompts=0;
  function node({sign=false,wrongFee=false,wrongRoot=false,beneficiary=null}={}){
    return {async request({method,params=[]}){
      const [arg,tag]=params;
      if(method==='eth_requestAccounts'||method==='eth_accounts') return rpc('eth_accounts');
      if(method==='eth_signTransaction'){
        assert(sign && ++prompts===1);
        return rpc(method,arg);
      }
      if(method==='eth_getBlockByNumber'){
        const header=await block(arg==='finalized'?'latest':arg);
        if(wrongRoot && arg===hex(quote.snapshotRef.block.number_or_slot))
          return {...header,stateRoot:header.parentHash};
        if(beneficiary?.hash===header.hash) return {...header,miner:from};
        return header;
      }
      if(pinned.has(method)){
        if(method==='eth_getTransactionCount' && tag==='pending') return rpc(method,...params);
        assert(tag.requireCanonical);
        const header=await rpc('eth_getBlockByHash',tag.blockHash,false);
        if(!header) throw Object.assign(new Error('unknown block'),{code:-32000});
        assert.equal((await block(header.number)).hash,tag.blockHash);
        if(beneficiary?.hash===header.hash && method==='eth_getBalance' && arg===from)
          return hex(BigInt(await rpc(method,arg,header.number))+beneficiary.credit);
        return rpc(method,arg,header.number);
      }
      assert(['eth_chainId','eth_getTransactionReceipt','eth_getTransactionByHash'].includes(method));
      const result=await rpc(method,...params);
      if(wrongFee && method==='eth_getTransactionReceipt')
        return {...result,effectiveGasPrice:hex(BigInt(result.effectiveGasPrice)+1n)};
      return result;
    }};
  }
  if(id!==1){
    await assert.rejects(signV3Template(node({wrongRoot:true,sign:true}),build,quote,chain,current));
    assert.equal(prompts,0);
  }
  const {signedTransaction,transactionHash}=await signV3Template(node({sign:true}),build,quote,chain,current);
  assert.equal(prompts,1);
  assert.equal(utils.keccak256(signedTransaction),transactionHash);
  const paired=w=>reviewV3Witness(node(),w,build,quote,chain,transactionHash,current);
  async function settle(reverted){
    assert.equal(await mine(signedTransaction,reverted),transactionHash);
    const receipt=await rpc('eth_getTransactionReceipt',transactionHash);
    assert.equal(receipt.status,reverted?'0x0':'0x1');
    const one=await reviewV3Receipt(node(),build,quote,chain,transactionHash,current);
    const both=await paired(node());
    assert.deepEqual(both,{...one,coverage:'COVERED',prior:null,
      checkpoint:{number:String(BigInt(receipt.blockNumber)),hash:receipt.blockHash}});
    assert.equal(one.status,reverted?'REVERTED':'SUCCESS');
    assert.equal(one.spent,reverted?'0':quote.consumedIn);
    assert.equal(one.received,reverted?'0':quote.grossBuyAmount);
    assert.equal(one.unusedInput,String(BigInt(build.approvalForMaximumInput.requiredInput)-BigInt(one.spent)));
    assert.equal(one.feeWei,String(BigInt(receipt.effectiveGasPrice)*BigInt(receipt.gasUsed)));
    // Controlled alternate observation for a payer that receives the tip.
    // Keep the real mined results separate from this accounting check.
    const mined=await block(receipt.blockNumber);
    const net=BigInt(mined.baseFeePerGas)*BigInt(receipt.gasUsed);
    const credit=BigInt(one.feeWei)-net;
    assert(credit>0n);
    const asMiner=amount=>node({beneficiary:{hash:receipt.blockHash,credit:amount}});
    const aliased=await reviewV3Receipt(asMiner(credit),build,quote,chain,transactionHash,current);
    assert.deepEqual(aliased,{...one,payerNetDebitWei:String(net)});
    await assert.rejects(reviewV3Receipt(asMiner(0n),build,quote,chain,transactionHash,current));
    await assert.rejects(paired(node({wrongFee:true})));
    if(id!==1) await assert.rejects(paired(node({wrongRoot:true})));
    return both;
  }

  // Alter only the synthetic token's allowance mapping. The sender nonce
  // remains unchanged, so both branches consume the same signed bytes.
  const snap=await rpc('evm_snapshot');
  let reverted;
  try{
    const slot=(address,base)=>utils.keccak256(utils.defaultAbiCoder.encode(['address','uint256'],[address,base]));
    const sell=quote.executionBinding.sellToken;
    const key=slot(to,slot(from,1));
    assert(BigInt(await rpc('eth_getStorageAt',sell,key,'latest'))>=BigInt(build.approvalForMaximumInput.requiredInput));
    await rpc('evm_setAccountStorageAt',sell,key,utils.hexZeroPad('0x00',32));
    reverted=await settle(true);
  }finally{
    assert(await rpc('evm_revert',snap));
  }
  const success=await settle(false);
  assert.notEqual(success.blockHash,reverted.blockHash);
  return {success,reverted};
}
