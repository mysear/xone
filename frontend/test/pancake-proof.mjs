// Replay each direction and quote kind with all proof policies.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import {evmPreparationMatches,evmPreparedEvidenceMatches,evmPreparedSimulationAvailable,
  parseQuoteResponse} from '../src/model.js';

const directory=process.env.XONE_PANCAKE_PREP_DIR;
assert(directory,'XONE_PANCAKE_PREP_DIR is required');
const rows=[];
for(const mode of ['proof','header','refresh']){
  const name='pancake-'+mode+'.json';
  const cases=parseQuoteResponse(await readFile(resolve(directory,name),'utf8'));
  assert.equal(cases.length,4);
  rows.push(...cases.map(row=>({...row,mode})));
}
const modes=new Set();
let rejected=0;
for(const {quote,chain,request,fees,prepared,evidence,mode} of rows){
  const header=mode!=='proof',refresh=mode==='refresh';
  modes.add(quote.kind+request.sellToken+mode);
  assert(evmPreparedSimulationAvailable(quote,chain));
  assert(await evmPreparationMatches(prepared,quote,request,chain,fees));
  const digest=createHash('sha256').update(Buffer.from(prepared.unsignedTransaction.slice(2),'hex')).digest('hex');
  const matches=(e,selected=true,verifyHeader=header,hydrate=refresh)=>evmPreparedEvidenceMatches(quote,prepared,e,digest,selected,verifyHeader,hydrate);
  assert(await matches(evidence));
  assert.equal(await matches(evidence,false),false);
  assert.equal(await matches(evidence,true,!header),false);
  assert.equal(await matches(evidence,true,header,!refresh),false);
  assert.equal(await matches(evidence,true,header,String(refresh)),false);
  rejected+=4;
  const {sourceAccountProofs:proof,...plain}=evidence;
  assert.equal(await matches(plain),false);
  assert.equal(await matches(plain,false,true),false);
  rejected+=2;
  const flip=s=>s.slice(0,-1)+(s.endsWith('0')?'1':'0');
  const authority=header?'RPC_OBSERVED_HEADER_STATE_ROOT':'HASH_VERIFIED_HEADER_STATE_ROOT';
  for(const change of [
    {blockHash:flip(proof.blockHash)},{stateRoot:flip(proof.stateRoot)},
    {scope:'ACCOUNTS_ONLY'},{authority},{authority,headerHashVerified:!header},
    {headerHashVerified:!header},{headerHashVerified:undefined},{headerHashVerified:String(header)},
    {refreshed:refresh?undefined:true},{refreshed:false},{refreshed:'true'},
    {accounts:0},{accounts:1},{accounts:253},{accounts:'8'},
    {storageSlots:0},{storageSlots:65537},{storageSlots:2.5}
  ]){
    assert.equal(await matches({...plain,sourceAccountProofs:{...proof,...change}}),false);
    rejected++;
  }
}
assert.equal(modes.size,12);
console.log(JSON.stringify({passed:rows.length,rejected}));
