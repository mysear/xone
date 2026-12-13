import assert from 'node:assert/strict';

const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>'0x'+BigInt(n).toString(16).padStart(64,'0');
const data=values=>'0x'+values.map(x=>word(x).slice(2)).join('');
const feeRecipient='0x0000000000000000000000000000000000000040';
const other='0x0000000000000000000000000000000000000041';

export function ledger(id,{ready:p,fields,options},signed,code,{revert=false,side=false,pending,lag=false}={}){
  const {caller,recipient,poolId,opFees:op,transaction:t,fundingObservation:f}=p;
  const {sellToken:sell,buyToken:buy}=fields;
  const pool=options.chains[0].pools[0],meta=pool.execution.directV2Router;
  const forward=sell===pool.token0;
  const orient=(a,b)=>forward?[a,b]:[b,a];
  const [poolIn,poolOut]=orient(1000000n,2000000n);
  const spent=revert?0n:BigInt(p.requiredInput),received=revert?0n:BigInt(p.grossBuyAmount);
  const fee=op?spent*30n/10000n:0n;
  const gas=100000n,price=BigInt(f.base_fee_per_gas)+BigInt(t.maxPriorityFeePerGas);
  const total=gas*price+(op?1001n+307n:0n);
  const b=p.snapshotRef.block;
  const anchor={number:quantity(b.number_or_slot),hash:b.hash,parentHash:b.parent_hash,
    timestamp:quantity(BigInt(b.timestamp_ms)/1000n),baseFeePerGas:quantity(f.base_fee_per_gas),
    gasLimit:'0x1c9c380',gasUsed:'0x0',stateRoot:word(7),transactions:[]};
  const block={...anchor,number:quantity(BigInt(anchor.number)+1n),timestamp:quantity(BigInt(anchor.timestamp)+1n),
    hash:word(pending?501:101),parentHash:b.hash,stateRoot:word(8),gasUsed:pending?'0x0':quantity(gas+(side?50000n:0n)),
    transactions:pending?[]:side?[signed.hash,word(45)]:[signed.hash]};
  const position={blockHash:block.hash,blockNumber:block.number,transactionIndex:'0x0'};
  const tx=pending?{...signed,gasPrice:t.maxFeePerGas,blockHash:null,blockNumber:null,transactionIndex:null}:
    {...signed,...position,gasPrice:quantity(price)};
  const receipt={...position,from:caller,to:t.to,type:t.type,status:revert?'0x0':'0x1',contractAddress:null,
    gasUsed:quantity(gas),cumulativeGasUsed:quantity(gas),effectiveGasPrice:quantity(price),
    transactionHash:signed.hash,logs:[],...(op?{l1Fee:quantity(1001),operatorFee:quantity(307)}:{})};
  const rows=[receipt];
  let index=0;
  function emit(row,address,signature,indexed,values){
    const {blockHash,blockNumber,transactionIndex,transactionHash}=row;
    row.logs.push({blockHash,blockNumber,transactionIndex,transactionHash,logIndex:quantity(index++),
      address,topics:[id(signature),...indexed.map(word)],data:data(values),removed:false});
  }
  const transfer='Transfer(address,address,uint256)';
  if(!revert){
    emit(receipt,sell,transfer,[caller,poolId],[spent]);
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
    const row={...receipt,transactionHash:block.transactions[1],transactionIndex:'0x1',from:other,to:sell,
      gasUsed:quantity(50000),cumulativeGasUsed:block.gasUsed,status:'0x1',logs:[]};
    emit(row,sell,transfer,[other,caller],[7n]);
    rows.push(row);
  }
  const after={sell:BigInt(f.token_balance)-spent+(side?7n:0n),buy:received,
    allowance:BigInt(f.allowance)-spent,balance:BigInt(f.native_balance)-total,
    poolIn:poolIn+spent-fee,poolOut:poolOut-received,fee,heldIn:0n,heldOut:0n};
  const before={sell:BigInt(f.token_balance),buy:0n,allowance:BigInt(f.allowance),
    balance:BigInt(f.native_balance),poolIn,poolOut,fee:0n,heldIn:0n,heldOut:0n};
  const methods=[];
  const provider={async request({method,params:[arg,pin]}){
    methods.push(method);
    if(method==='eth_chainId') return t.chainId;
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0') return {number:arg,hash:meta.genesisHash};
      if(arg==='latest') return block;
      if(arg==='finalized') return lag?anchor:block;
      if(arg===anchor.number) return anchor;
      if(arg===block.number) return block;
    }
    if(method==='eth_getBlockReceipts' && arg===block.hash) return rows;
    if(method==='eth_getTransactionReceipt' && arg===signed.hash) return pending?null:receipt;
    if(method==='eth_getTransactionByHash' && arg===signed.hash)
      return !pending||pending==='SEEN_PENDING'?tx:null;
    assert(pin?.requireCanonical===true);
    const state=pin.blockHash===anchor.hash?before:pin.blockHash===block.hash?after:null;
    if(!state) throw Object.assign(new Error('unknown block'),{code:-32000});
    if(method==='eth_getCode' && Object.hasOwn(code,arg)) return code[arg];
    if(method==='eth_getBalance' && arg===caller) return quantity(state.balance);
    if(method==='eth_getTransactionCount' && arg===caller)
      return (!pending && state===after) || pending==='NONCE_CONSUMED'?quantity(BigInt(t.nonce)+1n):t.nonce;
    if(method==='eth_call'){
      const call=(to,sig,args=[])=>arg.to===to && arg.data===id(sig).slice(0,10)+data(args).slice(2);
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
  return {provider,tx,receipt,rows,before,after,total,methods,block,anchor};
}
