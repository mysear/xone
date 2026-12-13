import assert from 'node:assert/strict';
import test from 'node:test';
import {verifyEvmAccountProof,verifyEvmStorageProof} from '../src/evm-account-proof.js';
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

const slot='0x'+'00'.repeat(31)+'01',other='0x'+'ff'.repeat(32);
const slotPath=keccak256(slot).slice(2),codeHash=keccak256('0x6000');
function storage(nodes,value=128n,changes={}){
  const storageHash=nodes.length?keccak256(nodes[0]):keccak256('0x80');
  const node=pair('20'+key,'f845808180a0'+storageHash.slice(2)+'a0'+codeHash.slice(2));
  const proof={...fields,accountProof:[node],storageHash,codeHash,
    storageProof:[{key:slot,value:'0x'+value.toString(16),proof:nodes}],...changes};
  return (slots=new Map([[slot,value]]),runtime=codeHash)=>
    verifyEvmStorageProof(keccak256(node),address,proof,runtime,slots);
}

test('Contract proofs bind runtime, complete slot set, secure physical keys and RLP values',()=>{
  const nodes=[pair('20'+slotPath,'8180')];
  assert.equal(storage(nodes)(),true);
  assert.throws(()=>storage(nodes)(undefined,fields.codeHash));
  assert.throws(()=>storage(nodes)(undefined,keccak256('0x6001')));
  assert.throws(()=>storage(nodes)(new Map()));
  assert.throws(()=>storage(nodes)(new Map([[slot,129n]])));
  assert.throws(()=>storage(nodes,129n)());
  assert.throws(()=>storage(nodes,0n)());
  for(const changes of [{balance:'0x7f'},{nonce:'0x1'},{storageHash:fields.storageHash},{codeHash:fields.codeHash}])
    assert.throws(()=>storage(nodes,128n,changes)());
  const slots=new Map([[slot,128n],[other,0n]]);
  const item={key:'0x1',value:'0x80',proof:nodes},absent={key:other,value:'0x0',proof:nodes};
  assert.equal(storage(nodes,128n,{storageProof:[absent,item]})(slots),true);
  for(const storageProof of [[item],[item,item],[item,{...item,key:slot}],[item,{...absent,proof:[]}],
    [item,{...absent,value:'0x00'}],[item,{...absent,unexpected:0}],[item,{...absent,proof:[...nodes,...nodes]}]])
    assert.throws(()=>storage(nodes,128n,{storageProof})(slots));
  for(const bad of [pair('20'+slot.slice(2),'8180'),pair('20'+slotPath,'820080'),pair('20'+slotPath,'80')])
    assert.throws(()=>storage([bad])());
});

test('Zero requires an empty trie, a vacant branch or a proven path divergence',()=>{
  assert.equal(storage([],0n)(),true);
  assert.throws(()=>storage([])());
  const mismatch=(parseInt(slotPath[0],16)^1).toString(16);
  const divergent=pair('20'+mismatch+slotPath.slice(1),'01');
  const fork=branch((parseInt(slotPath[0],16)+1)%16,divergent);
  assert.equal(storage([fork],0n)(),true);
  assert.equal(storage([divergent],0n)(),true);
  assert.equal(storage([pair('1'+mismatch,keccak256(fork).slice(2))],0n)(),true);
  assert.throws(()=>storage([pair('1'+slotPath[0],keccak256(fork).slice(2))],0n)());
  assert.throws(()=>storage([pair('20'+mismatch+slotPath.slice(1),'00')],0n)());
  assert.throws(()=>storage([pair('20'+slotPath,'80')],0n)());
  assert.throws(()=>storage([fork,divergent],0n)());
});

test('Short storage descendants are embedded RLP lists and must not be repeated as proof nodes',()=>{
  const index=parseInt(slotPath.at(-1),16),slots=Array(17).fill('80');
  const end=pair('20','8180');
  slots[index]=end.slice(2);
  slots[(index+1)%16]=pair('20','01').slice(2);
  const path=rlp('1'+slotPath.slice(0,-1));
  const embed=()=> '0x'+rlp(path+rlp(slots.join(''),192),192);
  const root=embed();
  assert.equal(storage([root])(),true);
  assert.throws(()=>storage([root,end])());
  slots[index]='80';
  slots[(index+2)%16]=pair('20','02').slice(2);
  assert.equal(storage([embed()],0n)(),true);
  slots[index]=rlp(end.slice(2));
  assert.throws(()=>storage([embed()])());
  slots[index]='a0'+keccak256(end).slice(2);
  const fork='0x'+rlp(slots.join(''),192);
  assert.throws(()=>storage([pair('1'+slotPath.slice(0,-1),keccak256(fork).slice(2)),fork,end])());
});
