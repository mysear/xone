from copy import deepcopy
from concurrent.futures import ThreadPoolExecutor
import io
import json
from pathlib import Path
import sys
from types import SimpleNamespace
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
                         planHash='plan', quoteId='id', requestHash='request', verification={'level': 'INDICATIVE'})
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

    def test_load_changes_only_recipient_and_checks_execution_binding(self):
        for request, _ in self.case['rows']:
            request.update(caller='caller', recipient='original')
        target = f'0x{0xbeef + 2:040x}'
        for reply in self.replies:
            reply['body']['executionBinding'] = dict(caller='caller', recipient=target,
                                                     requestHash='request', quoteViewId='view')
        with patch.object(replay, 'read_http', side_effect=self.replies) as read:
            rows = replay.grid_check(self.case, self.baseline, self.status, 'router', 'token', wave=2)
            self.assertEqual([call.args[2] for call in read.call_args_list],
                             [dict(req, recipient=target) for req, _ in self.case['rows']])
            self.assertTrue(all(row['recipient'] == target for row in rows))
            self.assertTrue(all(req['recipient'] == 'original' for req, _ in self.case['rows']))
        for field in ('caller', 'recipient', 'requestHash', 'quoteViewId'):
            with patch.dict(self.replies[0]['body']['executionBinding'], {field: 'stale'}), \
                    patch.object(replay, 'read_http', side_effect=self.replies), \
                    self.assertRaisesRegex(ValueError, 'LOAD_BINDING'):
                replay.grid_check(self.case, self.baseline, self.status, 'router', 'token', wave=2)

    def test_wrong_vm_amount_or_archive(self):
        proof = self.case['rows'][2][1]
        for key in ('amount_in', 'amount_out', 'report_sha256'):
            with patch.dict(proof, {key: '999'}), self.assertRaises(ValueError):
                self.check()

    def test_recovery_pins_state_and_advances_only_journal_generation_and_writer(self):
        restored = replay.recovery_case(self.case)
        expected = deepcopy(self.baseline)
        expected['reference'].update(journal_seq=3, online_generation=2, writer_epoch=2)
        self.assertEqual(restored['baseline'], expected)
        self.assertEqual(self.baseline['reference']['journal_seq'], 1)
        for reply in self.replies:
            reply['body']['snapshotRef'] = deepcopy(expected['reference'])

        def check(baseline):
            with patch.object(replay, 'read_http', side_effect=self.replies):
                return replay.grid_check(restored, baseline, self.status, 'url', 'token')

        self.assertEqual(len(check(expected)), 4)
        for field in ('journal_seq', 'online_generation', 'writer_epoch', 'canonical_epoch'):
            altered = deepcopy(expected)
            altered['reference'][field] += 1
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'ARCHIVED_BASELINE_MISMATCH'):
                check(altered)
        self.replies[-1]['body']['snapshotRef'] = self.baseline['reference']
        with self.assertRaisesRegex(ValueError, 'snapshot or pool mismatch'):
            check(expected)

    def test_dual_endpoint_evidence_is_phase_and_height_specific(self):
        pinned = dict(method='eth_getBlockByNumber', params=['0xa', False], error=None)
        identity = dict(method='eth_chainId', params=[], error=None)
        failed = dict(identity, error=dict(message=replay.OUTAGE))
        sources = [SimpleNamespace(height=10, trace=[failed]) for _ in range(2)]
        replay.phase_evidence('offline', sources, [0, 0])
        sources[0].trace.extend([identity, pinned])
        sources[1].trace.append(dict(pinned, error=failed['error']))
        with self.assertRaisesRegex(ValueError, 'SINGLE_SOURCE_NOT_ISOLATED'):
            replay.phase_evidence('single_source', sources, [1, 1])
        sources[1].trace[-1] = failed
        replay.phase_evidence('single_source', sources, [1, 1])
        sources[1].trace.append(pinned)
        with self.assertRaisesRegex(ValueError, 'SINGLE_SOURCE_NOT_ISOLATED'):
            replay.phase_evidence('single_source', sources, [1, 1])
        sources[0].trace.extend([identity, pinned, pinned])
        sources[1].trace.extend([identity, dict(pinned, params=['latest', False]), pinned])
        with self.assertRaisesRegex(ValueError, 'MISSING_DUAL_CONFIRMATION'):
            replay.phase_evidence('recovered', sources, [3, 3])
        sources[1].trace.append(pinned)
        with self.assertRaisesRegex(ValueError, 'MISSING_DUAL_CONFIRMATION'):
            replay.phase_evidence('recovered', sources, [3, 4])
        result = replay.phase_evidence('recovered', sources, [3, 3])
        self.assertEqual(result['secondary']['pinned_headers'], 2)

    def test_dual_endpoint_rejection_requires_matching_new_sync_failure(self):
        error = 'FORK_INDEPENDENT_PROVIDER_REQUIRED'
        def event(name='chain_sync_failed', code=error, key='evm:1'):
            return json.dumps(dict(event=name, fields=dict(chain_key=key, error_code=code))) + '\n'
        prefix = event('unrelated') + event(key='evm:56') + event(code='FORK_CONFIRMATION_UNAVAILABLE')
        log = io.StringIO(prefix + event())
        self.assertEqual(replay.wait_rejection(log, 'evm:1'), error)
        self.assertEqual(log.read(), '')
        with patch.object(replay.time, 'monotonic', side_effect=[0, 1, 61]), patch.object(replay.time, 'sleep'):
            with self.assertRaisesRegex(RuntimeError, 'MISSING_REJECTION'):
                replay.wait_rejection(log, 'evm:1')

    def test_stale_quote_rejected(self):
        self.replies[-1]['body']['snapshotRef']['online_generation'] += 1
        with self.assertRaisesRegex(ValueError, 'snapshot or pool mismatch'):
            self.check()

    def test_replica_requires_full_scope_and_matching_current_references(self):
        primary = {k: dict(ready=True, reference=dict(journal_seq=3)) for k in replay.CHAINS}
        secondary = deepcopy(primary)
        replay.replica_match(primary, secondary, 'recovered')
        secondary['evm:1']['reference']['journal_seq'] = 1
        with self.assertRaisesRegex(ValueError, 'REPLICA_MISMATCH:recovered:evm:1'):
            replay.replica_match(primary, secondary, 'recovered')
        secondary['evm:1'] = dict(ready=False)
        with self.assertRaisesRegex(ValueError, 'REPLICA_MISMATCH'):
            replay.replica_match(primary, secondary, 'offline')
        primary['evm:1'] = dict(ready=False)
        replay.replica_match(primary, secondary, 'offline')
        secondary.pop('evm:10')
        with self.assertRaisesRegex(ValueError, 'INCOMPLETE_REPLICA_SCOPE'):
            replay.replica_match(primary, secondary, 'offline')

    def test_rebuild_holds_owner_baseline_until_explicit_release(self):
        get = replay.read_http
        path = '/internal/chains/evm:1/baseline'
        journal = '/internal/chains/evm:1/journal?after=3'
        reply = dict(status=200, body=self.baseline)
        delivery = replay.BaselineDelivery(('evm:1',))
        with patch.object(replay, 'read_http', return_value=reply) as owner, ThreadPoolExecutor(1) as pool:
            with replay.held_baselines('owner', 'token', delivery) as relay:
                self.assertEqual(get(relay + path, 'wrong')['status'], 403)
                self.assertEqual(get(relay + journal, 'token')['status'], 403)
                owner.assert_not_called()
                future = pool.submit(get, relay + path, 'token')
                delivery.wait_all(delivery.held_ns, 3)
                owner.assert_called_once_with('owner' + path, 'token')
                self.assertEqual(delivery.refs, {'evm:1': self.baseline['reference']})
                self.assertFalse(future.done())
                delivery.release()
                self.assertEqual(future.result(timeout=3), reply)
                delivery.wait_all(delivery.written_ns, 3)
                delivery.stopping()
        self.assertEqual(delivery.evidence()['cancelled_polls'], [])

    def test_two_relays_hold_only_their_own_chains_and_wait_for_every_delivery(self):
        get = replay.read_http
        sol = 'solana:mainnet-beta'
        sol_path = '/internal/chains/' + sol + '/baseline'
        fault_path = '/internal/chains/evm:1/baseline'
        other_path = '/internal/chains/evm:56/baseline'

        def fetch(url, token):
            return dict(status=200, body=dict(reference=url))

        delivery = replay.BaselineDelivery(('evm:1', 'evm:56', sol))
        with patch.object(replay, 'read_http', side_effect=fetch), ThreadPoolExecutor(3) as pool, \
                replay.held_baselines('go', 'token', delivery) as go, \
                replay.held_baselines('rust', 'token', delivery, (sol,)) as rust:
            self.assertEqual(get(go + sol_path, 'token')['status'], 403)
            self.assertEqual(get(rust + fault_path, 'token')['status'], 403)
            self.assertEqual(get(rust + sol_path, 'wrong')['status'], 403)
            other = pool.submit(get, go + other_path, 'token')
            bank = pool.submit(get, rust + sol_path, 'token')
            with self.assertRaisesRegex(ValueError, 'MISSING_REPLICA_BASELINES.*evm:1'):
                delivery.wait_all(delivery.held_ns, 0)
            evm = pool.submit(get, go + fault_path, 'token')
            delivery.wait_all(delivery.held_ns, 3)
            self.assertFalse(bank.done() or evm.done() or other.done())
            self.assertEqual(delivery.refs[sol], 'rust' + sol_path)
            self.assertEqual(delivery.refs['evm:1'], 'go' + fault_path)
            self.assertFalse(delivery.written_ns)
            delivery.release()
            delivery.wait_all(delivery.written_ns, 3)
            self.assertEqual(evm.result(timeout=3), fetch('go' + fault_path, 'token'))
            self.assertEqual(other.result(timeout=3), fetch('go' + other_path, 'token'))
            self.assertEqual(bank.result(timeout=3), fetch('rust' + sol_path, 'token'))
            delivery.stopping()
        self.assertEqual(set(delivery.evidence()['first_written_ns']), delivery.scope)

    def test_relay_rejects_initial_or_midrun_disconnect_and_records_only_exit_cancellation(self):
        key = 'evm:1'
        for written, stopping, error in [(False, True, BrokenPipeError()), (True, False, BrokenPipeError()),
                                         (True, True, ValueError())]:
            delivery = replay.BaselineDelivery((key,))
            if written:
                delivery.written(key)
            if stopping:
                delivery.stopping()
            delivery.failed(key, error)
            with self.assertRaisesRegex(ValueError, 'REPLICA_RELAY_FAILURE'):
                delivery.wait_all(delivery.written_ns, 0)
        delivery = replay.BaselineDelivery((key,))
        delivery.held_ns[key] = 1
        delivery.release()
        delivery.written(key)
        delivery.stopping()
        delivery.failed(key, BrokenPipeError())
        event, = delivery.evidence()['cancelled_polls']
        self.assertEqual(event['chain'], key)
        self.assertGreaterEqual(event['at_ns'], delivery.stopping_ns)

    def test_relay_reports_handler_errors_instead_of_silently_retrying(self):
        delivery = replay.BaselineDelivery(('evm:1',))
        get = replay.read_http
        with patch.object(replay, 'read_http', return_value=dict(status=503)), \
                replay.held_baselines('go', 'token', delivery) as relay:
            get(relay + '/internal/chains/evm:1/baseline', 'token')
            with self.assertRaisesRegex(ValueError, 'REPLICA_RELAY_FAILURE'):
                delivery.wait_all(delivery.held_ns, 3)

    def test_joint_replica_requires_matching_solana_reference(self):
        sol = 'solana:mainnet-beta'
        scope = replay.CHAINS + (sol,)
        primary = {key: dict(ready=True, reference=dict(journal_seq=1)) for key in scope}
        peer = deepcopy(primary)
        replay.replica_match(primary, peer, 'recovered', scope)
        peer[sol]['reference']['journal_seq'] = 2
        with self.assertRaisesRegex(ValueError, 'REPLICA_MISMATCH:recovered:solana'):
            replay.replica_match(primary, peer, 'recovered', scope)
        del primary[sol], peer[sol]
        with self.assertRaisesRegex(ValueError, 'INCOMPLETE_REPLICA_SCOPE'):
            replay.replica_match(primary, peer, 'recovered', scope)

    def test_replica_rebuild_requires_recovery(self):
        argv = ['replay', '--go-parser', 'p', '--router', 'r', '--reports', 'reports', '--out', 'out',
                '--rebuild-replica']
        with patch.object(sys, 'argv', argv), patch.object(sys, 'stderr', io.StringIO()) as err:
            with self.assertRaises(SystemExit):
                replay.main()
            self.assertIn('--rebuild-replica requires --recover-in-place', err.getvalue())

    def test_joint_replay_requires_recovery_and_paired_options(self):
        argv = ['replay', '--go-parser', 'p', '--router', 'r', '--reports', 'reports', '--out', 'out']
        joint = ['--solana-parser', 'rust', '--solana-case', 'clmm']
        for flags, message in [(joint[:2], 'specified together'), (joint[2:], 'specified together'),
                               (joint, 'requires --recover-in-place'),
                               (joint + ['--rebuild-replica'], 'requires --recover-in-place')]:
            with self.subTest(flags=flags), patch.object(sys, 'argv', argv + flags), \
                    patch.object(sys, 'stderr', io.StringIO()) as err:
                with self.assertRaises(SystemExit):
                    replay.main()
                self.assertIn(message, err.getvalue())
        with patch.object(sys, 'argv', argv + joint + ['--recover-in-place', '--rebuild-replica']), \
                patch.object(Path, 'resolve', side_effect=FileNotFoundError), self.assertRaises(FileNotFoundError):
            replay.main()

    def test_load_requires_joint_rebuild_and_positive_waves(self):
        argv = ['replay', '--go-parser', 'p', '--router', 'r', '--reports', 'reports', '--out', 'out',
                '--recover-in-place', '--replica-load-waves']
        joint = ['--solana-parser', 'rust', '--solana-case', 'clmm']
        for flags in [['2', '--rebuild-replica'], ['2'] + joint, ['0', '--rebuild-replica'] + joint]:
            with patch.object(sys, 'argv', argv + flags), patch.object(sys, 'stderr', io.StringIO()) as err, \
                    self.assertRaises(SystemExit):
                replay.main()
            self.assertIn('--replica-load-waves requires', err.getvalue())

    def test_load_requires_stable_views_distinct_quotes_and_ordered_held_batches(self):
        scope = (*replay.CHAINS, 'solana')
        def batch(at):
            result = {}
            for chain in scope:
                rows = []
                for i in range(4):
                    key = f'{chain}.{i}.{at}'
                    row = dict(started_ns=at, finished_ns=at + 1, request_hash=key, quote_id=key)
                    if chain == 'solana':
                        row['bound'] = dict(started_ns=at + 1, finished_ns=at + 2)
                    rows.append(row)
                result[chain] = dict(ready=True, reference=chain, view='v', rows=rows)
            return result

        first, extra = batch(10), batch(12)
        rebuild = dict(load_waves=2, healthy_during=first, healthy_extra=[extra], hold_started_ns=10, hold_ns=4)
        replay.check_load(rebuild, batch(5), scope)
        for target, change, error in [
                (rebuild, dict(load_waves=3), 'LOAD_COUNT'),
                (extra['evm:1'], dict(view='old'), 'LOAD_VIEW'),
                (extra['solana'], dict(reference='changed'), 'REPLICA_MISMATCH'),
                (extra['solana']['rows'][0]['bound'], dict(finished_ns=15), 'LOAD_TIME'),
                (extra['evm:1']['rows'][0], dict(started_ns=11), 'LOAD_TIME'),
                (extra['evm:1']['rows'][0], dict(quote_id='evm:1.0.10'), 'LOAD_DUPLICATE'),
                (extra['evm:1']['rows'][0], dict(request_hash='evm:1.0.10'), 'LOAD_DUPLICATE')]:
            with patch.dict(target, change), self.assertRaisesRegex(ValueError, error):
                replay.check_load(rebuild, batch(5), scope)

    def test_joint_window_excludes_gaps_and_includes_rejected_requests(self):
        observations = {key: dict(ready=True, rows=[dict(started_ns=1, finished_ns=10)])
                        for key in replay.CHAINS}
        observations['solana'] = dict(ready=True, rows=[dict(started_ns=1, finished_ns=3),
                                                        dict(started_ns=6, finished_ns=12)])
        rejection = dict(started_ns=3, finished_ns=6)
        observations['evm:1'] = dict(ready=False, rejected=[rejection])
        with self.assertRaisesRegex(ValueError, 'NO_COMMON_QUOTE_WINDOW'):
            replay.common_window(observations)
        rejection.update(finished_ns=9)
        self.assertEqual(replay.common_window(observations), dict(started_ns=6, finished_ns=9, elapsed_ns=3))

    def test_quote_gate_after_readiness_before_http(self):
        with patch.object(replay, 'read_http', side_effect=self.replies) as read:
            starts = []
            rows = replay.grid_check(self.case, self.baseline, self.status, 'router', 'token',
                                     before_quotes=lambda: starts.append(read.call_count))
            self.assertEqual(starts, [0])
        with patch.object(replay, 'read_http', return_value=self.unavailable) as read:
            rejected = replay.check_rejection(self.case, 'parser', 'router', 'token',
                                              before_quotes=lambda: starts.append(read.call_count))
            self.assertEqual(starts, [0, 2])
        for row in rows + rejected['rejected']:
            self.assertEqual(row['elapsed_ns'], row['finished_ns'] - row['started_ns'])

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
        log = io.StringIO(json.dumps(dict(event='chain_sync_failed',
                                         fields=dict(chain_key='evm:1', error_code=error))) + '\n')
        self.assertEqual(replay.wait_rejection(log, 'evm:1'), error)
        log.seek(0)
        with patch.object(replay.time, 'monotonic', side_effect=[0, 1, 61]), self.assertRaises(RuntimeError):
            replay.wait_rejection(log, 'evm:56')


if __name__ == '__main__':
    unittest.main()
