// In-process chain only. Compare account membership at two adjacent roots
// against actual debits and credits, without sharing a trie builder with the UI.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {verifyEvmAccountProof} from '../../../frontend/src/evm-account-proof.js';

const runtime=createRequire(new URL('../../.runtime/stable-reference/package.json',import.meta.url));
const ganache=runtime('ganache');
const provider=ganache.provider({logging:{quiet:true},wallet:{deterministic:true,totalAccounts:32}});
const rpc=(method,...params)=>provider.request({method,params});
const header=()=>rpc('eth_getBlockByNumber','latest',false);
const quantity=n=>'0x'+n.toString(16);
let checked=0,rejected=0;
async function observe(address,block,other){
  const [proof,balance,nonce]=await Promise.all([
    rpc('eth_getProof',address,[],block.number),
    rpc('eth_getBalance',address,block.number),
    rpc('eth_getTransactionCount',address,block.number)
  ]);
  const state={balance:BigInt(balance),nonce:BigInt(nonce)};
  const check=(root,response,observed)=>verifyEvmAccountProof(root,address,response,observed);
  assert.equal(check(block.stateRoot,proof,state),true);
  checked++;
  function reject(root,response,observed){
    assert.throws(()=>check(root,response,observed));
    rejected++;
  }
  reject(other.stateRoot,proof,state);
  // Change the RPC projections together while leaving the original leaf intact.
  for(const key of ['nonce','balance']){
    const value=state[key]+1n;
    reject(block.stateRoot,{...proof,[key]:quantity(value)},{...state,[key]:value});
  }
  for(let i=0;i<proof.accountProof.length;i++){
    const accountProof=proof.accountProof.slice(),node=accountProof[i];
    accountProof[i]=node.slice(0,-1)+(node.endsWith('0')?'1':'0');
    reject(block.stateRoot,{...proof,accountProof},state);
  }
  return state;
}

try{
  const accounts=await rpc('eth_accounts');
  const [from,to]=accounts,value=123456789n;
  const before=await header();
  const tx=await rpc('eth_sendTransaction',{from,to,value:quantity(value),gas:'0x5208'});
  const receipt=await rpc('eth_getTransactionReceipt',tx);
  const after=await header();
  assert.equal(receipt.status,'0x1');
  assert.equal(receipt.blockHash,after.hash);
  assert.equal(after.parentHash,before.hash);
  assert.notEqual(after.stateRoot,before.stateRoot);
  const fee=BigInt(receipt.gasUsed)*BigInt(receipt.effectiveGasPrice);
  assert.ok(fee>0n);
  for(const address of accounts){
    const a=await observe(address,before,after),b=await observe(address,after,before);
    assert.equal(b.nonce-a.nonce,address===from?1n:0n);
    assert.equal(b.balance-a.balance,address===from?-fee-value:address===to?value:0n);
  }
  assert.equal(checked,64);
  console.log(JSON.stringify({passed:true,roots:2,accounts:accounts.length,checked,rejected}));
}finally{
  await provider.disconnect();
}
