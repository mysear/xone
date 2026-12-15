"""A preflight failure or a different outage cannot qualify the BSC negative replay."""
from io import StringIO
import json
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import grid_bsc_rejection as bsc


class BscRejectionTests(unittest.TestCase):
    def test_proof_requires_input_and_original_output(self):
        fixture = SimpleNamespace(trace=[], proof={'address': 'factory'}, expected=['factory', ['a', 'b'], {}])
        with self.assertRaises(ValueError):
            bsc.proof_observations(fixture)
        row = dict(method='eth_getProof', params=fixture.expected, error=None,
                   result_sha256=bsc.sha256(json.dumps(fixture.proof, sort_keys=True).encode()))
        fixture.trace = [row]
        self.assertEqual(bsc.proof_observations(fixture)['count'], 1)
        for altered in [dict(row, params=['factory', ['b', 'a'], {}]), dict(row, result_sha256='other'),
                        dict(row, error={'code': -32005})]:
            fixture.trace = [row, altered]
            with self.assertRaises(ValueError):
                bsc.proof_observations(fixture)

    def test_proof_source_only_serves_requested_keys_and_anchor(self):
        source = bsc.WrongSlotsRPC.__new__(bsc.WrongSlotsRPC)
        source.expected = ['factory', ['a', 'b'], {'blockHash': 'block', 'requireCanonical': True}]
        source.proof = {'storageProof': [{'key': 'other'}]}
        self.assertEqual(source.dispatch('eth_getProof', source.expected), source.proof)
        for params in [['factory', ['a', 'b'], 'latest'], ['factory', ['a'], source.expected[2]]]:
            with self.assertRaises(ValueError):
                source.dispatch('eth_getProof', params)

    def test_requires_proof_error_from_live_process(self):
        event = dict(event='chain_sync_failed', fields=dict(chain_key=bsc.CHAIN, error_code=bsc.ERROR))
        log = json.dumps(event) + '\n'
        process = SimpleNamespace(poll=lambda: None)
        self.assertEqual(bsc.rejection(StringIO(log), [process])['error_code'], bsc.ERROR)
        with self.assertRaisesRegex(ValueError, 'WRONG_FAILURE'):
            bsc.rejection(StringIO(log.replace(bsc.ERROR, 'RPC_ERROR')), [process])
        with self.assertRaisesRegex(ValueError, 'PROCESS_EXIT'):
            bsc.rejection(StringIO(log), [SimpleNamespace(poll=lambda: 1)])

    def test_no_unrelated_http_failure_or_ready_state(self):
        refused = dict(status=503, body=dict(error='CHAIN_NOT_READY'))
        for response in [dict(status=200), dict(status=503, body=dict(error='other')), dict(status=None)]:
            for replies in [[refused, response], [response, refused]]:
                with patch.object(bsc, 'read_http', side_effect=replies), self.assertRaises(ValueError):
                    bsc.unavailable('parser', 'router', 'token')

    def test_healthy_chain_startup_only_and_matching_reference(self):
        absent = dict(status=503)
        baseline = dict(status=200, body=dict(reference='current'))
        state = dict(status=200, body=dict(ready=True, chain_key=bsc.CONTROL, scope_pool_count=1,
                                           snapshot_ref='current', quote_view_id='view'))
        with patch.object(bsc, 'read_http', side_effect=[absent, absent, baseline, state]), \
                patch.object(bsc.time, 'sleep'), patch.object(bsc, 'grid_check', return_value=['ok']) as check:
            self.assertEqual(bsc.control_quotes({}, 'go', 'router', 'token', startup=True)['rows'], ['ok'])
            check.assert_called_once_with({}, baseline['body'], state['body'], 'router', 'token')
        with patch.object(bsc, 'read_http', side_effect=[absent, absent]), self.assertRaises(ValueError):
            bsc.control_quotes({}, 'go', 'router', 'token', startup=False)
        state['body']['snapshot_ref'] = 'stale'
        with patch.object(bsc, 'read_http', side_effect=[baseline, state]), self.assertRaises(ValueError):
            bsc.control_quotes({}, 'go', 'router', 'token', startup=False)

    def test_bidirectional_quote_requests(self):
        forward = dict(kind='EXACT_IN', sellToken='a', buyToken='b', sellAmount='10')
        case = bsc.quote_case(dict(quote_request=forward, original_VM_recipient_delta='12',
                                   parser_baseline=dict(body={})))
        self.assertEqual({(q['kind'], q['sellToken'], q['buyToken']) for q, _ in case['rows']},
                         {(kind, a, b) for kind in ('EXACT_IN', 'EXACT_OUT') for a, b in [('a', 'b'), ('b', 'a')]})
        for q, _ in case['rows']:
            self.assertEqual('sellAmount' in q, q['kind'] == 'EXACT_IN')
            self.assertEqual('buyAmount' in q, q['kind'] == 'EXACT_OUT')
