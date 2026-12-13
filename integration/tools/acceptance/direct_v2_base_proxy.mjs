// Restore pinned Base and Optimism contracts in memory. Holder state, allowances
// and the deliberate upgrade cases are synthetic. No signing or external RPC.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {verifiedTokenAccounts} from './base_token_layout.cjs';
import {tokenProfile} from './direct_v2_tokens.cjs';
import {prestate} from './grid_v2.cjs';
import {withArchive,word} from './grid_v3.cjs';
import {checkDirectTokenVersion,checkTokenStorage} from '../../../frontend/src/direct-v2-receipt.js';

const runtime=createRequire(new URL('../../.runtime/stable-reference/package.json',import.meta.url));
const {ethers}=runtime('ethers');
const pointer='0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
const flag=1n<<255n,max=(flag<<1n)-1n;
const abi=new ethers.utils.Interface([
  'function balanceOf(address) view returns (uint256)',
  'function allowance(address,address) view returns (uint256)'
]);
const slot=(owner,index)=>ethers.utils.keccak256(
  ethers.utils.defaultAbiCoder.encode(['address','uint256'],[owner,index]));
const [caller,recipient,target,poolId,feeRecipient,replacement]=[1,2,3,4,5,6].map(n=>'0x'+word(4096+n).slice(-40));
async function audit(accounts,block,archiveHeight){
  const chainId=ethers.utils.hexValue(Number(block.chain_key.split(':')[1]));
  const otherChain=chainId==='0xa'?'0x2105':'0xa';
  const [weth,usdc,implementation]=accounts.map(a=>a.address);
  const p={executor:{target},transaction:{chainId},poolId,opFees:true};
  let checked=0,rejected=0,versionChecks=0;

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
      const pinned=(method,...args)=>rpc(method,...args,header.number);
      const version=async(token=usdc,read=pinned)=>checkDirectTokenVersion(
        chainId,token,await pinned('eth_getCode',token),header.stateRoot,read,()=>{});
      return {check,header,proofs,state,version,pinned};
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
        const {check,header,proofs,state,version,pinned}=current;
        assert.equal(state.allowance,allowance);
        await check();
        await version(weth);
        await version(usdc);
        versionChecks+=2;
        await reject(version(usdc,(method,...args)=>method==='eth_getCode'?accounts[0].code:pinned(method,...args)));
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
        await reject(check(read,state,meta,{...p,transaction:{chainId:otherChain}}));
        await reject(check(address=>read(address===implementation?weth:address)));
        for(const token of [usdc,weth])for(const field of ['balanceSlot','allowanceSlot']){
          const wrong=structuredClone(meta);
          wrong.tokenStorageLayouts[token][field]+=2;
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
    const changed=await sample(usdc,weth);
    await reject(changed.check());
    await reject(changed.version());
    await write(usdc,pointer,flag+BigInt(implementation));
    const padded=await sample(usdc,weth);
    await reject(padded.check());
    await reject(padded.version());
    await write(usdc,pointer,BigInt(implementation));
    await (await sample(usdc,weth)).check();
    await rpc('evm_setAccountCode',implementation,accounts[2].code+'00');
    assert.notEqual(await code(implementation),accounts[2].codeHash);
    const altered=await sample(weth,usdc);
    await reject(altered.check());
    await reject(altered.version());
  });
  return {chainId,archiveHeight,directions:2,checked,versionChecks,rejected};
}

const reports=process.env.XONE_GRID_REPORTS;
const results=[];
if(reports){
  for(const id of ['base-aerodrome-v2','optimism-velodrome-v2']){
    const report=JSON.parse(readFileSync(join(reports,id,'report.json')));
    assert.equal(report.id,id);
    const d=await prestate(id,report);
    const [pool]=report.parser_baseline.body.pools;
    const {accounts,layouts}=tokenProfile(d,pool);
    // The two pools order their tokens differently. Audit WETH first on both.
    const ordered=layouts[accounts[0].address].packed?[accounts[1],accounts[0],accounts[2]]:accounts;
    const mapped=ordered.map(({address,code,proof})=>({address,code,codeHash:proof.codeHash,
      storage:proof.storageProof.map(row=>[row.key,row.value])}));
    const block={chain_key:pool.chain_key,timestamp_ms:Number(d.block.timestamp)*1000};
    results.push(await audit(mapped,block,report.fixed_H.height));
  }
}else{
  process.env.XONE_BASE_PRESTATE??=fileURLToPath(new URL(
    '../../test/source/deployment-catalog/evm-continuation-v2/anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json',import.meta.url));
  results.push(await audit(await verifiedTokenAccounts(),{chain_key:'evm:8453',timestamp_ms:1795826482000},63180533));
}
console.log(JSON.stringify({passed:true,results}));
