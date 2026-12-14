// Synthetic, isolated ledger. The test signer matches the DirectV2 browser
// export. No RPC server receives a signed transaction or a signing request.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {accountState,sealBlock} from './direct-v2-block.js';
import {baseTokens} from './direct-v2-codes.js';
import {opDeposit} from './direct-v2-deposit.js';
import {receiptFees} from './direct-v2-ledger.js';

const {utils:u}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const signer=new u.SigningKey(u.id('xone-direct-v2-local-fixture-only'));
const owner=u.computeAddress(signer.publicKey).toLowerCase();
const abi=new u.Interface(['function approve(address,uint256)','function allowance(address,address)',
  'event Approval(address indexed owner,address indexed spender,uint256 amount)']);
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>u.hexZeroPad(quantity(n),32);
const weth='0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2';
const wbnb='0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c';
const usdt='0x55d398326f99059ff775485246999027b3197955';
export const ethereumUsdc='0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48';
const opUsdc='0x0b2c639c533813f4aa9d7837caf62653d097ff85';
const localToken='0x'+'12'.repeat(20);
export function approval(chain=56,pancake=false){
  const token=({1:weth,56:wbnb,10:opUsdc,8453:baseTokens.usdc,31337:localToken})[chain];
  const spender=pancake?'0x1b81d678ffb9c0263b24a97847620c99d213eb14':'0x'+'34'.repeat(20);
  return {action:'APPROVE',chainKey:'evm:'+chain,owner,token,spender,amount:'89',
    requiredInput:'89',observedAllowance:'0',quoteId:'ab'.repeat(32),quoteBlockHash:word(8),
    preparationHash:'cd'.repeat(32),bindingHash:'ef'.repeat(32),
    executionAdapterVersion:pancake?'pancake-v3/bsc-official-swap-router-single-1':
      [56,8453,10].includes(chain)?'direct-v2/1':'uniswap-v2-router02/1.1.0-beta.0',
    blockHash:word(9),blockNumber:'10',expiresAtMs:1600000000000,
    transaction:{chainId:quantity(chain),from:owner,to:token,value:'0x0',data:abi.encodeFunctionData('approve',[spender,89])},
    signed:false,submitted:false};
}

// The synthetic state commits the deployed code hashes directly. Keep slot
// indices and runtime pins independent of the wallet's layout selector.
const layouts=new Map([
  [ethereumUsdc,[10,'0xd80d4b7c890cb9d6a4893e6b52bc34b56b25335cb13716e0d1d31383e6b41505',
    '0x43506849d7c04f9138d1a2050bbf3a0c054402dd','0xcdfb7d322961af3acae7a8f7ee8b69c205b36f576cc5b077f170c7eb8ecbe3ea']],
  [weth,[4,'0xd0a06b12ac47863b5c7be4185c2deaad1c61557033f56c7d4ea74429cbb25e23']],
  [localToken,[2,'0x476f12a64f633ace0a770407de65dce50d3eb237c70815536cb36c92cb1dc697']],
  [wbnb,[4,'0xb7d84205eaaf83ce7b3940c6beaad6d22790255e34a9a2b486aa8cdfff118fe6']],
  [usdt,[2,'0x97a48aa4c129657440dafdacd4c836389734d28cc4a0ca7403e68da660a74a59']],
  [baseTokens.weth,[4,'0x8a3a1f6a9f9dce633117adee5b458245835a8645a8c8726a26382a4622508b1c']],
  [baseTokens.usdc,[10,'0xa6705a10bb756b5dea144591118be77d7af0c3eee3bf2dfe2583dcb0364fefab',
    baseTokens.implementation,'0x11b75a237997ab8328f65b2d5a55c10f0346d0a175741ed42ddf4f2c66b9e873']],
  [opUsdc,[10,'0xaad43333d28e146557f1c682e8a4226743fb231fdd00a577512233bd9e920008',
    '0xded3b9a8dbedc2f9cb725b55d0e686a81e6d06dc','0x24c6e8b8e0aaea31861e014c15e9da1564402d3512eb474d46def8e8bb2b2259']]
]);

function allowanceState({chainKey,token,spender},value,height,nonce='0x4',executorRuntime){
  // Base and Optimism deploy distinct WETH runtimes at the same address.
  const [index,hash,implementation,logicHash]=chainKey==='evm:10' && token===baseTokens.weth?
    [4,'0x779bbf2a738ef09d961c945116197e2ac764c1b39304b2b4418cd4e42668b173']:
    layouts.get(token)??[4,u.keccak256('0x6001')];
  const slot=(address,base)=>u.keccak256(u.defaultAbiCoder.encode(['address','uint256'],[address,base]));
  const slots=[[slot(spender,slot(owner,index)),BigInt(value)]];
  const contracts=[[token,slots,null,hash]];
  if(executorRuntime)contracts.push([spender,[],executorRuntime]);
  if(implementation){
    slots.push([baseTokens.pointer,BigInt(implementation)]);
    contracts.push([implementation,[],null,logicHash]);
  }
  // A distinct unrelated account keeps proofs from adjacent roots non-interchangeable.
  contracts.push(['0x0000000000000000000000000000000000000040',[[word(1),height]],'0x6000']);
  const trie=accountState(u,owner,nonce,1000000n,contracts);
  return {stateRoot:trie.stateRoot,value:word(value),proof(address,keys){
    const account=trie.accounts.find(a=>a.address===address);
    assert(account);
    const storageProof=keys.map(key=>{
      const entry=account.storageProof.find(row=>row.key===key);
      assert(entry);
      return entry;
    });
    return structuredClone({...account,storageProof});
  }};
}

function seal(chain,b,txs,rows){
  sealBlock(u,b,txs,rows,chain===10||chain===8453);
  if(chain!==1 && chain!==31337)return;
  // Ethereum post-Merge, pre-Shanghai. Encode the header independently.
  for(const key of ['withdrawalsRoot','blobGasUsed','excessBlobGas','parentBeaconBlockRoot','requestsHash'])delete b[key];
  Object.assign(b,{difficulty:'0x0',extraData:'0x',mixHash:word(1500)});
  const bytes=n=>BigInt(n)===0n?'0x':u.hexlify(BigInt(n));
  b.hash=u.keccak256(u.RLP.encode([b.parentHash,b.sha3Uncles,b.miner,b.stateRoot,b.transactionsRoot,
    b.receiptsRoot,b.logsBloom,bytes(b.difficulty),bytes(b.number),bytes(b.gasLimit),bytes(b.gasUsed),
    bytes(b.timestamp),b.extraData,b.mixHash,b.nonce,bytes(b.baseFeePerGas)]));
  for(const row of [...txs,...rows,...rows.flatMap(r=>r.logs)])row.blockHash=b.hash;
}

export function ledger(pkg=approval(),fault='',executorRuntime){
  const {token,spender,amount,transaction:{chainId,data}}=pkg;
  assert.equal(pkg.owner,owner);
  const speedup=['speedup','speedupRevert','speedupChanged','speedupBadEvent'].includes(fault);
  const replaced=speedup || ['replacement','forgedReplacement'].includes(fault);
  const tracking=replaced || fault==='unspent';
  const key=fault==='signer'||fault==='forgedReplacement'?new u.SigningKey(u.id('other local fixture')):signer;
  const type=fault==='legacy'||fault==='unprotected'?0:fault==='type1'?1:2;
  const network=Number(chainId);
  const accessList=type===1?[{address:token,storageKeys:[word(12)]}]:[];
  const body={type,chainId:fault==='unprotected'?0:network,nonce:3,
    ...(type===2?{maxPriorityFeePerGas:speedup?3:2,maxFeePerGas:speedup?12:9}:{gasPrice:5}),
    gasLimit:80000,to:token,value:0,data:fault==='input'||(replaced&&!speedup)?abi.encodeFunctionData('approve',[spender,12]):data,
    ...(type!==0?{accessList}:{})};
  const signature=key.signDigest(u.keccak256(u.serializeTransaction(body)));
  const wire=u.serializeTransaction(body,signature),hash=u.keccak256(wire);
  const op=[10,8453].includes(body.chainId);
  const first=BigInt(pkg.blockNumber)+1n,time=op?1770000000:1670000000;
  // A different, internally consistent block can occupy the original height.
  // On re-inclusion the same signed call belongs to its child.
  const sibling={number:quantity(first),parentHash:pkg.blockHash,timestamp:quantity(time),
    baseFeePerGas:'0x3',gasLimit:quantity(30000000),gasUsed:'0x0',stateRoot:word(57),transactions:[]};
  const prior=tracking?allowanceState(pkg,pkg.observedAllowance,first,'0x3',executorRuntime):null;
  if(prior)sibling.stateRoot=prior.stateRoot;
  seal(network,sibling,[],[]);
  const moved=fault==='reincluded'||tracking,height=moved?first+1n:first;
  const shared={from:owner,to:token,type:quantity(type),transactionIndex:op?'0x1':'0x0',blockNumber:quantity(height)};
  const v=type!==0?signature.recoveryParam:u.parseTransaction(wire).v;
  const tx={...shared,hash,chainId:quantity(body.chainId),input:body.data,nonce:'0x3',gas:quantity(body.gasLimit),value:'0x0',
    ...(type!==0?{accessList}:{}),...(type===2?{maxPriorityFeePerGas:quantity(body.maxPriorityFeePerGas),
      maxFeePerGas:quantity(body.maxFeePerGas)}:{}),
    gasPrice:speedup?'0x6':'0x5',r:signature.r,s:signature.s,v:quantity(v)};
  // The original pending wire and the same-nonce transaction in the block
  // are independently signed. No transaction fields come from a claimed nonce.
  let pending=tx;
  if(replaced){
    const original={...body,data,maxPriorityFeePerGas:2,maxFeePerGas:9};
    const sig=signer.signDigest(u.keccak256(u.serializeTransaction(original)));
    pending={...tx,input:data,maxPriorityFeePerGas:'0x2',maxFeePerGas:'0x9',gasPrice:'0x5',
      r:sig.r,s:sig.s,v:quantity(sig.recoveryParam),
      hash:u.keccak256(u.serializeTransaction(original,sig))};
    assert.notEqual(pending.hash,hash);
  }
  const granted=replaced&&!speedup?12:amount;
  const event=abi.encodeEventLog(abi.getEvent('Approval'),[owner,fault==='spender'?token:spender,
    fault==='amount'||fault==='speedupBadEvent'?100:granted]);
  const reverted=fault==='revert'||fault==='speedupRevert';
  const value=reverted?pkg.observedAllowance:granted;
  const mined=allowanceState(pkg,value,height,'0x4',executorRuntime);
  const latest=allowanceState(pkg,fault==='changed'||fault==='speedupChanged'?17:value,height+1n,'0x4',executorRuntime);
  const log={...event,address:token,logIndex:'0x0',removed:false,transactionHash:hash,
    transactionIndex:shared.transactionIndex,blockNumber:shared.blockNumber};
  const row={...shared,transactionHash:hash,status:reverted?'0x0':'0x1',gasUsed:quantity(46000),
    cumulativeGasUsed:quantity(46000),contractAddress:null,effectiveGasPrice:fault==='fee'?'0x6':tx.gasPrice,
    logs:reverted||fault==='missing'?[]:[log]};
  const block={number:shared.blockNumber,parentHash:moved?sibling.hash:pkg.blockHash,timestamp:quantity(time+Number(moved)),
    baseFeePerGas:'0x3',gasLimit:quantity(30000000),gasUsed:row.gasUsed,stateRoot:mined.stateRoot,transactions:[hash]};
  const transactions=[tx],rows=[row];
  if(op){
    const fees=receiptFees(wire),deposit=opDeposit(block,fees);
    Object.assign(row,fees);
    block.transactions.unshift(deposit.hash);
    transactions.unshift(deposit);
    rows.unshift({type:'0x7e',depositNonce:deposit.nonce,depositReceiptVersion:'0x1',transactionHash:deposit.hash,
      transactionIndex:'0x0',blockNumber:block.number,from:deposit.from,to:deposit.to,contractAddress:null,
      status:'0x1',gasUsed:quantity(46230),cumulativeGasUsed:quantity(46230),effectiveGasPrice:'0x0',logs:[]});
    block.gasUsed=row.cumulativeGasUsed=quantity(46000+46230);
  }
  seal(network,block,transactions,rows);
  const head={...block,number:quantity(height+1n),timestamp:quantity(time+Number(moved)+1),parentHash:block.hash,
    stateRoot:latest.stateRoot,gasUsed:'0x0',transactions:[]};
  seal(network,head,[],[]);
  const allowance=abi.encodeFunctionData('allowance',[owner,spender]);
  const state={hash:pending.hash,block,head,tx,row,mode:tracking?'pending':'mined',canonical:'original',priorReads:0,reads:[],unexpected:[],async request({method,params}){
    state.reads.push(method);
    const [arg,option]=params;
    if(method==='eth_chainId')return chainId;
    if(method==='eth_getTransactionByHash'||method==='eth_getTransactionReceipt'){
      if(speedup && arg===hash){
        assert.equal(state.mode,'absent');
        return method==='eth_getTransactionReceipt'?row:tx;
      }
      assert.equal(arg,pending.hash);
      if(state.mode==='absent')return null;
      if(method==='eth_getTransactionReceipt')return state.mode==='pending'?null:row;
      if(state.mode==='pending')return {...pending,blockNumber:null,blockHash:null,transactionIndex:null};
      return tx;
    }
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0')return state.genesis;
      if(arg===state.anchor.number)return state.anchor;
      if(arg==='latest')return tracking && (state.mode==='pending'||fault==='unspent')?sibling:state.tip;
      if(arg==='finalized')return state.finalized;
      if(arg===head.number)return head;
      if(state.extensions.has(arg))return state.extensions.get(arg);
      if(arg===sibling.number && !option){
        if(state.canonical==='missing')return null;
        if(state.canonical==='drift')return ++state.priorReads===1?sibling:block;
        if(moved || state.canonical==='replaced')return sibling;
      }
      assert.equal(arg,block.number);
      return option?{...block,transactions}:block;
    }
    if(method==='eth_getBlockByHash'){
      assert.equal(arg,block.hash);
      assert.equal(option,true);
      return structuredClone({...block,transactions});
    }
    if(method==='eth_getBlockReceipts'){
      assert.equal(arg,block.hash);
      return rows;
    }
    if(method==='eth_call'||method==='eth_getProof'||method==='eth_getTransactionCount'){
      const pin=method==='eth_getProof'?params[2]:option;
      assert.equal(pin.requireCanonical,true);
      if(!(tracking && pin.blockHash===sibling.hash) &&
        ![head.hash,block.hash,...Array.from(state.extensions.values(),b=>b.hash)].includes(pin.blockHash) && fault!=='pin')
        throw Object.assign(Error('unknown block'),{code:-32000});
      const snapshot=pin.blockHash===sibling.hash?prior:pin.blockHash===block.hash?mined:latest;
      if(method==='eth_getTransactionCount'){
        assert.equal(arg,owner);
        return snapshot.proof(arg,[]).nonce;
      }
      if(method==='eth_getProof')return snapshot.proof(arg,option);
      assert.equal(arg.to,token);
      assert.equal(arg.data,allowance);
      return snapshot.value;
    }
    state.unexpected.push(method);
    throw Error('unexpected wallet request');
  }};
  state.genesis={number:'0x0',hash:word(1111)};
  state.anchor={number:quantity(pkg.blockNumber),hash:pkg.blockHash};
  state.tip=head;
  state.sibling=sibling;
  state.finalized=block;
  state.extensions=new Map();
  state.forkHead=()=>{
    head.timestamp=quantity(BigInt(head.timestamp)+1n);
    seal(network,head,[],[]);
  };
  // Extend a local fork with independently RLP-sealed empty headers. The
  // numbered reads, latest and finalized tags can move independently.
  state.extend=(count=1)=>{
    for(let i=0;i<count;i++){
      const parent=state.tip;
      const child={...parent,parentHash:parent.hash,number:quantity(BigInt(parent.number)+1n),
        timestamp:quantity(BigInt(parent.timestamp)+1n)};
      seal(network,child,[],[]);
      state.extensions.set(child.number,child);
      state.tip=child;
    }
    return state.tip;
  };
  return state;
}
