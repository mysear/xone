from copy import deepcopy
import io
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from test_quote_window_coverage import quotes
import shared_evm_replay as replay


class SharedEVMReplayTest(unittest.TestCase):
    unavailable = dict(status=503, body=dict(error='CHAIN_NOT_READY'))

    def setUp(self):
        pool = dict(chain_key='evm:1', pool_id='pool', protocol='uniswap-v3', token0='A', token1='B')
        self.replies = []
        self.status = dict(quote_view_id='view', graph_version=2)
        rows = []
        for quote in quotes(protocol=pool['protocol']):
            quote.update(quoteViewId='view', graphVersion=2, executionBindingHash='binding',
                         planHash='plan', quoteId='id', verification={'level': 'INDICATIVE'})
            self.replies.append(dict(status=200, body=quote))
            path = quote['routes'][0]
            sold, bought = path.get('path', path)['tokens']
            request = dict(chainKey='evm:1', kind=quote['kind'], sellToken=sold, buyToken=bought)
            request.update({'sellAmount': '11'} if quote['kind'] == 'EXACT_IN' else {'buyAmount': '9'})
            proof = dict(archive_id='archive', report_sha256='digest', engine='ARCHIVED_V3_POOL_EVM',
                         amount_in='11', amount_out='9',
                         proof=dict(runtime_sha256='a' * 64, archive_sha256='b' * 64))
            rows.append((request, proof))
        self.baseline = dict(reference=deepcopy(quote['snapshotRef']), pools=[pool])
        sample = ('archive', 'digest', pool, self.baseline['reference'], rows[0][0], '11')
        self.case = dict(baseline=self.baseline, rows=rows, sample=sample)

    def check(self, baseline=None):
        with patch.object(replay, 'read_http', side_effect=self.replies):
            return replay.grid_check(self.case, baseline or self.baseline, self.status, 'url', 'token')

    def test_all_cells_required(self):
        self.assertEqual(len(self.check()), 4)
        self.case['rows'].pop()
        with self.assertRaisesRegex(ValueError, 'QUOTE_DIRECTIONS'):
            self.check()

    def test_full_baseline_binding(self):
        for field in ('pools', 'reference'):
            altered = deepcopy(self.baseline)
            if field == 'pools':
                altered[field][0]['liquidity'] = '1'
            else:
                altered[field]['block']['hash'] = 'other'
            with self.assertRaisesRegex(ValueError, 'ARCHIVED_BASELINE_MISMATCH'):
                self.check(altered)

    def test_wrong_vm_amount_or_archive(self):
        proof = self.case['rows'][2][1]
        for key in ('amount_in', 'amount_out', 'report_sha256'):
            with patch.dict(proof, {key: '999'}), self.assertRaises(ValueError):
                self.check()

    def test_stale_quote_rejected(self):
        self.replies[-1]['body']['snapshotRef']['online_generation'] += 1
        with self.assertRaisesRegex(ValueError, 'snapshot or pool mismatch'):
            self.check()

    def test_initial_outage_waits_then_checks_all_four_quotes(self):
        responses = [dict(status=200)] * 2 + [self.unavailable] * 6
        with patch.object(replay, 'read_http', side_effect=responses) as read, patch.object(replay.time, 'sleep'):
            result = replay.check_rejection(self.case, 'parser', 'router', 'token', wait_for_outage=True)
        self.assertEqual(len(result['rejected']), 4)
        self.assertEqual([c.args[0] for c in read.call_args_list[-4:]],
                         ['router/v1/quote'] * 2 + ['router/v1/quote-exact-out'] * 2)
        self.assertEqual([c.args[2] for c in read.call_args_list[-4:]], [r for r, _ in self.case['rows']])

    def test_transient_ready_after_outage_fails_without_retry(self):
        for index in (0, 1):
            responses = [self.unavailable] * 8
            responses[index] = dict(status=200)
            with self.subTest(index=index), patch.object(replay, 'read_http', side_effect=responses) as read:
                with self.assertRaisesRegex(ValueError, 'EXPECTED_REJECTION'):
                    replay.check_rejection(self.case, 'parser', 'router', 'token')
                self.assertEqual(read.call_count, 2)

    def test_one_stale_quote_fails_either_direction_and_kind(self):
        for index, quote in enumerate(self.replies):
            responses = [self.unavailable] * 6
            responses[2 + index] = quote
            with self.subTest(index=index), patch.object(replay, 'read_http', side_effect=responses):
                with self.assertRaisesRegex(ValueError, 'STALE_QUOTE_ACCEPTED:evm:1:' + quote['body']['kind']):
                    replay.check_rejection(self.case, 'parser', 'router', 'token')

    def test_reanchor_error_must_belong_to_fault_chain(self):
        error = 'FORK_INDEPENDENT_PROVIDER_REQUIRED'
        log = io.StringIO(json.dumps(dict(fields=dict(chain_key='evm:1', error_code=error))) + '\n')
        self.assertEqual(replay.wait_rejection(log, 'evm:1'), error)
        log.seek(0)
        with patch.object(replay.time, 'monotonic', side_effect=[0, 1, 61]), self.assertRaises(RuntimeError):
            replay.wait_rejection(log, 'evm:56')


if __name__ == '__main__':
    unittest.main()
