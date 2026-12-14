import assert from 'node:assert/strict';
import {rlp} from '../src/model.js';
import {v3WireHash} from '../src/keccak.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {hash} from './build-fixture.js';
import {accountState} from './direct-v2-block.js';

const hex=n=>'0x'+BigInt(n).toString(16);
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const slot=(owner,base)=>v3WireHash('0x'+word(owner)+word(base));
// Keep the default Node-only tests independent of the integration runtime.
const encode=x=>Array.isArray(x)?rlp(x.map(encode).join(''),192):rlp(x.slice(2));
const utils={keccak256:v3WireHash,RLP:{encode:x=>'0x'+encode(x)}};

function digest(object,key){
  delete object[key];
  object[key]=hash(object);
  return object[key];
}

// The blocked exact-in export has a synthetic snapshot without trie nodes.
// Bind the wallet mock's replacement state throughout the unsigned package.
function bindAnchor(q,p,chain,anchor){
  const old=q.snapshotRef.block.hash;
  const {binding,component,rpcPreparation:rpc}=p;
  for(const item of [q,p,chain,...chain.protocolViews])item.snapshotRef.block.hash=anchor.hash;
  binding.plan.snapshot.block.hash=anchor.hash;
  const snapshot=hash(q.snapshotRef);
  for(const view of chain.protocolViews)view.parentViewId=snapshot;
  chain.viewId=q.quoteViewId=p.quoteViewId=q.executionBinding.quoteViewId=snapshot;
  q.planHash=p.planHash=q.executionBinding.planHash=component.plan_hash=digest(binding.plan,'plan_hash');
  p.bindingHash=p.callerApproval.bindingHash=component.binding_hash=digest(binding,'binding_hash');
  p.executionBindingHash=q.executionBindingHash=hash(q.executionBinding);
  p.quoteId=q.quoteId=hash({request_hash:q.requestHash,plan_hash:q.planHash,expires:q.validity.expiresAtMs,
    execution_binding_hash:q.executionBindingHash});
  for(const row of p.rpcObservations){
    const pin=row.params.at(-1);
    if(pin?.blockHash===old)pin.blockHash=anchor.hash;
    if(row.method==='eth_getBlockByNumber' && row.result.hash===old)row.result=structuredClone(anchor);
  }
  p.fundingObservation.snapshot_hash=component.snapshot_hash=rpc.rpc_observation.snapshotHash=snapshot;
  component.funding_observation_hash=hash(p.fundingObservation);
  digest(component,'preparation_hash');
  rpc.component=structuredClone(component);
  rpc.rpc_observation.captureHash=hash(p.rpcObservations);
  digest(rpc,'rpc_preparation_hash');
  digest(p,'preparationHash');
}

export function routerApprovalState(q,p,chain){
  assert.equal(q.chainKey,'evm:31337');
  assert.equal(q.kind,'EXACT_IN');
  assert.equal(p.ready,false);
  const f=p.fundingObservation;
  const anchor=p.rpcObservations.find(row=>row.method==='eth_getBlockByNumber' &&
    row.result.hash===q.snapshotRef.block.hash).result;
  const slots=[[slot(f.caller,1),BigInt(f.token_balance)],
    [slot(f.spender,slot(f.caller,2)),BigInt(f.allowance)]];
  const contracts=p.rpcObservations.filter(r=>r.method==='eth_getCode' &&
    r.params[1].blockHash===anchor.hash && r.params[0]!==f.caller)
    .map(({params:[address],result})=>[address,address===f.sell_token?slots:[],result]);
  const states=new Map();
  // Change a marker account at H+1 to detect swapped proofs across heights.
  function seal(block){
    const marker=['0x0000000000000000000000000000000000000040',[['0x'+word(1),BigInt(block.number)]],'0x6000'];
    const trie=accountState(utils,f.caller,hex(f.pending_nonce),BigInt(f.native_balance),[...contracts,marker]);
    block.stateRoot=trie.stateRoot;
    block.hash=evmHeaderHash('0x7a69',block);
    states.set(block.stateRoot,trie.accounts);
  }
  seal(anchor);
  bindAnchor(q,p,chain,anchor);
  const head={...anchor,parentHash:anchor.hash,number:hex(BigInt(anchor.number)+1n),
    timestamp:hex(BigInt(anchor.timestamp)+1n)};
  seal(head);
  return {anchor,head,proof(header,address,keys){
    const account=states.get(header.stateRoot).find(a=>a.address===address);
    assert(account);
    const storageProof=keys.map(key=>{
      const row=account.storageProof.find(s=>s.key===key);
      assert(row);
      return row;
    });
    return structuredClone({...account,storageProof});
  }};
}
