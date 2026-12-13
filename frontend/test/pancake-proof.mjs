// Replay four proof-bearing responses from the prepared Router worker.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import {evmPreparationMatches,evmPreparedEvidenceMatches,evmPreparedSimulationAvailable,
  parseQuoteResponse} from '../src/model.js';

const directory=process.env.XONE_PANCAKE_PREP_DIR;
assert(directory,'XONE_PANCAKE_PREP_DIR is required');
const rows=parseQuoteResponse(await readFile(resolve(directory,'pancake-proof.json'),'utf8'));
assert.equal(rows.length,4);
const modes=new Set();
let rejected=0;
for(const {quote,chain,request,fees,prepared,evidence} of rows){
  modes.add(quote.kind+request.sellToken);
  assert(evmPreparedSimulationAvailable(quote,chain));
  assert(await evmPreparationMatches(prepared,quote,request,chain,fees));
  const digest=createHash('sha256').update(Buffer.from(prepared.unsignedTransaction.slice(2),'hex')).digest('hex');
  const matches=(e,selected=true)=>evmPreparedEvidenceMatches(quote,prepared,e,digest,selected);
  assert(await matches(evidence));
  assert.equal(await matches(evidence,false),false);
  rejected++;
  const {sourceAccountProofs:proof,...plain}=evidence;
  assert.equal(await matches(plain),false);
  rejected++;
  const flip=s=>s.slice(0,-1)+(s.endsWith('0')?'1':'0');
  for(const change of [
    {blockHash:flip(proof.blockHash)},{stateRoot:flip(proof.stateRoot)},
    {scope:'ACCOUNTS_ONLY'},{authority:'HASH_VERIFIED_HEADER_STATE_ROOT'},
    {headerHashVerified:true},{headerHashVerified:undefined},
    {accounts:0},{accounts:1},{accounts:253},{accounts:'8'},
    {storageSlots:0},{storageSlots:65537},{storageSlots:2.5}
  ]){
    assert.equal(await matches({...plain,sourceAccountProofs:{...proof,...change}}),false);
    rejected++;
  }
}
assert.equal(modes.size,4);
console.log(JSON.stringify({passed:rows.length,rejected}));
