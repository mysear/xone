import hashlib
import json
import os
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
from configuration import rpc_operator_digest
import base_fixed_prefix
from r02_public_factory_process import (
    SLIPSTREAM_SUCCESSOR_ARCHIVE_SHA256, check_sealed_prefix, load_slipstream_prefix, slipstream_creation_facts,
    CASES, LFJRouterFollower, SLIPSTREAM_SUCCESSOR_ARCHIVE, SLIPSTREAM_SWAP, archived_factory_sources, check_probe_audit,
    factory_receipt_logs, factory_source_hosts, load_slipstream_successors, prefetch_evm_block, prefetch_receipts,
    probe_archive_digests, proxy, rpc_host_digest, rpc_request_key, slipstream_reference, refresh_provider_at_head,
    run, verify_probe_archive, with_follow_factory, LFJ_LIQUIDITY_HASH, LFJ_POOL, LFJ_TREE_SOURCES, LFJ_STATE_METHODS,
    lfj_recorded_state, run_lfj_quote, discovered_volatile_reference, check_discovered_volatile_quotes,
)
from public_evm_window import fact_decoder_base
from parser_pool_witness import endpoint_ids


class DiscoveredVolatileTests(unittest.TestCase):
    def reference(self, name, fault=None):
        case = replace(CASES[name], sell_amount='1000', forward_amount='998', reverse_amount='332')
        token0, token1 = sorted((case.base_token, case.new_token))
        reserves = (1000, 2000) if token0 == case.base_token else (2000, 1000)
        factory = case.factory['address']

        def words(*values):
            return '0x' + ''.join(f'{n:064x}' for n in values)

        def read(endpoint, method, params):
            request, anchor = params
            self.assertEqual((endpoint, method), (case.sources[0], 'eth_call'))
            self.assertEqual(anchor, dict(blockHash=case.quote_hash, requireCanonical=True))
            data = request['data']
            if data.startswith('0xcc56b2c5'):
                self.assertEqual(request['to'], factory)
                self.assertEqual(data[10:], words(int(case.new_pool, 16), 0)[2:])
                return words(30)
            self.assertEqual(request['to'], case.new_pool)
            if data == '0xc45a0155':
                return words(int(factory, 16) + (fault == 'factory'))
            if data == '0x392f37e9':
                tokens = (int(token0, 16), int(token1, 16))
                if fault == 'order':
                    tokens = tokens[::-1]
                return words(1, 1, *reserves, int(fault == 'stable'), *tokens)
            if data == '0x0902f1ac':
                return words(*reserves, 0)
            self.assertEqual(data[:10], '0xf140a35a')
            amount, sell = int(data[10:74], 16), int(data[74:], 16)
            self.assertIn(sell, (int(token0, 16), int(token1, 16)))
            if fault == 'boundary' and amount == 998 and sell == int(case.base_token, 16):
                return words(998)
            original, other = reserves if sell == int(token0, 16) else reserves[::-1]
            net = amount - amount * 30 // 10000
            return words(net * other // (original + net))

        with patch('r02_public_factory_process.rpc', side_effect=read):
            return discovered_volatile_reference(case, case.sources[0])

    def test_both_token_orders_and_minimal_inputs(self):
        for name in ('velodrome-v2', 'aerodrome-v2'):
            with self.subTest(name=name):
                self.assertEqual(self.reference(name), (999, 997))

    def test_identity_and_lower_boundary_rejected(self):
        for fault in ('factory', 'stable', 'order', 'boundary'):
            reason = 'VOLATILE_EXACT_OUT_BOUNDARY' if fault == 'boundary' else 'DISCOVERED_VOLATILE_IDENTITY'
            with self.subTest(fault=fault), self.assertRaisesRegex(ValueError, reason):
                self.reference('velodrome-v2', fault)

    def test_discovered_quotes_require_pinned_view_direction_and_accounting(self):
        for name in ('velodrome-v2', 'aerodrome-v2'):
            case = replace(CASES[name], sell_amount='1000', forward_amount='998', reverse_amount='332')
            snapshot = dict(block=dict(hash=case.quote_hash, number_or_slot=case.quote_height, chain_key=case.chain),
                            online_generation=2)
            view = hashlib.sha256(json.dumps(snapshot, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
            report = dict(scope=dict(snapshot_ref=snapshot), exact_out=[])
            for key, sell, buy, given, target, amount in (
                    ('forward', case.base_token, case.new_token, '1000', '998', '999'),
                    ('reverse', case.new_token, case.base_token, '998', '332', '997')):
                binding = dict(chainKey=case.chain, snapshotRef=snapshot, quoteViewId=view, estimateOnly=True,
                               sellToken=sell, buyToken=buy, grossBuyAmount=target, refund='0')
                edge = dict(pool_id=case.new_pool, to=buy, zero_for_one=sell < buy, protocol=name + '-volatile')
                path = dict(tokens=[sell, buy], edges=[edge], amount_in=given, amount_out=target)
                report[key] = dict(binding, kind='EXACT_IN', sellAmount=given, consumedIn=given,
                                   routes=[dict(path=path, amount_in=given, amount_out=target)])
                hop = dict(tokenIn=sell, tokenOut=buy, poolId=case.new_pool, amountIn=amount, amountDelivered=target,
                           inputUnit='token-atom', outputUnit='token-atom')
                route = dict(path, amount_in=amount, factory=case.factory['address'], amounts=[amount, target],
                             edges=[edge.copy()])
                budget = str(int(amount) * 2)
                report['exact_out'].append(dict(
                    binding, kind='EXACT_OUT', requiredSellAmount=amount, inputBudget=budget, maxSellAmount=budget,
                    unusedInputBudget=amount, buyAmount=target, minBuyAmount=target, outputSurplus='0',
                    intermediateSurplus={}, routes=[route],
                    routeSettlements=[dict(routeIndex=0, hops=[hop], targetOutput=target, outputSurplus='0')]))
            check_discovered_volatile_quotes(case, report, (999, 997))
            quotes = [report['forward'], report['reverse'], *report['exact_out']]
            for index, quote in enumerate(quotes):
                route = quote['routes'][0]
                path = route.get('path', route)
                changes = [(quote, key) for key in ('kind', 'sellToken', 'buyToken', 'quoteViewId', 'snapshotRef')]
                changes.extend((path['edges'][0], key) for key in ('to', 'protocol', 'zero_for_one'))
                changes.extend([(route, 'amount_in'), (path, 'amount_out')])
                if index < 2:
                    changes.append((quote, 'consumedIn'))
                else:
                    changes.extend([(route, 'amounts'), (quote, 'unusedInputBudget'),
                                    (quote['routeSettlements'][0]['hops'][0], 'amountDelivered')])
                for obj, key in changes:
                    with self.subTest(name=name, index=index, key=key):
                        value = obj.pop(key)
                        with self.assertRaisesRegex(ValueError, 'DISCOVERED_VOLATILE_'):
                            check_discovered_volatile_quotes(case, report, (999, 997))
                        obj[key] = value
            for quote in quotes:
                quote['quoteViewId'] = 'a' * 64
            with self.assertRaisesRegex(ValueError, 'DISCOVERED_VOLATILE_BINDING'):
                check_discovered_volatile_quotes(case, report, (999, 997))
            for quote in quotes:
                quote['quoteViewId'] = view
            for key in ('inputBudget', 'maxSellAmount', 'unusedInputBudget'):
                del quotes[3][key]
            with self.assertRaisesRegex(ValueError, 'DISCOVERED_VOLATILE_BUDGET'):
                check_discovered_volatile_quotes(case, report, (999, 997))


class LFJRouterFollowerTests(unittest.TestCase):
    def test_factory_requires_router_archive_and_separate_pin(self):
        for missing in ('follow_router_binary', 'follow_factory_archive', 'follow_factory_sha256'):
            options = dict(follow_router_binary=Path('router'), follow_factory_archive=Path('factory'),
                           follow_factory_sha256='a' * 64)
            del options[missing]
            with self.subTest(missing=missing), self.assertRaisesRegex(ValueError, 'LFJ_FOLLOW_FACTORY_PIN'):
                run(Path('.'), None, None, **options)

    def test_factory_archive_enables_owner_validation_without_mutating_old_capture_settings(self):
        case = CASES['avalanche-lfj-follow']
        recorded, path, digest = {}, Path('factory'), 'a' * 64
        pin = CASES['avalanche'].factory['factory_code_sha256']
        with patch('avalanche_factory_archive.load_archive') as load:
            updated = with_follow_factory(case, recorded, path, digest)
            load.assert_called_once_with(path, digest, case, recorded, pin)
            self.assertEqual(updated.static_pool['v3'], dict(case.static_pool['v3'], expected_factory_code_sha256=pin))
            self.assertNotIn('expected_factory_code_sha256', case.static_pool['v3'])
            load.side_effect = ValueError('invalid archive')
            with self.assertRaisesRegex(ValueError, 'invalid archive'):
                with_follow_factory(case, recorded, path, digest)

    def setUp(self):
        self.chain = 'evm:43114'
        self.child = SimpleNamespace(pid=123, poll=lambda: None)
        self.follower = LFJRouterFollower(self.child, 'router', 'token', self.chain)
        self.snapshot = dict(reference=dict(block='block', journal_seq=5), pools=[{}, {}])
        self.restored = dict(self.snapshot, reference=dict(block='block', journal_seq=8))
        self.status = dict(ready=True, snapshot_ref=self.snapshot['reference'], chain_key=self.chain,
                           quote_view_id='view', scope_pool_count=2)

    def test_waits_for_restored_reference_even_when_block_matches(self):
        statuses = [self.status, dict(self.status, snapshot_ref=self.restored['reference'], quote_view_id='after')]
        with (patch('r02_public_factory_process.read_http',
                    side_effect=[dict(status=200, body=state) for state in statuses]) as read,
              patch('r02_public_factory_process.time.sleep'),
              patch('avalanche_follow_quotes.check_snapshot',
                    return_value=dict(reference=self.restored['reference'], view='after')) as check):
            self.follower.observe(self.restored)
            self.assertEqual(read.call_count, 2)
            check.assert_called_once_with(self.restored, 'router', 'token')

    def test_refuses_reused_view_and_reply_from_other_snapshot(self):
        with (patch('r02_public_factory_process.wait', return_value=self.status),
              patch('avalanche_follow_quotes.check_snapshot') as check):
            check.return_value = dict(reference=self.restored['reference'], view='view')
            with self.assertRaisesRegex(ValueError, 'LFJ_FOLLOW_ROUTER_VIEW'):
                self.follower.observe(self.snapshot)
            check.return_value = dict(reference=self.snapshot['reference'], view='view')
            self.follower.observe(self.snapshot)
            with self.assertRaisesRegex(ValueError, 'LFJ_FOLLOW_ROUTER_SCOPE'):
                self.follower.observe(self.snapshot)

    def test_requires_rejections_and_complete_ordered_history(self):
        report = dict(created=self.snapshot, blocks=[], restart=dict(baseline=self.restored), successors=[])
        self.follower.views = [dict(reference=s['reference']) for s in (self.snapshot, self.restored)]
        with self.assertRaisesRegex(ValueError, 'LFJ_FOLLOW_ROUTER_COVERAGE'):
            self.follower.evidence(report)
        self.follower.withdrawn = [{}] * 4
        self.assertEqual(self.follower.evidence(report)['pid'], 123)
        self.follower.views.reverse()
        with self.assertRaisesRegex(ValueError, 'LFJ_FOLLOW_ROUTER_COVERAGE'):
            self.follower.evidence(report)


class CapturedRPCProxyTests(unittest.TestCase):
    def test_tree_root_discriminates_replay_mode_before_any_network_call(self):
        anchor = dict(blockHash=LFJ_LIQUIDITY_HASH, requireCanonical=True)
        with (TemporaryDirectory() as tmp, patch.dict(os.environ),
              patch('r02_public_factory_process.checked_reference', side_effect=RuntimeError('witness')) as witness):
            path = Path(tmp) / 'state.jsonl'
            for slot, enabled in [('0x8', True), ('0x4', False)]:
                row = dict(method='eth_getStorageAt', params=[LFJ_POOL['id'], slot, anchor], result='0x10')
                path.write_bytes(json.dumps(row).encode() + b'\r\n')
                digest = hashlib.sha256()
                lfj_recorded_state(path, LFJ_LIQUIDITY_HASH, digest=digest)
                self.assertEqual(digest.hexdigest(), hashlib.sha256(path.read_bytes()).hexdigest())
                for configured in (False, True):
                    if configured:
                        os.environ['XONE_LFJ_BIN_TREE'] = '1'
                    else:
                        os.environ.pop('XONE_LFJ_BIN_TREE', None)
                    witness.reset_mock()
                    if configured == enabled:
                        with self.assertRaisesRegex(RuntimeError, 'witness'):
                            run_lfj_quote(Path(tmp), None, None, path)
                        witness.assert_called_once()
                    else:
                        with self.assertRaisesRegex(ValueError, 'LFJ_TREE_REPLAY_MODE_MISMATCH'):
                            run_lfj_quote(Path(tmp), None, None, path)
                        witness.assert_not_called()

    def test_tree_replay_requires_an_archive_before_contacting_witnesses(self):
        with (patch.dict(os.environ, XONE_LFJ_BIN_TREE='1'),
              patch('r02_public_factory_process.checked_reference') as reference,
              self.assertRaisesRegex(ValueError, 'LFJ_TREE_REPLAY_REQUIRED')):
            run_lfj_quote(Path('.'), None, None)
        reference.assert_not_called()

    def test_tree_state_replay_binds_both_transports_and_refuses_partial_batch(self):
        anchor = dict(blockHash=LFJ_LIQUIDITY_HASH, requireCanonical=True)
        rows = [
            dict(method='eth_getStorageAt', params=['pool', '0x8', anchor], result='0x10'),
            dict(method='eth_getCode', params=['multicall', anchor], result='0x20'),
            dict(method='eth_call', params=[dict(to='multicall', data='0xab'), anchor], result='0x30'),
        ]
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / 'state.jsonl'
            path.write_text(''.join(json.dumps(row) + '\n' for row in rows))
            recorded = lfj_recorded_state(path, LFJ_LIQUIDITY_HASH)
            with self.assertRaisesRegex(ValueError, 'LFJ_REPLAY_STATE'):
                lfj_recorded_state(path, '0x' + '0' * 64)
            with path.open('a') as output:
                output.write(json.dumps(dict(rows[0], result='0xff')) + '\n')
            with self.assertRaisesRegex(ValueError, 'LFJ_REPLAY_DISAGREEMENT'):
                lfj_recorded_state(path, LFJ_LIQUIDITY_HASH)

        def send(url, requests):
            with urlopen(Request(url, data=json.dumps(requests).encode()), timeout=3) as reply:
                return json.load(reply)

        requests = [dict(jsonrpc='2.0', id=i, method=row['method'], params=row['params'])
                    for i, row in enumerate(rows)]
        with (ExitStack() as stack, redirect_stderr(StringIO()),
              patch('r02_public_factory_process.subprocess.run') as upstream):
            for source in LFJ_TREE_SOURCES:
                missing = Event()
                url = proxy(stack, source, lambda: 29155735, recorded, offline_methods=LFJ_STATE_METHODS,
                            offline_miss=missing)
                self.assertEqual([item['result'] for item in send(url, requests)], ['0x10', '0x20', '0x30'])
                self.assertFalse(missing.is_set())
                with self.assertRaises(HTTPError) as failure:
                    send(url, [requests[2], dict(requests[0], params=['pool', '0x9', anchor])])
                self.assertEqual(failure.exception.code, 502)
                self.assertTrue(missing.is_set())
            upstream.assert_not_called()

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
        for field in ('dedicated_proof_rpc_host_sha256', 'fixed_proof_archive_source_host_sha256'):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'PARSER_POOL_WITNESS_PROOF_ENDPOINT'):
                endpoint_ids(case, ['https://one.example', 'https://two.example'],
                             {field: rpc_host_digest('https://two.example/supplier')})
        for field in ('dedicated_proof_rpc_operator_sha256', 'fixed_proof_archive_source_operator_sha256'):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'PARSER_POOL_WITNESS_PROOF_ENDPOINT'):
                endpoint_ids(CASES['slipstream-swaps-follow'],
                             ['https://one.example', 'https://base-mainnet.g.alchemy.com'],
                             {field: rpc_operator_digest('base-mainnet.blastapi.io')})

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

    def test_fixed_proof_capture_and_offline_replay_require_the_bound_reply(self):
        case = CASES['slipstream-swaps-follow']
        params = ['0x4200000000000000000000000000000000000016', [],
                  {'blockHash': case.creation_hash, 'requireCanonical': True}]
        proof_request = dict(jsonrpc='2.0', id=1, method='eth_getProof', params=params)
        identity_request = dict(jsonrpc='2.0', id=2, method='eth_chainId', params=[])
        proof_value = dict(address=params[0], accountProof=['0xc0'], storageProof=[])
        proof_reply = dict(jsonrpc='2.0', id=1, result=proof_value)
        identity_reply = dict(jsonrpc='2.0', id=2, result='0x2105')
        archive = SimpleNamespace(lookup=lambda query: proof_value if query == params else None)
        recorded = {}
        upstream = CompletedProcess([], 0, stdout=json.dumps(identity_reply).encode() + b'200')

        def send(url, body):
            with urlopen(Request(url, data=json.dumps(body).encode()), timeout=3) as reply:
                return json.load(reply)

        with (ExitStack() as stack, redirect_stderr(StringIO()),
              patch('r02_public_factory_process.subprocess.run', return_value=upstream) as call_upstream):
            url = proxy(stack, 'https://example.invalid', lambda: case.creation_height,
                        recorded, retain_all=True, proof_archive=archive)
            self.assertEqual(send(url, [proof_request, dict(proof_request, id=3)]),
                             [proof_reply, dict(proof_reply, id=3)])
            call_upstream.assert_not_called()
            self.assertEqual(send(url, identity_request), identity_reply)
            self.assertEqual(json.loads(call_upstream.call_args.kwargs['input']), identity_request)
            for body in (dict(proof_request, params=[params[0], ['0x0'], params[2]]),
                         [proof_request, identity_request]):
                with self.assertRaises(HTTPError) as failure:
                    send(url, body)
                self.assertEqual(failure.exception.code, 502)
            call_upstream.assert_called_once()

        key = rpc_request_key('eth_getProof', params)
        self.assertEqual(recorded[key], proof_value)
        with (ExitStack() as stack, redirect_stderr(StringIO()),
              patch('r02_public_factory_process.subprocess.run') as call_upstream):
            missing = Event()
            url = proxy(stack, 'https://example.invalid', lambda: case.creation_height, recorded,
                        offline=True, offline_miss=missing, proof_archive=archive)
            self.assertEqual(send(url, proof_request), proof_reply)
            self.assertEqual(send(url, identity_request), identity_reply)
            self.assertFalse(missing.is_set())
            recorded[key] = dict(proof_value, accountProof=['0xc1'])
            with self.assertRaises(HTTPError) as failure:
                send(url, proof_request)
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


class SealedSlipstreamPrefixTests(unittest.TestCase):
    def setUp(self):
        self.case = CASES['slipstream-swaps-follow']
        self.sealed = load_slipstream_prefix(self.case)

        def by_number(source, calls):
            if calls[0][0] == 'eth_chainId':
                return ['0x2105', {'hash': self.case.genesis}]
            height = int(calls[0][1][0], 16)
            block_hash = self.case.probe_hash if height == self.case.probe_height else self.case.creation_hash
            full = self.sealed[source][height][rpc_request_key('eth_getBlockByHash', [block_hash, True])]
            return [dict(full, transactions=[tx['hash'] for tx in full['transactions']]), dict(full)]

        with (patch('r02_public_factory_process.capture_rpc_batch', side_effect=by_number),
              patch('r02_public_factory_process.capture_rpc_reply') as upstream):
            self.recorded = prefetch_receipts(self.case, sealed=self.sealed)
            upstream.assert_not_called()

    def test_exact_bulk_keys_and_bound_creation_facts(self):
        check_sealed_prefix(self.case, self.recorded, base_fixed_prefix.ARCHIVE_SHA256,
                            SLIPSTREAM_SUCCESSOR_ARCHIVE_SHA256)
        results = []
        for source, data in self.recorded.items():
            for height, block_hash in ((self.case.probe_height, self.case.probe_hash),
                                       (self.case.creation_height, self.case.creation_hash)):
                self.assertEqual(self.sealed[source][height].keys(), {
                    rpc_request_key('eth_getBlockByHash', [block_hash, True]),
                    rpc_request_key('eth_getBlockReceipts', [block_hash]),
                })
            self.assertFalse(any('eth_getTransactionReceipt' in key for key in data))
            full = data[rpc_request_key('eth_getBlockByHash', [self.case.creation_hash, True])]
            block = dict(chain_key=self.case.chain, number_or_slot=self.case.creation_height,
                         hash=self.case.creation_hash, parent_hash=self.case.probe_hash,
                         timestamp_ms=int(full['timestamp'], 16) * 1000)
            with self.assertRaisesRegex(ValueError, 'FACTORY_TRANSACTION_RECEIPTS_MISSING'):
                slipstream_creation_facts(self.case, block, data)
            results.append(slipstream_creation_facts(self.case, block, data, sealed_prefix=True))
        self.assertEqual(results[0], results[1])
        self.assertLess(results[0]['initialization']['log_index'], results[0]['creation']['log_index'])

    def test_reject_detached_digest_changed_header_and_body(self):
        digest = base_fixed_prefix.ARCHIVE_SHA256
        successors = SLIPSTREAM_SUCCESSOR_ARCHIVE_SHA256
        for args in ((None, successors), ('0' * 64, successors), (digest, None)):
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_PREFIX_ARCHIVE_BINDING'):
                check_sealed_prefix(self.case, self.recorded, *args)
        records = self.recorded[self.case.sources[1]]
        header = records[rpc_request_key('eth_getBlockByNumber', [hex(self.case.probe_height), False])]
        with (patch.dict(header, stateRoot='0x' + '0' * 64),
              self.assertRaisesRegex(ValueError, 'SLIPSTREAM_SUCCESSOR_PREFETCH_HEADER')):
            check_sealed_prefix(self.case, self.recorded, digest, successors)
        records[rpc_request_key('eth_getBlockReceipts', [self.case.creation_hash])].pop()
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_PREFIX_ARCHIVE_REPLAY'):
            check_sealed_prefix(self.case, self.recorded, digest, successors)


class SealedSlipstreamSuccessorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.case = CASES['slipstream-swaps-follow']
        cls.sealed = load_slipstream_successors(cls.case)

    def test_release_package_keeps_only_exact_hash_requests_per_original_source(self):
        self.assertEqual(tuple(self.sealed), self.case.sources)
        for source, blocks in self.sealed.items():
            self.assertEqual(tuple(blocks), tuple(range(48157127, 48157131)))
            for block_hash, (height, records), count in zip(self.case.quote_successors, blocks.items(),
                                                           (156, 141, 122, 156), strict=True):
                with self.subTest(source=source, height=height):
                    receipt_key = rpc_request_key('eth_getBlockReceipts', [block_hash])
                    block_key = rpc_request_key('eth_getBlockByHash', [block_hash, True])
                    self.assertEqual(records.keys(), {block_key, receipt_key})
                    self.assertEqual(len(records[receipt_key]), count)
                    self.assertEqual(records[block_key]['hash'], block_hash)
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_SUCCESSOR_ARCHIVE_SCOPE'):
            load_slipstream_successors(replace(self.case, sources=tuple(reversed(self.case.sources))))

    def test_reject_modified_package_before_reading_its_members(self):
        with TemporaryDirectory() as directory:
            candidate = Path(directory) / 'modified.tar.gz'
            candidate.write_bytes(SLIPSTREAM_SUCCESSOR_ARCHIVE.read_bytes() + b'\n')
            with (patch('r02_public_factory_process.SLIPSTREAM_SUCCESSOR_ARCHIVE', candidate),
                  self.assertRaisesRegex(ValueError, 'SLIPSTREAM_SUCCESSOR_ARCHIVE_DIGEST')):
                load_slipstream_successors(self.case)

    def test_prefetch_reuses_eight_bulk_results_but_pins_live_height_and_keeps_missing_requests_live(self):
        def number_batch(source, calls):
            if calls[0][0] == 'eth_chainId':
                return ['0x2105', {'hash': self.case.genesis}]
            label = int(calls[0][1][0], 16)
            self.assertEqual(calls, [('eth_getBlockByNumber', [hex(label), mode]) for mode in (False, True)])
            if label in self.sealed[source]:
                block_hash = self.case.quote_successors[label-self.case.creation_height-1]
                body = self.sealed[source][label][rpc_request_key('eth_getBlockByHash', [block_hash, True])]
            else:
                block_hash = self.case.creation_hash if label == self.case.creation_height else self.case.probe_hash
                body = {'number': hex(label), 'hash': block_hash, 'transactions': []}
            return [dict(body, transactions=[tx['hash'] for tx in body['transactions']]), dict(body, live_number=True)]

        raw_case = replace(self.case, quote_height=self.case.creation_height + len(self.case.quote_successors))
        with (patch('r02_public_factory_process.capture_rpc_batch', side_effect=number_batch),
              patch('r02_public_factory_process.capture_rpc_reply',
                    return_value={'jsonrpc': '2.0', 'id': 0, 'result': []}) as upstream):
            recorded = prefetch_receipts(raw_case, sealed=self.sealed)
        self.assertEqual(sorted((call.args[0], call.args[1]['params'][0]) for call in upstream.call_args_list),
                         sorted((source, block_hash) for source in self.case.sources
                                for block_hash in (self.case.probe_hash, self.case.creation_hash)))
        height = raw_case.quote_height
        block_hash = self.case.quote_successors[-1]
        number_key = rpc_request_key('eth_getBlockByNumber', [hex(height), True])
        body_key = rpc_request_key('eth_getBlockByHash', [block_hash, True])
        for source, records in recorded.items():
            self.assertTrue(records[number_key]['live_number'])
            self.assertNotIn('live_number', records[body_key])
            self.assertFalse(any(json.loads(key)[0] == 'eth_getTransactionReceipt' for key in records))
            body = records[body_key]
            block = dict(chain_key=self.case.chain, number_or_slot=height, hash=block_hash,
                         parent_hash=body['parentHash'], timestamp_ms=int(body['timestamp'], 16) * 1000)
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_SUCCESSOR_RECEIPT_SOURCE_UNBOUND'):
                factory_receipt_logs(records, block, {self.case.new_pool: (SLIPSTREAM_SWAP,)})
            logs = factory_receipt_logs(records, block, {self.case.new_pool: (SLIPSTREAM_SWAP,)}, sealed_successors=True)
            [log] = logs
            self.assertEqual(int(log['logIndex'], 16), 297)

    def test_prefetch_rejects_live_header_disagreement_before_reusing_receipts(self):
        source = self.case.sources[0]
        height = self.case.creation_height + 1
        block_hash = self.case.quote_successors[0]
        sealed = self.sealed[source][height]
        body = sealed[rpc_request_key('eth_getBlockByHash', [block_hash, True])]
        changed = dict(body, receiptsRoot='0x' + '0' * 64)
        header = dict(changed, transactions=[tx['hash'] for tx in body['transactions']])
        with (patch('r02_public_factory_process.capture_rpc_batch', return_value=[header, changed]),
              patch('r02_public_factory_process.capture_rpc_reply') as upstream,
              self.assertRaisesRegex(ValueError, 'SLIPSTREAM_SUCCESSOR_PREFETCH_HEADER')):
            prefetch_evm_block(source, height, True, sealed=sealed)
        upstream.assert_not_called()

    def test_unsealed_state_query_uses_original_upstream_live_and_no_upstream_offline(self):
        source = self.case.sources[0]
        height = self.case.creation_height + 1
        block_hash = self.case.quote_successors[0]
        sealed = self.sealed[source][height].copy()
        proof = dict(jsonrpc='2.0', id=1, method='eth_getProof',
                     params=['0x4200000000000000000000000000000000000016', [], {'blockHash': block_hash, 'requireCanonical': True}])
        bulk = dict(jsonrpc='2.0', id=7, method='eth_getBlockReceipts', params=[block_hash])
        rpc_error = dict(jsonrpc='2.0', id=1, error={'code': -32603, 'message': 'historical state unavailable'})

        def send(url, body):
            req = Request(url, data=json.dumps(body).encode(), headers={'Content-Type': 'application/json'})
            with urlopen(req, timeout=3) as reply:
                return json.load(reply)

        reply = CompletedProcess([], 0, stdout=json.dumps(rpc_error).encode() + b'200')
        with (ExitStack() as stack, redirect_stderr(StringIO()),
              patch('r02_public_factory_process.subprocess.run', return_value=reply) as upstream):
            address = proxy(stack, source, lambda: height, sealed, retain_all=True)
            self.assertEqual(len(send(address, bulk)['result']), 156)
            upstream.assert_not_called()
            self.assertEqual(send(address, proof), rpc_error)
            self.assertEqual(upstream.call_args.args[0][-1], source)
            self.assertEqual(json.loads(upstream.call_args.kwargs['input']), proof)
        miss = Event()
        with (ExitStack() as stack, redirect_stderr(StringIO()),
              patch('r02_public_factory_process.subprocess.run') as upstream):
            address = proxy(stack, source, lambda: height, sealed, offline=True, offline_miss=miss)
            self.assertEqual(send(address, proof), rpc_error)
            with self.assertRaises(HTTPError) as failed:
                send(address, dict(proof, params=proof['params'][:-1] + ['0x1']))
            self.assertEqual(failed.exception.code, 502)
            self.assertTrue(miss.is_set())
            upstream.assert_not_called()


if __name__ == '__main__':
    unittest.main()
