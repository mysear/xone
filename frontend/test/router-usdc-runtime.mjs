// Only the proxy, implementation and their captured storage come from the
// archive. The local payer, recipient, spender and funding are controlled.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {evidence,implementation,logic,pointer,proxy,token} from './router-usdc-archive.mjs';
import {verifyEvmStorageProof} from '../src/evm-account-proof.js';
import {routerAllowanceKey,routerBalanceKey,verifyRouterAllowance,verifyRouterFunding,verifyRouterProxy} from '../src/evm-wallet.js';

const runtime=createRequire(new URL('../../integration/.runtime/stable-reference/package.json',import.meta.url));
const {utils}=runtime('ethers');
const vm=runtime('ganache').provider({chain:{chainId:1,hardfork:'shanghai'},
  wallet:{deterministic:true},logging:{quiet:true}});
const rpc=(method,...params)=>vm.request({method,params});
const word=n=>utils.hexZeroPad(utils.hexlify(n),32);
const slot=(owner,index)=>utils.solidityKeccak256(['uint256','uint256'],[owner,index]);
const abi=new utils.Interface([
  'function approve(address,uint256) returns(bool)',
  'function transferFrom(address,address,uint256) returns(bool)',
  'function balanceOf(address) view returns(uint256)',
  'function isBlacklisted(address) view returns(bool)',
  'function allowance(address,address) view returns(uint256)',
  'event Approval(address indexed owner,address indexed spender,uint256 amount)',
  'event Transfer(address indexed from,address indexed to,uint256 amount)'
]);
const call=async(name,...args)=>BigInt(await rpc('eth_call',{to:token,data:abi.encodeFunctionData(name,args)},'latest'));
async function send(from,name,...args){
  const hash=await rpc('eth_sendTransaction',{from,to:token,gas:'0x40000',data:abi.encodeFunctionData(name,args)});
  const receipt=await rpc('eth_getTransactionReceipt',hash);
  assert.equal(receipt.status,'0x1');
  assert.equal(receipt.logs.length,1);
  const [log]=receipt.logs;
  assert.equal(log.address,token);
  const encoded=abi.encodeEventLog(abi.getEvent(name==='approve'?'Approval':'Transfer'),
    name==='approve'?[from,...args]:args);
  assert.deepEqual(log.topics,encoded.topics);
  assert.equal(log.data,encoded.data);
  return receipt;
}

try{
  for(const {address,code,proof} of [proxy,implementation]){
    await rpc('evm_setAccountCode',address,code);
    for(const {key,value} of proof.storageProof)
      await rpc('evm_setAccountStorageAt',address,key,utils.hexZeroPad(value,32));
  }
  const [owner,spender,recipient]=await rpc('eth_accounts');
  const weth='0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2';
  const wrapped=evidence.deployments.find(row=>row.address===weth);
  await rpc('evm_setAccountCode',weth,wrapped.code);
  await rpc('evm_setAccountStorageAt',weth,slot(owner,3),word(123n));
  await rpc('evm_setAccountStorageAt',weth,slot(spender,slot(owner,4)),word(45n));
  const chain='evm:1',hash=proxy.proof.codeHash;
  const balance=slot(owner,9),received=slot(recipient,9),allowance=slot(spender,slot(owner,10));
  assert.equal(routerBalanceKey(chain,token,hash,owner),balance);
  assert.equal(routerAllowanceKey(chain,token,hash,owner,spender),allowance);
  // Supply the same independent balance and allowance reads as the wallet.
  // Only the selected token changes direction, never the proof root.
  async function funding(sellToken,fault=''){
    const buyToken=sellToken===token?weth:token;
    const quote={chainKey:chain,executionBinding:{sellToken,buyToken,recipient}};
    const hashes=new Map([[token,hash],[weth,wrapped.proof.codeHash]]);
    const head=await rpc('eth_getBlockByNumber','latest',false);
    const read=(method,...params)=>rpc(method,...params,head.number);
    const erc=(name,...args)=>read('eth_call',{from:owner,to:sellToken,data:abi.encodeFunctionData(name,args)});
    const args=await Promise.all([read('eth_getTransactionCount',owner),read('eth_getBalance',owner),
      erc('balanceOf',owner),erc('allowance',owner,spender)]);
    let dropped=false;
    const pinned=async(method,address,keys)=>{
      if(method==='eth_call')return read(method,address);
      assert.equal(method,'eth_getProof');
      if((fault==='implementation' && address===logic) ||
          (fault==='pointer' && address===token && keys.includes(pointer))){
        dropped=true;
        return null;
      }
      return read(method,address,keys);
    };
    const check=verifyRouterFunding(pinned,head,quote,{from:owner,to:spender},hashes,...args,()=>{});
    if(!fault)return check;
    await assert.rejects(check);
    assert(dropped);
  }
  async function verifyState(raw,credit,available){
    const head=await rpc('eth_getBlockByNumber','latest',false);
    const pinned=(method,...params)=>rpc(method,...params,head.number);
    await verifyRouterProxy(chain,token,hash,head.stateRoot,pinned,()=>{});
    const slots=new Map([[balance,raw],[received,credit],[allowance,available]]);
    const proof=await pinned('eth_getProof',token,[...slots.keys()]);
    assert(verifyEvmStorageProof(head.stateRoot,token,proof,hash,slots));
    assert.equal(await call('balanceOf',owner),raw&((1n<<255n)-1n));
    assert.equal(await call('isBlacklisted',owner),raw>>255n);
    assert.equal(await call('balanceOf',recipient),credit);
    assert.equal(await call('allowance',owner,spender),available);
  }
  const flagged=(1n<<255n)+87n;
  await rpc('evm_setAccountStorageAt',token,balance,word(flagged));
  await verifyState(flagged,0n,0n);
  await assert.rejects(funding(token));
  await rpc('evm_setAccountStorageAt',token,balance,word(87n));
  await verifyState(87n,0n,0n);
  await rpc('evm_setAccountStorageAt',token,received,word(1n<<255n));
  assert.equal(await call('balanceOf',recipient),0n);
  assert.equal(await call('isBlacklisted',recipient),1n);
  await assert.rejects(funding(weth));
  await rpc('evm_setAccountStorageAt',token,received,word(0n));
  for(const sell of [token,weth]){
    await funding(sell);
    await funding(sell,'implementation');
    await funding(sell,'pointer');
  }
  let credit=0n;
  for(const amount of [33n,(1n<<256n)-1n]){
    await send(owner,'approve',spender,amount);
    await verifyState(87n-credit,credit,amount);
    await funding(token);
    const row=await send(spender,'transferFrom',owner,recipient,7n);
    credit+=7n;
    await verifyState(87n-credit,credit,amount-7n);
    assert(verifyRouterAllowance(chain,token,hash,owner,spender,[row],0,amount,amount-7n,7n));
    assert.throws(()=>verifyRouterAllowance(chain,token,hash,owner,spender,[row],0,amount,amount,7n));
    await send(owner,'approve',spender,0n);
    await verifyState(87n-credit,credit,0n);
  }
  console.log('Isolated Ethereum USDC: packed balance, blacklist, limited/MAX spends, reset, events and proofs verified.');
}finally{
  await vm.disconnect();
}
