import copy
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from replay_beacon_window import ArchiveRPC, BATCH_METHOD, STAGED_V1, STAGED_V2, check_rows, provider_id, read_window


class HistoricalWindow(unittest.TestCase):
    def test_staged_decoder_versions_select_distinct_content_at_the_same_block(self):
        endpoint = 'https://source.example'
        block = dict(chain_key='evm:56', number_or_slot=7, hash='block')
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            responses = {}
            for version, digest in ((STAGED_V1, 'old'), (STAGED_V2, 'new'), (provider_id(endpoint), 'source')):
                path = directory / f'{digest}.raw'
                path.touch()
                owner = dict(Chain='evm:56', Height=7, Hash='block', ProviderID=version)
                responses[path] = owner, json.dumps(dict(block=block)).encode(), dict(data_sha256=digest)
            with patch('replay_beacon_window.sealed_payload', side_effect=lambda path, *_: responses[path]), \
                    patch('replay_beacon_window.rpc_observation', return_value=(
                        'eth_chainId', [], b'{"jsonrpc":"2.0","id":1,"result":"0x38"}', 200)):
                _, legacy = read_window(directory, [endpoint], 'evm:56')
                _, current = read_window(directory, [endpoint], 'evm:56', staged_provider=STAGED_V2)
                self.assertEqual((legacy, current), ({(7, 'block'): 'old'}, {(7, 'block'): 'new'}))

    def test_provider_batch_matches_complete_requests_and_preserves_wire_order(self):
        source = ArchiveRPC('source')
        calls = [dict(id=i, jsonrpc='2.0', method='eth_call', params=[{'data': hex(i)}, '0x50'])
                 for i in range(1, 17)]
        replies = [dict(id=i, jsonrpc='2.0', result=hex(i)) for i in range(16, 0, -1)]
        raw = json.dumps(replies).encode()
        path = Path('record.raw')
        for invalid in [replies[:-1], replies[:-1] + replies[:1], [dict(replies[0], error={})] + replies[1:]]:
            source.add(path, BATCH_METHOD, calls, json.dumps(invalid).encode())
        self.assertEqual((source.index, source.errors), ({}, 3))
        source.add(path, BATCH_METHOD, calls, raw)
        source.add(path, BATCH_METHOD, calls, json.dumps(list(reversed(replies))).encode())
        with patch('replay_beacon_window.sealed_payload', return_value=({'ProviderID':'source'}, b'', {})), \
                patch('replay_beacon_window.rpc_observation', return_value=(BATCH_METHOD, calls, raw, 200)) as observation:
            self.assertEqual(source.dispatch(calls), raw)
            self.assertEqual((source.served, source.served_batches), (1, 1))
            observation.return_value = (BATCH_METHOD, calls, raw + b' ', 200)
            with self.assertRaisesRegex(ValueError, 'REPLAY_RESPONSE_CHANGED'):
                source.dispatch(calls)
            self.assertEqual((source.served, source.served_batches), (1, 1))
        changed = copy.deepcopy(calls)
        changed[0]['params'][1] = '0x51'
        with self.assertRaisesRegex(ValueError, 'UNRECORDED_RPC_REQUEST'):
            source.dispatch(changed)
        for invalid in [[], calls + [calls[-1]], [calls[-1]], [dict(calls[0], method='eth_chainId')],
                        dict(calls[0], method=BATCH_METHOD, params=calls)]:
            with self.assertRaisesRegex(ValueError, 'REPLAY_INVALID_CALL_BATCH'):
                source.dispatch(invalid)

    def test_conflicting_successes_rejected_and_transient_errors_counted(self):
        rpc = ArchiveRPC('source')
        params = ['0x1', False]
        add = lambda body: rpc.add(Path('record.raw'), 'eth_getBlockByNumber', params, json.dumps(body).encode())
        reply = dict(jsonrpc='2.0', id=1, result=dict(hash='a', number='0x1'))
        add(reply)
        add(dict(reply, result=dict(number='0x1', hash='a')))
        add(dict(jsonrpc='2.0', id=1, error=dict(code=15)))
        self.assertEqual((len(rpc.index), rpc.errors), (1, 1))
        with self.assertRaisesRegex(ValueError, 'AMBIGUOUS_CAPTURE_RESULT'):
            add(dict(reply, result=dict(hash='b', number='0x1')))
        with self.assertRaisesRegex(ValueError, 'UNRECORDED_RPC_REQUEST'):
            rpc.response('eth_getProof', [])

    def test_sealed_rate_limited_batch_can_trigger_the_original_fallback(self):
        source = ArchiveRPC('source')
        calls = [dict(id=1, jsonrpc='2.0', method='eth_call', params=[{'data': '0x01'}, '0x50'])]
        limited = [dict(id=1, jsonrpc='2.0', error=dict(code=-32005, message='Rate limit exceeded'))]
        raw = json.dumps(limited).encode()
        with patch('replay_beacon_window.sealed_payload', return_value=({'ProviderID': 'source'}, b'', {})), \
                patch('replay_beacon_window.rpc_observation', return_value=(BATCH_METHOD, calls, raw, 200)) as observation:
            bad = [dict(limited[0], error=dict(code=-32602))]
            source.add(Path('invalid.raw'), BATCH_METHOD, calls, json.dumps(bad).encode())
            with self.assertRaisesRegex(ValueError, 'UNRECORDED_RPC_REQUEST'):
                source.dispatch(calls)
            source.add(Path('limited.raw'), BATCH_METHOD, calls, raw)
            self.assertEqual(source.dispatch(calls), raw)
            observation.return_value = (BATCH_METHOD, calls, raw + b' ', 200)
            with self.assertRaisesRegex(ValueError, 'REPLAY_RESPONSE_CHANGED'):
                source.dispatch(calls)
            success = json.dumps([dict(id=1, jsonrpc='2.0', result='0x01')]).encode()
            source.add(Path('success.raw'), BATCH_METHOD, calls, success)
            observation.return_value = (BATCH_METHOD, calls, success, 200)
            self.assertEqual(source.dispatch(calls), success)

    def test_sealed_empty_reply_preserves_failover_and_prefers_success(self):
        source = ArchiveRPC('source')
        params = ['0x1', False]
        method = 'eth_getBlockByNumber'
        empty = Path('empty.raw')
        source.add(empty, method, params, b'')
        self.assertEqual((source.index, source.errors), ({}, 1))
        with patch('replay_beacon_window.sealed_payload', return_value=({'ProviderID': 'source'}, b'', {})) as seal, \
                patch('replay_beacon_window.rpc_observation', return_value=(method, params, b'', 200)) as observation:
            self.assertEqual(source.response(method, params), b'')
            seal.assert_called_once_with(empty, unittest.mock.ANY, 'evm:1')
            success = b'{"jsonrpc":"2.0","id":1,"result":{"hash":"a","number":"0x1"}}'
            source.add(Path('success.raw'), method, params, success)
            observation.return_value = (method, params, success, 200)
            self.assertEqual(source.response(method, params), success)
        with self.assertRaisesRegex(ValueError, 'UNRECORDED_RPC_REQUEST'):
            source.response(method, ['0x2', False])

    def test_replay_preserves_sealed_unsupported_bulk_receipts(self):
        source = ArchiveRPC('source', 'evm:43114')
        method = 'eth_getBlockReceipts'
        params = ['0x' + 'ab' * 32]
        raw = b'{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"the method does not exist"}}'
        for invalid in [raw.replace(b'-32601', b'-32000'), raw[:-1] + b',"result":[]}']:
            source.add(Path('invalid.raw'), method, params, invalid)
            with self.assertRaisesRegex(ValueError, 'UNRECORDED_RPC_REQUEST'):
                source.response(method, params)
        source.add(Path('missing.raw'), method, params, b'')
        source.add(Path('unsupported.raw'), method, params, raw)
        with patch('replay_beacon_window.sealed_payload', return_value=({'ProviderID': 'source'}, b'', {})), \
                patch('replay_beacon_window.rpc_observation', return_value=(method, params, raw, 200)) as observation:
            self.assertEqual(source.response(method, params), raw)
            success = b'{"jsonrpc":"2.0","id":1,"result":[]}'
            source.add(Path('success.raw'), method, params, success)
            observation.return_value = (method, params, success, 200)
            self.assertEqual(source.response(method, params), success)

    def test_replay_preserves_whole_batch_rate_limit(self):
        source = ArchiveRPC('source')
        calls = [dict(id=i, jsonrpc='2.0', method='eth_call', params=[{'data': '0x01'}, '0x50']) for i in (1, 2)]
        raw = b'{"id":1,"jsonrpc":"2.0","error":{"code":-32005,"message":"rate limit exceeded"}}'
        bad = raw[:-1] + b',"result":"0x01"}'
        source.add(Path('invalid.raw'), BATCH_METHOD, calls, bad)
        with self.assertRaisesRegex(ValueError, 'UNRECORDED_RPC_REQUEST'):
            source.dispatch(calls)
        source.add(Path('limited.raw'), BATCH_METHOD, calls, raw)
        with patch('replay_beacon_window.sealed_payload', return_value=({'ProviderID': 'source'}, b'', {})), \
                patch('replay_beacon_window.rpc_observation', return_value=(BATCH_METHOD, calls, raw, 200)):
            self.assertEqual(source.dispatch(calls), raw)
        self.assertEqual((source.errors, source.served_batches), (2, 1))

    def test_checks_stage_digest_and_original_journal_lineage(self):
        start = dict(block=dict(number_or_slot=7, hash='a'), online_generation=1, journal_seq=1)
        end = dict(start, journal_seq=2, block=dict(number_or_slot=8, hash='b', parent_hash='a'))
        report = dict(first=start, commits=[dict(reference=end, kind='BLOCK_COMMIT')])
        rows = [dict(block=r['block'], staged_sha256='digest') for r in [start, end]]
        check_rows(rows, report, {(8, 'b'): 'digest'})
        with self.assertRaisesRegex(ValueError, 'STATE_OR_FACTS_CHANGED'):
            check_rows(rows, report, {(8, 'b'): 'other'})
        changed = copy.deepcopy(report)
        changed['commits'][0]['reference']['online_generation'] = 2
        with self.assertRaisesRegex(ValueError, 'REPLAY_JOURNAL'):
            check_rows(rows, changed, {(8, 'b'): 'digest'})
