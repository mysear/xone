// Run against the eight captures exported by pancake_router_binds_both_single_directions.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import {hash} from './build-fixture.js';
import {evmPreparationMatches,parseQuoteResponse} from '../src/model.js';

const directory=process.env.XONE_PANCAKE_PREP_DIR;
assert(directory,'XONE_PANCAKE_PREP_DIR is required');
const flip=s=>s.slice(0,-1)+(s.endsWith('0')?'1':'0');
let passed=0,rejected=0;
for (const kind of ['in','out']) for (const direction of ['forward','reverse']) {
  for (const state of ['ready','allowance']) {
    const tag=`pancake-${kind}-${direction}-${state}`;
    const {prepared,quote,request,chain,fees}=parseQuoteResponse(await readFile(resolve(directory,tag+'.json'),'utf8'));
    const matches=(p,c=chain)=>evmPreparationMatches(p,quote,request,c,fees);
    assert.equal(quote.kind,kind==='in'?'EXACT_IN':'EXACT_OUT');
    assert.equal(request.sellToken,chain.pools[0][direction==='forward'?'token0':'token1']);
    assert.equal(prepared.ready,state==='ready');
    assert.equal(prepared.rpcPreparation.rpc_observation.sameCalldataReturnChecked,prepared.ready);
    if (!prepared.ready) {
      assert(prepared.blockers.includes('EVM_APPROVAL_REQUIRED'));
      assert.equal(prepared.unsignedTransaction,null);
    }
    assert.equal(await matches(prepared),true,tag);
    passed++;

    // Rebuild both public commitments so stale outer hashes cannot cause rejection.
    async function reject(name,mutate) {
      const p=structuredClone(prepared);
      mutate(p.rpcObservations);
      const rpc=p.rpcPreparation;
      rpc.rpc_observation.captureHash=hash(p.rpcObservations);
      delete rpc.rpc_preparation_hash;
      rpc.rpc_preparation_hash=hash(rpc);
      delete p.preparationHash;
      p.preparationHash=hash(p);
      assert.equal(await matches(p),false,tag+' '+name);
      rejected++;
    }
    for (const [i,{method}] of prepared.rpcObservations.entries()) {
      await reject(method+' '+i,rows=>{
        const row=rows[i];
        if (typeof row.result==='string') row.result=flip(row.result);
        else if (row.result.rpcError===true) row.result.rpcError=false;
        else row.result.hash=flip(row.result.hash);
      });
    }
    await reject('mixed unknown block controls',rows=>{
      const control=rows.find(r=>r.result.rpcError===true).params.at(-1);
      control.blockHash=flip(control.blockHash);
    });
    await reject('missing pool code',rows=>{
      const index=rows.findIndex(r=>r.method==='eth_getCode' && r.params[0]===chain.pools[0].poolId);
      assert(index>=0);
      rows.splice(index,1);
    });
    await reject('extra observation',rows=>rows.push({method:'eth_chainId',params:['latest'],result:'0x38'}));
    for (const key of ['pancakeGetterHash','pancakePoolCodeSha256']) {
      const forged=structuredClone(chain);
      const meta=forged.pools[0].execution.evmRouter;
      meta[key]=flip(meta[key]);
      assert.equal(await matches(prepared,forged),false,tag+' '+key);
      rejected++;
    }
  }
}
console.log(JSON.stringify({passed,rejected}));
