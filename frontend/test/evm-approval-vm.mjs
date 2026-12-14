// ABI compatibility only. Replay the browser's untouched calls on isolated
// Shanghai VMs. The payer, spender and initial state are controlled fixtures.
// The OP test pair uses address aliases, so install the proven OP token code
// and proxy state at those aliases. This does not verify live deployments.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {directV2Cases} from './direct-v2-codes.js';

const require=createRequire(import.meta.url);
const {prestate}=require('../../integration/tools/acceptance/grid_v2.cjs');
const {tokenProfile}=require('../../integration/tools/acceptance/direct_v2_tokens.cjs');
const runtime=createRequire(new URL('../../integration/.runtime/stable-reference/package.json',import.meta.url));
const {ethers}=runtime('ethers'),ganache=runtime('ganache');
const {hexZeroPad,hexlify,solidityKeccak256}=ethers.utils;
const erc=new ethers.utils.Interface([
  'function approve(address,uint256) returns (bool)',
  'function allowance(address,address) view returns (uint256)',
  'function balanceOf(address) view returns (uint256)',
  'event Approval(address indexed owner,address indexed spender,uint256 amount)'
]);
const {XONE_BROWSER_OUTPUT,XONE_DIRECT_V2_FIXTURE_DIR,XONE_GRID_REPORTS}=process.env;
const read=async(...parts)=>JSON.parse(await readFile(join(...parts),'utf8'));
const downloads=await read(XONE_BROWSER_OUTPUT,'approvals.json');
assert.equal(downloads.length,2*directV2Cases.length);
const ids={56:'bsc-pancake-v2',8453:'base-aerodrome-v2',10:'optimism-velodrome-v2'};
const profiles=new Map();

async function replay(name){
  const {q,fields,blocked}=await read(XONE_DIRECT_V2_FIXTURE_DIR,name+'.json');
  const {caller:owner,sellToken:token,recipient:other}=fields;
  const spender=blocked.executor.target,required=BigInt(q.consumedIn);
  const prior=BigInt(blocked.callerApproval.observedAllowance);
  assert(prior>0n && prior<required && required<ethers.constants.MaxUint256.toBigInt());
  assert.equal(new Set([owner,spender,other,token]).size,4);
  const pair=downloads.filter(row=>row.quoteId===q.quoteId);
  assert.deepEqual(pair.map(r=>r.action),['RESET','APPROVE']);
  const [chain,direction]=name.split('-'),id=ids[chain];
  assert.equal(q.chainKey,'evm:'+chain);
  if(!profiles.has(id)){
    const report=await read(XONE_GRID_REPORTS,id,'report.json');
    assert.equal(report.id,id);
    const d=await prestate(id,report);
    assert.equal(String(d.chain_id),chain);
    profiles.set(id,tokenProfile(d,report.parser_baseline.body.pools[0]));
  }
  const {accounts,layouts}=profiles.get(id);
  const sell=accounts[direction==='forward'?0:1];
  if(chain!=='10')assert.equal(sell.address,token);
  const vm=ganache.provider({chain:{chainId:Number(chain),hardfork:'shanghai'},
    wallet:{totalAccounts:0,unlockedAccounts:[owner]},logging:{quiet:true}});
  const rpc=(method,...params)=>vm.request({method,params});
  const word=value=>hexZeroPad(value,32);
  const send=async tx=>{
    const hash=await rpc('eth_sendTransaction',{...tx,gas:'0x40000'});
    const receipt=await rpc('eth_getTransactionReceipt',hash);
    assert.equal(receipt.status,'0x1');
    return receipt.logs;
  };
  const get=async(method,...args)=>BigInt(await rpc('eth_call',{
    to:token,data:erc.encodeFunctionData(method,args)
  },'latest'));
  const state=()=>Promise.all([get('allowance',owner,spender),get('allowance',owner,other),
    get('balanceOf',owner),get('balanceOf',spender),get('balanceOf',other)]);
  try{
    for(const account of [sell,...accounts.slice(2)]){
      const address=account===sell?token:account.address;
      await rpc('evm_setAccountCode',address,account.code);
      for(const {key,value} of account.proof.storageProof)
        await rpc('evm_setAccountStorageAt',address,word(key),word(value));
    }
    const slot=solidityKeccak256(['uint256','uint256'],[owner,layouts[sell.address].balance]);
    await rpc('evm_setAccountStorageAt',token,slot,word(hexlify(required+1n)));
    await rpc('evm_setAccountBalance',owner,'0x56bc75e2d63100000');
    for(const [target,n] of [[other,777n],[spender,prior]])
      await send({from:owner,to:token,data:erc.encodeFunctionData('approve',[target,n])});
    const [initial,...unchanged]=await state();
    assert.equal(initial,prior);
    assert.equal(unchanged[0],777n);
    assert.equal(unchanged[1],required+1n);
    for(const [i,amount] of [0n,required].entries()){
      const {transaction:tx}=pair[i];
      assert.deepEqual(tx,{chainId:ethers.utils.hexValue(Number(chain)),from:owner,to:token,value:'0x0',
        data:erc.encodeFunctionData('approve',[spender,amount])});
      assert.equal(BigInt(await rpc('eth_call',tx,'latest')),1n);
      const logs=await send(tx);
      assert.equal(logs.length,1);
      assert.equal(logs[0].address,token);
      const event=erc.parseLog(logs[0]);
      assert.equal(event.name,'Approval');
      assert.equal(event.args.owner.toLowerCase(),owner);
      assert.equal(event.args.spender.toLowerCase(),spender);
      assert.equal(event.args.amount.toBigInt(),amount);
      assert.deepEqual(await state(),[amount,...unchanged]);
    }
  }finally{await vm.disconnect();}
}
for(const name of directV2Cases)await replay(name);
console.log(JSON.stringify({scope:'LOCAL_TOKEN_RUNTIME_COMPATIBILITY',opAddressAliases:true,
  pairs:directV2Cases.length,approvals:downloads.length}));
