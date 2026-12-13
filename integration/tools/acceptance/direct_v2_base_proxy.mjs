// Restore the pinned Base contracts in memory. Only holder state, allowances
// and the deliberate upgrade cases are synthetic. No signing or external RPC.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {verifiedTokenAccounts} from './base_token_layout.cjs';
import {withArchive,word} from './grid_v3.cjs';
import {checkTokenStorage} from '../../../frontend/src/direct-v2-receipt.js';

const runtime=createRequire(new URL('../../.runtime/stable-reference/package.json',import.meta.url));
const {ethers}=runtime('ethers');
process.env.XONE_BASE_PRESTATE??=fileURLToPath(new URL(
  '../../test/source/deployment-catalog/evm-continuation-v2/anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json',import.meta.url));
const accounts=await verifiedTokenAccounts();
const [weth,usdc,implementation]=accounts.map(a=>a.address);
const pointer='0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
const flag=1n<<255n,max=(flag<<1n)-1n;
const abi=new ethers.utils.Interface([
  'function balanceOf(address) view returns (uint256)',
  'function allowance(address,address) view returns (uint256)'
]);
const slot=(owner,index)=>ethers.utils.keccak256(
  ethers.utils.defaultAbiCoder.encode(['address','uint256'],[owner,index]));
const [caller,recipient,target,poolId,feeRecipient,replacement]=[1,2,3,4,5,6].map(n=>'0x'+word(4096+n).slice(-40));
const p={executor:{target},transaction:{chainId:'0x2105'},poolId,opFees:true};
const block={chain_key:'evm:8453',timestamp_ms:1795826482000};
let checked=0,rejected=0;

await withArchive({pools:[],accounts,block,origin:caller},{},async({rpc,view,hashes})=>{
  const tokenStorageLayouts={},tokenCodeSha256={};
  const allowanceKey=new Map();
  const write=(token,key,n)=>rpc('evm_setAccountStorageAt',token,key,word(n));
  for(const [token,balanceSlot,allowanceSlot] of [[weth,3,4],[usdc,9,10]]){
    const codeSha256=hashes[token];
    tokenCodeSha256[token]=codeSha256;
    tokenStorageLayouts[token]={codeSha256,balanceSlot,allowanceSlot};
    allowanceKey.set(token,slot(target,slot(caller,allowanceSlot)));
    // WETH retains bit 255. USDC masks it even for a flagged zero balance.
    for(const [i,owner] of [target,caller,recipient,poolId,feeRecipient].entries()){
      await write(token,slot(owner,balanceSlot),flag+BigInt(i));
    }
    await write(token,allowanceKey.get(token),max);
  }
  const meta={tokenCodeSha256,tokenStorageLayouts};
  const get=(token,method,...args)=>view(token,abi.encodeFunctionData(method,args)).then(BigInt);
  const balance=(token,owner)=>get(token,'balanceOf',owner);
  const code=async token=>ethers.utils.keccak256(await rpc('eth_getCode',token,'latest'));
  async function sample(sellToken,buyToken){
    const header=await rpc('eth_getBlockByNumber','latest',false);
    const binding={sellToken,buyToken,caller,recipient};
    const state={
      sellCodeHash:await code(sellToken),buyCodeHash:await code(buyToken),
      sell:await balance(sellToken,caller),buy:await balance(buyToken,recipient),
      heldIn:await balance(sellToken,target),heldOut:await balance(buyToken,target),
      poolIn:await balance(sellToken,poolId),poolOut:await balance(buyToken,poolId),
      feeRecipient,feeBalance:await balance(sellToken,feeRecipient),
      allowance:await get(sellToken,'allowance',caller,target)
    };
    assert.equal(state.sell,sellToken===usdc?1n:flag+1n);
    assert.equal(state.buy,buyToken===usdc?2n:flag+2n);
    assert.equal(sellToken===usdc?state.heldIn:state.heldOut,0n);
    const proofs=new Map();
    async function getProof(address,keys){
      const response=await rpc('eth_getProof',address,keys,header.number);
      proofs.set(address,response);
      return response;
    }
    const check=(read=getProof,values=state,layout=meta,plan=p)=>checkTokenStorage(
      plan,binding,layout,header.stateRoot,values,read,()=>{});
    return {check,header,proofs,state};
  }
  async function reject(promise){
    await assert.rejects(promise);
    rejected++;
  }
  for(const [sell,buy] of [[weth,usdc],[usdc,weth]]){
    let previous;
    for(const allowance of [max,flag+17n]){
      if(previous)await write(sell,allowanceKey.get(sell),allowance);
      const current=await sample(sell,buy);
      const {check,header,proofs,state}=current;
      assert.equal(state.allowance,allowance);
      await check();
      assert.deepEqual(new Set(proofs.keys()),new Set([weth,usdc,implementation]));
      assert.deepEqual(proofs.get(implementation).storageProof,[]);
      assert(proofs.get(usdc).storageProof.some(row=>row.key===pointer && BigInt(row.value)===BigInt(implementation)));
      checked++;
      if(previous){
        assert.equal(header.parentHash,previous.header.hash);
        assert.notEqual(header.stateRoot,previous.header.stateRoot);
        await reject(check(address=>previous.proofs.get(address)));
      }
      previous=current;
      const read=address=>proofs.get(address);
      for(const key of ['sell','buy','heldIn','heldOut','poolIn','poolOut','feeBalance','allowance']){
        await reject(check(read,{...state,[key]:state[key]^1n}));
      }
      await reject(check(read,{...state,allowance:allowance^flag}));
      for(const key of ['sell','buy'])await reject(check(read,{...state,[key]:state[key]^flag}));
      await reject(check(read,state,meta,{...p,transaction:{chainId:'0xa'}}));
      await reject(check(address=>read(address===implementation?weth:address)));
      for(const field of ['balanceSlot','allowanceSlot']){
        const wrong=structuredClone(meta);
        wrong.tokenStorageLayouts[usdc][field]+=2;
        await reject(check(read,state,wrong));
      }
      for(const edit of [
        rows=>rows.splice(rows.findIndex(row=>row.key===pointer),1),
        rows=>{rows.find(row=>row.key===pointer).value='0x1';},
        rows=>{rows[0].key=word(77);}
      ]){
        const altered=structuredClone(read(usdc));
        edit(altered.storageProof);
        await reject(check(address=>address===usdc?altered:read(address)));
      }
    }
  }
  // Fresh, internally valid roots and identical getter results must not
  // authorize a different pointer or a runtime changed at the old address.
  await rpc('evm_setAccountCode',replacement,accounts[2].code);
  await write(usdc,pointer,BigInt(replacement));
  assert.notEqual(replacement,implementation);
  assert.equal(await rpc('eth_getStorageAt',usdc,pointer,'latest'),word(replacement));
  await reject((await sample(usdc,weth)).check());
  await write(usdc,pointer,BigInt(implementation));
  await (await sample(usdc,weth)).check();
  await rpc('evm_setAccountCode',implementation,accounts[2].code+'00');
  assert.notEqual(await code(implementation),accounts[2].codeHash);
  await reject((await sample(weth,usdc)).check());
});
console.log(JSON.stringify({passed:true,archiveHeight:63180533,directions:2,checked,rejected}));
