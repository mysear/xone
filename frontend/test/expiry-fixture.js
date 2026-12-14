import {hash} from './build-fixture.js';

export function expiryFixture(r) {
  const primaryFingerprint=hash('primary'),witnessFingerprint=hash('witness');
  const {signature,chainKey,preparationHash,transactionSha256}=r;
  const replay={
    modelVersion:'xone-solana-signed-sbf/1',signed:true,submitted:false,independentProductionVerification:false,
    signature,preparationHash,transactionSha256,unsignedEvidenceHash:r.evidenceHash,messageSha256:hash('message'),
    signedEvidenceHash:hash('signed'),bankSha256:hash('bank'),runtimeManifestSha256:hash('runtime'),
    workerSha256:hash('worker'),postAccountsHash:hash('accounts'),accountSource:'PINNED_LOCAL_BANK',
    actualInput:'1000',actualOutput:'971',feeLamports:'5000',unitsConsumed:500
  };
  return {...r,state:'EXPIRED',slot:null,confirmationStatus:null,failureFee:null,settlement:null,witness:null,
    feePreflight:{modelVersion:'xone-solana-fee-preflight/1',chainKey,transactionSha256,preparationHash,
      feeMessageSha256:replay.messageSha256,networkFeeNative:replay.feeLamports,
      signedSimulation:{...replay,bindingHash:hash(replay)},minimumSendContextSlot:120,
      blockhashValidity:{lastValidBlockHeight:80},
      finalizedBlockReview:{primaryFingerprint,witnessFingerprint,blocksHash:hash('blocks')}},
    error:{code:'SIGNATURE_NOT_OBSERVED',height:81,expiryReview:{primaryFingerprint,witnessFingerprint,
      lastValidBlockHeight:80,primaryHeight:81,witnessHeight:83,primaryContextSlot:120,witnessContextSlot:122}}};
}
