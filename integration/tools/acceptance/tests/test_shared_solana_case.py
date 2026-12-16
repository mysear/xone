"""Shared Router timing, view continuity, and search commitment boundaries."""
from email.message import Message
from io import BytesIO
from pathlib import Path
import sys
from threading import Lock
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import grid_commitment as commitment
import shared_solana_case as shared
from shared_solana_case import bank
from solana_bound_grid import _verify_cached_quote, check_bound_cell


class SearchProfileTests(unittest.TestCase):
    def setUp(self):
        # A minimal /192 policy isolates timeout normalization from newer revisions.
        self.base = dict(maxHops=1, maxCandidates=8, maxExpansions=8, maxPoolsPerHop=2,
                         maxSplits=1, quoteTimeoutMs=10000,
                         sharedV2DagIntegerSearch=dict(maxOrderAtoms=32, maxReplays=64))
        pin = patch.object(commitment, 'PROCESS_LIMITS', commitment._hash(self.base))
        pin.start()
        self.addCleanup(pin.stop)
        self.req = dict(chainKey=bank.CHAIN, kind='EXACT_IN')

    def quote(self, timeout):
        version = 'quote-search-policy/192'
        limits = dict(self.base, policyVersion=version, quoteTimeoutMs=timeout)
        strategy = 'FORWARD_TOKEN_BEAM_V36'
        search = commitment._hash(dict(version=version, economicPolicyHash='policy', limits=limits,
                                       exactInStrategy=strategy, exactOutStrategy='REVERSE_TOKEN_BEAM_V61'))
        candidate = dict(maxHops=1, maxCandidates=8, maxExpansions=8, maxPoolsPerHop=2,
                         maxCandidateEvaluations=8, maxPathEvaluations=8, probeParts=1, strategy=strategy)
        return dict(self.req, searchPolicyLimits=limits, economicPolicyHash='policy', searchPolicyHash=search,
                    quality=dict(quoteTimeoutMs=timeout, candidateSearch=candidate))

    def test_profiles_are_disjoint_and_hash_the_actual_limits(self):
        old, joint = self.quote(10000), self.quote(1500)
        for profile, valid, invalid in [('solana', old, joint), ('solana_joint', joint, old)]:
            self.assertEqual(commitment.verify_search_policy(self.req, valid, profile=profile),
                             valid['searchPolicyHash'])
            with self.assertRaises(ValueError):
                commitment.verify_search_policy(self.req, invalid, profile=profile)
        self.assertEqual(joint['searchPolicyLimits']['quoteTimeoutMs'], 1500)
        for invalid in [self.quote(1500.0), self.quote(1501), dict(joint, searchPolicyHash=old['searchPolicyHash']),
                        dict(joint, chainKey='evm:1')]:
            with self.assertRaises(ValueError):
                commitment.verify_search_policy(self.req, invalid, profile='solana_joint')


class CaseTests(unittest.TestCase):
    def test_distinct_waves_change_only_the_slippage_and_never_wrap(self):
        pool = dict(mint_a='a', mint_b='b')
        identities = set()
        for forward in (True, False):
            for exact_out in (False, True):
                base = bank.quote_grid_request(pool, forward, exact_out)
                self.assertEqual(bank.quote_grid_wave_request(base, None), base)
                for wave in (0, 1, 50, 9999):
                    req = bank.quote_grid_wave_request(base, wave)
                    self.assertEqual(req, dict(base, slippageBps=wave))
                    identities.add(shared.estimate_request_hash(req))
                self.assertEqual(base['slippageBps'], 50)
        self.assertEqual(len(identities), 16)
        for wave in (-1, 10000, 0.0, True, '1'):
            with self.assertRaisesRegex(bank.VerificationError, 'grid-wave-range'):
                bank.quote_grid_wave_request(base, wave)

    def test_estimate_identity_binds_direction_kind_and_amount_limits(self):
        pool = dict(mint_a='a', mint_b='b')
        rows = [bank.quote_grid_request(pool, forward, exact_out)
                for forward in (True, False) for exact_out in (False, True)]
        digests = {shared.estimate_request_hash(row) for row in rows}
        self.assertEqual(len(digests), 4)
        for field in ('maxSellAmount', 'buyAmount'):
            self.assertNotIn(shared.estimate_request_hash(dict(rows[1], **{field: '12'})), digests)

    @patch('solana_bound_grid.recorded_http_body', lambda response: response['body'])
    def test_joint_quote_age_must_match_http_wall_clock(self):
        quote = dict(snapshotRef=dict(block=dict(timestamp_ms=100)), stateAgeMs=20)
        native = dict(payer='sender', recipient='recipient')
        req = dict(caller='sender', recipient='recipient')
        for start, end in [(121, 130), (110, 119), (110, 120.0)]:
            response = dict(body=quote, timing=dict(requested_ms=start, received_ms=end))
            recorded = dict(request=req, response=response, evidence=dict(body={}))
            with self.assertRaisesRegex(bank.VerificationError, 'bound-grid-response-age'):
                check_bound_cell(None, native, {}, {}, recorded=recorded, profile='solana_joint')

    def test_only_joint_cache_age_can_advance_before_deadline(self):
        original = dict(stateAgeMs=10, snapshotRef=dict(block=dict(timestamp_ms=100)),
                        validity=dict(expiresAtMs=150), quoteId='fixed')
        evidence = dict(quote=original, expired=False, snapshot_valid=True, price_current=True)
        fresh = dict(original, stateAgeMs=49)
        _verify_cached_quote(original, evidence, 'solana')
        prior = {'fixed': (shared.canonical(original), 20)}
        _verify_cached_quote(fresh, evidence, 'solana_joint', prior)
        with self.assertRaises(bank.VerificationError):
            _verify_cached_quote(fresh, evidence, 'solana_joint')
        with self.assertRaises(bank.VerificationError):
            _verify_cached_quote(fresh, dict(evidence, quote=dict(original, stateAgeMs=9)), 'solana_joint', prior)
        self.assertEqual(original['stateAgeMs'], 10)
        with self.assertRaises(bank.VerificationError):
            _verify_cached_quote(fresh, evidence, 'solana')
        for changed in [dict(fresh, stateAgeMs=v) for v in (9, 19, 50, True, 21.0)] + [dict(fresh, quoteId='other')]:
            with self.assertRaises(bank.VerificationError):
                _verify_cached_quote(changed, evidence, 'solana_joint', prior)
        stale = dict(original, stateAgeMs=bank.FRESHNESS + 1, validity=dict(expiresAtMs=bank.FRESHNESS + 200))
        with self.assertRaises(bank.VerificationError):
            _verify_cached_quote(stale, dict(evidence, quote=stale), 'solana_joint')

    def setUp(self):
        proc = Mock(pid=42)
        proc.poll.return_value = None
        fixture = SimpleNamespace(slot=123, block=dict(blockhash='hash'), label='cpmm',
                                  manifest=dict(pool=dict(mint_a='a', mint_b='b')),
                                  lock=Lock(), trace=[dict(error=None)])
        self.case = shared.SolanaCase(fixture, {}, proc, {}, 'parser', 'private-token', 7, Mock())
        self.ref = dict(block=dict(number_or_slot=123, hash='hash'))
        self.status = dict(ready=True, snapshot_ref=self.ref, quote_view_id='view', graph_version=1,
                           chain_key=bank.CHAIN, scope_pool_count=1)

    def http(self, url, token, *args, **kwargs):
        return dict(http_status=200, body=self.status if url.endswith('/status') else dict(reference=self.ref))

    @patch.object(bank, 'recorded_http_body', lambda response: response['body'])
    def test_pause_allows_one_reinstall_of_the_original_owner_view(self):
        with patch.object(bank, 'read_http', self.http):
            self.case.ready('router', router_pid=10)
            self.case._prior_quotes['router', 10] = {'old': 'cached'}
            for pid, view, version in [(11, 'view', 2), (10, 'other', 2), (10, 'view', 1),
                                       (10, 'view', 3), (10, 'view', 2.0)]:
                self.status.update(quote_view_id=view, graph_version=version)
                with self.assertRaisesRegex(bank.VerificationError, 'resume-view'):
                    self.case.ready('router', router_pid=pid, after_pause=True)
            self.status.update(graph_version=2)
            self.ref['journal_seq'] = 123
            with self.assertRaisesRegex(bank.VerificationError, 'baseline-changed'):
                self.case.ready('router', router_pid=10, after_pause=True)
            del self.ref['journal_seq']
            self.case.ready('router', router_pid=10, after_pause=True)
            self.assertNotIn(('router', 10), self.case._prior_quotes)
            self.case.ready('router', router_pid=10)
            self.status.update(graph_version=3)
            with self.assertRaisesRegex(bank.VerificationError, 'view-changed'):
                self.case.ready('router', router_pid=10)
            with self.assertRaisesRegex(bank.VerificationError, 'resume-view'):
                self.case.ready('router', router_pid=10, after_pause=True)

    @patch.object(bank, 'recorded_http_body', lambda response: response['body'])
    def test_fixed_slot_and_view_cannot_drift(self):
        with patch.object(bank, 'read_http', self.http):
            self.case.ready('router', router_pid=10)
            self.status['graph_version'] += 1
            with self.assertRaisesRegex(bank.VerificationError, 'view-changed'):
                self.case.observe('router', router_pid=10)
            self.ref['block']['number_or_slot'] += 1
            with self.assertRaisesRegex(bank.VerificationError, 'fixed-block'):
                self.case.observe('router', router_pid=10)

    @patch.object(bank, 'recorded_http_body', lambda response: response['body'])
    @patch.object(bank, 'observe_window_scope', return_value={})
    def test_replacement_has_own_view_and_cache_but_same_baseline(self, _scope):
        caches = []

        def grid(*args, prior_quotes, **kwargs):
            caches.append(prior_quotes)
            raise bank.VerificationError('observed-cache')

        with patch.object(bank, 'read_http', self.http), patch.object(bank, 'quote_grid_rows', grid):
            for pid in (10, 20, 10):
                self.status['graph_version'] = pid
                with self.assertRaisesRegex(bank.VerificationError, 'observed-cache'):
                    self.case.observe('same-port', router_pid=pid)
            self.assertIsNot(caches[0], caches[1])
            self.assertIs(caches[0], caches[2])
            self.ref['journal_seq'] = 2
            with self.assertRaisesRegex(bank.VerificationError, 'baseline-changed'):
                self.case.ready('third-router', router_pid=30)

    def test_cold_rejections_cover_both_directions_and_exclude_private_details(self):
        response = dict(http_status=503, body=dict(error='CHAIN_NOT_READY', detail='private-token'))
        with patch.object(bank, 'read_http', return_value=response) as http, \
                patch.object(shared.time, 'monotonic_ns', side_effect=range(8)):
            result = self.case.rejected('router')
        self.assertFalse(result['ready'])
        self.assertNotIn('private-token', str(result))
        self.assertEqual([c.args[0] for c in http.call_args_list],
                         ['router/v1/quote'] * 2 + ['router/v1/quote-exact-out'] * 2)
        rows = result['rejected']
        self.assertEqual([(r['kind'], r['sell_token'], r['buy_token']) for r in rows],
                         [(kind, sell, buy) for kind in ('EXACT_IN', 'EXACT_OUT')
                          for sell, buy in [('a', 'b'), ('b', 'a')]])
        for i, row in enumerate(rows):
            self.assertEqual(row['reply'], dict(status=503, body=dict(error='CHAIN_NOT_READY')))
            self.assertEqual((row['started_ns'], row['finished_ns'], row['elapsed_ns']), (i*2, i*2+1, 1))

    def test_cold_rejection_must_be_chain_not_ready_for_every_cell(self):
        rejected = dict(http_status=503, body=dict(error='CHAIN_NOT_READY'))
        for bad in (dict(rejected, http_status=200), dict(rejected, body=dict(error='OTHER')), {}):
            with patch.object(bank, 'read_http', side_effect=[rejected] * 3 + [bad]):
                with self.assertRaisesRegex(bank.VerificationError, 'cold-quote'):
                    self.case.rejected('router')

    def test_pause_rejections_capture_unique_header_and_request_in_selected_order(self):
        def rejected(*ids):
            headers = Message()
            for value in ids:
                headers['X-Request-Id'] = value
            return bank.urllib.error.HTTPError('http://router', 503, 'not ready', headers,
                                               BytesIO(b'{"error":"CHAIN_NOT_READY"}'))

        with patch.object(bank.urllib.request, 'urlopen', side_effect=[rejected(str(i)) for i in range(4)]):
            rows = self.case.rejected('http://router', capture_request_id=True, exact_out_first=True)['rejected']
        for index, row in enumerate(rows):
            request = bank.quote_grid_request(self.case.fixture.manifest['pool'], index % 2 == 0, index < 2)
            self.assertEqual(row['kind'], request['kind'])
            self.assertEqual(row['request_id'], str(index))
            self.assertEqual(row['request_sha256'], shared.canonical(request))
        for error in (rejected(), rejected(''), rejected('one', 'two')):
            with patch.object(bank.urllib.request, 'urlopen', side_effect=error), \
                    self.assertRaisesRegex(bank.VerificationError, 'normal-http-request-id'):
                self.case.rejected('http://router', capture_request_id=True)

    @patch.object(bank, 'recorded_http_body', lambda response: response['body'])
    @patch.object(bank, 'observe_window_scope', return_value={})
    def test_wait_once_before_first_request_and_exclude_native_work(self, _scope):
        events = []

        def grid(*args, quote_http, profile, bound_grid, **kwargs):
            self.assertTrue(bound_grid)
            self.assertEqual(profile, 'solana_joint')
            for _ in range(2):
                reply = quote_http('router/v1/quote', 'private-token')
                events.append(reply['timing']['elapsed_ns'])
            raise bank.VerificationError('native-amount-mismatch')

        with patch.object(bank, 'read_http', self.http), patch.object(bank, 'quote_grid_rows', grid), \
                patch.object(shared.time, 'monotonic_ns', side_effect=[10, 13, 100, 105]):
            with self.assertRaisesRegex(bank.VerificationError, 'native-amount-mismatch'):
                self.case.observe('router', router_pid=10, before_quotes=lambda: events.append('wait'))
        self.assertEqual(events, ['wait', 3, 5])

    @patch.object(bank, 'recorded_http_body', lambda response: response['body'])
    @patch.object(bank, 'observe_window_scope', return_value={})
    def test_bound_gate_keeps_estimate_and_excludes_wait_from_both_intervals(self, _scope):
        events = []

        def grid(*args, quote_http, **kwargs):
            for request in ({}, dict(caller='a', recipient='b'), {}, dict(caller='a', recipient='b')):
                reply = quote_http('router/v1/quote-exact-out', 'private-token', request)
                events.append(reply['timing']['elapsed_ns'])
            raise bank.VerificationError('end-grid')

        with patch.object(bank, 'read_http', self.http), patch.object(bank, 'quote_grid_rows', grid), \
                patch.object(shared.time, 'monotonic_ns', side_effect=[1, 3, 10, 13, 20, 24, 30, 35]):
            with self.assertRaisesRegex(bank.VerificationError, 'end-grid'):
                self.case.observe('router', router_pid=10, before_quotes=lambda: events.append('wait'),
                                  sync_bound_start=True, exact_out_first=True)
        self.assertEqual(events, [2, 'wait', 3, 4, 5])

    def test_bound_window_excludes_estimate_and_touching_endpoints(self):
        row = dict(started_ns=1, finished_ns=6, bound=dict(started_ns=9, finished_ns=15))
        evm = dict(started_ns=2, finished_ns=9)
        observations = {bank.CHAIN: dict(ready=True, rows=[row]), 'evm:1': dict(ready=True, rows=[evm])}
        with self.assertRaisesRegex(ValueError, 'NO_COMMON_QUOTE_WINDOW'):
            shared.bound_window(observations)
        evm['finished_ns'] = 12
        self.assertEqual(shared.bound_window(observations), dict(started_ns=9, finished_ns=12, elapsed_ns=3))
        self.assertEqual(row['started_ns'], 1)
