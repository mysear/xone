// The HTTP harness supplies a signed local replay. Receipt fixtures below are
// controlled observations, including an alternative branch with a reverted call.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {reviewV3Receipt,reviewV3Witness,signV3Template} from '../src/evm-wallet.js';

const {utils,Wallet}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const hex=n=>'0x'+BigInt(n).toString(16);
const word=n=>'0x'+BigInt.asUintN(256,BigInt(n)).toString(16).padStart(64,'0');
const current=()=>true;

export async function checkOpV3Wallet({bundle,chain,quote,build,signedTransaction,transactionHash,opFees}){
  const {transaction:t,transactionContext:c,executionEnvironment:e,sourceAnchor:a,preSignatureFeeReserve:r}=build;
  const {recipient,sellToken,buyToken}=quote.executionBinding;
  const [leg]=build.legs,[hop]=leg.hops;
  assert.equal(build.legs.length,1);
  assert.equal(leg.hops.length,1);
  const code=new Map(bundle.fixture.accounts.map(account=>[account.address,account.code]));
  const origin={number:'0x0',hash:a.genesis_hash};
  const source={number:hex(a.block_number),hash:a.block_hash,parentHash:a.parent_hash,timestamp:hex(a.timestamp),
    gasLimit:hex(e.gas_limit),baseFeePerGas:hex(a.base_fee_per_gas),stateRoot:a.state_root};
  const used=hex(opFees.evmGasUsed),price=hex(opFees.gasPriceWei);
  const mined={number:hex(e.block_number),hash:e.block_hash,parentHash:e.parent_hash,timestamp:hex(e.timestamp),
    gasLimit:hex(e.gas_limit),gasUsed:used,baseFeePerGas:hex(e.base_fee),miner:e.coinbase,transactions:[transactionHash]};
  const link={blockNumber:mined.number,blockHash:mined.hash,transactionIndex:'0x0'};
  const parsed=utils.parseTransaction(signedTransaction);
  assert(parsed.hash===transactionHash && parsed.from.toLowerCase()===t.from);
  const {data,...context}=build.rpcTransaction;
  const tx={...context,...link,input:data,hash:transactionHash,v:hex(parsed.v),r:parsed.r,s:parsed.s,gasPrice:price};
  assert.equal(parsed.type??0,Number(tx.type));
  if(tx.type==='0x2'){
    tx.yParity=tx.v;
    assert.equal(parsed.maxFeePerGas.toString(),c.gas_price);
    assert.equal(parsed.maxPriorityFeePerGas.toString(),c.max_priority_fee_per_gas);
    assert.deepEqual(parsed.accessList,[]);
    assert.equal(BigInt(price),BigInt(e.base_fee)+BigInt(c.max_priority_fee_per_gas));
    assert(BigInt(price)<BigInt(tx.maxFeePerGas));
  }
  const ref={...link,transactionHash};
  const paid=BigInt(quote.consumedIn),received=BigInt(quote.grossBuyAmount);
  const deltas=hop.zero_for_one?[paid,-received]:[-received,paid];
  const swap={...ref,address:hop.pool_id,logIndex:'0x0',
    topics:[utils.id('Swap(address,address,int256,int256,uint160,uint128,int24)'),word(t.to),word(recipient)],
    data:'0x'+[...deltas,1n<<96n,1n,0n].map(n=>word(n).slice(2)).join('')};
  const limit=BigInt(build.approvalForMaximumInput.requiredInput),reserve=BigInt(r.maximumTotalFeeNative);
  const packed=!['op-regolith','op-canyon'].includes(e.fork);
  const active=['op-isthmus','op-jovian','op-karst'].includes(e.fork);
  const charges={l1GasPrice:hex(30000000000),l1Fee:hex(opFees.l1DataFeeWei),
    ...(packed?{l1BlobBaseFee:hex(30000),l1BaseFeeScalar:hex(1234),l1BlobBaseFeeScalar:hex(30000)}:{}),
    ...(active?{operatorFee:hex(opFees.operatorFeeWei),operatorFeeScalar:hex(20000),operatorFeeConstant:hex(71)}:{})};
  const receipt={...ref,from:t.from,to:t.to,contractAddress:null,type:tx.type,gasUsed:used,
    cumulativeGasUsed:used,effectiveGasPrice:price,...charges};
  // Keep the reviewed transaction intact. Both peers report the expected
  // payer even though a second local account signed the same call.
  const other=new Wallet(utils.id('xone-v3-test-only-wrong-payer'));
  const wrongWire=await other.signTransaction({
    chainId:c.chain_id,nonce:c.nonce,gasLimit:c.gas_limit,to:t.to,data:t.data,value:0,
    ...(tx.type==='0x2'?{type:2,maxFeePerGas:BigInt(c.gas_price),maxPriorityFeePerGas:BigInt(c.max_priority_fee_per_gas),
      accessList:[]}:{gasPrice:BigInt(c.gas_price)})
  });
  const wrong=utils.parseTransaction(wrongWire);
  assert(wrong.from===other.address && wrong.from.toLowerCase()!==t.from && wrong.hash!==transactionHash);
  const wrongTx={...tx,hash:wrong.hash,r:wrong.r,s:wrong.s,v:hex(wrong.v),
    ...(tx.type==='0x2'?{yParity:hex(wrong.v)}:{})};
  function node({sign=false,wrongPayer=false,pending=false,reverted=false,short=false,advance=false,extra={},txExtra={},debit=opFees.payerNetDebitWei,changeLast=false}={}){
    const hash=wrongPayer?wrong.hash:transactionHash;
    const row={...receipt,transactionHash:hash,status:reverted?'0x0':'0x1',
      logs:reverted?[]:[{...swap,transactionHash:hash}],...extra};
    const calls=[];
    let prompted=false,reads=0;
    return {calls,async request({method,params:[arg,pin]}){
      calls.push(method);
      if(method==='eth_chainId') return hex(c.chain_id);
      if(method==='eth_accounts'||method==='eth_requestAccounts') return [t.from];
      if(method==='eth_signTransaction' && sign){
        assert.deepEqual(arg,build.rpcTransaction);
        prompted=true;
        return wrongPayer?wrongWire:signedTransaction;
      }
      if(method==='eth_getBlockByNumber'){
        if(arg==='0x0') return origin;
        if(pending && (arg===source.number || arg==='latest')) return {...source,transactions:[]};
        if(arg===source.number) return source;
        if(arg==='latest' && sign && !(advance && prompted)) return source;
        if([mined.number,'latest','finalized'].includes(arg)) return {...mined,transactions:[hash]};
      }
      if(method==='eth_getTransactionByHash' && arg===hash) return {...(wrongPayer?wrongTx:tx),
        ...(pending?{blockHash:null,blockNumber:null,transactionIndex:null,gasPrice:hex(c.gas_price)}:{}),...txExtra};
      if(method==='eth_getTransactionReceipt' && arg===hash && pending) return null;
      if(method==='eth_getTransactionReceipt' && arg===hash)
        return changeLast && reads++>0?{...row,l1GasPrice:'0x1'}:row;
      if(method==='eth_getTransactionCount' && pin==='pending') return hex(c.nonce);
      assert(pin?.requireCanonical);
      if(![source.hash,mined.hash].includes(pin.blockHash))
        throw Object.assign(Error('unknown block'),{code:-32000});
      const after=pin.blockHash===mined.hash;
      if(method==='eth_getCode') return arg===t.from?'0x':code.get(arg);
      if(method==='eth_getTransactionCount') return hex(BigInt(c.nonce)+(after?1n:0n));
      if(method==='eth_getBalance') return hex(reserve-(short?1n:0n)-(after?BigInt(debit):0n));
      if(method==='eth_call'){
        if(arg.to===sellToken && arg.data==='0x70a08231'+word(t.from).slice(2)) return word(limit-(after&&!reverted?paid:0n));
        if(arg.to===buyToken && arg.data==='0x70a08231'+word(recipient).slice(2)) return word(after&&!reverted?received:0n);
        if(arg.to===sellToken && arg.data==='0xdd62ed3e'+word(t.from).slice(2)+word(t.to).slice(2)) return word(limit);
        if(arg.to===t.to && arg.data===t.data) return word(quote.kind==='EXACT_OUT'?paid:received);
      }
      throw Error('Unexpected wallet method '+method);
    }};
  }
  const sign=p=>signV3Template(p,build,quote,chain,current);
  const wallet=node({sign:true});
  const signed=await sign(wallet);
  assert(signed.transactionHash===transactionHash && signed.signedTransaction===signedTransaction);
  assert.equal(wallet.calls.filter(k=>k==='eth_signTransaction').length,1);
  assert(!wallet.calls.some(k=>k.startsWith('eth_send')));
  const deceptive=node({sign:true,wrongPayer:true});
  await assert.rejects(sign(deceptive));
  assert(deceptive.calls.includes('eth_signTransaction'));
  const insufficient=node({sign:true,short:true});
  await assert.rejects(sign(insufficient));
  assert(!insufficient.calls.includes('eth_signTransaction'));
  const moved=node({sign:true,advance:true});
  await assert.rejects(sign(moved));
  assert(moved.calls.includes('eth_signTransaction'));
  const paired=(left,right)=>reviewV3Witness(left,right,build,quote,chain,transactionHash,current);
  const single=p=>reviewV3Receipt(p,build,quote,chain,transactionHash,current);
  const pending=wrongPayer=>node({pending:true,wrongPayer});
  const seen=await paired(pending(false),pending(false));
  assert.equal(seen.status,'PENDING');
  assert.equal(seen.observation,'SEEN_PENDING');
  // Both nodes agree on an unmined hash and the spoofed tx.from. Only
  // recovery from the pending signature distinguishes the actual payer.
  const peers=[pending(true),pending(true)];
  // Template checks run independently. Hold each reply until both requests
  // arrive so the first rejection cannot cancel the slower peer's lookup.
  let release;
  const ready=new Promise(resolve=>{release=resolve;});
  for(const peer of peers){
    const read=peer.request;
    peer.request=async payload=>{
      const result=await read(payload);
      if(payload.method==='eth_getTransactionByHash'){
        if(peers.every(p=>p.calls.includes(payload.method))) release();
        await ready;
      }
      return result;
    };
  }
  await assert.rejects(reviewV3Witness(...peers,build,quote,chain,wrong.hash,current),/签名人与付款人不一致/);
  for(const peer of peers) assert(peer.calls.includes('eth_getTransactionByHash'));
  const observations={};
  for(const reverted of [false,true]){
    const forged=()=>node({wrongPayer:true,reverted});
    await assert.rejects(reviewV3Receipt(forged(),build,quote,chain,wrong.hash,current));
    await assert.rejects(reviewV3Witness(forged(),forged(),build,quote,chain,wrong.hash,current));
    const one=await single(node({reverted}));
    const two=await paired(node({reverted}),node({reverted}));
    assert.deepEqual(two,{...one,coverage:'COVERED',prior:null,checkpoint:{number:String(e.block_number),hash:e.block_hash}});
    assert.equal(one.status,reverted?'REVERTED':'SUCCESS');
    assert.equal(one.spent,reverted?'0':quote.consumedIn);
    assert.equal(one.received,reverted?'0':quote.grossBuyAmount);
    assert.equal(one.unusedInput,String(limit-(reverted?0n:paid)));
    assert.equal(one.feeWei,opFees.totalChargedWei);
    assert.equal(one.payerNetDebitWei,opFees.payerNetDebitWei);
    assert.equal(one.executionFeeWei,opFees.evmFeeWei);
    assert.equal(one.l1FeeWei,opFees.l1DataFeeWei);
    assert.equal(one.operatorFeeWei,opFees.operatorFeeWei);
    // Lower both the reported charge and balance debit. The two nodes agree
    // and stay below the reserve but neither can change the signed byte cost.
    const reduced=BigInt(opFees.payerNetDebitWei)-1n;
    for(const extra of [
      {l1Fee:hex(BigInt(opFees.l1DataFeeWei)-1n)},
      ...(active?[{operatorFee:hex(BigInt(opFees.operatorFeeWei)-1n),operatorFeeConstant:hex(70)}]:[])
    ]){
      const forgedCharge=()=>node({reverted,extra,debit:reduced});
      await assert.rejects(paired(forgedCharge(),forgedCharge()));
    }
    for(const extra of [{l1GasPrice:'0x1'},{l1GasUsed:'0x0'},
      ...(packed?[{l1BlobBaseFeeScalar:hex(30001)}]:[])]){
      await assert.rejects(paired(node({reverted,extra}),node({reverted,extra})));
    }
    observations[reverted?'reverted':'success']=two;
  }
  await assert.rejects(paired(node(),node({extra:{l1GasPrice:'0x1'}})));
  await assert.rejects(paired(node(),node({changeLast:true})));
  if(tx.type==='0x2'){
    await assert.rejects(single(node({txExtra:{yParity:hex(1n-BigInt(tx.v))}})));
    await assert.rejects(single(node({txExtra:{maxPriorityFeePerGas:'0x0'}})));
    // Even internally consistent receipt and balance observations cannot
    // substitute the fee cap for the effective price.
    await assert.rejects(single(node({txExtra:{gasPrice:tx.maxFeePerGas},extra:{effectiveGasPrice:tx.maxFeePerGas},
      debit:BigInt(opFees.payerNetDebitWei)+(BigInt(tx.maxFeePerGas)-BigInt(price))*BigInt(used)})));
  }
  await assert.rejects(single(node({debit:BigInt(opFees.totalChargedWei)-1n})));
  for(const [key,cap,actual] of [['l1Fee',r.maximumL1DataFeeNative,opFees.l1DataFeeWei],
    ['operatorFee',r.maximumOperatorFeeNative,opFees.operatorFeeWei]]){
    if(key==='l1Fee')await assert.rejects(single(node({extra:{l1Fee:undefined}})));
    const over=BigInt(cap)+1n;
    await assert.rejects(single(node({extra:{[key]:hex(over)},debit:BigInt(opFees.totalChargedWei)+over-BigInt(actual)})));
  }
  return observations;
}
