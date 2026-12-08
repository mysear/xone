import json
from contextlib import ExitStack, redirect_stderr
from dataclasses import replace
from io import StringIO
from pathlib import Path
from subprocess import CompletedProcess
import sys
from tempfile import TemporaryDirectory
from threading import Event
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from r02_public_factory_process import (
    CASES, archived_factory_sources, check_probe_audit, factory_source_hosts, prefetch_receipts,
    probe_archive_digests, proxy, rpc_request_key, slipstream_reference, refresh_provider_at_head, verify_probe_archive,
)
from public_evm_window import fact_decoder_base
from parser_pool_witness import endpoint_ids


class CapturedRPCProxyTests(unittest.TestCase):
    def test_replacement_sources_keep_legacy_archive_identity_and_witness_disjointness(self):
        case = CASES['arbitrum-sushi-v2-follow']
        current = factory_source_hosts(case.sources)
        self.assertEqual(archived_factory_sources(case, current), case.sources)
        self.assertEqual(archived_factory_sources(case, None), case.prior_sources)
        with self.assertRaisesRegex(ValueError, 'FACTORY_RPC_ARCHIVE_SOURCE_BINDING'):
            archived_factory_sources(case, list(reversed(current)))
        with self.assertRaisesRegex(ValueError, 'PARSER_POOL_WITNESS_ENDPOINTS'):
            endpoint_ids(case, [case.sources[1], 'https://witness.example'], {'rpc_source_hosts_sha256': current})
        with self.assertRaisesRegex(ValueError, 'PARSER_POOL_WITNESS_OPERATORS'):
            endpoint_ids(case, [case.prior_sources[1], 'https://witness.example'], {'rpc_source_hosts_sha256': current})
        with self.assertRaisesRegex(ValueError, 'PARSER_POOL_WITNESS_OPERATORS'):
            endpoint_ids(case, [case.sources[1], 'https://witness.example'], {})
        self.assertEqual(len(endpoint_ids(case, ['https://one.example', 'https://two.example'], {})), 2)

    def test_full_cl_journal_keeps_the_base_protocol_decoder(self):
        for profile in ('avalanche-lfj-v21-settled-swaps/2', 'base-slipstream-swaps/1'):
            with self.subTest(profile=profile):
                self.assertEqual(fact_decoder_base(f'{profile}+pair-liquidity/1+cl-journal/1'), profile)

    def test_offline_replays_recorded_capability_error_without_fabricating_unrecorded_replies(self):
        error = {'code': -32001, 'message': 'historical state unavailable'}
        payload = {'jsonrpc': '2.0', 'id': 1, 'error': error}
        upstream = CompletedProcess([], 0, stdout=json.dumps(payload).encode() + b'200')
        recorded = {rpc_request_key('eth_chainId', []): '0x1'}
        lookup = {'jsonrpc': '2.0', 'id': 1, 'method': 'eth_getBalance', 'params': ['0x1234', '0x12']}

        def send(url, value):
            with urlopen(Request(url, data=json.dumps(value).encode()), timeout=3) as reply:
                return json.load(reply)

        with (ExitStack() as stack, redirect_stderr(StringIO()),
              patch('r02_public_factory_process.subprocess.run', return_value=upstream)):
            capture_url = proxy(stack, 'https://example.invalid', lambda: 0x12, recorded, retain_all=True)
            self.assertEqual(send(capture_url, lookup), payload)
        with (ExitStack() as stack, redirect_stderr(StringIO()),
              patch('r02_public_factory_process.subprocess.run') as call_upstream):
            missing = Event()
            replay_url = proxy(stack, 'https://example.invalid', lambda: 0x12, recorded, offline=True,
                               offline_miss=missing)
            self.assertEqual(send(replay_url, [dict(lookup, id=4), {'jsonrpc': '2.0', 'id': 5, 'method': 'eth_chainId'}]),
                             [dict(payload, id=4), {'jsonrpc': '2.0', 'id': 5, 'result': '0x1'}])
            self.assertFalse(missing.is_set())
            with self.assertRaises(HTTPError) as failure:
                send(replay_url, dict(lookup, params=['0x1234', '0x13']))
            self.assertEqual(failure.exception.code, 502)
            self.assertTrue(missing.is_set())
            call_upstream.assert_not_called()

    def test_probe_archive_rejects_wrong_bytes_phase_and_missing_restart(self):
        with TemporaryDirectory() as directory:
            transcript = Path(directory) / 'probes.json'
            raw = b'{"version":1,"phase":"startup","draws":[{"nonce":1}]}'
            transcript.write_bytes(raw)
            contents, digest, count = verify_probe_archive(transcript, 'startup')
            self.assertEqual((contents, count), (raw, 1))
            manifest = {'restart_owner': False, 'probe_controls_sha256': {'startup': digest}}
            self.assertEqual(probe_archive_digests(manifest), {'startup': digest})
            with self.assertRaisesRegex(ValueError, 'FACTORY_PROBE_ARCHIVE_PHASE'):
                verify_probe_archive(transcript, 'restart', digest)
            with self.assertRaisesRegex(ValueError, 'FACTORY_PROBE_ARCHIVE_MANIFEST'):
                probe_archive_digests(dict(manifest, restart_owner=True))
            transcript.write_bytes(raw + b'\n')
            with self.assertRaisesRegex(ValueError, 'FACTORY_PROBE_ARCHIVE_DIGEST'):
                verify_probe_archive(transcript, 'startup', digest)
            transcript.write_bytes(raw.replace(b'"draws":', b'"draws":[],"draws":', 1))
            with self.assertRaisesRegex(ValueError, 'DUPLICATE_JSON_KEY'):
                verify_probe_archive(transcript, 'startup')

    def test_probe_replay_requires_successful_child_and_coherent_draw_counts(self):
        with TemporaryDirectory() as directory:
            audit_file = Path(directory) / 'audit.json'
            audit = dict(version=1, phase='restart', status='ok', recorded=3, consumed=2, remaining=1)
            audit_file.write_text(json.dumps(audit))
            success = SimpleNamespace(returncode=0)
            self.assertEqual(check_probe_audit(audit_file, 'restart', success, 3, True),
                             dict(recorded=3, consumed=2, remaining=1))
            with self.assertRaisesRegex(ValueError, 'FACTORY_PROBE_OWNER_EXIT'):
                check_probe_audit(audit_file, 'restart', SimpleNamespace(returncode=1), 3, True)
            audit_file.write_text(json.dumps(dict(audit, consumed=0, remaining=3)))
            with self.assertRaisesRegex(ValueError, 'FACTORY_PROBE_OWNER_AUDIT'):
                check_probe_audit(audit_file, 'restart', success, 3, True)

    def test_explicit_refresh_waits_for_the_recorded_head(self):
        head_hash = '0x' + 'a' * 64
        anchor = dict(Chain='evm:10', Height=22, Hash=head_hash)
        capabilities = dict.fromkeys(('Identity', 'Head', 'CurrentHashPinned', 'CurrentCodePinned',
                                      'CurrentCallPinned'), {'Status': 'supported'})
        owner = SimpleNamespace(poll=lambda: None)
        block_key = rpc_request_key('eth_getBlockByNumber', ['0x16', False])
        recorded = {'primary': {block_key: {'hash': head_hash}}}

        def response(head):
            return {'status': 200, 'body': dict(Chain='evm:10', Providers=[dict(capabilities, HTTPHead=head)])}

        with (patch('r02_public_factory_process.read_http', side_effect=[{'status': 429}, response(anchor)]) as read,
              patch('r02_public_factory_process.time.sleep')):
            refresh_provider_at_head(owner, 'http://127.0.0.1', 'token', 'evm:10', 22, recorded)
            self.assertEqual(read.call_count, 2)
        with patch('r02_public_factory_process.read_http', return_value=response(dict(anchor, Height=21))):
            with self.assertRaisesRegex(ValueError, 'FACTORY_PROBE_REFRESH_HEAD'):
                refresh_provider_at_head(owner, 'http://127.0.0.1', 'token', 'evm:10', 22, recorded)

    def test_proxy_reports_jsonrpc_codes_once_and_leaves_response_intact(self):
        upstream_reply = [{'jsonrpc': '2.0', 'id': 2, 'error': {'code': -32603, 'message': 'provider detail'}},
                          {'jsonrpc': '2.0', 'id': 1, 'result': '0x1'}]
        request_body = [{'jsonrpc': '2.0', 'id': 1, 'method': 'eth_chainId', 'params': []},
                        {'jsonrpc': '2.0', 'id': 2, 'method': 'eth_getProof', 'params': []}]
        response = CompletedProcess([], 0, stdout=json.dumps(upstream_reply).encode() + b'200')
        log = StringIO()
        with (ExitStack() as stack, redirect_stderr(log),
              patch('r02_public_factory_process.subprocess.run', return_value=response)):
            url = proxy(stack, 'https://example.invalid/private-path', lambda: 0x12)
            for _ in range(2):
                request = Request(url, data=json.dumps(request_body).encode())
                with urlopen(request, timeout=3) as reply:
                    self.assertEqual(json.load(reply), upstream_reply)
        self.assertEqual(log.getvalue().splitlines(), [
            "RPC proxy example.invalid: methods=('eth_chainId', 'eth_getProof') HTTP=200 curl=0 RPC_ERRORS=(-32603,)"
        ])

    def test_slipstream_reference_retries_rate_limit_without_changing_the_pinned_read(self):
        case = CASES['slipstream-swaps-follow']
        error = ValueError('eth_getBlockByNumber curl: (56) The requested URL returned error: 429')
        with (patch('r02_public_factory_process.rpc', side_effect=error) as read,
              patch('r02_public_factory_process.time.sleep') as sleep):
            with self.assertRaisesRegex(ValueError, '429'):
                slipstream_reference(case, case.sources[0])
            self.assertEqual([call.args for call in read.call_args_list],
                             [(case.sources[0], 'eth_getBlockByNumber', [hex(case.quote_height), False])] * 4)
            self.assertEqual([call.args[0] for call in sleep.call_args_list], [0.5, 1, 2])

    def test_bulk_receipt_response_is_retained_only_for_its_source(self):
        case = replace(CASES['bsc-v3-recovery'], probe_height=12, quote_height=12)
        block_hash = '0x' + 'a' * 64
        tx_hash = '0x' + 'b' * 64
        header = {'number': '0xc', 'hash': block_hash}
        receipt = {'blockHash': block_hash, 'transactionHash': tx_hash}

        def batch(_endpoint, calls):
            method, _params = calls[0]
            if method == 'eth_chainId':
                return ['0x38', {'hash': case.genesis}]
            if method == 'eth_getBlockByNumber':
                return [dict(header, transactions=[tx_hash]), dict(header, transactions=[{'hash': tx_hash}])]
            self.assertEqual(calls, [('eth_getTransactionReceipt', [tx_hash])])
            return [receipt]

        with (patch('r02_public_factory_process.capture_rpc_batch', side_effect=batch),
              patch('r02_public_factory_process.capture_rpc_reply',
                    return_value={'jsonrpc': '2.0', 'id': 0, 'result': [receipt]}) as bulk):
            captured = prefetch_receipts(case)

        first, second = case.sources
        bulk.assert_called_once_with(first, {'jsonrpc': '2.0', 'id': 0, 'method': 'eth_getBlockReceipts',
                                            'params': [block_hash]}, 'eth_getBlockReceipts')
        bulk_key = rpc_request_key('eth_getBlockReceipts', [block_hash])
        tx_key = rpc_request_key('eth_getTransactionReceipt', [tx_hash])
        self.assertEqual(captured[first][bulk_key], [receipt])
        self.assertNotIn(bulk_key, captured[second])
        self.assertEqual(captured[first][tx_key], captured[second][tx_key])

    def test_captured_batch_keeps_request_ids_and_response_shape(self):
        header = {'number': '0x12', 'hash': '0xexample'}
        recorded = {
            rpc_request_key('eth_chainId', []): '0x1',
            rpc_request_key('eth_getBlockByNumber', ['0x12', False]): header,
        }
        requests = [
            {'jsonrpc': '2.0', 'id': 9, 'method': 'eth_chainId'},
            {'jsonrpc': '2.0', 'id': 3, 'method': 'eth_getBlockByNumber', 'params': ['finalized', False]},
        ]
        expected = [
            {'jsonrpc': '2.0', 'id': 9, 'result': '0x1'},
            {'jsonrpc': '2.0', 'id': 3, 'result': header},
        ]
        with ExitStack() as stack, patch('r02_public_factory_process.subprocess.run') as upstream:
            url = proxy(stack, 'https://example.invalid', lambda: 0x12, recorded)

            def send(body):
                request = Request(url, data=json.dumps(body).encode(), headers={'Content-Type': 'application/json'})
                with urlopen(request, timeout=3) as response:
                    return json.load(response)

            self.assertEqual(send(requests), expected)
            self.assertEqual(send(requests[1:]), expected[1:])
            self.assertEqual(send(requests[0]), expected[0])
            upstream.assert_not_called()


if __name__ == '__main__':
    unittest.main()
