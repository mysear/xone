// Test-only Shanghai state reconstruction. The submitted bytes come from
// the browser export, but the VM, mined headers and gas charges are local.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {preparedSignatureRequest} from '../src/model.js';
import {checkRouter02Receipt} from './router02-receipt.mjs';

const require=createRequire(import.meta.url);
const ganache=require('../../integration/.runtime/stable-reference/node_modules/ganache');
const quantity=value=>'0x'+BigInt(value).toString(16);

async function retainedState(q,p){
  const route=q.routes[0],{tokens}=route.path??route;
  const multi=tokens.length>2;
  const file=multi?'v2-path-execution.json':'v2-complete.json';
  const {cases}=JSON.parse(await readFile(new URL('../../dex-router/test/contracts/'+file,import.meta.url),'utf8'));
  const source=cases.find(c=>multi?
    c.kind===q.kind && c.amount_in===q.consumedIn && c.amount_out===q.grossBuyAmount &&
      c.path.length===tokens.length && tokens.every((v,i)=>c.path[i]===v):
    c.service_eligible && c.state_anchor.block_hash===q.snapshotRef.block.hash &&
      c.token_in===tokens[0] && c.token_out===tokens[1]);
  assert(source && source.transaction.from===p.transaction.from && source.transaction.to===p.transaction.to &&
    source.recipient===q.executionBinding.recipient);
  const bank=multi?source.fixture:source;
  assert.equal(bank.state_anchor.block_hash,q.snapshotRef.block.hash);
  assert.equal(bank.state_anchor.chain_key,q.chainKey);
  return bank;
}

async function rebuild(rpc,accounts){
  for(const {address,balance,nonce,code,storage} of accounts){
    await rpc('evm_setAccountBalance',address,quantity(balance));
    await rpc('evm_setAccountNonce',address,quantity(nonce));
    if(code!=='0x')await rpc('evm_setAccountCode',address,code);
    for(const {slot,value} of storage){
      if(BigInt(value))await rpc('evm_setAccountStorageAt',address,slot,value);
    }
  }
  for(const {address,balance,nonce,code,storage} of accounts){
    assert.equal(await rpc('eth_getCode',address,'latest'),code);
    assert.equal(BigInt(await rpc('eth_getBalance',address,'latest')),BigInt(balance));
    assert.equal(BigInt(await rpc('eth_getTransactionCount',address,'latest')),BigInt(nonce));
    for(const {slot,value} of storage){
      const stored=await rpc('eth_getStorageAt',address,slot,'latest');
      assert.equal(stored==='0x'?0n:BigInt(stored),BigInt(value));
    }
  }
}

async function branch(rpc,q,p,wire,hash,expired){
  const {from,nonce}=p.transaction;
  const {sellToken,buyToken,recipient}=q.executionBinding;
  const deadline=Math.floor(q.validity.expiresAtMs/1000);
  const header=()=>rpc('eth_getBlockByNumber','latest',false);
  const start=await header(),snap=await rpc('evm_snapshot');
  const token=async(to,owner)=>BigInt(await rpc('eth_call',{
    to,data:'0x70a08231'+owner.slice(2).padStart(64,'0')
  },'latest'));
  const balances=async()=>Promise.all([token(sellToken,from),token(buyToken,recipient),
    rpc('eth_getBalance',from,'latest'),rpc('eth_getTransactionCount',from,'latest')]);
  let sends=0;
  async function submit(){
    const next=await rpc('eth_getTransactionCount',from,'pending');
    if(BigInt(next)!==BigInt(nonce) || await rpc('eth_getTransactionByHash',hash)!==null)
      throw new Error('Already submitted or stale nonce');
    sends++;
    return rpc('eth_sendRawTransaction',wire);
  }
  try{
    if(expired)await rpc('evm_mine',deadline+1);
    const parent=await header();
    const [sell,buy,native,prior]=await balances();
    assert.equal(BigInt(prior),BigInt(nonce));
    assert.equal(await submit(),hash);
    const block=await header();
    assert.equal(block.parentHash,parent.hash);
    assert.deepEqual(block.transactions,[hash]);
    assert.equal(BigInt(block.timestamp)>BigInt(deadline),expired);
    const tx=await rpc('eth_getTransactionByHash',hash);
    const receipt=await rpc('eth_getTransactionReceipt',hash);
    assert.equal(receipt.status,expired?'0x0':'0x1');
    await assert.rejects(submit(),/Already submitted or stale nonce/);
    assert.equal(sends,1);
    const audit=await checkRouter02Receipt(p,q,hash,tx,receipt,block);
    const [sellAfter,buyAfter,nativeAfter,next]=await balances();
    const spent=sell-sellAfter,received=buyAfter-buy;
    const fee=BigInt(native)-BigInt(nativeAfter);
    assert.equal(spent,expired?0n:BigInt(q.consumedIn));
    assert.equal(received,expired?0n:BigInt(q.grossBuyAmount));
    assert.equal(fee,BigInt(receipt.gasUsed)*BigInt(receipt.effectiveGasPrice));
    assert(fee>0n && fee<=BigInt(p.maxNetworkFee));
    assert.equal(BigInt(next),BigInt(prior)+1n);
    assert.equal(await rpc('eth_getTransactionCount',from,'pending'),next);
    assert.equal(audit.status,expired?'REVERTED':'SUCCESS');
    assert.equal(audit.spent,String(spent));
    assert.equal(audit.received,String(received));
    assert.equal(audit.unusedInput,String(BigInt(p.inputLimit)-spent));
    assert.equal(audit.feeWei,String(fee));
    return {...audit,transactionHash:hash,blockHash:block.hash,nonceBefore:String(BigInt(prior)),
      nonceAfter:String(BigInt(next)),duplicateBlocked:true,gasUsed:String(BigInt(receipt.gasUsed)),
      effectiveGasPrice:String(BigInt(receipt.effectiveGasPrice)),expired};
  }finally{
    assert(await rpc('evm_revert',snap));
    assert.equal((await header()).hash,start.hash);
  }
}

export async function settleRouter02(q,p,wire,transactionHash){
  assert(q.chainKey==='evm:31337' && BigInt(p.transaction.chainId)===31337n);
  await preparedSignatureRequest(p,transactionHash,wire);
  const bank=await retainedState(q,p);
  const vm=ganache.provider({logging:{quiet:true},wallet:{totalAccounts:0},
    chain:{chainId:31337,networkId:31337,hardfork:'shanghai',time:new Date(bank.state_anchor.timestamp*1000)},
    miner:{timestampIncrement:0,instamine:'eager'}});
  const rpc=(method,...params)=>vm.request({method,params});
  try{
    assert.equal(await rpc('eth_chainId'),quantity(31337));
    await rebuild(rpc,bank.accounts);
    const success=await branch(rpc,q,p,wire,transactionHash,false);
    const reverted=await branch(rpc,q,p,wire,transactionHash,true);
    assert.notEqual(success.blockHash,reverted.blockHash);
    return {chainId:31337,transactionHash,success,reverted};
  }catch(error){
    // A rejected RPC can contain the whole signed transaction.
    const frames=String(error?.stack).match(/router02-(?:settle-vm|receipt)\.mjs:\d+:\d+/g);
    throw new Error('Router02 isolated execution failed '+(frames??[]).join(' '));
  }finally{
    await vm.disconnect();
  }
}
