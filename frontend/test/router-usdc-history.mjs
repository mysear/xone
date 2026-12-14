// Ethereum 26511767. Prove the recorded proxy state, including both pool
// balances. The archive does not contain an approval for either wallet.
import assert from 'node:assert/strict';
import {verifyEvmContractProof,verifyEvmStorageProof} from '../src/evm-account-proof.js';
import {checkRouterUpgrades,routerBalanceKey,verifyRouterBalance,verifyRouterProxy} from '../src/evm-wallet.js';
import {header,proxy,implementation,token,logic,pointer} from './router-usdc-archive.mjs';

const chain='evm:1',root=header.stateRoot,codeHash=proxy.proof.codeHash;
const slots=proxy.proof.storageProof;
const subset=key=>({...proxy.proof,storageProof:slots.filter(row=>row.key===key)});
assert.equal(verifyEvmStorageProof(root,token,proxy.proof,codeHash,
  new Map(slots.map(row=>[row.key,BigInt(row.value)]))),true);
assert.equal(verifyEvmContractProof(root,logic,implementation.proof,implementation.proof.codeHash),true);
const pointerProof=subset(pointer);
assert.equal(pointerProof.storageProof[0].value,logic);

async function verify(change=()=>{},network=chain,address=token,hash=codeHash,stateRoot=root){
  const proofs=structuredClone([pointerProof,implementation.proof]);
  change(...proofs);
  const reads=[];
  const pinned=async(method,account,keys)=>{
    assert.equal(method,'eth_getProof');
    assert([token,logic].includes(account));
    assert.deepEqual(keys,account===token?[pointer]:[]);
    reads.push(account);
    return proofs[account===token?0:1];
  };
  const result=await verifyRouterProxy(network,address,hash,stateRoot,pinned,()=>{});
  return {result,reads:reads.sort()};
}
assert.deepEqual(await verify(),{result:true,reads:[logic,token].sort()});
for(const change of [
  p=>{p.storageProof[0].value=token;},
  p=>{p.storageProof[0].key=slots[0].key;},
  p=>{p.storageProof[0].proof.pop();},
  p=>{p.accountProof.pop();},
  (_,i)=>{i.codeHash=codeHash;},
  (_,i)=>{i.address=token;},
  (_,i)=>{i.accountProof.pop();}
])await assert.rejects(verify(change));
await assert.rejects(verify(undefined,chain,token,codeHash,header.parentHash));
await assert.rejects(verify(undefined,'evm:8453'));
await assert.rejects(verify(undefined,chain,logic));
await assert.rejects(verify(undefined,chain,token,implementation.proof.codeHash));

for(const [pool,balance] of [
  ['0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc',8273585755389n],
  ['0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640',12050115410006n]
]){
  const key=routerBalanceKey(chain,token,codeHash,pool),proof=subset(key);
  const check=(slot,value)=>verifyEvmStorageProof(root,token,proof,codeHash,new Map([[slot,value]]));
  assert.equal(check(key,balance),true);
  assert.equal(verifyRouterBalance(chain,token,codeHash,balance),true);
  assert.throws(()=>check(key,balance+1n));
  assert.throws(()=>check(routerBalanceKey(chain,token,codeHash,logic),balance));
  assert.throws(()=>verifyRouterBalance(chain,token,codeHash,balance|(1n<<255n)));
}
assert.throws(()=>routerBalanceKey('evm:10',token,codeHash,logic));
assert.throws(()=>routerBalanceKey(chain,token,implementation.proof.codeHash,logic));
const upgraded='0xbc7cd75a20ee27fd9adebab32041f755214dbc6bffa90cc0225b39da2e5c2d3b';
const rows=[{logs:[]},{logs:[{address:token,topics:[upgraded,'0x'+logic.slice(2).padStart(64,'0')]}]}];
assert.throws(()=>checkRouterUpgrades(chain,[token],rows));
checkRouterUpgrades(chain,[logic],rows);
console.log('Ethereum 26511767 USDC proxy, implementation and V2/V3 pool balances verified.');
