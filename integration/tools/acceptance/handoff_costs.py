"""Reconcile ordered and merged DAG costs on the fixed two-path local Geth bank."""
from pathlib import Path

from grid_parity import read
from joint_quote_window import (digest, integer, local_single_score, quote_quality, require, sha256,
                                shared_candidate_version, shared_settlement)


def _budget(q, verified):
    quality, limits = q['quality'], q['searchPolicyLimits']
    ranking = quality['costRanking']
    optimizer = ranking['optimizer']
    allocation = quality['allocationSearch']
    rows = ranking['candidateExecutions']
    # FAST can prune an execution when even a zero fee cannot beat the leader.
    # VERIFIED on this bank retains both single routes and both split orders.
    dominated = integer(optimizer.get('zero_fee_dominated_candidates', 0))
    attempts = integer(ranking['simulationAttempts'])
    shared = integer(ranking['sharedSimulationAttempts'])
    require(allocation['evaluations'] == allocation['maxEvaluations'] == limits['maxAllocationEvaluations']
            == optimizer['evaluated_candidates'] == allocation['gridPlanCountLowerBound'] == 4
            and allocation['gridPlanCountExact'] is True and allocation['exhaustiveWithinGrid'] is True
            and allocation['singleRouteEvaluations'] == allocation['gridRefinementEvaluations'] == 2
            and allocation['offGridPending'] == 2 and allocation['unattemptedSingleRoutes'] == 0
            and allocation['budgetExhausted'] is True and quality['budgetExhausted'] is True
            and quality['optimalityClaim'] == 'LOCAL_EXECUTION_FEE_OBJECTIVE_WITHIN_EVALUATED_ALLOCATIONS',
            'DAG allocation coverage')
    require(attempts == len(rows) == optimizer['priced_candidates'] == 4 - dominated
            and (not verified or dominated == 0)
            and optimizer['interrupted_candidates'] == optimizer['unavailable_candidates']
            == optimizer['execution_rejected_candidates'] == 0 and ranking['unavailableReasons'] == {}
            and ranking['simulationBudgetExhausted'] is False and ranking['simulationDeadlineHit'] is False
            and ranking['simulationAttemptDeadlineHits'] == 0 and shared == 2
            and shared <= ranking['sharedSimulationPlansReserved'] == 4
            and attempts + shared <= ranking['maxSimulationPlans'] == limits['evmCandidateCostMaxPlans'] == 16,
            'DAG pricing budget')
    reasons = ['ALLOCATION_LIMIT', 'SHARED_DAG_REFINEMENT_LIMIT']
    if verified:
        search = quality['verifiedExecutionSearch']
        reasons.append('VERIFICATION_LIMIT')
        require(search['candidateLimitHit'] is True and search['deadlineHit'] is False
                and search['comparableOrderedCandidates'] == attempts
                and search['comparableSharedCandidates'] == shared
                and search['eligibleAttempts'] == search['prioritizedAttempts'] == 5
                and search['eligibleAttempts'] <= limits['maxVerifiedQuoteExecutions']
                and search['attempts'] == [dict(candidateHash=ranking['executionSelection']['candidateHash'],
                                               planHash=q['planHash'], kind='SHARED', status='VERIFIED')],
                'DAG verification budget')
    require(sorted(quality['budgetReasons']) == reasons
            and quality['sharedSearch']['sharedDag']['refinementTruncated'] is True,
            'DAG truncation disclosure')


def _score(req, q, execution):
    # The same payer, token conservation, gas and balance checks apply to
    # Router02, the ordered split executor and the merged DAG executor.
    spent, received, fee, objective = local_single_score(req, q, execution)
    out = q['kind'] == 'EXACT_OUT'
    debit = int(execution['costs']['payerNetNativeDebit'])
    expected = (debit + 2) // 3 if out else (3 * debit + 1) // 2
    require(fee == expected > 0, 'DAG test oracle conversion')
    return dict(bindingHash=execution['bindingHash'], input=str(spent), output=str(received),
                feeAtoms=str(fee), objectiveAtoms=str(objective))


def _candidate(req, q, row, entry):
    basis, candidate = entry['basisPlanHash'], entry['candidate']
    version = shared_candidate_version('dag', q)
    require(entry['executionSupported'] is True and sha256(basis) and row['sharedBasisPlanHash'] == basis
            and row['candidateHash'] == entry['candidateHash'] == digest([f'xone-shared-v2-{version}', basis, candidate]),
            'detached DAG candidate')
    spent, gross = shared_settlement(req, candidate['steps'], q['quality']['retainedAllocationPaths'], 'SHARED_DAG')
    require(str(spent) == candidate['sellAmount'] == row['shared']['input']
            and str(gross) == candidate['buyAmount'] == row['shared']['output'], 'DAG candidate amounts')
    return candidate


def _check_quote(req, q, policy, replay, selected_replay=None):
    verified = req['verification'] == 'VERIFIED'
    out = req['kind'] == 'EXACT_OUT'
    best = min if out else max
    quality = q['quality']
    ranking = quality['costRanking']
    choice = ranking['executionSelection']
    require(q['kind'] == req['kind'] and q['searchPolicyLimits']['policyVersion'] == policy
            and q['verification']['level'] == ('VERIFIED' if verified else 'INDICATIVE')
            and q['verification']['success'] is verified
            and q['routeKind'] == 'SHARED_DAG' and choice['scope'] == 'LOCAL_EVM_EXECUTION_FEES'
            and ranking['scope'] == 'LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY'
            and ranking['completeQuoteCostRanking'] is False and ranking['productionVerified'] is False,
            'unexpected Geth quote scope')
    # The archive describes the response at capture time; never claim current validity.
    observed = integer(q['snapshotRef']['block']['timestamp_ms']) + integer(q['stateAgeMs'])
    sample = quote_quality(req, q, dict(clock_skew_ms=0, max_snapshot_age_ms=observed), observed)
    require(sample['singleRouteBaselineBasis'] == 'shared-vs-evaluated-local-single', 'DAG baseline')
    _budget(q, verified)
    rows = ranking['candidateExecutions']
    scores = {key: _score(req, q, execution) for key, execution in rows.items()}
    selector = '0x8803dbee' if out else '0x38ed1739'
    singles = [int(scores[key]['objectiveAtoms']) for key, row in rows.items()
               if row['transaction']['data'].startswith(selector)]
    require(len(singles) == (2 if verified else 1), 'missing Router02 baseline')
    single = best(singles)
    ordered = scores[q['planHash']]
    optimizer = ranking['optimizer']
    require(ranking['selectedExecution'] == rows[q['planHash']] and ranking['selectedPlanHash'] == q['planHash']
            and ordered['feeAtoms'] == optimizer['selected_cost_token_units']
            and ordered['objectiveAtoms'] == optimizer['signed_objective_token_units']
            == str(best(int(row['objectiveAtoms']) for row in scores.values())), 'ordered net objective')

    primary = ranking['sharedDagComparison']
    alternative, = [row for row in ranking['sharedAlternativeComparisons'] if row['status'] == 'COMPARED']
    entry, = [row for row in quality['sharedExecutionCandidates'] if row['flow'] == 'sharedDag']
    candidates = (_candidate(req, q, primary, quality['sharedDag']), _candidate(req, q, alternative, entry))
    require(alternative['flow'] == 'sharedDag' and candidates[0] != candidates[1], 'duplicate DAG candidate')
    require(all(replay[key] == q[key] for key in ('quoteId', 'planHash', 'quoteViewId', 'snapshotRef')),
            'detached DAG simulation')
    # The node receipt is separate from the local execution commitment.
    envelope = {'quoteId', 'planHash', 'quoteViewId', 'snapshotRef', 'sharedDagCandidateHash',
                'sharedBasisPlanHash'}
    if verified:
        envelope.add('nodeSimulation')
        node, baseline = replay['nodeSimulation'], selected_replay['nodeSimulation']
        outcome = replay['outcome']
        require(node['authority'] == 'CANONICAL_RPC_SIMULATED'
                and all(node[k] == baseline[k] for k in ('sourceStateRoot', 'sourceBlockHash', 'executionContextBlockHash'))
                and node['evidenceHash'] == digest({k: v for k, v in node.items() if k != 'evidenceHash'})
                and node['bindingHash'] == replay['bindingHash']
                and node['logsHash'] == outcome['execution']['logs_hash']
                and node['gasUsed'] == outcome['execution']['gas_used']
                and node['executionFee']['amountWei'] == replay['fees']['evmFeeWei']
                and node['settlement']['actualBuyAmount'] == outcome['actual_buy_amount']
                and node['settlement']['actualInputConsumed'] == outcome['actual_input_consumed'],
                'alternative Geth receipt')
    raw = {k: v for k, v in replay.items() if k not in envelope}
    require(replay['sharedDagCandidateHash'] == alternative['candidateHash']
            and replay['sharedBasisPlanHash'] == alternative['sharedBasisPlanHash']
            and digest(raw) == alternative['shared']['executionEvidenceHash'], 'alternative simulation')
    alternate_score = _score(req, q, raw)
    if verified:
        require(all(selected_replay[k] == q[k] for k in ('quoteId', 'planHash', 'quoteViewId', 'snapshotRef',
                                                          'executionSelectionHash'))
                and selected_replay['sharedDagCandidateHash'] == choice['candidateHash'], 'verified selection')
    primary_score = _score(req, q, primary['shared']['execution'])
    for row, expected in ((primary, primary_score), (alternative, alternate_score)):
        require(row['ordered'] == ordered and row['attempts'] == 1 and row['status'] == 'COMPARED'
                and row['basisPlanHash'] == q['planHash'] and row['priceBookHash'] == ranking['priceBookHash']
                and row['publicationRevision'] == ranking['publicationRevision']
                and row['preferred'] == 'SHARED_DAG'
                and all(row['shared'][k] == v for k, v in expected.items()),
                'DAG comparison economics')
    selected, = [r for r in (primary, alternative) if r['appliedToQuote'] is True]
    winner = selected['shared']
    objective = int(winner['objectiveAtoms'])
    delta = (single - objective) if out else (objective - single)
    require(sha256(alternative['shared']['executionEvidenceHash'])
            and selected['candidateHash'] == choice['candidateHash']
            and all(winner[k] == choice[k] for k in ordered)
            and (not verified or all(winner[k] == v for k, v in _score(req, q, selected_replay).items()))
            and objective == best(int(row['objectiveAtoms']) for row in (ordered, primary_score, alternate_score))
            and delta > 0 and str(delta) == quality['sharedSingleRouteComparison']['improvementAtoms'],
            'wrong shared net winner')
    result = dict(quoteId=q['quoteId'], planHash=q['planHash'], singleObjectiveAtoms=str(single),
                  objectiveAtoms=str(objective), improvementAtoms=str(delta), feeAtoms=winner['feeAtoms'],
                  simulationAttempts=ranking['simulationAttempts'],
                  sharedSimulationAttempts=ranking['sharedSimulationAttempts'],
                  allocationEvaluations=quality['allocationSearch']['evaluations'],
                  budgetReasons=quality['budgetReasons'])
    return result, candidates


def verify_costs(dag_dir: Path, policy: str) -> dict:
    results = {}
    try:
        for mode, key, kind in [('exact-in', 'request', 'EXACT_IN'), ('exact-out', 'exactOutRequest', 'EXACT_OUT')]:
            directory = dag_dir / mode
            req = read(directory / 'ready.json')[0][key]
            require(req['kind'] == kind and req['verification'] == 'FAST', 'wrong DAG request')
            fast = read(directory / 'quote.json')[0]
            verified = read(directory / 'verified-quote.json')[0]
            first, candidates = _check_quote(req, fast, policy, read(directory / 'alternative-1.json')[0])
            second, confirmed = _check_quote(req | {'verification': 'VERIFIED'}, verified, policy,
                                             read(directory / 'verified-alternative-1.json')[0],
                                             read(directory / 'verified-simulation.json')[0])
            require(candidates == confirmed and fast['quoteId'] != verified['quoteId']
                    and fast['requestHash'] != verified['requestHash']
                    and all(fast[k] == verified[k] for k in ('snapshotRef', 'searchPolicyHash', 'feeAdjustedAmount',
                                                             'economicPolicyHash', 'routes'))
                    and first['singleObjectiveAtoms'] == second['singleObjectiveAtoms'], 'FAST/VERIFIED cost drift')
            results[mode] = {'FAST': first, 'VERIFIED': second}
    except (OSError, AttributeError, KeyError, TypeError, IndexError) as exc:
        raise ValueError(f'invalid DAG fee evidence: {exc}') from exc
    return results
