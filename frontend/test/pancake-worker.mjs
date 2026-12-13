// Run against the four HTTP responses from pancake_prepared_signed_vm with a worker.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import {hash} from './build-fixture.js';
import {evmPreparationMatches,evmPreparedEvidenceMatches,evmPreparedSimulationAvailable,
  parseQuoteResponse} from '../src/model.js';

const directory=process.env.XONE_PANCAKE_PREP_DIR;
assert(directory,'XONE_PANCAKE_PREP_DIR is required');
const rows=parseQuoteResponse(await readFile(resolve(directory,'pancake-worker.json'),'utf8'));
assert.equal(rows.length,4);
const modes=new Set();
let rejected=0;
for(const {quote,chain,request,fees,prepared,evidence} of rows){
  modes.add(quote.kind+request.sellToken);
  assert.equal(evmPreparedSimulationAvailable(quote,chain),true);
  assert.equal(await evmPreparationMatches(prepared,quote,request,chain,fees),true);
  const digest=createHash('sha256').update(Buffer.from(prepared.unsignedTransaction.slice(2),'hex')).digest('hex');
  const matches=e=>evmPreparedEvidenceMatches(quote,prepared,e,digest);
  assert.equal(await matches(evidence),true,quote.kind);
  for(const change of [
    e=>e.preparedExecution.commitment_hash='',
    e=>e.preparedExecution.exact_out_preparation_hash=digest,
    e=>e.preparedExecution.preparation_hash=digest,
    e=>e.preparedExecution.unsigned_transaction_hash='',
    e=>e.apiPreparationHash=digest,
    e=>e.rpcPreparationHash=digest,
    e=>e.bindingHash=digest,
    e=>e.snapshotRef.block.hash='',
    e=>e.transaction.data='0x',
    e=>e.transactionContext.nonce=0,
    e=>e.executor.target='',
    e=>e.verification.verified=true,
    e=>e.productionReady=true,
    e=>e.independentExecutionVerified=true,
    e=>e.fees.evmFeeWei='0',
    e=>e.fees.chainFeeCompleteness='COMPLETE',
    e=>e.outcome.receipt_hash=digest,
  ]){
    const edited=structuredClone(evidence);
    change(edited);
    assert.equal(await matches(edited),false,String(change));
    rejected++;
  }
  // Both copies and their commitment agree. Reject inconsistent semantics.
  for(const change of [
    s=>s.simulator_version='other',
    s=>s.authority='PUBLIC_VERIFIED',
    s=>s.execution.status='REVERT',
    s=>s.execution.sender_nonce_after=0,
    s=>s.execution.gas_used=1,
    s=>s.execution.output='0x',
    s=>s.actual_buy_amount='0',
    s=>s.actual_input_consumed='0',
    s=>s.balances.recipient_buy_after='0',
    s=>s.native_fees.execution_fee='0',
    s=>s.unused_input_budget='1',
    s=>s.refund='1',
    s=>s.observations=[],
  ]){
    const edited=structuredClone(evidence);
    change(edited.outcome);
    const result=edited.preparedExecution;
    result.simulation=edited.outcome;
    delete result.commitment_hash;
    result.commitment_hash=hash(result);
    assert.equal(await matches(edited),false,String(change));
    rejected++;
  }
}
assert.equal(modes.size,4);
console.log(JSON.stringify({passed:rows.length,rejected}));
