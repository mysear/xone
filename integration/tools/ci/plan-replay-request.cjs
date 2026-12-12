'use strict';

// The projector verifies the policy and execution binding. Replay independently
// binds the request with the caller's lossless canonical JSON implementation.
function matchesRequest(hash, request, quote, engine) {
  if (quote.engineVersion !== engine) return false;
  const identity = {request, view_id: quote.quoteViewId, policy: quote.economicPolicyHash, engine};
  const quality = quote.quality ?? {};
  const strategy = quality.candidateSearch?.strategy;
  const direction = request.kind === 'EXACT_OUT' ? 'REVERSE' : 'FORWARD';
  const legacyStrategy = direction + '_TOKEN_BEAM_V1';
  const current = ['searchPolicyLimits', 'searchPolicyHash', 'executionBinding', 'executionBindingHash',
    'routeSettlements', 'routeSettlementHash'].some(key => Object.hasOwn(quote, key))
    || Object.hasOwn(quality, 'optionalEvidenceDeadlineHit');
  if (current) {
    if (typeof strategy !== 'string' || !strategy.startsWith(direction + '_TOKEN_BEAM_V')
        || strategy === legacyStrategy || !/^[a-f0-9]{64}$/.test(quote.searchPolicyHash)
        || !quote.searchPolicyLimits || !quote.executionBinding || !quote.executionBindingHash) return false;
    identity.search_policy_hash = quote.searchPolicyHash;
    const ranking = quality.costRanking;
    if (ranking?.priceBookHash != null || ranking?.publicationRevision != null) {
      if (!ranking.priceBookHash || ranking.publicationRevision == null) return false;
      identity.candidate_price_book = [ranking.priceBookHash, ranking.publicationRevision];
    }
  } else if (strategy !== undefined && strategy !== legacyStrategy) {
    return false;
  }
  if (strategy !== undefined) identity.candidate_search = strategy;
  return hash(identity) === quote.requestHash;
}

module.exports = {matchesRequest};
