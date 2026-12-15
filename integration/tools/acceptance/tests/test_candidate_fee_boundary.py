from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from candidate_fee_boundary import boundary_rate, check_boundary


def fixture(exact):
    def pool(a, b, x, y):
        return dict(token0=a, token1=b, reserve0=x, reserve1=y, pool_id=a+b,
                    fee_numerator=3, fee_denominator=1000, protocol='uniswap-v2-complete')

    case = dict(pools=[pool('B', 'A', 1000, 1000), pool('C', 'A', 2000, 1000),
                       pool('C', 'B', 1000, 1000)])
    request = dict(kind='EXACT_OUT' if exact else 'EXACT_IN', chainKey='evm:31337',
                   sellToken='A', buyToken='B', buyAmount='100', sellAmount='100', maxSellAmount='200')
    amounts = ['60', '112', '100'] if exact else ['100', '181', '152']
    path = dict(amount_in=amounts[0], amount_out=amounts[-1], amounts=amounts, tokens=['A', 'C', 'B'],
                edges=[dict(pool_id='CA', to='C', zero_for_one=False, protocol='uniswap-v2-complete'),
                       dict(pool_id='CB', to='B', zero_for_one=True, protocol='uniswap-v2-complete')])
    route = path if exact else dict(path=path, amount_in='100', amount_out='152')
    selected = dict(costs=dict(payerNetNativeDebit='7'), bindingHash='binding')
    rank = dict(selectedExecution=selected, candidateExecutions=dict(a=selected),
                simulationAttempts=1, simulationAttemptDeadlineHits=0, simulationDeadlineHit=False,
                simulationBudgetExhausted=False, optimizer=dict(evaluated_candidates=2, priced_candidates=1,
                    interrupted_candidates=0, execution_rejected_candidates=0, unavailable_candidates=0,
                    zero_fee_dominated_candidates=1))
    q = dict(**request, consumedIn=amounts[0], grossBuyAmount=amounts[-1], requiredSellAmount='60',
             inputBudget='200', unusedInputBudget='140', routes=[route], refund='0', planHash='a', costs={},
             quality=dict(costRanking=rank, budgetReasons=[], budgetExhausted=False))
    return case, request, q


class FeeBoundaryTests(unittest.TestCase):
    def test_rates_use_integer_legs_and_observed_debit(self):
        # The direct quote returns 90 for 100 sold and needs 112 for 100 bought.
        for exact, gap in ((False, 152-90), (True, 112-60)):
            for delta in (-1, 0, 1):
                self.assertEqual(boundary_rate(*fixture(exact), delta), (gap + delta, 7))

    def test_wrong_pool_or_intermediate_amount_cannot_calibrate(self):
        case, request, q = fixture(True)
        q['routes'][0]['amounts'][1] = '111'
        with self.assertRaisesRegex(RuntimeError, 'legs'):
            boundary_rate(case, request, q, 0)
        case, request, q = fixture(False)
        q['routes'][0]['path']['edges'][0]['pool_id'] = 'BA'
        with self.assertRaisesRegex(RuntimeError, 'V2 replay'):
            boundary_rate(case, request, q, 0)

    def test_tie_and_one_atom_loss_must_not_prune(self):
        for exact in (False, True):
            case, request, q = fixture(exact)
            book = dict(prices=[dict(observation=dict(token=t)) for t in 'AB'])
            for delta in (0, 1):
                with self.assertRaisesRegex(RuntimeError, 'strict zero-fee'):
                    check_boundary(case, request, book, q, delta)
            q['quality']['budgetExhausted'] = True
            with self.assertRaisesRegex(RuntimeError, 'interrupted'):
                check_boundary(case, request, book, q, -1)
