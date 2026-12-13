// Verify the browser's secure storage path against a pinned Base archive
// and a separate in-memory database. No external RPC or signing is used.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createRequire} from 'node:module';
import {verifyHeader} from './r01_public_catalog_evm_commitments.cjs';
import {verifyEvmStorageProof} from '../../../frontend/src/evm-account-proof.js';

const runtime=createRequire(new URL('../../.runtime/stable-reference/package.json',import.meta.url));
const ganache=runtime('ganache');
const {ethers}=runtime('ethers');
const word=value=>'0x'+value.toString(16).padStart(64,'0');
let checked=0,rejected=0;
function observe(block,address,code,proof,slots){
  const codeHash=ethers.utils.keccak256(code);
  const check=(response,map)=>verifyEvmStorageProof(block.stateRoot,address,response,codeHash,map);
  assert.equal(check(proof,slots),true);
  checked+=slots.size;
  for(const [i,row] of proof.storageProof.entries()){
    const modified=structuredClone(proof),key=word(BigInt(row.key));
    const changed=slots.get(key)^1n;
    modified.storageProof[i].value='0x'+changed.toString(16);
    assert.throws(()=>check(modified,new Map(slots).set(key,changed)));
    rejected++;
    for(const [j,node] of row.proof.entries()){
      const copy=structuredClone(proof);
      copy.storageProof[i].proof[j]=node.slice(0,-1)+(node.endsWith('0')?'1':'0');
      assert.throws(()=>check(copy,slots));
      rejected++;
    }
  }
}

// This checks the physical values and both trie levels, not the semantic
// layout of a proxy or eligibility to execute a swap using that token.
const source=new URL('../../test/source/deployment-catalog/evm-continuation-v2/anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json',import.meta.url);
const archive=JSON.parse(readFileSync(source,'utf8'));
assert.equal(archive.chain_id,'8453');
assert.equal(archive.chain,'base');
assert.equal(archive.block.hash,'0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484');
assert.equal(verifyHeader(archive.chain,archive.block).height,63180533);
for(const address of ['0x4200000000000000000000000000000000000006','0x833589fcd6edb6e08f4c7c32d4f71b54bda02913']){
  const matches=archive.deployments.filter(row=>row.address===address);
  assert.equal(matches.length,1);
  const [{code,proof}]=matches;
  const slots=new Map(proof.storageProof.map(row=>[row.key,BigInt(row.value)]));
  assert.equal(slots.size,7);
  observe(archive.block,address,code,proof,slots);
}
const archived=checked;

const provider=ganache.provider({logging:{quiet:true},wallet:{deterministic:true}});
const rpc=(method,...params)=>provider.request({method,params});
try{
  const address='0x'+'12'.repeat(20),code='0x60005460005260206000f3';
  const slots=new Map(Array.from({length:8},(_,i)=>[word(i),0n]));
  async function snapshot(){
    const block=await rpc('eth_getBlockByNumber','latest',false);
    const proof=await rpc('eth_getProof',address,[...slots.keys()],block.number);
    observe(block,address,code,proof,slots);
  }
  await rpc('evm_setAccountCode',address,code);
  await snapshot();
  for(const [i,n] of [1n,127n,128n,255n,256n,2n**255n,2n**256n-1n].entries()){
    slots.set(word(i),n);
    await rpc('evm_setAccountStorageAt',address,word(i),word(n));
  }
  await snapshot();
  slots.set(word(1),0n);
  await rpc('evm_setAccountStorageAt',address,word(1),word(0));
  await snapshot();
  console.log(JSON.stringify({passed:true,archived,local:checked-archived,rejected}));
}finally{
  await provider.disconnect();
}
