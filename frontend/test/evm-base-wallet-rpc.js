import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {fileURLToPath} from 'node:url';
import {v3WireHash} from '../src/keccak.js';
import {rlp} from '../src/model.js';
import {accountState,sealBlock} from './direct-v2-block.js';
import {baseTokens} from './direct-v2-codes.js';

// Adapt the empty-block and state trie builders to the dependency-free
// wallet suite. The approval VM separately builds both with ethers.
const encode=value=>Array.isArray(value)?rlp(value.map(encode).join(''),192):rlp(value.slice(2));
const utils={
  RLP:{encode:value=>'0x'+encode(value)},keccak256:v3WireHash,
  hexlify:bytes=>'0x'+Buffer.from(bytes).toString('hex'),
  sha256:value=>'0x'+createHash('sha256').update(Buffer.from(value.slice(2),'hex')).digest('hex')
};
const genesis={number:'0x0',hash:'0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd'};
const {weth,usdc,implementation,pointer}=baseTokens;
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const slot=(key,index)=>v3WireHash('0x'+word(key)+word(index));

let runtimes;
function tokenCode(){
  if(runtimes)return runtimes;
  // The unpacked prestate is ignored by git. Use its tracked archive so
  // the default tests also work without a local replay installation.
  const root='integration/test/source/deployment-catalog/';
  const archive=new URL('../../'+root+'evidence/fixed-evm-2026-11-28.tar.gz',import.meta.url);
  const member=root+'evm-continuation-v2/anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json';
  const {block,deployments}=JSON.parse(execFileSync('tar',['-xOf',fileURLToPath(archive),member],{encoding:'utf8'}));
  assert.equal(block.hash,'0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484');
  runtimes=Object.fromEntries([weth,usdc,implementation].map(address=>
    [address,deployments.find(row=>row.address===address).code]));
  return runtimes;
}

export function baseWalletReads(reads,result,buyToken,anchor,latest,pin,runtime,nonce,nativeBalance){
  const {from,to}=result.transaction,snapshot=result.snapshotRef.block;
  const {allowance:{token:sell},max_input}=result.binding;
  const buy=buyToken??(sell===weth?usdc:weth);
  assert.deepEqual([sell,buy].sort(),[weth,usdc]);
  const code=tokenCode(),index=sell===weth?3:9;
  const funds=slot(from,index),approval=slot(to,slot(from,index+1));
  const slots=[[funds,BigInt(max_input)],[approval,BigInt(max_input)]];
  const contracts=[sell,buy].map(token=>{
    const entries=token===sell?slots:[];
    if(token===usdc)entries.push([pointer,BigInt(implementation)]);
    return [token,entries,code[token]];
  });
  const trie=accountState(utils,from,nonce,BigInt(nativeBalance),
    [...contracts,[implementation,[],code[implementation]],[to,[],runtime]]);
  Object.assign(anchor,{parentHash:snapshot.parent_hash,stateRoot:'0x'+'aa'.repeat(32),
    timestamp:'0x'+(BigInt(snapshot.timestamp_ms)/1000n).toString(16)});
  Object.assign(latest,{parentHash:anchor.hash,stateRoot:trie.stateRoot,gasUsed:'0x0',transactions:[]});
  sealBlock(utils,latest,[],[],true);
  pin.blockHash=latest.hash;
  reads[9].result=structuredClone(latest);
  for(const header of [genesis,genesis,anchor])
    reads.push({method:'eth_getBlockByNumber',params:[header.number,false],result:structuredClone(header)});
  reads.push({method:'eth_getTransactionCount',params:[from,'pending'],result:nonce});
  for(const address of [sell,buy,implementation])
    reads.push({method:'eth_getCode',params:[address,pin],result:code[address]});
  for(const [address,keys] of [[to,[]],[buy,[]],[usdc,[pointer]],[implementation,[]],[from,[]],[sell,[funds,approval]]]){
    const account=trie.accounts.find(a=>a.address===address);
    const storageProof=keys.map(key=>account.storageProof.find(row=>row.key===key));
    reads.push({method:'eth_getProof',params:[address,keys,pin],result:{...account,storageProof}});
  }
}
