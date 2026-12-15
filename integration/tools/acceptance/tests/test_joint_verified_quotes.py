from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import joint_verified_quotes as joint


class JointVerifiedQuotesTest(unittest.TestCase):
    def test_one_instant_or_one_engine_is_not_concurrency(self):
        timing = dict(evm=dict(start_ns=1, end_ns=10), solana=dict(start_ns=9, end_ns=15))
        self.assertEqual(joint.check_window(timing), 1)
        timing['solana']['start_ns'] = 10
        with self.assertRaisesRegex(ValueError, 'NO_HTTP_OVERLAP'):
            joint.check_window(timing)
        del timing['solana']
        with self.assertRaisesRegex(ValueError, 'ENGINES'):
            joint.check_window(timing)

    def test_verified_needs_attestation_and_conservation(self):
        req = dict(chainKey='evm:1', kind='EXACT_OUT', buyAmount='15', maxSellAmount='7')
        quote = dict(req, snapshotRef=dict(block=dict(chain_key='evm:1')), planHash='plan',
                     verification=dict(level='VERIFIED', success=True, planHash='plan', evidenceId='id'),
                     consumedIn='7', grossBuyAmount='15')
        joint.check_response(req, quote, 'VERIFIED')
        for change in [dict(verification=dict(level='INDICATIVE')), dict(grossBuyAmount='14'),
                       dict(consumedIn='8'), dict(planHash='other'), dict(chainKey='solana:mainnet-beta')]:
            with self.assertRaises(ValueError):
                joint.check_response(req, quote | change, 'VERIFIED')
        req.update(kind='EXACT_IN', sellAmount='9')
        with self.assertRaisesRegex(ValueError, 'JOINT_INPUT'):
            joint.check_response(req, quote | dict(kind='EXACT_IN'), 'VERIFIED')

    def test_sbf_requires_fresh_verified_execution_with_same_economics(self):
        from ordered_split_http import digest

        ref = dict(block=dict(hash='bank'))

        def solana(i):
            plan = str(i)
            selected = dict(snapshotRef=ref, planHash=plan, actualInput='7', actualOutput='15')
            ranking = dict(selectedExecution=selected, quoteCachePolicy='RESIMULATE_MESSAGE_AT_CURRENT_BANK',
                           simulationAttempts=1, selectedPlanHash=plan)
            return dict(snapshotRef=ref, planHash=plan, quality=dict(costRanking=ranking),
                        verification=dict(executionContextBlockHash='bank', evidenceId=digest(selected)),
                        consumedIn='7', grossBuyAmount='15', requestHash='same', quoteViewId='view',
                        feeAdjustedAmount='14', routes=[], routeSettlements=[], quoteId=plan,
                        validity=dict(expiresAtMs=i))

        cold, repeat = solana(1), solana(2)
        joint.check_sbf_pair(cold, repeat, ref)
        for change in [cold, dict(snapshotRef={}), dict(verification=cold['verification']),
                       dict(feeAdjustedAmount='13'), dict(consumedIn='6'), dict(quoteId=cold['quoteId'])]:
            with self.assertRaises(ValueError):
                joint.check_sbf_pair(cold, repeat | change, ref)
        cold['quality']['costRanking']['quoteCachePolicy'] = 'REUSE'
        with self.assertRaisesRegex(ValueError, 'SBF_POLICY'):
            joint.check_sbf_pair(cold, repeat, ref)

    def test_per_mode_metrics_reject_missing_duplicate_and_wrong_engine(self):
        requests = {e: dict(chainKey=f'{e}:local', kind='EXACT_IN') for e in joint.ENGINES}
        lines = []
        for engine in requests:
            for mode, n in [('FAST', 1), ('VERIFIED', 2)]:
                key = f'chain="{engine}:local",verification="{mode}"'
                success = 0 if mode == 'FAST' else (2 if engine == 'solana' else 1)
                lines.extend([
                    f'xone_quote_chain_mode_requests_total{{{key}}} {n}',
                    f'xone_quote_chain_mode_results_total{{{key},result="success"}} {n}',
                    f'xone_quote_chain_mode_duration_seconds_count{{{key}}} {n}',
                    f'xone_quote_chain_quality_responses_total{{{key},kind="EXACT_IN"}} {n}',
                ])
                for measured in joint.ENGINES:
                    for result in ('success', 'rejected', 'unavailable', 'timeout', 'cancelled'):
                        value = success if measured == engine and result == 'success' else 0
                        labels = f'{key},engine="{measured}",result="{result}"'
                        lines.append(f'xone_quote_chain_final_verifications_total{{{labels}}} {value}')
        joint.check_metrics('\n'.join(lines), requests)
        for bad in [lines[1:], lines + [lines[1]], lines[:-1]]:
            with self.assertRaises(ValueError):
                joint.check_metrics('\n'.join(bad), requests)
        for i, line in enumerate(lines):
            if 'final_verifications_total' in line:
                label, value = line.rsplit(' ', 1)
                for changed in (int(value) + 1, int(value) - 1):
                    with self.assertRaisesRegex(ValueError, 'JOINT_FINAL_ENGINE'):
                        joint.check_metrics('\n'.join(lines[:i] + [f'{label} {changed}'] + lines[i+1:]), requests)
