import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {hash} from './build-fixture.js';
import {rehash} from './direct-v2-funding.js';
import {accountState,sealBlock} from './direct-v2-block.js';
import {baseTokens,directV2Codes} from './direct-v2-codes.js';

const quantity=n=>'0x'+BigInt(n).toString(16);

// Only the wallet mock needs a synthetic header. The unmodified Rust exports
// continue to exercise the API preparation and receipt tests independently.
function bindHeader(header,q,chain,preparations){
  q.snapshotRef.block.hash=chain.snapshotRef.block.hash=header.hash;
  const snapshot=hash(q.snapshotRef);
  for(const p of preparations){
    p.snapshotRef.block.hash=header.hash;
    p.component.snapshot_hash=p.fundingObservation.snapshot_hash=snapshot;
    rehash(p);
  }
}

// Build one trie per block, including the EOA, allowance, balance and USDC
// implementation. The unrelated marker account makes stale proofs observable
// even if all wallet balances and approvals remain unchanged.
export function fundingBlock(p,q,chain,opts={}){
  const {utils}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
  const code=opts.code??directV2Codes(chain);
  const {parent,seconds=2,blocked}=opts;
  const {fundingObservation:f,transaction:tx}=p;
  const b=p.snapshotRef.block,sell=f.sell_token;
  const height=parent?BigInt(parent.number)+1n:BigInt(b.number_or_slot);
  const slot=(owner,index)=>utils.keccak256(utils.defaultAbiCoder.encode(['address','uint256'],[owner,index]));
  const [pool]=chain.pools;
  const base=chain.chainKey==='evm:8453';
  // Use the simulated ledgers' mapping bases independently of the API.
  const index=base?(sell===baseTokens.usdc?9:3):(sell===pool.token0?0:3);
  const slots=[
    [slot(tx.from,index),BigInt(opts.amount??f.token_balance)],
    [slot(tx.to,slot(tx.from,index+1)),BigInt(opts.allowance??f.allowance)]
  ];
  const contracts=[[sell,slots,code[sell]]];
  if(base){
    const {usdc,implementation,pointer}=baseTokens;
    const entry=[pointer,BigInt(opts.pointerValue??implementation)];
    if(sell===usdc)slots.push(entry);
    else contracts.push([usdc,[entry],code[usdc]]);
    contracts.push([implementation,[],opts.logicCode??code[implementation]]);
  }
  contracts.push(['0x0000000000000000000000000000000000000040',[[utils.hexZeroPad('0x01',32),height]],'0x6000']);
  const trie=accountState(utils,tx.from,quantity(opts.nonce??tx.nonce),BigInt(opts.native??f.native_balance),contracts);
  const header={number:quantity(height),parentHash:parent?.hash??b.parent_hash,
    timestamp:quantity(parent?BigInt(parent.timestamp)+BigInt(seconds):BigInt(b.timestamp_ms)/1000n),
    baseFeePerGas:quantity(f.base_fee_per_gas),gasLimit:quantity(30000000),gasUsed:'0x0',
    stateRoot:trie.stateRoot,transactions:[]};
  sealBlock(utils,header,[],[],chain.chainKey!=='evm:56');
  if(!parent)bindHeader(header,q,chain,blocked?[p,blocked]:[p]);
  return {header,proof(address,keys){
    const account=[trie.proof,trie.sell,trie.buy,trie.logic].find(a=>a?.address===address);
    assert(account);
    const storageProof=keys.map(key=>{
      const row=account.storageProof.find(s=>s.key===key);
      assert(row);
      return row;
    });
    return structuredClone({...account,storageProof});
  }};
}
