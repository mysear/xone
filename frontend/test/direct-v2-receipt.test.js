import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import test from 'node:test';
import {directV2Codes} from './direct-v2-codes.js';
import {parseQuoteResponse,encodeTransactionTemplate} from '../src/model.js';
import {directV2ReviewPackage,reviewDirectV2WalletReceipt} from '../src/evm-wallet.js';

const dir=process.env.XONE_DIRECT_V2_FIXTURE_DIR;
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>'0x'+BigInt(n).toString(16).padStart(64,'0');
const data=values=>'0x'+values.map(x=>word(x).slice(2)).join('');
const feeRecipient='0x0000000000000000000000000000000000000040';
const other='0x0000000000000000000000000000000000000041';

// Derive a signed RPC transaction locally. No raw wire goes into the archive.
async function transaction(ethers,p){
  const wallet=new ethers.Wallet(ethers.utils.id('xone-direct-v2-local-fixture-only'));
  assert(wallet.address.toLowerCase()===p.caller,'Re-export with XONE_DIRECT_V2_TEST_CALLER set to the fixture wallet');
  const u=ethers.utils.parseTransaction(p.unsignedTransaction);
  const raw=await wallet.signTransaction({type:2,chainId:u.chainId,nonce:u.nonce,gasLimit:u.gasLimit,
    maxFeePerGas:u.maxFeePerGas,maxPriorityFeePerGas:u.maxPriorityFeePerGas,to:u.to,value:u.value,
    data:u.data,accessList:u.accessList});
  const {hash,v,r,s}=ethers.utils.parseTransaction(raw);
  return {...p.transaction,hash,v:quantity(v),r,s,input:u.data};
}

function ledger(id,{ready:p,fields,options},signed,code,{revert=false,side=false,pending}={}){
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
    hash:word(101),parentHash:b.hash,stateRoot:word(8),gasUsed:quantity(gas+(side?50000n:0n)),
    transactions:side?[signed.hash,word(45)]:[signed.hash]};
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
      if(arg==='latest') return pending?anchor:block;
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
      return state===after || pending==='NONCE_CONSUMED'?quantity(BigInt(t.nonce)+1n):t.nonce;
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
  return {provider,tx,receipt,rows,after,total,methods,block};
}

for(const name of ['56-forward-EXACT_IN','8453-forward-EXACT_OUT','10-reverse-EXACT_OUT']){
  test('DirectV2 historical receipt '+name,{skip:!dir},async t=>{
    const fixture=parseQuoteResponse(await readFile(join(dir,name+'.json'),'utf8'));
    const {ready:p,q,fees,fields,options,now}=fixture;
    if(p.caller==='0x0000000000000000000000000000000000000033')
      return t.skip('Set XONE_DIRECT_V2_TEST_CALLER to the local fixture wallet when exporting');
    const {ethers}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
    const chain=options.chains[0],code={...directV2Codes(chain),[p.caller]:'0x'};
    const signed=await transaction(ethers,p);
    const clock=t.mock.method(Date,'now',()=>now);
    const archive=parseQuoteResponse(encodeTransactionTemplate(
      await directV2ReviewPackage(p,q,fields,chain,fees,signed.hash)));
    assert.equal(archive.transactionHash,signed.hash);
    assert(!encodeTransactionTemplate(archive).includes(signed.r.slice(2)));
    clock.mock.mockImplementation(()=>Number(p.deadlineMs)+60000);
    const make=opts=>ledger(ethers.utils.id,fixture,signed,code,opts);
    const read=(state,pkg=archive,hash=signed.hash)=>reviewDirectV2WalletReceipt(state.provider,pkg,hash,()=>true);
    for(const revert of [false,true]){
      for(const side of [false,true]){
        const state=make({revert,side});
        if(p.opFees && !side){
          state.receipt.operatorFeeConstant=state.receipt.operatorFee;
          state.receipt.operatorFeeScalar='0x0';
          delete state.receipt.operatorFee;
        }
        const result=await read(state);
        assert.equal(result.status,revert?'REVERTED':'SUCCESS');
        assert.equal(result.spent,revert?'0':p.requiredInput);
        assert.equal(result.received,revert?'0':p.grossBuyAmount);
        assert.equal(result.unusedInput,revert?p.inputBudget:p.unusedInputBudget);
        assert.equal(result.poolFee,p.opFees && !revert?String(BigInt(p.requiredInput)*30n/10000n):'0');
        assert.equal(result.feeWei,String(state.total));
        assert.equal(result.remainingAllowance,String(state.after.allowance));
        assert.equal(state.methods.includes('eth_getBlockReceipts'),side);
      }
    }
    for(const pending of ['UNKNOWN','SEEN_PENDING','NONCE_CONSUMED']){
      const result=await read(make({pending}));
      assert.equal(result.status,'PENDING');
      assert.equal(result.observation,pending);
    }
    const state=make();
    await assert.rejects(read(state,archive,word(9)));
    await assert.rejects(read(state,{...archive,preparation:{...p,requiredInput:'1'}}));
    assert.equal(state.methods.length,0);
    for(const mutate of [
      s=>{s.tx.r=word(1);},
      s=>{s.receipt.logs[0].data=word(1);},
      s=>{s.receipt.logs.at(-1).topics[2]=word(other);},
      s=>{s.receipt.logs.at(-2).data=data([1,2]);},
      s=>{s.after.allowance++;},
      s=>{s.after.heldIn++;},
      s=>{s.after.poolOut++;},
      s=>{s.after.balance++;},
      s=>{s.rows[1].logs[0].data=word(6);},
      s=>{s.rows[1].from=p.caller;},
      s=>{s.block.parentHash=word(9);},
      s=>{s.receipt.logsBloom='0x'+'00'.repeat(256);},
      ...(p.opFees?[s=>{s.after.fee++;},s=>{delete s.receipt.l1Fee;},
        s=>{s.receipt.l1Fee=quantity(2004);s.after.balance-=1003n;},
        s=>{s.receipt.operatorFeeScalar='0x1';s.receipt.operatorFeeConstant='0x0';},
        s=>{s.receipt.operatorFee=quantity(308);s.after.balance--;}]:[])
    ]){
      const invalid=make({side:true});
      mutate(invalid);
      await assert.rejects(read(invalid),String(mutate));
    }
  });
}
