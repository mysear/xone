// Execute browser downloads only in an isolated ledger with archived token code.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {lfjSamples} from './lfj-approval-fixture.mjs';

const {tokenAccounts,balanceSlot,allowanceSlot}=createRequire(import.meta.url)(
  '../../integration/tools/acceptance/lfj_allowance_layout.cjs');
const runtime=createRequire(new URL('../../integration/.runtime/stable-reference/package.json',import.meta.url));
const {ethers}=runtime('ethers'),ganache=runtime('ganache');
const word=value=>ethers.utils.defaultAbiCoder.encode(['uint256'],[value]);
const abi=new ethers.utils.Interface(['function approve(address,uint256) returns (bool)',
  'function allowance(address,address) view returns (uint256)','function balanceOf(address) view returns (uint256)',
  'event Approval(address indexed owner,address indexed spender,uint256 amount)']);
const rows=JSON.parse(await readFile(join(process.env.XONE_LFJ_PREFLIGHT_DIR,'downloads.json'),'utf8'));
const samples=await lfjSamples();
assert.equal(rows.length,samples.length*2);
const expected=new Map(samples.flatMap(sample=>[sample.shortAllowance,sample.zeroAllowance]
  .map(build=>[build.buildHash,{build,quote:sample.quote}])));
assert.equal(expected.size,rows.length);
const vm=ganache.provider({chain:{chainId:43114,hardfork:'shanghai'},logging:{quiet:true},
  wallet:{totalAccounts:0,unlockedAccounts:[...new Set(rows.map(row=>row.owner))]}});
const rpc=(method,...params)=>vm.request({method,params});
try{
  for(const {address,code,storage} of tokenAccounts('all')){
    await rpc('evm_setAccountCode',address,code);
    for(const [slot,value] of storage)await rpc('evm_setAccountStorageAt',address,word(slot),word(value));
  }
  const coverage=new Set();
  for(const row of rows){
    const {build,quote}=expected.get(row.preparationHash);
    expected.delete(row.preparationHash);
    const {owner,spender,token,observedAllowance}=build.callerApproval;
    const amount=observedAllowance==='0'?quote.consumedIn:'0';
    const tx={from:owner,to:token,chainId:'0xa86a',value:'0x0',data:abi.encodeFunctionData('approve',[spender,amount])};
    assert.equal(row.quoteId,quote.quoteId);
    assert.equal(row.bindingHash,build.bindingHash);
    assert.equal(row.executionAdapterVersion,build.executionAdapterVersion);
    assert.equal(row.blockHash,build.lfjSimulation.blockHash);
    assert.equal(row.amount,amount);
    assert.deepEqual(row.transaction,tx);
    const held=BigInt(quote.consumedIn)+1n;
    await rpc('evm_setAccountBalance',owner,'0x56bc75e2d63100000');
    await rpc('evm_setAccountStorageAt',token,balanceSlot(token,owner),word(held));
    await rpc('evm_setAccountStorageAt',token,allowanceSlot(token,owner,spender),word(observedAllowance));
    // Use the same caller as approval. Ganache defaults to the zero address,
    // which equals the unpopulated admin slot in the isolated proxy state.
    const read=async(method,...args)=>BigInt(await rpc('eth_call',
      {from:owner,to:token,data:abi.encodeFunctionData(method,args)},'latest'));
    const state=()=>Promise.all([read('allowance',owner,spender),read('balanceOf',owner),read('balanceOf',spender)]);
    const [prior,balance,other]=await state();
    assert.equal(prior,BigInt(observedAllowance));
    assert.equal(balance,held);
    assert.equal(BigInt(await rpc('eth_call',row.transaction,'latest')),1n);
    const hash=await rpc('eth_sendTransaction',{...row.transaction,gas:'0x40000'});
    const receipt=await rpc('eth_getTransactionReceipt',hash);
    assert.equal(receipt.status,'0x1');
    assert.equal(receipt.logs.length,1);
    assert.equal(receipt.logs[0].address,token);
    const event=abi.parseLog(receipt.logs[0]);
    assert.equal(event.name,'Approval');
    assert.equal(event.args.owner.toLowerCase(),owner);
    assert.equal(event.args.spender.toLowerCase(),spender);
    assert.equal(event.args.amount.toString(),amount);
    assert.deepEqual(await state(),[BigInt(amount),held,other]);
    coverage.add([token,quote.kind,amount==='0'].join('/'));
  }
  assert.equal(coverage.size,16);
  assert.equal(expected.size,0);
  console.log('Avalanche archived WAVAX, USDC, BTC.b and USDT verified',rows.length,'approvals, events and balances.');
}finally{await vm.disconnect();}
