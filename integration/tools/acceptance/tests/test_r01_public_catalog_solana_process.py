"""Fixed public-bank input and normal-process differential counterexamples."""
import base64
import copy
import gzip
import hashlib
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import sys
import unittest
import tempfile
import threading
from types import SimpleNamespace
import urllib.error
import urllib.request
from urllib.parse import urlsplit
from unittest.mock import MagicMock
from unittest.mock import patch
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
import r01_public_catalog_solana_process as process
import r01_public_catalog_solana_bank as bank
import solana_finalized_history as history
from r01_public_catalog_solana_rebuild import VerificationError
from test_r01_public_catalog_solana_bank import RECAPTURE, RecapturedBankTests


class LiveRPCSwitchTests(unittest.TestCase):
    def test_proxy_preserves_upstream_retry_after(self):
        enabled = threading.Event()
        enabled.set()
        response = urllib.error.HTTPError('https://solana.invalid', 429, 'limited', {'Retry-After': '2'}, None)
        with (patch.object(process.urllib.request, 'urlopen', side_effect=response),
              process.live_rpc_switch('https://solana.invalid', enabled) as (url, _)):
            address = urlsplit(url)
            conn = HTTPConnection(address.hostname, address.port, timeout=3)
            try:
                conn.request('POST', '/', json.dumps({'method': 'getBlock'}))
                reply = conn.getresponse()
                self.assertEqual(reply.status, 429)
                self.assertEqual(reply.getheader('Retry-After'), '2')
                self.assertEqual(reply.read(), b'')
            finally:
                conn.close()

    def test_only_reads_are_forwarded_until_provider_is_disabled(self):
        enabled = threading.Event()
        enabled.set()
        payload = gzip.compress(b'{"jsonrpc":"2.0","id":1,"result":"fixture"}')
        upstream = MagicMock()
        response = upstream.__enter__.return_value
        response.read.return_value = payload
        response.headers = {'Content-Encoding': 'gzip'}

        with (patch.object(process.urllib.request, 'urlopen', return_value=upstream) as forward,
              process.live_rpc_switch('https://solana.invalid', enabled) as (url, rejected)):
            address = urlsplit(url)

            def post(method):
                conn = HTTPConnection(address.hostname, address.port, timeout=3)
                try:
                    body = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': method})
                    conn.request('POST', '/', body, {'Accept-Encoding': 'gzip'})
                    reply = conn.getresponse()
                    return reply.status, reply.getheader('Content-Encoding'), reply.read()
                finally:
                    conn.close()

            self.assertEqual(post('sendTransaction')[0], 400)
            forward.assert_not_called()
            self.assertEqual(post('getGenesisHash'), (200, 'gzip', payload))
            self.assertEqual(forward.call_args.args[0].get_header('Accept-encoding'), 'gzip')
            self.assertFalse(rejected.is_set())
            enabled.clear()
            self.assertEqual(post('getGenesisHash')[0], 503)
            self.assertTrue(rejected.is_set())
            forward.assert_called_once()


class LiveWALReplayTests(unittest.TestCase):
    def evidence(self, number, slot, endpoint):
        block = dict(number_or_slot=slot, hash=f'block-{slot}')
        snapshot = dict(reference=dict(block=block), pools=[{'pool_id': 'pool', 'reserve0': str(slot)}])
        return dict(scope='offline-rpc-baseline-read', evidence_only=True, read_number=number,
                    snapshot=snapshot, read=dict(session_id=1,
                                                 source_id=hashlib.sha256(endpoint.encode()).hexdigest(),
                                                 snapshot_sha256=f'{number:064x}'))

    @staticmethod
    def output(value):
        return SimpleNamespace(returncode=0, stdout=json.dumps(value), stderr='')

    def test_replay_matches_both_provider_publications_below_a_newer_unobserved_read(self):
        endpoints = ['http://127.0.0.1:10001', 'http://127.0.0.1:10002']
        first = self.evidence(1, 100, endpoints[0])
        switched = self.evidence(2, 105, endpoints[1])
        later = self.evidence(3, 108, endpoints[1])
        publications = [(first['snapshot'], endpoints[0]), (switched['snapshot'], endpoints[1])]
        with patch.object(process.subprocess, 'run', side_effect=list(map(self.output, (later, switched, first)))) as run:
            actual = process.replay_live_source_wal('source-evidence-rust', 'config.json', publications)
        self.assertEqual([row['read_number'] for row in actual], [1, 2])
        self.assertEqual([row['source_id'] for row in actual], [first['read']['source_id'], switched['read']['source_id']])
        self.assertEqual([call.args[0][-2:] for call in run.call_args_list[1:]], [['--read', '2'], ['--read', '1']])

    def test_replay_rejects_same_height_with_wrong_block_state_or_provider(self):
        endpoint = 'http://127.0.0.1:10001'
        expected = self.evidence(1, 100, endpoint)['snapshot']
        for reason, edit in (
                ('block', lambda r: r['snapshot']['reference']['block'].update(hash='wrong-block')),
                ('pools', lambda r: r['snapshot']['pools'][0].update(reserve0='99')),
                ('provider', lambda r: r['read'].update(source_id='f' * 64)),
        ):
            with self.subTest(reason=reason):
                changed = self.evidence(1, 100, endpoint)
                edit(changed)
                with (patch.object(process.subprocess, 'run', return_value=self.output(changed)),
                      self.assertRaisesRegex(VerificationError, f'live-rpc-source-replay-{reason}')):
                    process.replay_live_source_wal('source-evidence-rust', 'config.json', [(expected, endpoint)])


class LiveHistoryTests(unittest.TestCase):
    def test_cold_restore_batches_and_verifies_all_persisted_receipts(self):
        pages = [
            dict(sha256=f'{slot:064x}', manifest_sha256=f'{slot + 1000:064x}',
                 canonical_revision=4, bytes=16 << 20, **{'from': slot, 'to': slot})
            for slot in range(100, 105)
        ]
        by_digest = {page['sha256']: page for page in pages}
        by_slot = {page['from']: page for page in pages}
        restored = set()
        submitted = []
        dataset = {'genesis_hash': 'genesis'}
        archive = 'http://127.0.0.1:18000'
        restarted = False

        def coverage():
            return [{'from': min(restored), 'to': max(restored)}] if restored else []

        def request(url, token, body=None, *, timeout):
            self.assertEqual(token, 'test-token')
            if url.endswith('/history-status'):
                return {'http_status': 200, 'body': {'queue': {
                    'paused': True, 'revoked': False, 'canonical_revision': 4,
                    'records': len(restored), 'archived_records': len(restored),
                    'covered_ranges': coverage(), 'dataset': dataset, 'dataset_hash': 'dataset-pin',
                }}}
            if url.endswith('/history-restore'):
                pins = body['pages']
                if any(pin['manifest_sha256'] != by_digest[pin['page_sha256']]['manifest_sha256']
                       for pin in pins):
                    return {'http_status': 503, 'body': {'error': 'HISTORY_ARCHIVE_DIGEST'}}
                slots = [by_digest[pin['page_sha256']]['from'] for pin in pins]
                submitted.append(slots)
                added = len(set(slots) - restored)
                restored.update(slots)
                return {'http_status': 200, 'body': {
                    'restored': added, 'covered_ranges': coverage(), 'canonical_revision': 4,
                }}
            self.assertTrue(restarted)
            end = int(url.rsplit('/', 1)[-1])
            self.assertTrue(url.endswith(f'/history-archive/dataset-pin/4/{end}/{end}'))
            page = by_slot[end]
            obj = f'{archive}/solana-history/v1/{page["sha256"]}'
            return {'http_status': 200, 'body': {
                'manifest_sha256': page['manifest_sha256'],
                'page_url': obj + '/page.json', 'manifest_url': obj + '/manifest.json',
                'manifest': dict(dataset=dataset, canonical_revision=4, page_sha256=page['sha256'],
                                 page_bytes=page['bytes'], **{'from': end, 'to': end}),
            }}

        before = {'snapshot': {'writer_epoch': 1, 'canonical_epoch': 8, 'block': {'number_or_slot': 109}}}

        def restart(observed):
            nonlocal restarted
            self.assertEqual(observed, before)
            restarted = True
            return [{'http_status': 503}], {'snapshot': dict(before['snapshot'], writer_epoch=2)}

        with patch.object(process, 'read_http', side_effect=request):
            report = process.verify_live_history_restore(
                'http://parser', 'test-token', archive, pages, lambda: before, restart)
        self.assertEqual(submitted, [[103, 102, 101, 100], [104], [100, 101, 102, 103], [104]])
        self.assertEqual([row['bytes'] for row in report['imports']], [64 << 20, 16 << 20])
        self.assertEqual(report['repeat_restored'], 0)
        self.assertTrue(report['bad_pin_rejected'])
        self.assertTrue(report['passed'])

    def test_cold_restore_requires_history_archives(self):
        with self.assertRaisesRegex(VerificationError, 'live-history-restore-requires-archives'):
            process.run_live_quote(
                'https://online.invalid', 'parser', 'router', bank_directory=None, catalog=None,
                verify_history_restore=True,
            )

    def test_failed_cold_restore_reports_failure_even_if_backfill_passed(self):
        report = {'history_backfill': {'passed': True}, 'history_restore': {'passed': False}}
        with (
            patch.object(sys, 'argv', ['acceptance', 'live-quote', '--bank-directory', '.',
                                      '--history-pages', '2', '--witness-endpoint', 'witness',
                                      '--verify-history-restore']),
            patch.object(process, 'run_live_quote', return_value=report) as run,
            patch('builtins.print') as output,
            self.assertRaises(SystemExit) as result,
        ):
            process.main()
        self.assertTrue(run.call_args.kwargs['verify_history_restore'])
        self.assertEqual(result.exception.code, 1)
        self.assertEqual(json.loads(output.call_args.args[0]), report)

    def test_witness_rate_limit_retries_only_within_the_lookup_deadline(self):
        def limited(delay):
            return urllib.error.HTTPError('https://witness.invalid', 429, 'limited', {'Retry-After': delay}, None)

        reply = {'response': {'jsonrpc': '2.0', 'id': 1, 'result': ['witnessed']}}
        with (patch.object(history, 'rpc_read', side_effect=[limited('4'), reply]) as read,
              patch.object(history.time, 'sleep') as sleep):
            self.assertEqual(history.read_witness('witness', 'getBlock', [100]), ['witnessed'])
            self.assertEqual(read.call_count, 2)
            sleep.assert_called_once_with(4)
        with (patch.object(history, 'rpc_read', side_effect=limited('60')) as read,
              patch.object(history.time, 'sleep') as sleep):
            with self.assertRaises(urllib.error.HTTPError):
                history.read_witness('witness', 'getBlock', [100])
            read.assert_called_once()
            sleep.assert_not_called()

    def test_history_witness_retries_a_transient_internal_error_within_the_attempt_limit(self):
        def unavailable():
            return urllib.error.HTTPError('https://witness.invalid', 500, 'unavailable', {}, None)

        reply = {'response': {'jsonrpc': '2.0', 'id': 1, 'result': ['witnessed']}}
        with (patch.object(history, 'rpc_read', side_effect=[unavailable(), reply]) as read,
              patch.object(history.time, 'sleep') as sleep):
            self.assertEqual(history.read_witness('witness', 'getBlock', [100]), ['witnessed'])
            self.assertEqual(read.call_count, 2)
            sleep.assert_called_once_with(1)
        with (patch.object(history, 'rpc_read', side_effect=[unavailable() for _ in range(3)]) as read,
              patch.object(history.time, 'sleep') as sleep):
            with self.assertRaises(urllib.error.HTTPError):
                history.read_witness('witness', 'getBlock', [100])
            self.assertEqual(read.call_count, 3)
            self.assertEqual([call.args[0] for call in sleep.call_args_list], [1, 2])

    def test_live_outage_requires_a_witness_host_distinct_from_all_sources(self):
        for seconds, witness, error in (
            (-1, 'https://witness.invalid', 'live-outage-duration'),
            (60, None, 'live-outage-requires-independent-witness'),
            (60, 'https://online.invalid/witness', 'live-outage-requires-independent-witness'),
            (60, 'https://online.invalid./witness', 'live-outage-requires-independent-witness'),
            (60, 'https://backup.invalid/witness', 'live-outage-requires-independent-witness'),
            (60, 'https://history.invalid/witness', 'live-outage-requires-independent-witness'),
        ):
            with self.subTest(error=error), self.assertRaisesRegex(VerificationError, error):
                process.validate_outage_options('https://online.invalid', 'https://backup.invalid',
                                                witness, seconds, ['https://history.invalid'])

    def test_live_outage_carries_cold_recovery_duration_from_cli(self):
        with (
            patch.object(sys, 'argv', ['acceptance', 'live-quote', '--bank-directory', '.',
                                      '--offline-seconds', '3600', '--witness-endpoint', 'https://witness.invalid',
                                      '--history-pages', '2', '--history-endpoint', 'https://history.invalid']),
            patch.object(process, 'run_live_quote', return_value={
                'outage': {'passed': True}, 'history_backfill': {'passed': True},
            }) as run,
            patch('builtins.print'),
        ):
            process.main()
        self.assertEqual(run.call_args.kwargs['offline_seconds'], 3600)
        self.assertEqual(run.call_args.kwargs['history_pages'], 2)

    def test_live_outage_journal_distinguishes_first_baseline_from_later_quote(self):
        def reference(slot, writer, generation, sequence):
            return {'block': {'chain_key': process.CHAIN, 'number_or_slot': slot, 'hash': str(slot)},
                    'writer_epoch': writer, 'canonical_epoch': 1,
                    'online_generation': generation, 'journal_seq': sequence}

        def record(ref, kind='ONLINE_BASELINE_COMMIT'):
            return {'reference': ref, 'kind': kind}

        before = reference(100, 1, 1, 4)
        stopped = reference(101, 1, 2, 5)
        first = reference(700, 2, 3, 6)
        quoted = reference(705, 2, 4, 7)
        rows = [record(stopped), record(first), record(quoted)]
        self.assertEqual(process.live_outage_anchors(before, quoted, rows), (stopped, first))
        self.assertEqual(process.live_outage_anchors(stopped, first, rows[1:]), (stopped, first))
        for invalid, error in (
            (rows[1:], 'live-outage-journal-continuity'),
            ([record(stopped), record(first, 'ONLINE_SCOPE_REVOKED')], 'live-outage-journal-recovery-baseline'),
            ([record(stopped)], 'live-outage-journal-recovery-missing'),
        ):
            with self.subTest(error=error), self.assertRaisesRegex(VerificationError, error):
                process.live_outage_anchors(before, quoted, invalid)

    def test_live_outage_preserves_the_pending_gap_across_a_new_generation(self):
        before = {'block': {'number_or_slot': 100}, 'canonical_epoch': 1,
                  'online_generation': 1, 'writer_epoch': 1, 'journal_seq': 4}
        after = dict(before, block={'number_or_slot': 700}, online_generation=2, writer_epoch=2, journal_seq=5)
        gap = {'from': 101, 'to': 699, 'reason': 'HEAD_FIRST_HISTORY_DECOUPLED'}
        queue = {'enabled': True, 'history_independent': True, 'revoked': False,
                 'records': 0, 'missing_ranges': [{'from': 100, 'to': 705}]}
        history_status = {'max_worker_share': 0, 'queue': queue}
        self.assertEqual(process.live_outage_gap(before, after, [gap], history_status), gap)
        paused = {'max_worker_share': 0.15, 'queue': dict(queue, paused=True)}
        self.assertEqual(process.live_outage_gap(before, after, [gap], paused), gap)
        with self.assertRaisesRegex(VerificationError, 'live-outage-history-worked'):
            process.live_outage_gap(before, after, [gap], dict(paused, queue=dict(queue, paused=False)))
        with self.assertRaisesRegex(VerificationError, 'live-outage-recovery-fence'):
            process.live_outage_gap(before, dict(after, canonical_epoch=2), [gap], history_status)
        with self.assertRaisesRegex(VerificationError, 'live-outage-missing-gap'):
            process.live_outage_gap(before, after, [dict(gap, to=698)], history_status)
        with self.assertRaisesRegex(VerificationError, 'live-outage-missing-gap'):
            process.live_outage_gap(before, after, [{**gap, 'from': 102}], history_status)
        with self.assertRaisesRegex(VerificationError, 'live-outage-gap-not-in-queue'):
            process.live_outage_gap(before, after, [gap],
                                    dict(history_status, queue=dict(queue, missing_ranges=[])))
        with self.assertRaisesRegex(VerificationError, 'live-outage-history-worked'):
            process.live_outage_gap(before, after, [gap], dict(history_status, queue=dict(queue, records=1)))

    def test_outage_backfill_requires_witnessed_archive_pages_inside_the_gap(self):
        gap = {'from': 102, 'to': 109}
        pages = [{'from': slot, 'to': slot} for slot in range(100, 103)]
        initial, during, later = ({'snapshot': {'block': {'number_or_slot': slot},
                                               'writer_epoch': 2, 'canonical_epoch': 1,
                                               'online_generation': slot, 'journal_seq': slot}}
                                  for slot in (110, 112, 114))
        opening = {'enabled': True, 'history_independent': True, 'historical_accounts_complete': False,
                   'dataset': {'genesis_hash': process.GENESIS},
                   'dataset_hash': 'dataset', 'canonical_revision': 1, 'revoked': False,
                   'paused': True, 'head': {'slot': 110}, 'jobs': [{'next': 100, 'to': 109}],
                   'records': 0, 'archived_records': 0}
        resumed = dict(opening, paused=False)
        observations = [
            dict(resumed, head={'slot': 112}, records=count, archived_records=count,
                 jobs=[{'next': 100 + count}], covered_ranges=[{'from': 100, 'to': 99 + count}],
                 source_status='PUBLIC_FINALIZED_TRANSACTIONS_ONLY', last_error='')
            for count in (2, 3)
        ]
        statuses = iter([opening, resumed, *observations])

        def read(url, token, body=None):
            if url.endswith('/history-status'):
                status = dict(queue=next(statuses), archive_enabled=True, archive_error='', runtime_error='',
                              max_worker_share=0.15)
                return {'http_status': 200, 'body': status}
            return {'http_status': 200, 'body': {'manifest': {}}}

        def archive_prefix(root, queue, start, count):
            self.assertEqual(start, 100)
            return [(None, b'', page) for page in pages[:count]]

        with (
            patch.object(process, 'read_http', side_effect=read) as rpc,
            patch.object(process, 'archive_prefix', side_effect=archive_prefix),
            patch.object(process, 'verify_archived_pages', return_value=pages) as witness,
            patch.object(process.time, 'monotonic', side_effect=range(32)),
            patch.object(process.time, 'sleep') as sleep,
        ):
            _, report = process.observe_live_history('parser', 'token', initial, MagicMock(side_effect=[during, later]),
                                                     Path('/archive'), 'archive', 2, 'witness', outage_gap=gap)
        rpc.assert_any_call('parser/internal/chains/solana:mainnet-beta/history-status', 'token', {'paused': False})
        sleep.assert_called_once_with(1)
        self.assertEqual(witness.call_args.args[-3:-1], (100, 3))
        self.assertTrue(report['passed'])
        self.assertEqual(report['verified_outage_pages'], 1)
        self.assertEqual(report['verified_outage_slots'], 1)

    def test_outage_backfill_rejects_online_regression_and_same_snapshot_quote_drift(self):
        before = {'snapshot': {'online_generation': 2, 'journal_seq': 6}, 'quotes': [{'exact_in_output': '105'}]}
        with self.assertRaisesRegex(VerificationError, 'live-outage-backfill-online-regression'):
            process.verify_outage_backfill_quotes(before, dict(before, snapshot={
                'online_generation': 2, 'journal_seq': 5,
            }))
        with self.assertRaisesRegex(VerificationError, 'live-outage-backfill-changed-same-snapshot-quotes'):
            process.verify_outage_backfill_quotes(before, dict(before, quotes=[{'exact_in_output': '106'}]))

    def test_busy_status_after_history_command_retries_read_without_repeating_command(self):
        reply = {'http_status': 200, 'body': {'queue': {'paused': False}}}
        busy = {'http_status': 200, 'body': {'queue': None, 'runtime_error': 'HISTORY_OWNER_BUSY'}}
        with (patch.object(process, 'read_http', side_effect=[busy, reply]) as rpc,
              patch.object(process.time, 'sleep') as sleep):
            result = process.live_history_read('history-status', 'token', body={'paused': False})
        self.assertEqual(result, reply['body'])
        self.assertEqual([call.args for call in rpc.call_args_list],
                         [('history-status', 'token', {'paused': False}), ('history-status', 'token', None)])
        sleep.assert_called_once_with(0.1)

    def test_dedicated_history_endpoint_cannot_witness_its_own_archive(self):
        with self.assertRaisesRegex(VerificationError, 'live-history-requires-independent-witness'):
            process.run_live_quote(
                'https://online.invalid', 'parser', 'router', bank_directory=None, catalog=None,
                history_pages=2, history_endpoints=['https://archive.invalid/'],
                witness_endpoint='https://archive.invalid',
            )

    def test_dedicated_history_pacing_rejects_an_online_fallback_host(self):
        with self.assertRaisesRegex(VerificationError, 'live-history-pacing-requires-dedicated-rpc'):
            process.run_live_quote(
                'https://online.invalid', 'parser', 'router', bank_directory=None, catalog=None,
                fallback_endpoint='https://example.invalid:8443/online',
                history_pages=2, history_endpoints=['https://example.invalid./archive'],
                witness_endpoint='https://witness.invalid', history_dedicated_rpc_pacing=True,
            )

    def test_quote_block_witness_retries_http_500_and_verifies_the_original_record(self):
        block = {'blockhash': process.b58encode(bytes([1]) * 32),
                 'previousBlockhash': process.b58encode(bytes([2]) * 32), 'parentSlot': 99, 'blockTime': 3}
        response = {'jsonrpc': '2.0', 'id': 1, 'result': block}
        raw = json.dumps(response).encode()
        record = {'method': 'getBlock', 'params': [100, {'commitment': 'finalized'}], 'response': response,
                  'raw_response_base64': base64.b64encode(raw).decode(), 'raw_response_sha256': hashlib.sha256(raw).hexdigest()}
        snapshot = {'block': {'number_or_slot': 100, 'hash': block['blockhash'],
                              'parent_hash': block['previousBlockhash'], 'timestamp_ms': 3000}}
        error = urllib.error.HTTPError('https://witness.invalid', 500, 'unavailable', {}, None)
        with (patch.object(history, 'rpc_read', side_effect=[error, record]) as read,
              patch.object(history.time, 'sleep') as sleep):
            self.assertEqual(process.live_block_witness(snapshot, 'witness'),
                             {'slot': 100, 'hash': block['blockhash'], 'parent_slot': 99})
            self.assertEqual(read.call_count, 2)
            sleep.assert_called_once_with(1)
        corrupted = dict(record, raw_response_sha256='0' * 64)
        with patch.object(history, 'rpc_read', return_value=corrupted) as read:
            with self.assertRaisesRegex(VerificationError, 'rpc-raw-response-hash'):
                process.live_block_witness(snapshot, 'witness')
            read.assert_called_once()

    def test_history_deadline_reports_verified_partial_progress_without_passing(self):
        def online(slot):
            return {'snapshot': {'block': {'number_or_slot': slot}, 'writer_epoch': 1, 'canonical_epoch': 1}}

        initial, during, later = (online(slot) for slot in (100, 103, 105))
        initial_queue = dict(enabled=True, history_independent=True, historical_accounts_complete=False,
                             revoked=False, dataset={'genesis_hash': process.GENESIS}, dataset_hash='dataset',
                             canonical_revision=1, records=0, head={'slot': 103}, jobs=[{'next': 100, 'to': 102}])
        partial_queue = dict(initial_queue, records=1, archived_records=1, head={'slot': 105},
                             jobs=[{'next': 101}], covered_ranges=[{'from': 100, 'to': 100}],
                             source_status='PUBLIC_FINALIZED_TRANSACTIONS_ONLY', last_error='')
        opening = dict(archive_enabled=True, queue=initial_queue, runtime_error='', archive_error='')
        for revoked in (False, True):
            with self.subTest(revoked=revoked):
                observed = dict(opening, queue=dict(partial_queue, revoked=revoked), max_worker_share=0.15)
                responses = [{'http_status': 200, 'body': body} for body in (opening, observed, {'manifest': {}})]
                with (
                    patch.object(process, 'read_http', side_effect=responses),
                    patch.object(process, 'archive_prefix', return_value=[(None, b'', {'from': 100, 'to': 100})]),
                    patch.object(process, 'verify_archived_pages', return_value=[{'from': 100, 'to': 100}]) as verify,
                    patch.object(process.time, 'monotonic', side_effect=[0, 0, 180, 180, 180, 180]),
                ):
                    latest, report = process.observe_live_history(
                        'parser', 'token', initial, MagicMock(side_effect=[during, later]),
                        Path('/archive'), 'archive', 2, 'witness',
                    )
                self.assertEqual(latest, during if revoked else later)
                self.assertFalse(report['passed'])
                self.assertEqual(report['missing_slots'], 4)
                self.assertEqual(report['covered_slots'], 1)
                self.assertEqual(report['quote_error'], 'live-history-online-revoked' if revoked else None)
                self.assertEqual(verify.call_args.args[-2], 1)

    def test_verified_history_sources_counts_only_witnessed_pages_by_configured_source(self):
        urls = ['https://one.example', 'https://two.example/?key=example', 'https://idle.example']
        fingerprints = [hashlib.sha256(json.dumps(['public-solana-rpc-history-v1', url],
                                                separators=(',', ':')).encode()).hexdigest() for url in urls]
        pages = [
            {'from': 100, 'to': 102, 'rpc_source_fingerprint': fingerprints[1],
             'produced': [{'slot': 100, 'transactions': 0}, {'slot': 102, 'transactions': 4}]},
            {'from': 103, 'to': 103, 'rpc_source_fingerprint': fingerprints[0],
             'produced': [{'slot': 103, 'transactions': 2}]},
            {'from': 104, 'to': 104, 'rpc_source_fingerprint': fingerprints[1], 'produced': []},
        ]
        actual = process.verified_history_sources(urls, pages)
        self.assertEqual([row['configured_index'] for row in actual], [0, 1, 2])
        self.assertEqual([row['rpc_source_fingerprint'] for row in actual], fingerprints)
        self.assertEqual(
            [(row['pages'], row['covered_slots'], row['produced_slots'], row['transactions']) for row in actual],
            [(1, 1, 1, 2), (2, 4, 2, 4), (0, 0, 0, 0)],
        )
        self.assertNotIn(urls[1], json.dumps(actual))
        with self.assertRaisesRegex(VerificationError, 'live-history-archive-provider'):
            process.verified_history_sources(urls, [dict(pages[0], rpc_source_fingerprint='unknown')])

    def test_history_capacity_requires_a_full_window_and_verified_contiguous_progress(self):
        def online(slot):
            return {'snapshot': {'block': {'number_or_slot': slot}, 'writer_epoch': 1, 'canonical_epoch': 1}}

        initial, during, later = (online(slot) for slot in (100, 110, 112))
        initial_queue = dict(enabled=True, history_independent=True, historical_accounts_complete=False,
                             revoked=False, dataset={'genesis_hash': process.GENESIS}, dataset_hash='dataset',
                             canonical_revision=1, records=0, head={'slot': 100})
        opening = dict(archive_enabled=True, queue=initial_queue, runtime_error='', archive_error='',
                       max_worker_share=0.15)

        def observed(head, frontier, records, ranges):
            queue = dict(initial_queue, head={'slot': head}, jobs=[{'next': frontier}],
                         covered_ranges=ranges, records=records, archived_records=records,
                         source_status='PUBLIC_FINALIZED_TRANSACTIONS_ONLY', last_error='')
            return dict(opening, queue=queue)

        first = observed(110, 101, 1, [{'from': 100, 'to': 100}])
        for frontier, witnessed, reason in ((104, 103, None), (104, 101, 'VERIFIED_RATE_NOT_ABOVE_HEAD'),
                                            (102, 101, 'COMMITTED_RATE_NOT_ABOVE_HEAD'),
                                            (110, 109, 'BACKLOG_NOT_CONTINUOUS')):
            with self.subTest(frontier=frontier, witnessed=witnessed):
                final = observed(112, frontier, 2, [{'from': 100, 'to': frontier - 1}])
                receipt = {'manifest': {}}
                responses = [{'http_status': 200, 'body': body} for body in
                             (opening, first, final, receipt, receipt)]
                first_page = {'from': 100, 'to': 100}
                second_page = {'from': 101, 'to': witnessed}
                with (
                    patch.object(process, 'read_http', side_effect=responses),
                    patch.object(process, 'archive_prefix', return_value=[
                        (None, b'', first_page), (None, b'', second_page),
                    ]),
                    patch.object(process, 'verify_archived_pages', return_value=[first_page, second_page]),
                    patch.object(process.time, 'monotonic', side_effect=[0] * 5 + [30] * 4),
                    patch.object(process.time, 'sleep') as sleep,
                ):
                    latest, report = process.observe_live_history(
                        'parser', 'token', initial, MagicMock(side_effect=[during, later]),
                        Path('/archive'), 'archive', 2, 'witness', capacity_seconds=30,
                    )
                sleep.assert_called_once_with(1)
                self.assertEqual(latest, later)
                self.assertEqual(report['passed'], reason is None)
                self.assertEqual(report['capacity']['reason'], reason)
                self.assertEqual(report['capacity']['head_slots_advanced'], 2)
                self.assertEqual(report['capacity']['estimated_remaining_seconds'], 240 if reason is None else None)

    def test_failed_history_capacity_prints_the_report_and_exits_one(self):
        report = {'history_backfill': {'passed': False, 'capacity': {'passed': False}}}
        with (
            patch.object(sys, 'argv', ['acceptance', 'live-quote', '--bank-directory', '.',
                                      '--history-pages', '2', '--witness-endpoint', 'witness',
                                      '--history-endpoint', 'https://history.invalid', '--history-dedicated-rpc-pacing',
                                      '--history-capacity-seconds', '90', '--history-rpc-read-timeout-ms', '15000',
                                      '--history-capacity-backlog-slots', '150',
                                      '--history-parallel-pages', '16', '--history-archive-max-bytes', '335544320']),
            patch.object(process, 'run_live_quote', return_value=report) as run,
            patch('builtins.print') as output,
            self.assertRaises(SystemExit) as result,
        ):
            process.main()
        self.assertEqual(run.call_args.kwargs['history_capacity_seconds'], 90)
        self.assertEqual(run.call_args.kwargs['history_capacity_backlog_slots'], 150)
        self.assertEqual(run.call_args.kwargs['history_rpc_read_timeout_ms'], 15000)
        self.assertEqual(run.call_args.kwargs['history_parallel_pages'], 16)
        self.assertTrue(run.call_args.kwargs['history_dedicated_rpc_pacing'])
        self.assertEqual(run.call_args.kwargs['history_archive_max_bytes'], 335544320)
        self.assertEqual(result.exception.code, 1)
        self.assertEqual(json.loads(output.call_args.args[0]), report)

    def test_capacity_verifies_beyond_the_minimum_without_counting_post_window_pages(self):
        initial, during, later = (
            {'snapshot': {'block': {'number_or_slot': slot}, 'writer_epoch': 1, 'canonical_epoch': 1}}
            for slot in (100, 130, 150)
        )
        dataset = {'genesis_hash': process.GENESIS}
        queue = dict(enabled=True, history_independent=True, historical_accounts_complete=False,
                     revoked=False, dataset=dataset, dataset_hash='dataset', canonical_revision=1,
                     records=0, head={'slot': 100}, limits={'page_slots': 128})
        opening = dict(archive_enabled=True, queue=queue, runtime_error='', archive_error='',
                       max_worker_share=0.15)

        def observed(head, frontier, records, gaps=()):
            return dict(opening, queue=dict(
                queue, head={'slot': head}, records=records, archived_records=records,
                jobs=[{'next': frontier}], covered_ranges=[{'from': 100, 'to': frontier - 1}, *gaps],
                source_status='PUBLIC_FINALIZED_TRANSACTIONS_ONLY', last_error='',
            ))

        first = observed(130, 101, 1)
        final = observed(150, 127, 4, [{'from': 140, 'to': 142}])
        pages = [{'from': first, 'to': end} for first, end in ((100, 100), (101, 110), (111, 126), (127, 128))]

        def read(url, _token, _body=None):
            if url.endswith('/history-status'):
                return {'http_status': 200, 'body': next(samples)}
            self.assertFalse(url.endswith('/127/128'), 'page after the sampled frontier')
            return {'http_status': 200, 'body': {'manifest': {}}}

        def manifests(_root, _queue, _start, count):
            return [(None, b'', page) for page in pages[:count]]

        def verify(_root, _url, _receipt, _queue, _start, count, _endpoint, *, transaction_metadata):
            self.assertTrue(transaction_metadata)
            return pages[:count]

        samples = iter((opening, first, final))
        with (
            patch.object(process, 'read_http', side_effect=read),
            patch.object(process, 'archive_prefix', side_effect=manifests),
            patch.object(process, 'verify_archived_pages', side_effect=verify),
            patch.object(process.time, 'monotonic', side_effect=[0] * 5 + [30] * 10),
            patch.object(process.time, 'sleep'),
        ):
            _, report = process.observe_live_history(
                'parser', 'token', initial, MagicMock(side_effect=[during, later]),
                Path('/archive'), 'archive', 1, 'witness', capacity_seconds=30, transaction_metadata=True,
            )
        self.assertTrue(report['passed'])
        self.assertEqual(report['verified_pages'], pages[:3])
        self.assertEqual(report['capacity']['verified_contiguous_slots'], 26)

    def test_capacity_window_starts_when_the_intentionally_paused_worker_is_resumed(self):
        initial, during, later = (
            {'snapshot': {'block': {'number_or_slot': slot}, 'writer_epoch': 1, 'canonical_epoch': 1}}
            for slot in (100, 110, 125)
        )
        queue = dict(enabled=True, history_independent=True, historical_accounts_complete=False,
                     revoked=False, dataset={'genesis_hash': process.GENESIS}, dataset_hash='dataset',
                     canonical_revision=1, records=0, archived_records=0, paused=False, head={'slot': 100},
                     jobs=[{'next': 100}], covered_ranges=[], source_status='PUBLIC_FINALIZED_TRANSACTIONS_ONLY',
                     last_error='')
        samples = iter([queue, dict(queue, paused=True), dict(queue, paused=True, head={'slot': 110}),
                        dict(queue, paused=True, head={'slot': 120}), dict(queue, head={'slot': 120}),
                        dict(queue, head={'slot': 125})])
        clock = 0
        controls = []
        process_sample_times = []

        def sample_processes():
            process_sample_times.append(clock)
            return {'parser': {'cpu_seconds': clock / 3, 'rss_bytes': clock * 1024}}

        def read(_url, _token, body=None):
            if body is not None:
                controls.append((clock, body['paused']))
            return {'http_status': 200, 'body': dict(
                archive_enabled=True, queue=next(samples), runtime_error='', archive_error='', max_worker_share=0.15,
            )}

        def sleep(seconds):
            nonlocal clock
            self.assertEqual(seconds, 1)
            clock = 20 if clock == 0 else 50

        with (
            patch.object(process, 'read_http', side_effect=read),
            patch.object(process.time, 'monotonic', side_effect=lambda: clock),
            patch.object(process.time, 'sleep', side_effect=sleep),
        ):
            _, report = process.observe_live_history(
                'parser', 'token', initial, MagicMock(side_effect=[during, later]),
                Path('/archive'), 'archive', 1, 'witness', capacity_seconds=30, capacity_backlog_slots=20,
                sample_processes=sample_processes,
            )
        self.assertEqual(controls, [(0, True), (20, False)])
        self.assertEqual(report['capacity']['initial_backlog_slots'], 20)
        self.assertEqual(report['capacity']['elapsed_seconds'], 30)
        self.assertEqual(report['capacity']['head_slots_advanced'], 5)
        self.assertEqual(report['capacity']['reason'], 'COMMITTED_RATE_NOT_ABOVE_HEAD')
        self.assertEqual(process_sample_times, [20, 50])
        resources = report['capacity']['resources']
        self.assertEqual(resources['samples'], 2)
        self.assertEqual(resources['processes']['parser'], {
            'samples': 2, 'cpu_seconds': 10, 'mean_cpu_cores': 0.333, 'max_sampled_rss_bytes': 51200,
        })
        self.assertIsNone(resources['processes']['router']['cpu_seconds'])

    def test_capacity_reads_bsd_and_linux_process_counters(self):
        children = {'parser': SimpleNamespace(pid=12), 'router': SimpleNamespace(pid=34)}
        with patch.object(process.subprocess, 'run', return_value=SimpleNamespace(
                stdout=' 12 76:24.31 1000\n34 1-02:03:04 2048\n888 0:00 2000\n')) as ps:
            samples = process.sample_capacity_processes(children)
        self.assertEqual(samples, {
            'parser': {'cpu_seconds': 4584.31, 'rss_bytes': 1024000},
            'router': {'cpu_seconds': 93784.0, 'rss_bytes': 2097152},
        })
        self.assertEqual(ps.call_args.args[0][-2:], ['-p', '12,34'])
        self.assertEqual(ps.call_args.kwargs['timeout'], 1)
        missing_boundary = process.capacity_resources([(0, {}), (10, samples)])
        self.assertIsNone(missing_boundary['processes']['parser']['cpu_seconds'])
        self.assertEqual(missing_boundary['processes']['parser']['max_sampled_rss_bytes'], 1024000)

    def test_capacity_fingerprints_the_binary_and_detects_replacement(self):
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary) / 'parser'
            binary.write_bytes(b'optimized executable')
            expected = hashlib.sha256(binary.read_bytes()).hexdigest()
            self.assertEqual(process.capacity_binary(binary), {'sha256': expected, 'bytes': 20})
            original_hash = hashlib.file_digest

            def replace_binary(open_file, algorithm):
                replacement = binary.with_suffix('.new')
                replacement.write_bytes(b'changed')
                replacement.replace(binary)
                return original_hash(open_file, algorithm)

            with patch.object(process.hashlib, 'file_digest', side_effect=replace_binary):
                with self.assertRaisesRegex(VerificationError, 'capacity-binary-changed-during-hash'):
                    process.capacity_binary(binary)

    def test_archive_requires_conditional_authenticated_writes_with_the_exact_page_digest(self):
        with tempfile.TemporaryDirectory() as directory:
            with history.serve_archive(Path(directory), 'archive-key') as endpoint:
                address = urlsplit(endpoint)
                data = b'{"page":"raw"}'
                digest = hashlib.sha256(data).hexdigest()
                path = f'/solana-history/v1/{digest}/page.json'

                def exchange(method, body=None, **headers):
                    conn = HTTPConnection(address.hostname, address.port, timeout=3)
                    try:
                        conn.request(method, path, body=body, headers=headers)
                        reply = conn.getresponse()
                        return reply.status, reply.read()
                    finally:
                        conn.close()

                auth = {'Authorization': 'Bearer archive-key'}
                conditional = {**auth, 'If-None-Match': '*'}
                self.assertEqual(exchange('PUT', data)[0], 401)
                self.assertEqual(exchange('PUT', data, **auth)[0], 428)
                self.assertEqual(exchange('PUT', b'different', **conditional)[0], 400)
                self.assertEqual(exchange('PUT', data, **conditional)[0], 201)
                self.assertEqual(exchange('PUT', data, **conditional)[0], 412)
                self.assertEqual(exchange('GET', **auth), (200, data))

    def test_archive_enforces_its_configured_total_byte_quota(self):
        data = b'{}'
        digest = hashlib.sha256(data).hexdigest()
        with tempfile.TemporaryDirectory() as directory:
            with history.serve_archive(Path(directory), 'archive-key', max_bytes=len(data)) as endpoint:
                address = urlsplit(endpoint)
                headers = {'Authorization': 'Bearer archive-key', 'If-None-Match': '*'}
                for name, status in (('page', 201), ('manifest', 507)):
                    conn = HTTPConnection(address.hostname, address.port, timeout=3)
                    try:
                        conn.request('PUT', f'/solana-history/v1/{digest}/{name}.json', data, headers)
                        reply = conn.getresponse()
                        self.assertEqual(reply.status, status)
                        reply.read()
                    finally:
                        conn.close()

    def test_independent_witness_binds_slots_block_identity_and_signature_order(self):
        block = {'blockhash': 'block', 'previousBlockhash': 'parent', 'parentSlot': 98}
        head = {'blockhash': 'head', 'previousBlockhash': 'block', 'parentSlot': 100, 'blockTime': 3}
        signatures = ['signature1', 'signature2']
        responses = [
            ('full', dict(block, transactions=[{'transaction': {'signatures': [value]}} for value in signatures])),
            ('signatures', dict(block, signatures=signatures)),
        ]

        def envelope(result):
            return dict(jsonrpc='2.0', id=1, result=result)

        page = {'from': 99, 'to': 101, 'head': {'slot': 102, 'hash': 'head', 'parent_hash': 'block',
                                              'timestamp_ms': 3000},
                'produced': [{'slot': 100, 'hash': 'block', 'parent_slot': 98, 'parent_hash': 'parent'}],
                'raw': [{'method': 'getBlock', 'params': [100, {'transactionDetails': mode,
                                                               'commitment': 'finalized'}],
                         'response': base64.b64encode(json.dumps(envelope(result)).encode()).decode()}
                        for mode, result in responses]}
        expected = [{'slot': 100, 'hash': 'block', 'transactions': 2}]
        for listing, witnessed, error in (
                ([100], dict(block, signatures=signatures), None),
                ([99, 100], dict(block, signatures=signatures), 'enumeration'),
                ([100], dict(block, signatures=list(reversed(signatures))), 'signatures'),
                ([100], dict(block, signatures=signatures, parentSlot=97), 'block')):
            with self.subTest(error=error):
                replies = [{'response': envelope(value)} for value in (head, listing, witnessed)]
                with patch.object(history, 'rpc_read', side_effect=replies):
                    if error is None:
                        self.assertEqual(history.witness_page(page, 'witness'), expected)
                    else:
                        with self.assertRaisesRegex(VerificationError, 'live-history-witness-' + error):
                            history.witness_page(page, 'witness')

    def test_archive_receipt_is_bound_to_the_stored_manifest_and_page(self):
        dataset = {'genesis_hash': 'genesis'}
        page = dict(dataset=dataset, canonical_revision=1, historical_accounts_complete=False,
                    rpc_source_fingerprint='source-a',
                    verification='PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2',
                    **{'from': 100, 'to': 101})
        data = json.dumps(page).encode()
        page_sha = hashlib.sha256(data).hexdigest()
        manifest = dict(dataset=dataset, version=1, canonical_revision=1, page_bytes=len(data),
                        page_sha256=page_sha, **{'from': 100, 'to': 101})
        manifest_data = json.dumps(manifest).encode()
        origin = 'http://127.0.0.1:18000'
        archive = f'{origin}/solana-history/v1/{page_sha}'
        receipt = dict(manifest=manifest, manifest_sha256=hashlib.sha256(manifest_data).hexdigest(),
                       page_url=archive + '/page.json', manifest_url=archive + '/manifest.json')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            objects = root / page_sha
            objects.mkdir()
            (objects / 'page.json').write_bytes(data)
            (objects / 'manifest.json').write_bytes(manifest_data)
            queue = dict(dataset=dataset, canonical_revision=1, limits={'page_slots': 128})
            later = root / ('0' * 64)
            later.mkdir()
            (later / 'manifest.json').write_text(json.dumps(dict(manifest, **{'from': 103, 'to': 104})))
            self.assertEqual(len(history.archive_prefix(root, queue, 100, 2)), 1)
            with (patch.object(history, 'rpc_read', return_value={
                    'response': {'jsonrpc': '2.0', 'id': 1, 'result': 'genesis'}}),
                  patch.object(history, 'witness_page', return_value=[])):
                verified = history.verify_archived_pages(root, origin, lambda *_: receipt, queue, 100, 1, 'witness')
                self.assertEqual(verified[0]['sha256'], page_sha)
                self.assertEqual(verified[0]['manifest_sha256'], receipt['manifest_sha256'])
                self.assertEqual(verified[0]['canonical_revision'], 1)
                page['rpc_source_fingerprint'] = 'source-b'
                # A changed page must fail even if the receipt still carries the old digest.
                (objects / 'page.json').write_bytes(json.dumps(page).encode())
                with self.assertRaisesRegex(VerificationError, 'live-history-archive-receipt'):
                    history.verify_archived_pages(root, origin, lambda *_: receipt, queue, 100, 1, 'witness')


class ArchivedLiveInputTests(unittest.TestCase):
    def test_bundled_live_inputs_bind_all_pool_identities_and_cleanup(self):
        with (
            patch.object(bank, 'native_imports', side_effect=AssertionError('live quote loaded LiteSVM')),
            process.archived_live_bank_inputs() as inputs,
        ):
            directory = inputs['bank_directory']
            for label in process.DEFAULT_LABELS:
                with self.subTest(label=label):
                    _, protocol, _ = process.SPECS[label]
                    fixture = process.FixedBankRPC(label, clmm_window='nearest-three', **inputs)
                    self.assertEqual(process.pool_config(fixture)['protocol'], protocol)
                    with self.assertRaisesRegex(VerificationError, 'live-sourcebank-reference-hash'):
                        inputs['reference_reader'](dict(fixture.manifest['block'], sha256='0' * 64))
        self.assertFalse(directory.exists())


class RecapturedProcessTests(RecapturedBankTests):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.bank_directory = cls.catalog.parent / 'sourcebanks'
        for label in process.DEFAULT_LABELS:
            folder, _, _ = process.SPECS[label]
            member = Path(folder) / 'sourcebank.json'
            destination = cls.bank_directory / member
            destination.parent.mkdir(parents=True)
            destination.write_bytes(cls.snapshot_bytes(RECAPTURE / member))
        loader = patch.object(process, 'load_reference', bank.load_reference)
        loader.start()
        cls.addClassCleanup(loader.stop)

    @classmethod
    def fixed_bank(cls, label, **options):
        return process.FixedBankRPC(label, bank_directory=cls.bank_directory, catalog=cls.catalog, **options)


class FixedRPCTests(RecapturedProcessTests):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.fixture = cls.fixed_bank('clmm')

    def test_sourcebank_block_rejects_wrong_request_and_broken_ancestry(self):
        fixture = self.fixture
        original = bank.load_reference(fixture.manifest['block'])
        self.assertEqual(process.sourcebank_block(original, fixture.slot), fixture.block)

        for field, value in (
            ('method', 'getBlockTime'),
            ('params', [fixture.slot + 1, {'commitment': 'finalized'}]),
            ('params', [fixture.slot, {'commitment': 'confirmed'}]),
        ):
            with self.subTest(field=field, value=value):
                with self.assertRaisesRegex(VerificationError, 'fixed-bank-block-request'):
                    process.sourcebank_block(dict(original, **{field: value}), fixture.slot)

        record = copy.deepcopy(original)
        record['response']['result']['parentSlot'] = fixture.slot
        raw = json.dumps(record['response']).encode()
        record['raw_response_base64'] = base64.b64encode(raw).decode()
        record['raw_response_sha256'] = process.digest(raw)
        with self.assertRaisesRegex(VerificationError, 'fixed-bank-parent-slot'):
            process.sourcebank_block(record, fixture.slot)

    def test_real_loopback_http_serves_original_clock(self):
        f=self.fixture;server=f.serve()
        try:
            request={'jsonrpc':'2.0','id':7,'method':'getMultipleAccounts','params':[[process.CLOCK],{'encoding':'base64','commitment':'finalized'}]}
            with urllib.request.urlopen(urllib.request.Request(f'http://127.0.0.1:{server.server_port}',data=json.dumps(request).encode(),headers={'Content-Type':'application/json'}),timeout=3) as response:body=json.load(response)
            self.assertEqual(body['id'],7);self.assertEqual(body['result']['value'],[f.accounts[process.CLOCK]])
        finally:server.shutdown();server.server_close()

    def test_clock_and_account_bytes_are_never_refreshed(self):
        f=self.fixture;ids=[process.CLOCK,f.manifest['catalog_row']['upgrade']['programdata']]
        a=f.dispatch('getMultipleAccounts',[ids,{'encoding':'base64','commitment':'finalized'}])
        b=f.dispatch('getMultipleAccounts',[ids,{'encoding':'base64','commitment':'finalized'}])
        self.assertEqual(a,b);self.assertEqual(a['context']['slot'],f.slot)
        self.assertEqual(a['value'],[f.accounts[x] for x in ids])

    def test_caller_mutation_cannot_modify_captured_account(self):
        f=self.fixture;ids=[process.CLOCK];r=f.dispatch('getMultipleAccounts',[ids,{'encoding':'base64','commitment':'finalized'}]);r['value'][0]['data'][0]=''
        self.assertNotEqual(f.accounts[process.CLOCK]['data'][0],'')

    def test_uncaptured_account_cannot_be_synthesized(self):
        with self.assertRaises(VerificationError):self.fixture.dispatch('getMultipleAccounts',[['11111111111111111111111111111111'],{'encoding':'base64','commitment':'finalized'}])

    def test_other_slot_cannot_use_captured_blockhash(self):
        with self.assertRaises(VerificationError):self.fixture.dispatch('getBlock',[self.fixture.slot+1,{'commitment':'finalized'}])

    def test_blockhash_and_genesis_are_original(self):
        f=self.fixture;self.assertEqual(f.dispatch('getBlock',[f.slot,{'commitment':'finalized'}]),f.block)
        self.assertEqual(f.dispatch('getGenesisHash',[]),process.GENESIS)

    def test_transactions_cannot_be_submitted(self):
        with self.assertRaises(VerificationError):self.fixture.dispatch('sendTransaction',['x'])

    def test_min_context_slot_is_only_a_lower_bound(self):
        f=self.fixture
        with self.assertRaises(VerificationError):f.dispatch('getMultipleAccounts',[[process.CLOCK],{'encoding':'base64','commitment':'finalized','minContextSlot':f.slot+1}])

class ProcessConfigTests(RecapturedProcessTests):
    def test_normal_binary_is_executed_at_original_project_path(self):
        with tempfile.TemporaryDirectory(prefix='binary-pin-test-') as directory:
            original=Path(sys.executable).resolve();command_path,record=process.pin_binary(original,Path(directory))
            self.assertEqual(command_path,original)
            self.assertEqual(record['sha256'],process.digest(original.read_bytes()))

    def test_configs_select_normal_rpc_parser_and_normal_router(self):
        f=self.fixed_bank('cpmm');cfg=process.make_configs(f,Path('/tmp/unused-r01-config'), 'http://127.0.0.1:9000',9001,9002,'r01-local-auth-token-with-32-characters')
        self.assertEqual(cfg['parser']['service']['mode'],'rpc');self.assertEqual(cfg['parser']['service']['name'],'chain-parser-rust')
        self.assertEqual(cfg['router']['journal']['source_auth_tokens'],{'http://127.0.0.1:9001':'r01-local-auth-token-with-32-characters'});self.assertEqual(cfg['router']['service']['name'],'dex-router');self.assertEqual(cfg['parser']['chains'][0]['genesis_hash'],process.GENESIS)
        self.assertEqual(cfg['parser']['chains'][0]['key'],'solana:mainnet-beta');self.assertEqual(cfg['router']['journal']['source_urls'],['http://127.0.0.1:9001'])

    def test_freshness_policy_is_explicit_without_altering_clock(self):
        f=self.fixed_bank('orca');before=copy.deepcopy(f.accounts[process.CLOCK]);cfg=process.make_configs(f,Path('/tmp/unused-r01-config'),'http://127.0.0.1:9000',9001,9002,'r01-local-auth-token-with-32-characters')
        self.assertEqual(cfg['parser']['startup']['max_baseline_age_ms'],315360000000)
        self.assertEqual(cfg['router']['routing']['max_state_age_ms'],315360000000);self.assertEqual(f.accounts[process.CLOCK],before)

    def test_upgradeable_token_owner_is_preserved_and_elf_pin_is_explicit(self):
        f=self.fixed_bank('cpmm');p=process.pool_config(f);identity=f.token_identity()
        self.assertEqual(identity['owner'],process.LOADER);self.assertEqual(p['raydium_cpmm']['expected_token_program_code_sha256'],identity['payload_sha256'])
        self.assertNotEqual(identity['payload_sha256'],identity['program_account_sha256'])

def specimen(fixture, native):
    gross=native['cases'][1]['net_recipient_raw_delta'];minimum=gross*9950//10000
    edge={'protocol':process.SPECS[fixture.label][1],'pool_id':fixture.manifest['pool']['pool'],'zero_for_one':True,'to':fixture.manifest['pool']['mint_b']}
    path={'amount_in':'1000000','amount_out':str(gross),'edges':[edge],'tokens':[process.WSOL,fixture.manifest['pool']['mint_b']]}
    route={'path':path,'amount_in':'1000000','amount_out':str(gross)}
    plan={'context':{'chain_key':process.CHAIN,'caller':native['payer'],'recipient':native['recipient'],'sell_token':process.WSOL,'buy_token':fixture.manifest['pool']['mint_b'],'slippage_bps':50,'deadline_ms':2000000000000},'snapshot':{'block':{'chain_key':process.CHAIN,'number_or_slot':fixture.slot,'hash':fixture.block['blockhash']}},'allocation':{'sell_amount':'1000000','gross_buy_amount':str(gross),'net_buy_amount':str(gross),'refund':'0','routes':[route]},'min_buy_amount':str(minimum),'economic_policy_hash':'unit-test-policy'}
    plan['plan_hash']=process.plan_hash(plan)
    quote={'quoteId':'unit-only-not-a-normal-process-quote','planHash':plan['plan_hash'],'snapshotRef':plan['snapshot'],'grossBuyAmount':str(gross),'minBuyAmount':str(minimum),'netBuyAmountEstimate':None,'costs':{'unavailableReason':'CHAIN_FEE_MODEL_NOT_IMPLEMENTED'},'consumedIn':'1000000','refund':'0','routes':[route]}
    return quote,{'quote':copy.deepcopy(quote),'execution_plan':plan,'expired':False,'snapshot_valid':True},native

class UpgradeConfigTests(RecapturedProcessTests):
    def test_actual_upgrade_mode_is_explicit_for_each_protocol(self):
        for label in ['cpmm','clmm','orca']:
            with self.subTest(protocol=label):
                fixture=self.fixed_bank(label);identity=fixture.token_identity();config=process.pool_config(fixture)
                nested=config[process.SPECS[label][2]]
                self.assertEqual(nested['token_program_upgrade'],{'programdata':identity['programdata'],'deployed_slot':identity['upgrade_slot']})
                self.assertEqual(nested['expected_token_program_code_sha256'],identity['payload_sha256'])

    def test_declared_token_programdata_owner_is_not_trusted_by_generator(self):
        fixture=self.fixed_bank('cpmm');pd=fixture.token_identity()['programdata']
        fixture.accounts[pd]['owner']=process.TOKEN
        with self.assertRaises(VerificationError):fixture.token_identity()

    def test_immutable_mode_does_not_invent_upgrade_configuration(self):
        fixture=self.fixed_bank('cpmm')
        with patch.object(fixture,'token_identity',return_value={'programdata':None,'payload_sha256':'0'*64}):
            config=process.pool_config(fixture)
        self.assertNotIn('token_program_upgrade',config['raydium_cpmm'])

class ClmmWindowTests(RecapturedProcessTests):
    def test_default_preserves_full_captured_config(self):
        f=self.fixed_bank('clmm')
        self.assertEqual(f.clmm_window,'full-captured')
        self.assertEqual(process.pool_config(f)['raydium_clmm']['tick_array_starts'],
                         sorted(t['start'] for t in f.manifest['extras']['tick_arrays']))

    def test_nearest_three_uses_negative_floor_and_original_superset(self):
        full=self.fixed_bank('clmm');f=self.fixed_bank('clmm',clmm_window='nearest-three')
        before=copy.deepcopy(f.accounts);manifest=copy.deepcopy(f.manifest)
        declaration=process.tick_window_declaration(f)
        self.assertEqual(declaration['declared_starts'],[-26640, -26580, -26520])
        self.assertEqual(declaration['tick_lower_inclusive'],-26640)
        self.assertEqual(declaration['tick_upper_exclusive'],-26460)
        self.assertEqual(declaration['input_amount'],1000000)
        self.assertEqual(len(declaration['captured_arrays']),7)
        self.assertEqual(len(declaration['declared_arrays']),3)
        self.assertEqual(process.pool_config(f)['raydium_clmm']['tick_array_starts'],declaration['declared_starts'])
        self.assertEqual(f.accounts,before);self.assertEqual(f.accounts,full.accounts);self.assertEqual(f.manifest,manifest)
        self.assertNotEqual(declaration['declaration_sha256'],process.tick_window_declaration(full)['declaration_sha256'])
        self.assertFalse(declaration['whole_pool_or_all_inputs_claimed'])

    def test_missing_selected_array_cannot_be_synthesized_or_widened(self):
        f=self.fixed_bank('clmm',clmm_window='nearest-three')
        selected=next(t for t in f.manifest['extras']['tick_arrays'] if t['start']==-26640)
        del f.accounts[selected['address']]
        with self.assertRaises(VerificationError):process.pool_config(f)

    def test_duplicate_captured_start_is_rejected(self):
        f=self.fixed_bank('clmm',clmm_window='nearest-three')
        f.manifest['extras']['tick_arrays'].append(copy.deepcopy(f.manifest['extras']['tick_arrays'][0]))
        with self.assertRaises(VerificationError):process.tick_window_declaration(f)

    def test_unknown_window_rejected(self):
        with self.assertRaises(VerificationError):self.fixed_bank('clmm',clmm_window='automatic')

    def test_clmm_option_does_not_change_other_protocols(self):
        for label in ['cpmm','orca']:
            full=self.fixed_bank(label);f=self.fixed_bank(label,clmm_window='nearest-three')
            self.assertEqual(process.pool_config(f),process.pool_config(full))
            self.assertEqual(process.tick_window_declaration(f)['effective_clmm_window'],'not-applicable')

    def test_actual_scope_hash_is_not_replaced_by_window_declaration_hash(self):
        f=self.fixed_bank('clmm',clmm_window='nearest-three')
        d=process.tick_window_declaration(f)
        scope=process.digest(json.dumps([f.manifest['pool']['pool']],separators=(',',':')).encode())
        baseline={'reference':{'scope_hash':scope},'pools':[{'pool_id':f.manifest['pool']['pool'],'raydium_clmm':{'tick_arrays':[
            {'start_tick_index':t['start'],'address':t['address']} for t in d['declared_arrays']]}}]}
        observed=process.observe_window_scope(f,baseline,{'snapshotRef':{'scope_hash':scope}})
        self.assertEqual(observed['parser_scope_hash'],scope);self.assertEqual(observed['quote_scope_hash'],scope)
        self.assertFalse(observed['production_scope_hash_includes_tick_window'])
        self.assertEqual(observed['declaration_sha256'],d['declaration_sha256'])
        baseline['pools'][0]['raydium_clmm']['tick_arrays'].pop()
        with self.assertRaises(VerificationError):process.observe_window_scope(f,baseline)

    def test_wrong_quote_scope_is_rejected_even_if_window_matches(self):
        f=self.fixed_bank('cpmm');scope=process.digest(json.dumps([f.manifest['pool']['pool']],separators=(',',':')).encode())
        baseline={'reference':{'scope_hash':scope},'pools':[{'pool_id':f.manifest['pool']['pool']}]}
        with self.assertRaises(VerificationError):process.observe_window_scope(f,baseline,{'snapshotRef':{'scope_hash':'0'*64}})

class DifferentialTests(unittest.TestCase):
    def test_one_atom_pool_gross_difference_is_failure(self):
        q={'grossBuyAmount':'100','netBuyAmountEstimate':None,'consumedIn':'1000000','refund':'0'}
        r=process.compare_quote(q,{'pool_gross':101,'recipient_token_delta':101});self.assertFalse(r['r01_pool_gross_verified'])

    def test_after_chain_fees_unavailable_does_not_block_r01_pool_math(self):
        q={'grossBuyAmount':'100','netBuyAmountEstimate':None,'costs':{'unavailableReason':'CHAIN_FEE_MODEL_NOT_IMPLEMENTED'},'consumedIn':'1000000','refund':'0'}
        r=process.compare_quote(q,{'pool_gross':100,'recipient_token_delta':100})
        self.assertTrue(r['r01_pool_gross_verified']);self.assertIsNone(r['quantities']['after_chain_fees']['value'])
        self.assertEqual(r['quantities']['after_chain_fees']['quantity_basis'],'after_chain_fees_unavailable')
        self.assertNotIn('full_gross_and_net_differential_verified',r)

    def test_gas_net_is_not_compared_with_recipient_token_delta(self):
        r=process.compare_quote({'grossBuyAmount':'100','netBuyAmountEstimate':'99','consumedIn':'1000000','refund':'0'},{'pool_gross':100,'recipient_token_delta':100})
        self.assertTrue(r['r01_pool_gross_verified']);self.assertEqual(r['quantities']['after_chain_fees']['value'],99)
        self.assertIsNone(r['quantities']['after_chain_fees']['reference_value'])

    def test_pool_gross_and_recipient_delta_use_distinct_quantities(self):
        r=process.compare_quote({'grossBuyAmount':'100','netBuyAmountEstimate':None,'consumedIn':'1000000','refund':'0'},{'pool_gross':100,'recipient_token_delta':97})
        self.assertTrue(r['r01_pool_gross_verified']);self.assertEqual(r['quantities']['recipient_token_delta']['reference_value'],97)
        self.assertIsNone(r['quantities']['recipient_token_delta']['router_selected_replay_value'])

    def test_matching_quote_requires_full_input_consumption(self):
        with self.assertRaises(VerificationError):process.compare_quote({'grossBuyAmount':'100','netBuyAmountEstimate':None,'consumedIn':'999999','refund':'1'},{'pool_gross':100,'recipient_token_delta':100})

class QuoteGridTests(unittest.TestCase):
    def setUp(self):
        self.pool = {'pool': 'P', 'mint_a': 'A', 'mint_b': 'B'}
        self.fixture = SimpleNamespace(label='cpmm', manifest={'pool': self.pool, 'catalog_row': {'address': 'SBF'}}, slot=9,
                                       block={'blockhash': 'H', 'previousBlockhash': 'G', 'blockTime': 10})
        self.protocol = process.SPECS['cpmm'][1]
        self.reference = {'block': {'chain_key': process.CHAIN, 'number_or_slot': 9, 'hash': 'H',
                                    'parent_hash': 'G', 'timestamp_ms': 10000}}
        self.status = {'quote_view_id': process.canonical_json_digest(self.reference), 'graph_version': 1}
        self.baseline = {'reference': self.reference, 'pools': [{'pool_id': 'P', 'token0': 'A', 'token1': 'B',
                                                               'protocol': self.protocol, 'adapter_version': 'v1'}]}
        self.native = {'controlled_net_recipient_verified': True,
                       'cases': [{}, {'required_input_raw': 123, 'net_recipient_raw_delta': 15000}]}
        self.rows = {'address_free_quotes': [self.row(direction, False) for direction in (True, False)],
                     'address_free_exact_out_quotes': [self.row(direction, True) for direction in (True, False)]}

    @staticmethod
    def http(body):
        raw = json.dumps(body).encode()
        return {'http_status': 200, 'body': body, 'body_sha256': process.digest(raw),
                'raw_body_base64': base64.b64encode(raw).decode()}

    def row(self, direction, exact_out):
        request = process.quote_grid_request(self.pool, direction, exact_out)
        sold = '123' if exact_out else '1000000'
        path = {'tokens': [request['sellToken'], request['buyToken']], 'amount_in': sold, 'amount_out': '15000',
                'edges': [{'pool_id': 'P', 'protocol': self.protocol, 'zero_for_one': direction, 'to': request['buyToken']}]}
        q = dict(request, estimateOnly=True, snapshotRef=copy.deepcopy(self.reference), refund='0', grossBuyAmount='15000')
        q.update(quoteViewId=self.status['quote_view_id'], graphVersion=self.status['graph_version'])
        q['protocolViewIds'] = {self.protocol + '@v1': 'a' * 64}
        q['verification'] = {'level': 'INDICATIVE', 'success': False, 'reason': 'AMOUNT_ESTIMATE'}
        if exact_out:
            hop = dict(poolId='P', tokenIn=request['sellToken'], tokenOut=request['buyToken'],
                       amountIn=sold, amountDelivered='15000', inputUnit='token-atom', outputUnit='token-atom')
            q.update(requiredSellAmount=sold, minBuyAmount='15000', outputSurplus='0', intermediateSurplus={},
                     inputBudget='1000000', unusedInputBudget='999877',
                     routeSettlements=[dict(routeIndex=0, hops=[hop], targetOutput='15000', outputSurplus='0')],
                     routes=[dict(path, amounts=[sold, '15000'], factory='SBF')])
            return {'request': request, 'response': self.http(q), 'native_amount_in': 123}
        q.update(consumedIn=sold, routes=[{'path': path, 'amount_in': sold, 'amount_out': '15000'}])
        return {'request': request, 'response': self.http(q), 'native_amount_out': 15000}

    def verify(self, records):
        with patch.object(process, 'run_native', return_value=self.native) as replay:
            process.quote_grid_rows(self.fixture, self.baseline, self.native, None, status=self.status,
                                    bound_grid=False, recorded=records)
            self.assertEqual([(call.kwargs['a_to_b'], call.kwargs['exact_out']) for call in replay.call_args_list],
                             [(False, None), (True, 15000), (False, 15000)])

    def test_exact_out_first_calls_both_directions_before_exact_in(self):
        groups = ('address_free_exact_out_quotes', 'address_free_quotes')
        rows = [row for key in groups for row in self.rows[key]]
        http = MagicMock(side_effect=[row['response'] for row in rows])
        with patch.object(process, 'run_native', return_value=self.native):
            grid = process.quote_grid_rows(self.fixture, self.baseline, self.native, None, status=self.status,
                                           bound_grid=False, router_url='router', quote_http=http, exact_out_first=True)
        self.assertEqual(tuple(grid), groups)
        self.assertEqual([call.args[2] for call in http.call_args_list], [row['request'] for row in rows])
        self.assertEqual([call.args[0] for call in http.call_args_list],
                         ['router/v1/quote-exact-out'] * 2 + ['router/v1/quote'] * 2)

    def test_shared_bank_reuses_only_local_native_executions(self):
        import shared_solana_case as shared

        responses = [r['response'] for group in self.rows.values() for r in group]
        with patch.object(process, 'run_native', return_value=self.native) as execute, \
                patch('solana_bound_grid.check_bound_cell') as bound:
            lookup = shared._startup_native(self.fixture, shared.CATALOG)
            self.assertEqual([(c.kwargs['a_to_b'], c.kwargs['exact_out']) for c in execute.call_args_list],
                             [(False, None), (True, 15000), (False, 15000)])
            request = self.rows['address_free_quotes'][1]['request']
            for fixture, req in [(copy.deepcopy(self.fixture), request), (self.fixture, dict(request, sellAmount='1'))]:
                with self.assertRaisesRegex(VerificationError, 'shared-solana-native-case'):
                    lookup(fixture, shared.CATALOG, req)

            def wave(replies, number=None):
                return process.quote_grid_rows(self.fixture, self.baseline, self.native, shared.CATALOG,
                                               status=self.status, bound_grid=True, profile='solana_joint',
                                               router_url='router', quote_http=MagicMock(side_effect=replies),
                                               startup_native=lookup, forward_elapsed_ns=7, wave=number)

            first = wave(responses)
            second = wave(responses)
            self.assertEqual(bound.call_count, 8)
            for group in first:
                for a, b in zip(first[group], second[group]):
                    self.assertEqual(a['native_startup_elapsed_ns'], b['native_startup_elapsed_ns'])
                    self.assertNotIn('native_elapsed_ns', b)
            distinct = wave(responses, 17)
            varied = [row['request'] for group in distinct.values() for row in group]
            self.assertEqual(varied, [dict(row['request'], slippageBps=17)
                                      for group in first.values() for row in group])
            self.assertEqual([c.args[2] for c in bound.call_args_list[-4:]], varied)
            with self.assertRaisesRegex(VerificationError, 'grid-wave-scope'):
                process.quote_grid_rows(self.fixture, self.baseline, self.native, shared.CATALOG,
                                        status=self.status, bound_grid=False, recorded=self.rows, wave=17)
            for change in [dict(quoteViewId='bad'), dict(grossBuyAmount='14999')]:
                bad = self.http(dict(responses[1]['body'], **change))
                with self.assertRaises(VerificationError):
                    wave([responses[0], bad])
            bound.side_effect = VerificationError('bound-mismatch')
            with self.assertRaisesRegex(VerificationError, 'bound-mismatch'):
                wave(responses)
            self.assertEqual(execute.call_count, 3)

    def test_rechecks_raw_http_inventory_and_native_execution(self):
        self.verify(self.rows)
        for change in (lambda pair: pair.pop(), lambda pair: pair.reverse(),
                       lambda pair: pair[0]['request'].update(caller='extra'),
                       lambda pair: pair[1].update(native_amount_out=14999),
                       lambda pair: pair[0]['response']['body'].update(estimateOnly=False),
                       lambda pair: pair[0].update(bound={})):
            rows = copy.deepcopy(self.rows)
            change(rows['address_free_quotes'])
            with self.assertRaises(VerificationError):
                self.verify(rows)

    def test_rehashed_wrong_bank_pool_direction_or_atom_fails(self):
        rows = copy.deepcopy(self.rows)
        row = rows['address_free_quotes'][0]
        body = row['response']['body']
        body['routes'][0]['amount_out'] = '14999'
        row['response'] = self.http(body)
        with self.assertRaises(VerificationError):
            self.verify(rows)
        for change in (lambda q: q['snapshotRef']['block'].update(hash='X'),
                       lambda q: q.update(quoteViewId='f' * 64),
                       lambda q: q.update(graphVersion=2),
                       lambda q: q.update(protocolViewIds={self.protocol + '@v1': 'b' * 64}),
                       lambda q: q.update(protocolViewIds={self.protocol + '@v2': 'a' * 64}),
                       lambda q: q['routes'][0]['edges'][0].update(pool_id='Q'),
                       lambda q: q['routes'][0]['edges'][0].update(zero_for_one=True),
                       lambda q: q['routes'][0]['tokens'].reverse(),
                       lambda q: q['routes'][0].update(amounts=['124', '15000']),
                       lambda q: q['routes'][0].update(factory='OTHER'),
                       lambda q: q['routeSettlements'][0]['hops'][0].update(amountDelivered='15001'),
                       lambda q: q.update(inputBudget='999999'),
                       lambda q: q.update(unusedInputBudget='999878'),
                       lambda q: q.update(intermediateSurplus={'B': '1'}),
                       lambda q: q.update(requiredSellAmount='124'),
                       lambda q: q.update(grossBuyAmount='15001')):
            rows = copy.deepcopy(self.rows)
            row = rows['address_free_exact_out_quotes'][1]
            body = row['response']['body']
            change(body)
            row['response'] = self.http(body)
            with self.assertRaises(VerificationError):
                self.verify(rows)
        self.status['quote_view_id'] = 'f' * 64
        with self.assertRaisesRegex(VerificationError, 'router-view'):
            self.verify(self.rows)
        self.baseline['reference']['block']['timestamp_ms'] += 1
        self.status['quote_view_id'] = process.canonical_json_digest(self.reference)
        with self.assertRaisesRegex(VerificationError, 'fixed-block'):
            self.verify(self.rows)


class BinaryFreezeTests(unittest.TestCase):
    def test_three_cases_must_use_the_same_normal_binary_pair(self):
        case={'binaries':{'parser':{'sha256':'a'*64},'router':{'sha256':'b'*64}},'binary_source_changed_during_case':{'parser':False,'router':False}}
        self.assertTrue(process.same_binary_freeze([case,copy.deepcopy(case),copy.deepcopy(case)]))
        other=copy.deepcopy(case);other['binaries']['parser']['sha256']='c'*64
        self.assertFalse(process.same_binary_freeze([case,other]))

    def test_missing_or_inflight_changed_binary_cannot_pass(self):
        self.assertFalse(process.same_binary_freeze([{}]))
        case={'binaries':{'parser':{'sha256':'a'*64},'router':{'sha256':'b'*64}},'binary_source_changed_during_case':{'parser':True,'router':False}}
        self.assertFalse(process.same_binary_freeze([case]))

class RouterPlanTests(RecapturedProcessTests):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.fixture = cls.fixed_bank('cpmm')

    def specimen(self):
        return specimen(self.fixture, self.recaptured('cpmm-native-execution.json'))

    def test_router_status_uses_snapshot_ref_and_ready(self):
        q,e,n=self.specimen();reference=e['execution_plan']['snapshot']
        self.assertTrue(process.router_scope_ready({'http_status':200,'body':{'ready':True,'snapshot_ref':reference}},reference))
        self.assertFalse(process.router_scope_ready({'http_status':200,'body':{'ready':False,'snapshot_ref':reference}},reference))
        self.assertFalse(process.router_scope_ready({'http_status':200,'body':{'ready':True,'snapshot_ref':{}}},reference))

    def test_single_pool_selected_amount_and_minimum_are_bound(self):
        q,e,n=self.specimen();s=process.selected_plan_quantities(q,e,self.fixture,n)
        self.assertEqual(s['amount_in'],1000000);self.assertEqual(s['minimum_amount_out'],int(q['minBuyAmount']))
        self.assertFalse(s['production_instruction_provided'])
        self.assertEqual(s['optimizer_after_route_activation_cost']['quantity_basis'],'after_configured_route_activation_cost')
        self.assertFalse(s['optimizer_after_route_activation_cost']['used_as_chain_fee_net'])

    def test_minimum_cannot_be_changed_to_one(self):
        q,e,n=self.specimen();e['execution_plan']['min_buy_amount']='1'
        with self.assertRaises(VerificationError):process.selected_plan_quantities(q,e,self.fixture,n)

    def test_rehashed_wrong_slippage_floor_is_rejected(self):
        q,e,n=self.specimen();p=e['execution_plan'];p['min_buy_amount']=str(int(p['min_buy_amount'])+1);p['plan_hash']=process.plan_hash(p);q['planHash']=p['plan_hash'];q['minBuyAmount']=p['min_buy_amount'];e['quote']=copy.deepcopy(q)
        with self.assertRaises(VerificationError):process.selected_plan_quantities(q,e,self.fixture,n)

    def test_other_bank_is_not_silently_rebound(self):
        q,e,n=self.specimen();p=e['execution_plan'];p['snapshot']['block']['hash']='other';p['plan_hash']=process.plan_hash(p);q['planHash']=p['plan_hash'];e['quote']=copy.deepcopy(q)
        with self.assertRaises(VerificationError):process.selected_plan_quantities(q,e,self.fixture,n)

    def test_split_or_multi_hop_requires_separate_support(self):
        q,e,n=self.specimen();p=e['execution_plan'];p['allocation']['routes'].append(copy.deepcopy(p['allocation']['routes'][0]));p['plan_hash']=process.plan_hash(p);q['routes']=p['allocation']['routes'];q['planHash']=p['plan_hash'];e['quote']=copy.deepcopy(q)
        with self.assertRaises(VerificationError):process.selected_plan_quantities(q,e,self.fixture,n)

    def test_pool_selection_and_recipient_cannot_be_swapped(self):
        q,e,n=self.specimen();p=e['execution_plan'];p['context']['recipient']=n['payer'];p['plan_hash']=process.plan_hash(p);q['planHash']=p['plan_hash'];e['quote']=copy.deepcopy(q)
        with self.assertRaises(VerificationError):process.selected_plan_quantities(q,e,self.fixture,n)

class RecordedProcessTests(RecapturedProcessTests):
    @classmethod
    def load_record(cls, label, original_path):
        output = os.environ.get('XONE_SOLANA_PROCESS_RESULTS')
        cls.bank_inputs = {}
        if output:
            super().setUpClass()
            member = f'{label}-native-execution.json'
            (cls.bank_directory / member).write_bytes(cls.snapshot_bytes(RECAPTURE / member))
            cls.bank_inputs = {'bank_directory': cls.bank_directory, 'catalog': cls.catalog}
            path = Path(output) / label / 'result.json'
        else:
            path = process.ROOT / 'integration/artifacts/local' / original_path / label / 'result.json'
            if not path.is_file():
                raise unittest.SkipTest(f'actual normal {label} process observation required')
        cls.record = json.loads(path.read_text())

    def verify_record(self, record):
        return process.verify_recorded_case(record, **self.bank_inputs)


class RecordedNormalPlanTests(RecordedProcessTests):
    @classmethod
    def setUpClass(cls):
        cls.load_record('cpmm', 'r01-solana-process-token-upgrade-v2')

    def test_actual_cached_plan_and_native_quantity_replay_are_independently_rechecked(self):
        result=self.verify_record(self.record)
        self.assertTrue(result['r01_pool_gross_verified']);self.assertTrue(result['selected_plan_recipient_token_delta_verified'])
        self.assertIsNone(result['after_chain_fees']['value']);self.assertFalse(result['normal_process_reexecuted'])

    def test_success_flags_cannot_replace_missing_real_quote(self):
        record=copy.deepcopy(self.record);record['normal_quote_response']['http_status']=503
        record['r01_pool_gross_verified']=True;record['selected_plan_recipient_token_delta_verified']=True
        with self.assertRaises(VerificationError):self.verify_record(record)

    def test_tampered_selected_instruction_is_rejected(self):
        record=copy.deepcopy(self.record)
        record['selected_plan_quantity_replay']['execution']['cases'][1]['instruction_data_base64']='AA=='
        with self.assertRaises(VerificationError):self.verify_record(record)

class RecordedWindowTests(RecordedProcessTests):
    @classmethod
    def setUpClass(cls):
        cls.load_record('clmm', 'r01-solana-process-bounded-window-v4')

    def test_actual_bounded_plan_and_all_original_bytes_replay(self):
        result=self.verify_record(self.record)
        self.assertTrue(result['r01_pool_gross_verified']);self.assertTrue(result['selected_plan_recipient_token_delta_verified'])
        expected = [-26640, -26580, -26520] if self.bank_inputs else [-24180, -24120, -24060]
        self.assertEqual(result['tick_window']['declared_starts'], expected)
        self.assertFalse(result['normal_process_reexecuted'])

    def test_bounded_quote_cannot_be_relabelled_as_full_scope(self):
        record=copy.deepcopy(self.record);record['tick_window']['requested_clmm_window']='full-captured'
        with self.assertRaises(VerificationError):self.verify_record(record)

    def test_rehashed_full_declaration_cannot_replace_actual_decoded_three(self):
        record=copy.deepcopy(self.record);record['tick_window']=process.tick_window_declaration(process.FixedBankRPC('clmm', **self.bank_inputs))
        with self.assertRaises(VerificationError):self.verify_record(record)

    def test_window_hash_cannot_replace_observed_production_scope_hash(self):
        record=copy.deepcopy(self.record)
        record['window_scope_observation']['parser_scope_hash']=record['tick_window']['declaration_sha256']
        with self.assertRaises(VerificationError):self.verify_record(record)

if __name__=='__main__':unittest.main()
