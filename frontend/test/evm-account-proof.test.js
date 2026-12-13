import assert from 'node:assert/strict';
import test from 'node:test';
import {verifyEvmAccountProof} from '../src/evm-account-proof.js';
import {keccak256} from '../src/keccak.js';
import {rlp} from '../src/model.js?v=v3-chain-scope';

const address='0x'+'12'.repeat(20),key=keccak256(address).slice(2);
const state={balance:128n,nonce:0n};
const fields={address,balance:'0x80',nonce:'0x0',codeHash:keccak256('0x'),storageHash:keccak256('0x80'),storageProof:[]};
const hashes='a0'+fields.storageHash.slice(2)+'a0'+fields.codeHash.slice(2);
const account='f845808180'+hashes;
const leaf='0xf86ba120'+key+'b847'+account;
const pair=(path,value)=>'0x'+rlp(rlp(path)+rlp(value),192);
function branch(index,child){
  const slots=Array(17).fill('80');
  slots[index]='a0'+keccak256(child).slice(2);
  slots[(index+1)%16]='a0'+fields.storageHash.slice(2);
  return '0x'+rlp(slots.join(''),192);
}
function verify(accountProof,changes={},observed=state,root=keccak256(accountProof[0])){
  return verifyEvmAccountProof(root,address,{...fields,accountProof,...changes},observed);
}

test('Account membership binds all quantities and hashes to a canonical EOA leaf',()=>{
  assert.equal(verify([leaf]),true);
  for(const changes of [{nonce:'0x00'},{balance:'0x080'},{address:'0x'+'13'.repeat(20)},
    {storageProof:[{}]},{storageHash:fields.codeHash},{codeHash:fields.storageHash},
    {balance:undefined},{extra:true},{accountProof:[]},{accountProof:Array(66).fill(leaf)},
    {accountProof:['0x'+'00'.repeat(533)]},{accountProof:[leaf,leaf]}])
    assert.throws(()=>verify([leaf],changes));
  for(const observed of [{...state,balance:129n},{...state,nonce:1n},{...state,balance:128}])
    assert.throws(()=>verify([leaf],{},observed));
  assert.throws(()=>verify([leaf],{},state,fields.storageHash));
  // Rehash each malformed node, so canonicality is tested independently of digest comparison.
  for(const bad of ['0xf9006b'+leaf.slice(6),leaf+'00',leaf.slice(0,-2),
    pair('21'+key,account),pair('40'+key,account),pair('20'+key,'f845008180'+hashes)])
    assert.throws(()=>verify([bad]));
  const contract=pair('20'+key,'f845808180'+('a0'+fields.storageHash.slice(2)).repeat(2));
  assert.throws(()=>verify([contract],{codeHash:fields.storageHash}));
});

test('Account paths consume one hashed key through extensions, branches and a terminal leaf',()=>{
  for(const length of [0,1,2,63]){
    const tail=key.slice(length+1),end=pair((tail.length%2?'3':'20')+tail,account);
    const index=parseInt(key[length],16),fork=branch(index,end);
    const prefix=(length%2?'1':'00')+key.slice(0,length);
    const nodes=length?[pair(prefix,keccak256(fork).slice(2)),fork,end]:[fork,end];
    assert.equal(verify(nodes),true);
    assert.throws(()=>verify(nodes.slice(0,-1)));
    assert.throws(()=>verify([branch((index+1)%16,end),end]));
    assert.throws(()=>verify([pair('00',keccak256(fork).slice(2)),fork,end]));
    assert.throws(()=>verify([pair(prefix,keccak256(end).slice(2)),end]));
  }
});
