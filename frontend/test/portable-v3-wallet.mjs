// Only an in-process Ganache test ledger may sign or mine here. The two
// read-only adapters share that ledger. The finalized tag is controlled.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {reviewV3Receipt,reviewV3Witness,signV3Template} from '../src/evm-wallet.js';
import {v3BuildMatches} from '../src/model.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {hash} from './build-fixture.js';
import {canonicalGanacheBlock} from './ganache-receipts.mjs';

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
  function node({sign=false,wrongFee=false,wrongRoot=false,alternate,credit=0n,alterFull,inspectProof}={}){
    const original=hash=>alternate?.header.hash===hash?alternate.original:hash;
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
        if(alternate?.original===header.hash) return {...alternate.header};
        return header;
      }
      if(method==='eth_getBlockByHash'){
        assert.equal(id,1);
        assert.equal(tag,true);
        const full=await rpc(method,original(arg),true);
        if(alternate?.original===full.hash){
          for(const tx of full.transactions) tx.blockHash=arg;
          Object.assign(full,alternate.header,{transactions:full.transactions});
        }
        alterFull?.(full);
        return full;
      }
      if(pinned.has(method) || method==='eth_getProof'){
        if(method==='eth_getTransactionCount' && tag==='pending') return rpc(method,...params);
        const ref=params.at(-1);
        assert.equal(ref.requireCanonical,true);
        const key=original(ref.blockHash);
        const header=await rpc('eth_getBlockByHash',key,false);
        if(!header) throw Object.assign(new Error('unknown block'),{code:-32000});
        assert.equal((await block(header.number)).hash,key);
        if(method==='eth_getProof'){
          assert.equal(id,1);
          assert.deepEqual(tag,[]);
          const proof=await rpc(method,arg,tag,header.number);
          inspectProof?.(proof,arg,ref.blockHash);
          return proof;
        }
        if(alternate?.original===header.hash && method==='eth_getBalance' && arg===from)
          return hex(BigInt(await rpc(method,arg,header.number))+credit);
        return rpc(method,arg,header.number);
      }
      assert(['eth_chainId','eth_getTransactionReceipt','eth_getTransactionByHash'].includes(method));
      const result=await rpc(method,...params);
      if(alternate && result.blockHash===alternate.original){
        result.blockHash=alternate.header.hash;
        for(const log of result.logs??[])log.blockHash=result.blockHash;
      }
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
  const single=w=>reviewV3Receipt(w,build,quote,chain,transactionHash,current);
  async function replayHeader(original,receipt){
    const fullBlock=await rpc('eth_getBlockByHash',original.hash,true);
    return canonicalGanacheBlock({chainId:'0x1',block:original,fullBlock,rows:[receipt],index:0,
      signedHex:signedTransaction}).block;
  }
  // Give the payer the actual priority fee in an isolated mining branch.
  // A forged balance adjustment would disagree with the account trie.
  async function asMiner(reverted){
    const snap=await rpc('evm_snapshot'),miner=await rpc('eth_coinbase');
    try{
      assert(await rpc('miner_setEtherbase',from));
      assert.equal(await rpc('eth_sendRawTransaction',signedTransaction),transactionHash);
      const receipt=await rpc('eth_getTransactionReceipt',transactionHash);
      assert.equal(receipt.status,reverted?'0x0':'0x1');
      const original=await block(receipt.blockNumber);
      assert.equal(original.miner,from);
      const header=await replayHeader(original,receipt);
      const result=await single(node({alternate:{original:original.hash,header}}));
      assert.equal(result.blockHash,header.hash);
      return result;
    }finally{
      assert(await rpc('miner_setEtherbase',miner));
      assert(await rpc('evm_revert',snap));
    }
  }
  async function settle(reverted){
    const beneficiary=id===1?await asMiner(reverted):null;
    assert.equal(await mine(signedTransaction,reverted),transactionHash);
    const receipt=await rpc('eth_getTransactionReceipt',transactionHash);
    assert.equal(receipt.status,reverted?'0x0':'0x1');
    const original=await block(receipt.blockNumber);
    let mined=original;
    if(id===1 && reverted){
      // Ganache commits a noncanonical zero status. Reject that exact block
      // before replaying the same EVM outcome under a canonical receipt root.
      await assert.rejects(single(node()),/交易、回执或区块头与收录区块不一致/);
      await assert.rejects(reviewV3Witness(node(),node(),build,quote,chain,transactionHash,current));
      mined=await replayHeader(original,receipt);
      assert.notEqual(mined.hash,original.hash);
    }
    const ledger=options=>node({alternate:mined===original?undefined:{original:original.hash,header:mined},...options});
    const paired=w=>reviewV3Witness(ledger(),w,build,quote,chain,transactionHash,current);
    const observed=[new Set(),new Set(),new Set()];
    const tracked=i=>ledger({inspectProof:(_,address,hash)=>observed[i].add(hash+address)});
    const one=await single(tracked(0));
    const both=await reviewV3Witness(tracked(1),tracked(2),build,quote,chain,transactionHash,current);
    const addresses=[from,to,build.executor.factory,...Object.keys(build.codeDependencies)];
    const expected=new Set(id===1?[mined.parentHash,mined.hash].flatMap(h=>addresses.map(a=>h+a)):[]);
    for(const reads of observed)assert.deepEqual(reads,expected);
    assert.deepEqual(both,{...one,coverage:'COVERED',prior:null,
      checkpoint:{number:String(BigInt(receipt.blockNumber)),hash:mined.hash}});
    assert.equal(one.status,reverted?'REVERTED':'SUCCESS');
    assert.equal(one.spent,reverted?'0':quote.consumedIn);
    assert.equal(one.received,reverted?'0':quote.grossBuyAmount);
    assert.equal(one.unusedInput,String(BigInt(build.approvalForMaximumInput.requiredInput)-BigInt(one.spent)));
    assert.equal(one.feeWei,String(BigInt(receipt.effectiveGasPrice)*BigInt(receipt.gasUsed)));
    // Controlled alternate observation for a payer that receives the tip.
    // Keep the real mined results separate from this accounting check.
    const net=BigInt(mined.baseFeePerGas)*BigInt(receipt.gasUsed);
    const credit=BigInt(one.feeWei)-net;
    assert(credit>0n);
    function alternateHeader(changes){
      const header={...mined,...changes};
      if(id===1)header.hash=evmHeaderHash('0x1',header);
      return {original:original.hash,header};
    }
    const alternate=alternateHeader({miner:from});
    const aliased=beneficiary??await single(node({alternate,credit}));
    assert.deepEqual(aliased,{...one,blockHash:beneficiary?.blockHash??alternate.header.hash,payerNetDebitWei:String(net)});
    await assert.rejects(single(node({alternate})));
    if(id===1){
      await assert.rejects(single(node({alternate,credit})));
      for(const [target,hash,field] of [[from,mined.parentHash,'nonce'],[from,mined.hash,'balance'],
        [to,mined.hash,'codeHash'],[build.executor.factory,mined.parentHash,'accountProof'],
        [quote.executionBinding.sellToken,mined.hash,'codeHash']]){
        let touched=false;
        const tampered=ledger({inspectProof:(proof,address,at)=>{
          if(target!==address || hash!==at)return;
          touched=true;
          if(field==='accountProof')proof.accountProof=[];
          else if(field==='codeHash')proof.codeHash=utils.keccak256('0x');
          else proof[field]=hex(BigInt(proof[field])+1n);
        }});
        await assert.rejects(target===from?single(tampered):paired(tampered));
        assert(touched);
      }
      // Both peers agree on a self-consistent header. Only reconstruction
      // from the actual transaction or receipt can refute each wrong root.
      for(const key of ['transactionsRoot','receiptsRoot']){
        const bad=alternateHeader({[key]:mined.stateRoot});
        const peer=()=>node({alternate:bad});
        await assert.rejects(single(peer()));
        await assert.rejects(reviewV3Witness(peer(),peer(),build,quote,chain,transactionHash,current));
      }
      // Only the witness supplies different signed bytes under the same hash.
      let changed=false;
      await assert.rejects(paired(ledger({alterFull:full=>{
        changed=true;
        full.transactions[0].input+='00';
      }})));
      assert(changed);
      // A parent with a changed root cannot match the stored parent hash.
      // The execution header must also survive a second canonical read.
      for(const parent of [true,false]){
        const peer=ledger();
        let reads=0;
        await assert.rejects(single({async request(req){
          const value=await peer.request(req);
          if(req.method==='eth_getBlockByNumber' && value.hash===(parent?mined.parentHash:mined.hash)){
            if(++reads>1 || parent)return {...value,receiptsRoot:mined.stateRoot};
          }
          return value;
        }}));
        assert(reads>=(parent?1:2));
      }
    }
    await assert.rejects(paired(ledger({wrongFee:true})));
    if(id!==1) await assert.rejects(paired(node({wrongRoot:true})));
    return mined===original?both:{...both,ganacheBlockHash:original.hash,canonicalReceiptReplay:true};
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
