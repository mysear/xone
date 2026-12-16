from contextlib import ExitStack
from copy import deepcopy
import hashlib
import json
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import Mock, call, patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from current_v2_evidence import provider_id
from r02_public_factory_process import proxy, rpc_request_key, slipstream_event_identity
from slipstream_history_window import (
    ACTIVE, ACTIVE_HEIGHT, LEGACY, READ_ONLY_METHODS, ProofWindowOutage,
    audit_outage_startup, audit_state, capture_cached_blocks, check_outage_capture, history_job, main, verify_follow,
)


class SlipstreamHistoryWindowTests(unittest.TestCase):
    def test_outage_audit_checks_late_errors_after_scope_publication(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            log = path / 'process-startup/service.log'
            log.parent.mkdir()

            def event(name, **fields):
                return dict(event=name, fields=dict(chain_key=ACTIVE.case.chain, **fields))

            def save(*events):
                raw = b''.join(json.dumps(row).encode() + b'\n' for row in events)
                log.write_bytes(raw)
                return hashlib.sha256(raw).hexdigest()

            initial = event('scope_owner_committed', scope_pool_count=1)
            restored = event('scope_owner_committed', scope_pool_count=2)
            pending = event('historical_factory_admission_pending', error_code='RPC_PROOF_WINDOW_UNAVAILABLE')
            digest = save(initial, pending, pending, restored, event('baseline_committed'))
            self.assertEqual(audit_outage_startup(path, [pending, pending]), digest)
            self.assertEqual(check_outage_capture(path, dict(outage_startup_log_sha256=digest)), digest)
            for manifest in ({}, dict(outage_startup_log_sha256='0' * 64)):
                with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_LOG_DIGEST'):
                    check_outage_capture(path, manifest)
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_LOG_EVENTS'):
                audit_outage_startup(path, [pending])
            one = save(initial, pending, restored)
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_LOG_EVENTS'):
                check_outage_capture(path, dict(outage_startup_log_sha256=one))
            self.assertEqual(audit_outage_startup(path, [pending], recording=False), one)
            for name in ('catalog_qualification_pending', 'chain_sync_failed', 'chain_start_failed',
                         'historical_factory_seal_pending', 'writer_lease_lost'):
                save(initial, pending, pending, restored, event(name))
                with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_UNEXPECTED_ERROR'):
                    audit_outage_startup(path)
            for code in ('PROVIDER_CAPABILITY_NOT_READY', 'RPC_RECORDING_FAILED', 'RPC_HTTP_502'):
                save(initial, pending, pending, restored, event('historical_factory_admission_pending', error_code=code))
                with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_UNEXPECTED_ERROR'):
                    audit_outage_startup(path)
            save(initial, pending, restored, pending)
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_EVENT_ORDER'):
                audit_outage_startup(path)
            save(initial, restored)
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_LOG_EVENTS'):
                audit_outage_startup(path)

    def test_proof_outage_wakes_on_injection_and_requires_all_checks_before_restoring(self):
        old = dict(number_or_slot=1, hash='old')
        first = dict(online_generation=1, block=dict(hash='current'), canonical_epoch=1)
        initial = dict(reference=first, pools=[dict(pool_id='static')])
        event = dict(event='historical_factory_admission_pending', fields=dict(
            chain_key=ACTIVE.case.chain, error_code='RPC_PROOF_WINDOW_UNAVAILABLE'))
        job = dict(Reason='ACCEPTANCE_FIXED_HISTORY_GAP', Done=True, From=1, To=1, Next=2,
                   LastHash='old', Baseline=first['block'], CanonicalEpoch=1)
        status = dict(catalog=dict(pool_count=0),
                      history=dict(Queue=dict(Jobs=[job], AcceptanceFixedHeight=1, Complete=False)))
        pending = deepcopy(status)
        pending['history']['Queue']['Jobs'][0]['Done'] = False
        owner = Mock()
        owner.poll.return_value = None
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / 'service.log'
            log.touch()
            for changed in ('none', 'record', 'baseline', 'catalog'):
                with self.subTest(changed=changed):
                    outage = ProofWindowOutage(-32602, log)
                    params = [ACTIVE.case.new_pool, [], dict(blockHash=ACTIVE.current_hashes[0], requireCanonical=True)]
                    outage(params)
                    self.assertTrue(outage.injected.is_set())
                    with log.open('a') as stream:
                        stream.write(json.dumps(event) + '\n')
                    final = deepcopy(status)
                    if changed == 'catalog':
                        final['catalog']['pool_count'] = 1
                    responses = iter([
                        ('ensure-pool-scope', 404, dict(error='POOL_NOT_IN_ADMITTED_CATALOG', ready=False)),
                        ('baseline', 200, {} if changed == 'baseline' else initial),
                        ('source-status', 200, pending),
                        ('source-status', 200, final),
                    ])

                    def reply(url, *_):
                        self.assertFalse(outage.released)
                        path, code, body = next(responses)
                        self.assertEqual(url, 'owner/' + path)
                        return dict(status=code, body=body)

                    def retry(delay):
                        if delay == .005:
                            self.assertEqual(changed, 'record')
                            with log.open('a') as stream:
                                stream.write(json.dumps(dict(event, timestamp_ms=2)) + '\n')

                    with patch('slipstream_history_window.read_http', side_effect=reply), \
                            patch('slipstream_history_window.time.sleep', side_effect=retry) as sleep:
                        if changed in ('none', 'record'):
                            recording = changed == 'record'
                            evidence = outage.release(owner, 'owner', 'token', old, initial, recording=recording)
                            self.assertEqual(evidence['event'], event)
                            self.assertEqual(evidence['history_job'], job)
                            self.assertTrue(outage.released)
                            self.assertEqual(evidence['pending_count'], 2 if recording else 1)
                            self.assertEqual(evidence['pending_events'],
                                             [event, dict(event, timestamp_ms=2)] if recording else [event])
                            self.assertEqual(sleep.call_args_list, [call(.005), call(.05)] if recording else [call(.05)])
                        else:
                            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_(BASELINE|PREMATURE_ADMISSION)'):
                                outage.release(owner, 'owner', 'token', old, initial, recording=False)
                            self.assertFalse(outage.released)

    def test_proof_outage_capture_cannot_replace_normal_or_other_fault_replay(self):
        for captured, replay in ((-32602, None), (-32602, -32603), (None, -32602)):
            with self.subTest(captured=captured, replay=replay), tempfile.TemporaryDirectory() as directory:
                path = Path(directory)
                manifest = {} if captured is None else dict(proof_window_outage=captured)
                data = json.dumps(manifest).encode()
                (path / 'capture.json').write_bytes(data)
                sources = dict(rpc=['https://mainnet.base.org', 'https://base.gateway.tenderly.co'],
                               history_rpc=['https://mainnet.base.org', 'https://base.gateway.tenderly.co'],
                               proof_rpc='https://base-mainnet.g.alchemy.com',
                               witness_rpc=['https://base.quiknode.pro', 'https://base.sentio.xyz'])
                (path / 'sources.json').write_text(json.dumps(sources))
                args = ['test', '--case', ACTIVE.name, '--parser-acceptance-bin', 'unused',
                        '--output', str(path / 'out'), '--sources-file', str(path / 'sources.json'),
                        '--replay-directory', directory, '--expected-capture-sha256', hashlib.sha256(data).hexdigest()]
                if replay is not None:
                    args.extend(['--proof-window-outage', str(replay)])
                with patch('sys.argv', args), patch('slipstream_history_window.validate_sources'):
                    with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_CAPTURE'):
                        main()

    def test_outage_scope_only_retries_actor_contention_and_requires_explicit_absence(self):
        outage = ProofWindowOutage(-32602, None)
        owner = Mock()
        owner.poll.return_value = None
        busy = dict(status=429, body=dict(error='CHAIN_ACTOR_BUSY', ready=False))
        absent = dict(status=404, body=dict(error='POOL_NOT_IN_ADMITTED_CATALOG', ready=False))
        first = dict(online_generation=1)
        with patch('slipstream_history_window.read_http', side_effect=[busy, absent]), \
                patch('slipstream_history_window.time.sleep'):
            self.assertEqual(outage.check_absent(owner, 'owner', 'token', first), (absent, 1))
        invalid = [dict(status=429, body=dict(error='RATE_LIMIT', ready=False)), dict(status=None),
                   dict(status=404, body=dict(error='POOL_NOT_IN_ADMITTED_CATALOG', ready=True)),
                   dict(status=200, body=dict(ready=True))]
        for row in invalid:
            with patch('slipstream_history_window.read_http', return_value=row):
                with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_SCOPE'):
                    outage.check_absent(owner, 'owner', 'token', first)
        with patch('slipstream_history_window.read_http', return_value=busy), \
                patch('slipstream_history_window.time.monotonic', side_effect=[1, 32]):
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_SCOPE:429'):
                outage.check_absent(owner, 'owner', 'token', first)

    def test_proof_window_fault_is_offline_exact_and_restores_original_reply(self):
        for code in (-32602, -32603):
            with self.subTest(code=code), ExitStack() as stack:
                log = stack.enter_context(tempfile.NamedTemporaryFile())
                outage = ProofWindowOutage(code, Path(log.name))
                with self.assertRaisesRegex(ValueError, 'RPC_PROOF_ERROR_REPLAY_ONLY'):
                    proxy(stack, 'https://one.example', lambda: 0, {}, replay_proof_error=outage)
                target = [ACTIVE.case.new_pool, ['0x00'], dict(blockHash=ACTIVE.current_hashes[0], requireCanonical=True)]
                other = ['other', *target[1:]]
                later = [*target[:2], dict(blockHash=ACTIVE.current_hashes[1], requireCanonical=True)]
                proof = dict(accountProof=['raw'])
                rows = {rpc_request_key('eth_getProof', p): proof for p in (target, other, later)}
                rows[rpc_request_key('eth_call', target)] = '0x00'
                miss = threading.Event()
                url = proxy(stack, 'https://one.example', lambda: 0, rows, offline=True, offline_miss=miss,
                            replay_proof_error=outage)

                def read(params, method='eth_getProof'):
                    query = dict(jsonrpc='2.0', method=method, params=params, id=41)
                    with urlopen(Request(url, json.dumps(query).encode()), timeout=3) as response:
                        return json.load(response)

                self.assertEqual(read(target), dict(jsonrpc='2.0', id=41, error=dict(
                    code=code, message='distance to target block exceeds maximum proof window')))
                self.assertEqual(read(other)['result'], proof)
                self.assertEqual(read(later)['result'], proof)
                self.assertEqual(read(target, 'eth_call')['result'], '0x00')
                missing = [target[0], ['0x01'], target[2]]
                with self.assertRaises(HTTPError) as failure:
                    read(missing)
                self.assertEqual(failure.exception.code, 502)
                self.assertTrue(miss.is_set())
                outage.released = True
                with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_OUTAGE_RETRY'):
                    outage.recovery()
                self.assertEqual(read(target)['result'], proof)
                self.assertEqual(outage.recovery(), [hashlib.sha256(rpc_request_key('eth_getProof', target).encode()).hexdigest()])

    def test_proof_window_evidence_requires_owner_classification_after_injection(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / 'service.log'
            outage = ProofWindowOutage(-32602, log)
            event = dict(event='historical_factory_admission_pending',
                         fields=dict(chain_key=ACTIVE.case.chain, error_code='RPC_PROOF_WINDOW_UNAVAILABLE'))
            log.write_text(json.dumps(event) + '\n')
            self.assertEqual(outage.pending_events(), [])
            outage([ACTIVE.case.new_pool, [], dict(blockHash=ACTIVE.current_hashes[0], requireCanonical=True)])
            self.assertEqual(outage.pending_events(), [])
            log.write_text((json.dumps(event) + '\n') * 2)
            self.assertEqual(outage.pending_events(), [event])
            event['fields']['error_code'] = 'RPC_NETWORK'
            log.write_text(log.read_text().splitlines()[0] + '\n' + json.dumps(event) + '\n')
            self.assertEqual(outage.pending_events(), [])

    def test_active_receipt_cache_keeps_exact_methods_and_original_provider_replies(self):
        url, height = 'https://one.example', 12
        header = dict(number=hex(height), hash='block', parentHash='parent', transactions=['tx'],
                      receiptsRoot='receipts', transactionsRoot='txs', stateRoot='state')
        body = dict(header, transactions=[dict(hash='tx')])
        receipt = dict(transactionHash='tx', blockHash='block', transactionIndex='0x0', logs=[])
        hash_key = rpc_request_key('eth_getBlockByHash', ['block', False])
        receipt_key = rpc_request_key('eth_getBlockReceipts', ['block'])
        cached = {hash_key: header, receipt_key: [receipt]}
        with patch('slipstream_history_window.rpc', side_effect=[header, body]) as read:
            result = capture_cached_blocks(url, [height], cached)
        self.assertEqual(read.call_args_list, [call(url, 'eth_getBlockByNumber', ['0xc', False]),
                                               call(url, 'eth_getBlockByNumber', ['0xc', True])])
        self.assertEqual(result[hash_key], cached[hash_key])
        self.assertEqual(result[receipt_key], cached[receipt_key])
        self.assertEqual(result[rpc_request_key('eth_getTransactionReceipt', ['tx'])], receipt)

    def test_active_window_pins_three_exact_swaps_even_if_other_views_agree(self):
        previous = dict(block=dict(number_or_slot=ACTIVE_HEIGHT, hash=ACTIVE.current_hashes[0]), journal_seq=2)
        block = dict(number_or_slot=ACTIVE_HEIGHT + 1, hash=ACTIVE.current_hashes[1],
                     parent_hash=ACTIVE.current_hashes[0])
        reference = dict(previous, block=block, journal_seq=3)
        snapshot = dict(reference=reference, pools=[])
        expected = [slipstream_event_identity(ACTIVE.case, block, swap) for _, swap in ACTIVE.case.expected_slipstream_swaps]
        normalized = dict(decoder_version='base-slipstream-swaps/1', reverted_blocks=[],
                          blocks=[dict(block=block, swaps=deepcopy(expected))])
        record = dict(reference=reference, pools=[], kind='BLOCK_COMMIT', normalized_facts=normalized)
        journal = dict(status=200, body=[record])
        with (patch('slipstream_history_window.factory_receipt_logs'),
              patch('slipstream_history_window.slipstream_receipt_swaps', return_value=expected),
              patch('slipstream_history_window.slipstream_pool', return_value={'core': expected[-1]['concentrated']})):
            self.assertEqual(verify_follow(previous, snapshot, journal, [{}, {}], ACTIVE), (record, 3))
        mutated = normalized['blocks'][0]['swaps']
        mutated[0]['amount0_in'] = '1'
        with (patch('slipstream_history_window.factory_receipt_logs'),
              patch('slipstream_history_window.slipstream_receipt_swaps', return_value=mutated)):
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_HISTORY_ACTIVE_EXPECTED_SWAPS'):
                verify_follow(previous, snapshot, journal, [{}, {}], ACTIVE)
        self.assertEqual(LEGACY.spacing, 200)
        self.assertEqual(LEGACY.case.creation_height, 48157126)

    def test_rpc_proxy_denies_a_batch_with_an_out_of_window_method(self):
        requests = [dict(jsonrpc='2.0', id=1, method='eth_chainId', params=[]),
                    dict(jsonrpc='2.0', id=2, method='eth_sendRawTransaction', params=['0x'])]
        denied = threading.Event()
        with ExitStack() as stack, patch('r02_public_factory_process.subprocess.run') as upstream:
            address = proxy(stack, 'https://example.invalid', lambda: 1,
                            allowed_methods=READ_ONLY_METHODS, offline_miss=denied)
            with self.assertRaises(HTTPError) as error:
                urlopen(Request(address, data=json.dumps(requests).encode()), timeout=2)
            self.assertEqual(error.exception.code, 403)
            self.assertTrue(denied.is_set())
            upstream.assert_not_called()

    def test_offline_witness_cannot_fall_back_to_http(self):
        endpoints = ['https://one.example', 'https://two.example']
        block = {'number_or_slot': 67575372}
        snapshot = {'reference': {'block': block}, 'pools': []}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            evidence = dict(block=block, sources=[dict(source_id=provider_id(url), records=None) for url in endpoints])
            data = json.dumps(evidence).encode()
            (path / 'pool-state.json').write_bytes(data)
            with patch('slipstream_history_window.read_endpoint') as read:
                with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_HISTORY_RETAINED_WITNESSES'):
                    audit_state(endpoints, snapshot, path, path / 'pool-state.json', hashlib.sha256(data).hexdigest())
                read.assert_not_called()

    def test_fixed_history_job_requires_the_exact_older_block_and_owner_epoch(self):
        old = {'number_or_slot': 48157126, 'hash': 'old'}
        initial = {'block': {'number_or_slot': 67575370, 'hash': 'current'}, 'canonical_epoch': 2}
        job = dict(Reason='ACCEPTANCE_FIXED_HISTORY_GAP', From=48157126, To=48157126,
                   Next=48157127, Done=True, LastHash='old', Baseline=initial['block'], CanonicalEpoch=2)
        status = dict(history=dict(Queue=dict(Jobs=[job], AcceptanceFixedHeight=48157126, Complete=False)))
        self.assertEqual(history_job(status, old, initial), job)
        job['CanonicalEpoch'] = 1
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_HISTORY_FIXED_JOB'):
            history_job(status, old, initial)
