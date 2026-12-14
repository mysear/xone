import assert from 'node:assert/strict';
import {fjordDataFee} from '../src/direct-v2-op-fees.js';
import {opDeposit} from './direct-v2-deposit.js';
import {baseTokens} from './direct-v2-codes.js';
import {accountState,neighborTransaction,replacementTransaction,sealBlock} from './direct-v2-block.js';

const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>'0x'+BigInt(n).toString(16).padStart(64,'0');
const data=values=>'0x'+values.map(x=>word(x).slice(2)).join('');
const feeRecipient='0x0000000000000000000000000000000000000040';

// Use the actual test wallet bytes before the simulated RPC reconstructs tx fields.
// Only the resulting charge observations go into this in-memory receipt.
export function receiptFees(raw,gasPrice=400000){
  const rates={l1GasPrice:quantity(gasPrice),l1BaseFeeScalar:'0x1',l1BlobBaseFee:'0x1',
    l1BlobBaseFeeScalar:quantity(1000000),operatorFeeScalar:'0x0',operatorFeeConstant:quantity(307),
    daFootprintGasScalar:quantity(400)};
  const {l1,l1GasUsed}=fjordDataFee(raw,rates);
  return {...rates,l1Fee:quantity(l1),l1GasUsed:quantity(l1GasUsed),operatorFee:rates.operatorFeeConstant};
}

// The original hash remains missing. Only the competing wire is mined.
// A top-up between quote and parent funds a price above the initial reserve.
export async function repricedLedger(utils,wallet,fixture,original,code){
  const p=fixture.ready,t=p.transaction;
  const maxFeePerGas='0xab123456789abc',maxPriorityFeePerGas='0x13b16b00b51fcd';
  const raw=await wallet.signTransaction({type:2,chainId:Number(t.chainId),nonce:Number(t.nonce),
    gasLimit:t.gas,maxFeePerGas,maxPriorityFeePerGas,to:t.to,value:t.value,data:t.data,accessList:[]});
  const {hash,v,r,s}=utils.parseTransaction(raw);
  assert.notEqual(hash,original.hash);
  const signed={...t,maxFeePerGas,maxPriorityFeePerGas,hash,v:quantity(v),r,s,input:t.data};
  const charges=p.opFees?receiptFees(raw):null;
  return ({revert=false,fees=charges,descendants=1,finalizedDepth=0,lag=false}={})=>{
    const view=ledger(utils,fixture,signed,code,fees,{revert,descendants,finalizedDepth,lag,openingFunds:10n**23n});
    const rpc=view.provider.request;
    view.provider.request=req=>req.method==='eth_getTransactionByHash' && req.params[0]===original.hash?
      Promise.resolve(null):rpc(req);
    return view;
  };
}

export function ledger(utils,{ready:p,fields,options},signed,code,charges,
  {revert=false,side=false,pending,replacement,descendants=0,finalizedDepth=0,lag=false,operatorOracle,depositRates=charges,payerCharges=charges,
    parentOfParent=p.snapshotRef.block.hash,buyOffset=0n,flagged=false,
    pointerValue=BigInt(baseTokens.implementation),logicCode,allowanceBit=false,upgradeEmitter,
    openingAllowance=BigInt(p.fundingObservation.allowance),openingFunds=BigInt(p.fundingObservation.native_balance),
    preserve=false,emitApproval=false,bscRuntime=false}={}){
  const {id}=utils;
  const {caller,recipient,poolId,opFees:op,transaction:t,fundingObservation:f}=p;
  const {sellToken:sell,buyToken:buy}=fields;
  const pool=options.chains[0].pools[0],meta=pool.execution.directV2Router;
  const forward=sell===pool.token0;
  const orient=(a,b)=>forward?[a,b]:[b,a];
  const [poolIn,poolOut]=orient(1000000n,2000000n);
  const consumed=pending==='NONCE_CONSUMED',empty=pending && !consumed;
  const spent=revert||pending?0n:BigInt(p.requiredInput),received=revert||pending?0n:BigInt(p.grossBuyAmount);
  const fee=op?spent*30n/10000n:0n;
  const gas=consumed?25300n:100000n,price=BigInt(f.base_fee_per_gas)+BigInt(signed.maxPriorityFeePerGas);
  const total=gas*price+(op?BigInt(payerCharges.l1Fee)+BigInt(payerCharges.operatorFee):0n);
  const b=p.snapshotRef.block;
  const anchor={number:quantity(b.number_or_slot),hash:b.hash,parentHash:b.parent_hash,
    timestamp:quantity(BigInt(b.timestamp_ms)/1000n),baseFeePerGas:quantity(f.base_fee_per_gas),
    gasLimit:'0x1c9c380',gasUsed:'0x0',stateRoot:word(7),transactions:[]};
  // Keep the quoted snapshot immutable. A separate canonical parent commits
  // the initial account independently of the post-inclusion proof.
  const funds=openingFunds,nextNonce=quantity(BigInt(t.nonce)+1n);
  const after={sell:BigInt(f.token_balance)-spent+(side?7n:0n),buy:received+buyOffset,
    allowance:openingAllowance-(preserve?0n:spent),balance:funds-total,
    poolIn:poolIn+spent-fee,poolOut:poolOut-received,fee,heldIn:0n,heldOut:0n};
  const before={sell:BigInt(f.token_balance),buy:buyOffset,allowance:openingAllowance,
    balance:funds,poolIn,poolOut,fee:0n,heldIn:0n,heldOut:0n};
  // Independent of discovery. For Base, use the archive's mapping bases and
  // the extra USDC implementation slot. Only the account contents are staged.
  const base=options.chains[0].chainKey==='evm:8453';
  const slot=(owner,index)=>utils.keccak256(utils.defaultAbiCoder.encode(['address','uint256'],[owner,index]));
  const [input,output]=base?orient(3,9):orient(bscRuntime?1:0,3);
  const sellKeys=[slot(caller,input),slot(t.to,input),slot(poolId,input),slot(t.to,slot(caller,input+1))];
  if(op)sellKeys.push(slot(feeRecipient,input));
  const buyKeys=[slot(recipient,output),slot(t.to,output),slot(poolId,output)];
  if(base)(forward?buyKeys:sellKeys).push(baseTokens.pointer);
  function account(token,keys,values){
    if(base && token===baseTokens.usdc){
      // An untouched executor with zero visible balance can carry bit 255.
      if(flagged)values[1]|=1n<<255n;
      if(allowanceBit && token===sell)values[3]|=1n<<255n;
      values.push(pointerValue);
    }
    assert.equal(keys.length,values.length);
    return [token,keys.map((k,i)=>[k,values[i]]),code[token]];
  }
  const accounts=(state,nonce)=>accountState(utils,caller,nonce,state.balance,[
    account(sell,sellKeys,[state.sell,state.heldIn,state.poolIn,state.allowance,...(op?[state.fee]:[])]),
    account(buy,buyKeys,[state.buy,state.heldOut,state.poolOut]),
    ...(base?[[baseTokens.implementation,[],logicCode??code[baseTokens.implementation]]]:[])
  ]);
  const initial=accounts(before,t.nonce),final=empty?initial:accounts(after,nextNonce);
  const parent={...anchor,number:quantity(BigInt(anchor.number)+1n),timestamp:quantity(BigInt(anchor.timestamp)+1n),
    parentHash:parentOfParent,stateRoot:initial.stateRoot};
  sealBlock(utils,parent,[],[],op);
  const depositGas=op?46230n:0n;
  const block={...anchor,number:quantity(BigInt(parent.number)+1n),timestamp:quantity(BigInt(parent.timestamp)+1n),
    hash:word(pending?501:101),parentHash:parent.hash,stateRoot:final.stateRoot,gasUsed:empty?'0x0':quantity(depositGas+gas+(side?50000n:0n)),
    transactions:empty?[]:[signed.hash]};
  const deposit=op && !empty?opDeposit(block,depositRates):null;
  if(deposit)block.transactions.unshift(deposit.hash);
  const position={blockHash:block.hash,blockNumber:block.number,transactionIndex:deposit?'0x1':'0x0'};
  const candidate=consumed?replacementTransaction(utils,t,replacement):signed;
  if(consumed)block.transactions[block.transactions.length-1]=candidate.hash;
  const tx=empty?{...signed,gasPrice:t.maxFeePerGas,blockHash:null,blockNumber:null,transactionIndex:null}:
    {...candidate,...position,gasPrice:quantity(price)};
  const transactions=deposit?[deposit,tx]:[tx];
  const receipt={...position,from:tx.from,to:tx.to,type:t.type,status:revert?'0x0':'0x1',contractAddress:null,
    gasUsed:quantity(gas),cumulativeGasUsed:quantity(depositGas+gas),effectiveGasPrice:quantity(price),
    transactionHash:tx.hash,logs:[],...charges};
  const rows=[receipt];
  if(deposit)rows.unshift({...position,transactionIndex:'0x0',transactionHash:deposit.hash,type:deposit.type,
    from:deposit.from,to:deposit.to,contractAddress:null,status:'0x1',gasUsed:quantity(depositGas),
    cumulativeGasUsed:quantity(depositGas),effectiveGasPrice:'0x0',depositNonce:deposit.nonce,
    depositReceiptVersion:'0x1',l1Fee:'0x0',logs:[]});
  let index=0;
  function emit(row,address,signature,indexed,values){
    const {blockHash,blockNumber,transactionIndex,transactionHash}=row;
    row.logs.push({blockHash,blockNumber,transactionIndex,transactionHash,logIndex:quantity(index++),
      address,topics:[id(signature),...indexed.map(word)],data:data(values),removed:false});
  }
  const transfer='Transfer(address,address,uint256)';
  if(!revert && !pending){
    const approval=()=>emit(receipt,sell,'Approval(address,address,uint256)',[caller,t.to],[after.allowance]);
    if(emitApproval===true)approval();
    emit(receipt,sell,transfer,[caller,poolId],[spent]);
    if(emitApproval==='after')approval();
    emit(receipt,buy,transfer,[poolId,recipient],[received]);
    if(fee){
      emit(receipt,sell,transfer,[poolId,feeRecipient],[fee]);
      emit(receipt,poolId,'Fees(address,uint256,uint256)',[t.to],orient(fee,0n));
    }
    emit(receipt,poolId,op?'Sync(uint256,uint256)':'Sync(uint112,uint112)',[],
      orient(poolIn+spent-fee,poolOut-received));
    emit(receipt,poolId,op?'Swap(address,address,uint256,uint256,uint256,uint256)':
      'Swap(address,uint256,uint256,uint256,uint256,address)',[t.to,recipient],
      [...orient(spent,0n),...orient(0n,received)]);
  }
  if(side){
    const neighbor=neighborTransaction(utils,t,sell,quantity(price));
    transactions.push({...neighbor,...position,transactionIndex:quantity(rows.length)});
    block.transactions.push(neighbor.hash);
    const row={...receipt,transactionHash:neighbor.hash,transactionIndex:quantity(rows.length),from:neighbor.from,to:sell,
      gasUsed:quantity(50000),cumulativeGasUsed:block.gasUsed,status:'0x1',logs:[]};
    emit(row,sell,transfer,[neighbor.from,caller],[7n]);
    if(upgradeEmitter){
      emit(row,upgradeEmitter,'Upgraded(address)',[neighbor.from],[]);
      emit(row,upgradeEmitter,'Upgraded(address)',[baseTokens.implementation],[]);
    }
    rows.push(row);
  }
  if(empty){transactions.length=0;rows.length=0;}
  sealBlock(utils,block,transactions,rows,op);
  const full={...block,transactions:structuredClone(transactions)};
  const children=[];
  for(let i=0;i<descendants;i++){
    const prior=children.at(-1)??block;
    const child={...prior,number:quantity(BigInt(prior.number)+1n),parentHash:prior.hash,
      timestamp:quantity(BigInt(prior.timestamp)+1n),transactions:[],gasUsed:'0x0'};
    sealBlock(utils,child,[],[],op);
    children.push(child);
  }
  const isAfter=hash=>hash===block.hash || children.some(h=>h.hash===hash);
  const methods=[],operatorReads=[],proofReads=[],tokenReads=[];
  const proofs={before:initial.proof,after:final.proof};
  const tokens={before:initial,after:final};
  const provider={async request({method,params}){
    const [arg,pin,at]=params;
    methods.push(method);
    if(method==='eth_chainId') return t.chainId;
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0') return {number:arg,hash:meta.genesisHash};
      if(arg==='latest') return children.at(-1)??block;
      if(arg==='finalized') return lag?anchor:finalizedDepth?children[finalizedDepth-1]:block;
      if(arg===anchor.number) return anchor;
      if(arg===parent.number) return parent;
      if(arg===block.number) return block;
      const child=children.find(h=>h.number===arg);
      if(child)return child;
    }
    if(method==='eth_getBlockReceipts' && arg===block.hash) return rows;
    if(method==='eth_getBlockByHash'){
      assert(!empty && arg===block.hash && pin===true);
      return full;
    }
    if(method==='eth_getTransactionByBlockHashAndIndex'){
      assert(deposit && arg===block.hash && pin==='0x0');
      return deposit;
    }
    if(method==='eth_getTransactionReceipt')return pending?null:rows.find(row=>row.transactionHash===arg)??null;
    if(method==='eth_getTransactionByHash' && arg===signed.hash)
      return !pending||pending==='SEEN_PENDING'?tx:null;
    if(method==='eth_getProof'){
      if(pending)assert.equal(arg,caller);
      assert([caller,sell,buy].includes(arg) || (base && arg===baseTokens.implementation));
      const keys=arg===sell?sellKeys:arg===buy?buyKeys:[];
      assert.deepEqual(params,[arg,keys,{blockHash:at.blockHash,requireCanonical:true}]);
      if(parent.hash!==at.blockHash && !isAfter(at.blockHash))
        throw Object.assign(new Error('unknown block'),{code:-32000});
      if(arg!==caller){
        tokenReads.push([arg,at.blockHash]);
        return (at.blockHash===parent.hash?initial:final)[arg===sell?'sell':arg===buy?'buy':'logic'];
      }
      proofReads.push(at.blockHash);
      return at.blockHash===parent.hash?proofs.before:proofs.after;
    }
    assert(pin?.requireCanonical===true);
    const state=pin.blockHash===parent.hash?before:isAfter(pin.blockHash)?after:null;
    if(!state) throw Object.assign(new Error('unknown block'),{code:-32000});
    if(method==='eth_getCode' && Object.hasOwn(code,arg)) return code[arg];
    if(method==='eth_getBalance' && arg===caller) return quantity(state.balance);
    if(method==='eth_getTransactionCount' && arg===caller)
      return !empty && state===after?nextNonce:t.nonce;
    if(method==='eth_call'){
      const call=(to,sig,args=[])=>arg.to===to && arg.data===id(sig).slice(0,10)+data(args).slice(2);
      if(op && call('0x420000000000000000000000000000000000000f','getOperatorFee(uint256)',[gas])){
        assert.equal(pin.blockHash,block.hash);
        assert.equal(arg.from,caller);
        assert.deepEqual(Object.keys(arg).sort(),['data','from','to']);
        operatorReads.push(pin.blockHash);
        if(operatorOracle===undefined) throw new Error('Missing operator fee proof');
        return operatorOracle;
      }
      if(call(poolId,'factory()')) return word(meta.factory);
      if(op && call(poolId,'poolFees()')) return word(feeRecipient);
      if(op && call(meta.factory,'getFee(address,bool)',[poolId,0])) return word(30);
      if(call(sell,'allowance(address,address)',[caller,t.to])) return word(state.allowance);
      for(const [token,owner,key] of [[sell,caller,'sell'],[buy,recipient,'buy'],[sell,poolId,'poolIn'],
        [buy,poolId,'poolOut'],[sell,t.to,'heldIn'],[buy,t.to,'heldOut'],[sell,feeRecipient,'fee']]){
        if(call(token,'balanceOf(address)',[owner])) return word(state[key]);
      }
    }
    throw new Error('Unexpected RPC '+method);
  }};
  return {provider,tx,receipt,rows,before,after,total,methods,operatorReads,proofReads,proofs,tokens,tokenReads,
    block,full,anchor,parent,deposit,children};
}
