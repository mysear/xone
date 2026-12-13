// Replay each direction and quote kind with all proof policies.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import {evmPreparationMatches,evmPreparedEvidenceMatches,evmPreparedSimulationAvailable,
  pancakeRegistration,pancakeTrackedPageMatches,preparedSignatureMatches,parseQuoteResponse} from '../src/model.js';

const directory=process.env.XONE_PANCAKE_PREP_DIR;
assert(directory,'XONE_PANCAKE_PREP_DIR is required');
const rows=[];
for(const mode of ['proof','header','refresh','context','discovery','code','rpc']){
  const name='pancake-'+mode+'.json';
  const cases=parseQuoteResponse(await readFile(resolve(directory,name),'utf8'));
  assert.equal(cases.length,4);
  rows.push(...cases.map(row=>({...row,mode})));
}
const modes=new Set();
let rejected=0;
for(const {quote,chain,request,fees,prepared,evidence,mode,verified,registered} of rows){
  const code=mode==='code'||mode==='rpc',discovery=mode==='discovery'||code,context=mode==='context'||discovery,header=mode!=='proof',refresh=mode==='refresh'||context;
  modes.add(quote.kind+request.sellToken+mode);
  assert(evmPreparedSimulationAvailable(quote,chain));
  assert(await evmPreparationMatches(prepared,quote,request,chain,fees));
  const digest=createHash('sha256').update(Buffer.from(prepared.unsignedTransaction.slice(2),'hex')).digest('hex');
  const matches=(e,selected=true,verifyHeader=header,hydrate=refresh,project=context,discover=discovery)=>
    evmPreparedEvidenceMatches(quote,prepared,e,digest,selected,verifyHeader,hydrate,project,discover,chain);
  assert(await matches(evidence));
  assert.equal(await matches(evidence,false),false);
  assert.equal(await matches(evidence,true,!header),false);
  assert.equal(await matches(evidence,true,header,!refresh),false);
  assert.equal(await matches(evidence,true,header,String(refresh)),false);
  assert.equal(await matches(evidence,true,header,refresh,!context),false);
  assert.equal(await matches(evidence,true,header,refresh,String(context)),false);
  assert.equal(await matches(evidence,true,header,refresh,context,!discovery),false);
  assert.equal(await matches(evidence,true,header,refresh,context,String(discovery)),false);
  rejected+=8;
  const {sourceAccountProofs:proof,...plain}=evidence;
  assert.equal(await matches(plain),false);
  assert.equal(await matches(plain,false,true),false);
  rejected+=2;
  const flip=s=>s.slice(0,-1)+(s.endsWith('0')?'1':'0');
  if(mode==='rpc'){
    const hash=evidence.simulationReviewHash;
    const registration=pancakeRegistration(quote,prepared,chain,hash);
    assert(registration);
    assert(preparedSignatureMatches(prepared,verified.transactionHash,verified,null,hash));
    assert(preparedSignatureMatches(prepared,registered.transactionHash,registered,registration,hash));
    const restored=row=>pancakeTrackedPageMatches({items:[row],nextAfter:null});
    assert(restored(registered.tracking));
    for(const changed of [null,undefined,flip(hash)]){
      const reply={...verified,simulationReviewHash:changed};
      const tracking=structuredClone(registered.tracking);
      tracking.registration.simulationReviewHash=changed;
      if(changed===undefined){
        delete reply.simulationReviewHash;
        delete tracking.registration.simulationReviewHash;
      }
      assert(!preparedSignatureMatches(prepared,verified.transactionHash,reply,null,hash));
      assert(!preparedSignatureMatches(prepared,registered.transactionHash,{...registered,tracking},registration,hash));
      if(changed===null) assert(!restored(tracking));
      rejected+=2;
    }
  }
  assert.equal(await matches({...evidence,simulationReviewHash:context?undefined:'f'.repeat(64)}),false);
  rejected++;
  if(context){
    for(const key of ['simulationReviewHash','bundleHash','workerHash']){
      assert.equal(await matches({...evidence,[key]:flip(evidence[key])}),false);
      rejected++;
    }
  }
  const authority=header?'RPC_OBSERVED_HEADER_STATE_ROOT':'HASH_VERIFIED_HEADER_STATE_ROOT';
  if(code){
    assert.equal(chain.pools[0].execution.pancakePreparedCodeRequired,true);
    const incomplete=structuredClone(chain);
    delete incomplete.pools[0].execution.pancakeStorageDiscoveryRequired;
    assert.equal(evmPreparedSimulationAvailable(quote,incomplete),false);
    assert.equal(await matches({...plain,sourceAccountProofs:{...proof,storageDiscovery:{...proof.storageDiscovery,addedSlots:0}}}),false);
    rejected++;
    for(const change of [{scope:'RPC'},{contracts:4},{contracts:'5'},{preparationHash:flip(prepared.preparationHash)}]){
      assert.equal(await matches({...plain,sourceAccountProofs:{...proof,preparedCode:{...proof.preparedCode,...change}}}),false);
      rejected++;
    }
    const codes=prepared.rpcObservations.filter(r=>r.method==='eth_getCode'&&r.params[1].blockHash===quote.snapshotRef.block.hash&&r.result!=='0x');
    assert.equal(codes.length,5);
    for(const row of codes){
      const rpcObservations=prepared.rpcObservations.map(r=>r===row?{...r,result:flip(r.result)}:r);
      assert.equal(await evmPreparedEvidenceMatches(quote,{...prepared,rpcObservations},evidence,digest,true,true,true,true,true,chain),false);
      rejected++;
    }
  }
  if(discovery){
    assert.equal(chain.pools[0].execution.pancakeStorageDiscovery,true);
    assert.equal(chain.pools[0].execution.pancakeStorageDiscoveryRequired,true);
    const unsupported=structuredClone(chain);
    unsupported.pools[0].execution.pancakeStorageDiscovery=false;
    assert.equal(evmPreparedSimulationAvailable(quote,unsupported),false);
    assert.equal(proof.storageDiscovery.addedSlots,proof.storageSlots);
    for(const change of [
      {scope:'ACCESS_LIST_ONLY'},{accessListCalls:7},{accessListCalls:'8'},
      {addedSlots:-1},{addedSlots:'1'},{addedSlots:1.5},{addedSlots:proof.storageSlots+1}
    ]){
      assert.equal(await matches({...plain,sourceAccountProofs:{...proof,
        storageDiscovery:{...proof.storageDiscovery,...change}}}),false);
      rejected++;
    }
  }
  if(context){
    const stale=structuredClone(chain);
    assert.equal(stale.pools[0].execution.evmIndependentLocalSimulation,false);
    stale.pools[0].execution.pancakeBlockContextRefresh=false;
    assert.equal(evmPreparedSimulationAvailable(quote,stale),false);
    const c=proof.executionContext;
    for(const change of [
      {scope:'H_PLUS_ONE_HEADER_FIELDS'},{authority:'RPC'},{parentHash:flip(c.parentHash)},
      {blockHash:c.parentHash},{blockHash:'0x'+'00'.repeat(32)},{blockNumber:c.blockNumber+1},
      {timestamp:0},{timestamp:quote.validity.expiresAtMs},{gasLimit:1},{gasLimit:'99999999'},
      {baseFee:String(BigInt(c.baseFee)+1n)},{coinbase:flip(c.coinbase)},
      {prevrandao:'0x'+'ff'.repeat(32)},{prevrandao:'0x0'}
    ]){
      assert.equal(await matches({...plain,sourceAccountProofs:{...proof,executionContext:{...c,...change}}}),false);
      rejected++;
    }
  }
  for(const change of [
    {preparedCode:code?undefined:{scope:'PREPARATION_RPC_CODE',contracts:5,preparationHash:prepared.preparationHash}},{preparedCode:null},
    {storageDiscovery:discovery?undefined:{}},{storageDiscovery:null},
    {executionContext:context?undefined:{}},{executionContext:null},
    {blockHash:flip(proof.blockHash)},{stateRoot:flip(proof.stateRoot)},
    {scope:'ACCOUNTS_ONLY'},{authority},{authority,headerHashVerified:!header},
    {headerHashVerified:!header},{headerHashVerified:undefined},{headerHashVerified:String(header)},
    {refreshed:refresh?undefined:true},{refreshed:false},{refreshed:'true'},
    {accounts:0},{accounts:1},{accounts:discovery?243:context?251:253},{accounts:'8'},
    {storageSlots:0},{storageSlots:65537},{storageSlots:2.5}
  ]){
    assert.equal(await matches({...plain,sourceAccountProofs:{...proof,...change}}),false);
    rejected++;
  }
}
assert.equal(modes.size,28);
console.log(JSON.stringify({passed:rows.length,rejected}));
