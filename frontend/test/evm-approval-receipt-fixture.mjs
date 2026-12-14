// Synthetic, isolated ledger. The test signer matches the DirectV2 browser
// export. No RPC server receives a signed transaction or a signing request.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {sealBlock} from './direct-v2-block.js';
import {opDeposit} from './direct-v2-deposit.js';
import {receiptFees} from './direct-v2-ledger.js';

const {utils:u}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const signer=new u.SigningKey(u.id('xone-direct-v2-local-fixture-only'));
const owner=u.computeAddress(signer.publicKey).toLowerCase();
const abi=new u.Interface(['function approve(address,uint256)','function allowance(address,address)',
  'event Approval(address indexed owner,address indexed spender,uint256 amount)']);
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>u.hexZeroPad(quantity(n),32);
export function approval(chain=56,pancake=false){
  const token='0x'+'12'.repeat(20),spender=pancake?'0x1b81d678ffb9c0263b24a97847620c99d213eb14':'0x'+'34'.repeat(20);
  return {action:'APPROVE',chainKey:'evm:'+chain,owner,token,spender,amount:'89',
    requiredInput:'89',observedAllowance:'0',quoteId:'ab'.repeat(32),quoteBlockHash:word(8),
    preparationHash:'cd'.repeat(32),bindingHash:'ef'.repeat(32),
    executionAdapterVersion:pancake?'pancake-v3/bsc-official-swap-router-single-1':
      chain===56?'direct-v2/1':'uniswap-v2-router02/1.1.0-beta.0',
    blockHash:word(9),blockNumber:'10',expiresAtMs:1600000000000,
    transaction:{chainId:quantity(chain),from:owner,to:token,value:'0x0',data:abi.encodeFunctionData('approve',[spender,89])},
    signed:false,submitted:false};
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

export function ledger(pkg=approval(),fault=''){
  const {token,spender,amount,transaction:{chainId,data}}=pkg;
  assert.equal(pkg.owner,owner);
  const key=fault==='signer'?new u.SigningKey(u.id('other local fixture')):signer;
  const type=fault==='legacy'||fault==='unprotected'?0:fault==='type1'?1:2;
  const network=Number(chainId);
  const accessList=type===1?[{address:token,storageKeys:[word(12)]}]:[];
  const body={type,chainId:fault==='unprotected'?0:network,nonce:3,
    ...(type===2?{maxPriorityFeePerGas:2,maxFeePerGas:9}:{gasPrice:5}),
    gasLimit:80000,to:token,value:0,data:fault==='input'?abi.encodeFunctionData('approve',[spender,12]):data,
    ...(type!==0?{accessList}:{})};
  const signature=key.signDigest(u.keccak256(u.serializeTransaction(body)));
  const wire=u.serializeTransaction(body,signature),hash=u.keccak256(wire);
  const op=[10,8453].includes(body.chainId);
  const first=BigInt(pkg.blockNumber)+1n,time=op?1770000000:1670000000;
  // A different, internally consistent block can occupy the original height.
  // On re-inclusion the same signed call belongs to its child.
  const sibling={number:quantity(first),parentHash:pkg.blockHash,timestamp:quantity(time),
    baseFeePerGas:'0x3',gasLimit:quantity(30000000),gasUsed:'0x0',stateRoot:word(57),transactions:[]};
  seal(network,sibling,[],[]);
  const moved=fault==='reincluded',height=moved?first+1n:first;
  const shared={from:owner,to:token,type:quantity(type),transactionIndex:op?'0x1':'0x0',blockNumber:quantity(height)};
  const v=type!==0?signature.recoveryParam:u.parseTransaction(wire).v;
  const tx={...shared,hash,chainId:quantity(body.chainId),input:body.data,nonce:'0x3',gas:quantity(body.gasLimit),value:'0x0',
    ...(type!==0?{accessList}:{}),...(type===2?{maxPriorityFeePerGas:'0x2',maxFeePerGas:'0x9'}:{}),
    gasPrice:'0x5',r:signature.r,s:signature.s,v:quantity(v)};
  const event=abi.encodeEventLog(abi.getEvent('Approval'),[owner,fault==='spender'?token:spender,
    fault==='amount'?100:amount]);
  const reverted=fault==='revert';
  const log={...event,address:token,logIndex:'0x0',removed:false,transactionHash:hash,
    transactionIndex:shared.transactionIndex,blockNumber:shared.blockNumber};
  const row={...shared,transactionHash:hash,status:reverted?'0x0':'0x1',gasUsed:quantity(46000),
    cumulativeGasUsed:quantity(46000),contractAddress:null,effectiveGasPrice:fault==='fee'?'0x6':'0x5',
    logs:reverted||fault==='missing'?[]:[log]};
  const block={number:shared.blockNumber,parentHash:moved?sibling.hash:pkg.blockHash,timestamp:quantity(time+Number(moved)),
    baseFeePerGas:'0x3',gasLimit:quantity(30000000),gasUsed:row.gasUsed,stateRoot:word(55),transactions:[hash]};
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
    stateRoot:word(56),gasUsed:'0x0',transactions:[]};
  seal(network,head,[],[]);
  const allowance=abi.encodeFunctionData('allowance',[owner,spender]);
  const state={hash,block,head,tx,row,mode:'mined',canonical:'original',priorReads:0,reads:[],unexpected:[],async request({method,params}){
    state.reads.push(method);
    const [arg,option]=params;
    if(method==='eth_chainId')return chainId;
    if(method==='eth_getTransactionByHash'||method==='eth_getTransactionReceipt'){
      assert.equal(arg,hash);
      if(state.mode==='absent')return null;
      if(method==='eth_getTransactionReceipt')return state.mode==='pending'?null:row;
      if(state.mode==='pending')return {...tx,blockNumber:null,blockHash:null,transactionIndex:null};
      return tx;
    }
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0')return state.genesis;
      if(arg===state.anchor.number)return state.anchor;
      if(arg==='latest')return state.tip;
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
    if(method==='eth_getBlockReceipts'){
      assert.equal(arg,block.hash);
      return rows;
    }
    if(method==='eth_call'){
      assert.equal(arg.to,token);
      assert.equal(arg.data,allowance);
      assert.equal(option.requireCanonical,true);
      if(![head.hash,block.hash,...Array.from(state.extensions.values(),b=>b.hash)].includes(option.blockHash) && fault!=='pin')
        throw Object.assign(Error('unknown block'),{code:-32000});
      if(reverted)return word(pkg.observedAllowance);
      return word(fault==='changed' && option.blockHash===head.hash?17:amount);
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
    head.stateRoot=word(12345);
    seal(network,head,[],[]);
  };
  // Extend a local fork with independently RLP-sealed empty headers. The
  // numbered reads, latest and finalized tags can move independently.
  state.extend=(count=1)=>{
    for(let i=0;i<count;i++){
      const parent=state.tip;
      const child={...parent,parentHash:parent.hash,number:quantity(BigInt(parent.number)+1n),
        timestamp:quantity(BigInt(parent.timestamp)+1n),stateRoot:word(BigInt(parent.stateRoot)+1n)};
      seal(network,child,[],[]);
      state.extensions.set(child.number,child);
      state.tip=child;
    }
    return state.tip;
  };
  return state;
}
