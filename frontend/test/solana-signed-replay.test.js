import test from 'node:test';
import assert from 'node:assert/strict';
import {hash} from './build-fixture.js';
import {solanaReplayBinding,solanaReplayMatches} from '../src/model.js';

test('Solana submission binds both simulations, including recomputed summaries and legacy recovery',async()=>{
  const chainKey='solana:localnet',preparationHash=hash('prepare'),signature='1'.repeat(64);
  const postAccounts=[{lamports:'17'}],transactionSha256=hash('wire'),messageSha256=hash('message');
  const fields={preparationHash,actualInput:'1',actualOutput:'3',feeLamports:'5000',unitsConsumed:427,
    accountSource:'PINNED_LOCAL_BANK',bankSha256:hash('bank'),workerSha256:hash('worker'),
    runtimeManifestSha256:hash('manifest'),postAccountsHash:hash(postAccounts)};
  const body={...fields,postAccounts,transactionSha256:hash('unsigned'),costs:{transactionSha256:hash('unsigned')},
    signed:false,submitted:false,success:true};
  const evidenceHash=hash(body);
  const signed={signature,transactionSha256,messageSha256,preparationHash,evidenceHash};
  const expected=await solanaReplayBinding({...body,evidenceHash},signed);
  const summary={...fields,modelVersion:'xone-solana-signed-sbf/1',signature,transactionSha256,messageSha256,
    unsignedEvidenceHash:evidenceHash,signedEvidenceHash:hash({...body,signed:true,walletSignature:signature,
      transactionSha256,messageSha256,costs:{transactionSha256}}),signed:true,submitted:false,
    independentProductionVerification:false};
  const legacy={chainKey,preparationHash,evidenceHash,signature,transactionSha256};
  const record=s=>({...legacy,feePreflight:{modelVersion:'xone-solana-fee-preflight/1',chainKey,
    transactionSha256,feeMessageSha256:messageSha256,networkFeeNative:'5000',preparationHash,
    signedSimulation:{bindingHash:hash(s),...s}}});
  assert(await solanaReplayMatches(legacy));
  assert(!await solanaReplayMatches(legacy,expected));
  assert(await solanaReplayMatches(record(summary),expected));
  for(const patch of [{signedEvidenceHash:hash('other')},{unitsConsumed:1},{actualInput:'2'},
    {workerSha256:hash('worker2')},{postAccountsHash:hash([])},{signedTransaction:'unexpected'}]){
    assert(!await solanaReplayMatches(record({...summary,...patch}),expected));
  }
  assert(!await solanaReplayMatches(record({...summary,bindingHash:hash('invalid')})));
  await assert.rejects(solanaReplayBinding({...body,evidenceHash,postAccounts:[]},signed));
});
