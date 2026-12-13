import {hash} from './build-fixture.js';

export function rehash(p) {
  p.component.funding_observation_hash = hash(p.fundingObservation);
  delete p.component.preparation_hash;
  p.component.preparation_hash = hash(p.component);
  delete p.preparationHash;
  p.preparationHash = hash(p);
}

// Change every copy and both commitments, keeping the transaction intact.
export function withAllowance(preparation, chain, mode, allowance=preparation.fundingObservation.allowance) {
  const [p, catalog] = structuredClone([preparation, chain]);
  catalog.pools[0].execution.directV2Router.allowanceModes[p.allowancePolicy.token] = mode;
  p.allowancePolicy.mode = p.component.allowance_policy.mode = mode;
  p.fundingObservation.allowance = p.callerApproval.observedAllowance = String(allowance);
  rehash(p);
  return [p, catalog];
}
