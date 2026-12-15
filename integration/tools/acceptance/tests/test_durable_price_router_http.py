import copy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from durable_price_router_http import check_price_switch, check_quote, check_restart, digest


def fixture(exact):
    request = dict(kind='EXACT_OUT' if exact else 'EXACT_IN', chainKey='evm:31337',
                   sellToken='A', buyToken='B', sellAmount='10', buyAmount='20', maxSellAmount='16')
    book = dict(prices=[dict(observation=dict(token=t, token_atoms='3', native_atoms='2'))
                        for t in ('A', 'B')])
    source = dict(priceBookHash=digest(book), publicationRevision=2)
    side, token, base, score = ('sell', 'A', '10', '15') if exact else ('buy', 'B', '20', '15')
    economics = {'priceBookHash': digest(book), side + 'TokenFee': '5'}
    candidate = dict(bindingHash='direct', bundleHash='bundle', workerHash='worker', quoteKind=request['kind'],
                     costs=dict(payerNetNativeDebit='3', transactionEconomics=economics),
                     outcome=dict(actual_input_consumed='10', actual_buy_amount='20'),
                     verification=dict(success=True))
    other = copy.deepcopy(candidate)
    other['bindingHash'] = 'two-hop'
    other['outcome'].update(actual_input_consumed='11', actual_buy_amount='19')
    rank = dict(**source, costAdjustmentApplied=True, selectedPlanHash='chosen', selectedExecution=candidate,
                simulationAttempts=2, simulationBudgetExhausted=False, simulationDeadlineHit=False,
                simulationAttemptDeadlineHits=0,
                candidateExecutions=dict(chosen=candidate, other=other),
                optimizer=dict(signed_objective_token_units=score, evaluated_candidates=2, priced_candidates=2,
                               interrupted_candidates=0, execution_rejected_candidates=0, unavailable_candidates=0))
    source.update(planHash='chosen', quoteViewId='view', snapshotRef={'slot': 1},
                  bindingHash='direct', bundleHash='bundle', workerHash='worker')
    path = dict(tokens=['A', 'B'], amount_in='10', amount_out='20')
    route = path if exact else dict(path=path, amount_in='10', amount_out='20')
    q = dict(**request, consumedIn='10', grossBuyAmount='20', refund='0', quoteViewId='view', snapshotRef={'slot': 1},
             requiredSellAmount='10', inputBudget='16', unusedInputBudget='6',
             routes=[route], quality=dict(costRanking=rank), planHash='chosen',
             verification=dict(level='INDICATIVE', success=False),
             costs=dict(completeQuoteCosts=False, sourceEvidence=source,
                        transactionEconomics=economics, rankingObjective=dict(signedAmountAtoms=score)),
             feeAdjustedAmount=dict(token=token, baseAtoms=base, feeAtoms='5', signedAmountAtoms=score,
                                    chainFeeCompleteness='LOCAL_EVM_ONLY', rankingApplied=True,
                                    valuationTimestampMs=10000),
             unavailableReason='COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE',
             netBuyAmountEstimate=None, netSellAmountEstimate=None)
    return q, request, book


class DurablePriceRouterTests(unittest.TestCase):
    def test_repricing_must_displace_better_gross_path_on_same_snapshot(self):
        for exact in (False, True):
            current, _, _ = fixture(exact)
            kind = current['kind']
            route = current['routes'][0]
            path = route if exact else route['path']
            path['edges'] = ['direct']
            previous = copy.deepcopy(current)
            route = previous['routes'][0]
            path = route if exact else route['path']
            path.update(edges=['first', 'second'], tokens=['A', 'C', 'B'])
            field = 'consumedIn' if exact else 'grossBuyAmount'
            previous[field] = '9' if exact else '21'
            check_price_switch({kind: previous}, {kind: current})
            for key in (field, 'snapshotRef', 'routes'):
                wrong = copy.deepcopy(previous)
                wrong[key] = current[key] if key != 'snapshotRef' else {'slot': 2}
                with self.assertRaises(RuntimeError):
                    check_price_switch({kind: wrong}, {kind: current})

    def test_winner_alone_cannot_establish_a_ranking(self):
        for exact in (False, True):
            q, request, book = fixture(exact)
            plans = q['quality']['costRanking']['candidateExecutions']
            del plans['other']
            with self.assertRaisesRegex(RuntimeError, 'Incomplete competing'):
                check_quote(q, request, book, 2, 10)
            plans['other'] = copy.deepcopy(plans['chosen'])
            with self.assertRaisesRegex(RuntimeError, 'Incomplete competing'):
                check_quote(q, request, book, 2, 10)

    def test_both_directions_reject_stale_publications_and_wrong_rankings(self):
        for exact in (False, True):
            q, request, book = fixture(exact)
            check_quote(q, request, book, 2, 10)
            for path, value in (
                ('costs.sourceEvidence.publicationRevision', 1),
                ('costs.sourceEvidence.planHash', 'other'),
                ('costs.sourceEvidence.quoteViewId', 'other'),
                ('costs.sourceEvidence.snapshotRef.slot', 2),
                ('costs.sourceEvidence.bindingHash', 'two-hop'),
                ('quality.costRanking.simulationAttempts', 1),
                ('quality.costRanking.simulationBudgetExhausted', True),
                ('quality.costRanking.optimizer.evaluated_candidates', 1),
                ('quality.costRanking.optimizer.priced_candidates', 1),
                ('quality.costRanking.optimizer.interrupted_candidates', 1),
                ('quality.costRanking.priceBookHash', 'old'),
                ('quality.costRanking.candidateExecutions.other.costs.transactionEconomics.priceBookHash', 'old'),
                ('quality.costRanking.candidateExecutions.other.outcome.actual_input_consumed'
                 if exact else 'quality.costRanking.candidateExecutions.other.outcome.actual_buy_amount',
                 '9' if exact else '21'),
                ('costs.rankingObjective.signedAmountAtoms', '16'),
                ('feeAdjustedAmount.feeAtoms', '4'),
                ('unusedInputBudget' if exact else 'sellAmount', '0'),
            ):
                with self.subTest(exact=exact, path=path):
                    wrong = copy.deepcopy(q)
                    row = wrong
                    *keys, field = path.split('.')
                    for key in keys:
                        row = row[key]
                    row[field] = value
                    with self.assertRaises(RuntimeError):
                        check_quote(wrong, request, book, 2, 10)

    def test_restart_preserves_paths_and_amounts_without_pinning_quote_ids(self):
        pair = {q['kind']: q for q, _, _ in (fixture(False), fixture(True))}
        restarted = copy.deepcopy(pair)
        restarted['EXACT_OUT']['quoteId'] = 'fresh'
        check_restart(pair, restarted)
        for kind in pair:
            for key in ('routes', 'grossBuyAmount', 'consumedIn', 'feeAdjustedAmount'):
                changed = copy.deepcopy(restarted)
                changed[kind][key] = None
                with self.assertRaises(RuntimeError):
                    check_restart(pair, changed)
