// Execute only the unsigned approve calls downloaded by base-approval-browser.
// The spender and wallet are fixtures. No approval is sent to a public RPC.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {validateApprovalPackage} from '../src/evm-approval-receipt.js';

const {verifiedTokenAccounts}=createRequire(import.meta.url)('../../integration/tools/acceptance/base_token_layout.cjs');
const runtime=createRequire(new URL('../../integration/.runtime/stable-reference/package.json',import.meta.url));
const {ethers}=runtime('ethers'),ganache=runtime('ganache');
const {defaultAbiCoder,keccak256,Interface}=ethers.utils;
const abi=new Interface(['function approve(address,uint256) returns (bool)',
  'function allowance(address,address) view returns (uint256)','function balanceOf(address) view returns (uint256)',
  'event Approval(address indexed owner,address indexed spender,uint256 amount)']);
const word=n=>defaultAbiCoder.encode(['uint256'],[n]);
const slot=(address,index)=>keccak256(defaultAbiCoder.encode(['address','uint256'],[address,index]));
const accounts=await verifiedTokenAccounts();
const layouts=new Map([[accounts[0].address,3],[accounts[1].address,9]]);
const rows=JSON.parse(await readFile(join(process.env.XONE_BASE_APPROVAL_DIR,'downloads.json'),'utf8'));
assert.equal(rows.length,16);
// The browser writes in fixture order. Bind each call to its original
// response, including exact-output input caps, before loading the VM.
let i=0;
for(const name of ['slip','split'])for(const exactOut of [false,true])for(const reverse of [false,true])
  for(const allowance of ['0','1']){
    const path=join(process.env.XONE_BASE_APPROVAL_DIR,[name,reverse,exactOut,allowance].join('-')+'.json');
    const {quote,build,request}=JSON.parse(await readFile(path,'utf8'));
    const row=validateApprovalPackage(rows[i++]);
    assert.equal(row.quoteId,quote.quoteId);
    assert.equal(row.quoteBlockHash,quote.snapshotRef.block.hash);
    assert.equal(row.preparationHash,build.buildHash);
    assert.equal(row.bindingHash,build.bindingHash);
    assert.equal(row.owner,request.caller);
    assert.equal(row.token,request.sellToken);
    assert.equal(row.spender,build.transaction.to);
    assert.equal(row.requiredInput,build.binding.max_input);
    assert.equal(row.executionAdapterVersion,build.executionAdapterVersion);
    assert.equal(row.observedAllowance,allowance);
  }
const vm=ganache.provider({chain:{chainId:8453,hardfork:'shanghai'},logging:{quiet:true},
  wallet:{totalAccounts:0,unlockedAccounts:[...new Set(rows.map(row=>row.owner))]}});
const rpc=(method,...params)=>vm.request({method,params});
try{
  for(const {address,code,storage} of accounts){
    await rpc('evm_setAccountCode',address,code);
    for(const [key,value] of storage)
      await rpc('evm_setAccountStorageAt',address,word(key),word(value));
  }
  const groups=new Map();
  for(const row of rows){
    const {owner,token,spender,transaction,action,amount,requiredInput,observedAllowance,executionAdapterVersion}=row;
    assert(['xone-base-slipstream/1','xone-base-v3-split/1'].includes(executionAdapterVersion));
    assert(layouts.has(token));
    const key=[executionAdapterVersion,token,action].join('/');
    groups.set(key,(groups.get(key)??0)+1);
    assert.equal(transaction.chainId,'0x2105');
    assert.equal(transaction.data,abi.encodeFunctionData('approve',[spender,amount]));
    const base=layouts.get(token),balance=BigInt(requiredInput)+1n;
    await rpc('evm_setAccountBalance',owner,'0x56bc75e2d63100000');
    await rpc('evm_setAccountStorageAt',token,slot(owner,base),word(balance));
    await rpc('evm_setAccountStorageAt',token,slot(spender,slot(owner,base+1)),word(observedAllowance));
    const read=async(method,...args)=>BigInt(await rpc('eth_call',{to:token,
      data:abi.encodeFunctionData(method,args)},'latest'));
    const state=()=>Promise.all([read('allowance',owner,spender),read('balanceOf',owner),read('balanceOf',spender)]);
    const [prior,held,other]=await state();
    assert.equal(prior,BigInt(observedAllowance));
    assert.equal(held,balance);
    assert.equal(BigInt(await rpc('eth_call',transaction,'latest')),1n);
    const hash=await rpc('eth_sendTransaction',{...transaction,gas:'0x40000'});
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
  }
  assert.equal(groups.size,8);
  assert([...groups.values()].every(count=>count===2));
  console.log('Base archived WETH and USDC proxy verified 16 browser approvals, logs and balance checks.');
}finally{await vm.disconnect();}
