from pathlib import Path
import json
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_owner_pause_audit as audit


class PauseAudit(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.report = dict(passed=True, production_ready=False, distinct_requests=True, scope=audit.LOCAL,
                           owner_pid=1, solana_pid=2, logs={}, waves=[], solana_case='cpmm')
        pair = lambda time: dict(primary=time, original=time + 1)
        self.report['owner_pause'] = dict(stopped_ns=200, pending_ready_ns=pair(400), unready_ns=pair(420),
                                          resumed_ns=600, ready_ns=pair(620))
        # Fixture only exercises capture matching. The protocol-specific checks
        # are independently covered by test_shared_update_quality.
        for target, name, result in [
            (audit, '_cases', {}), (audit.quality, '_bank', ('cpmm', {}, {})),
            (audit, '_owner_evidence', (False, {stage: (dict(block=dict(chain_key=audit.SOLANA)), {})
                                               for stage in ('initial', 'resumed')})),
            (audit.quality, 'quote_grid_request', dict(sellToken='a', buyToken='b')),
            (audit.quality, '_fixed_evm', None), (audit.quality, '_solana', None),
        ]:
            stub = patch.object(target, name, return_value=result)
            stub.start()
            self.addCleanup(stub.stop)
        logs = {r: [] for r in audit.ROUTERS}
        for stage in audit.STAGES:
            for i, name in enumerate(audit.ROUTERS):
                number = len(self.report['waves'])
                graph = 1 + i + int(stage == 'resumed')
                states = {}
                for key in sorted(audit.SCOPE):
                    bank = key == audit.SOLANA
                    if bank and stage == 'pending':
                        continue
                    rejected = bank and stage == 'paused'
                    ref = dict(block=dict(chain_key=key))
                    view = audit.quality.digest(ref)
                    rows = []
                    for j, (kind, direction) in enumerate(audit.QUOTE_DIRECTIONS):
                        start = 100 * number + 50 + 4 * j
                        request = f'{number}:{key}:{j}'
                        row = dict(kind=kind, zero_for_one=direction, started_ns=start, finished_ns=start+1,
                                   elapsed_ns=1)
                        trace = dict(request_id=request, verification='FAST',
                                     duration_ns=dict(total=5, math=1, allocation=1, search=2))
                        if rejected:
                            row.update(sell_token='a', buy_token='b',
                                       request_id=f'{number * 4 + j:032x}',
                                       request_sha256=audit.quality.digest(dict(sellToken='a', buyToken='b')),
                                       reply=dict(status=503, body=dict(error='CHAIN_NOT_READY')))
                            trace.update(http_status=503, error_code='CHAIN_NOT_READY', outcome='state',
                                         request_id=row['request_id'])
                        else:
                            row.update(quote_id=request, request_hash=request)
                            trace.update(http_status=200, outcome='success', kind=kind, snapshot_ref=ref,
                                         quote_view_id=view, requestHash=request, estimate=False)
                            if bank:
                                row['graph_version'] = trace['graph_version'] = graph
                                estimate = request + ':estimate'
                                row.update(estimate_request_hash=estimate,
                                           bound=dict(started_ns=start+2, finished_ns=start+3, elapsed_ns=1))
                                logs[name].append(dict(trace, estimate=True, request_id=estimate, requestHash=estimate))
                            trace.update(quote_id=request)
                        logs[name].append(trace)
                        rows.append(row)
                    states[key] = (dict(ready=False, rejected=rows) if rejected else
                                   dict(ready=True, reference=ref, view=view, rows=rows, parser_pid=2,
                                        router_pid=i+3, graph_version=graph, scope={}))
                live = {k: s for k, s in states.items() if s['ready']}
                self.report['waves'].append(dict(router=name, step=0, stage=stage, observations=states,
                                                 window=audit.common_window(live)))
        for i, name in enumerate(audit.ROUTERS):
            path = self.root / audit.LOGS[name]
            path.parent.mkdir(exist_ok=True)
            data = b''.join(json.dumps(dict(event='quote_trace', fields=row)).encode() + b'\n' for row in logs[name])
            path.write_bytes(data)
            self.report['logs'][name] = dict(path=audit.LOGS[name], pid=i+3, state_directory=name,
                                              sha256=audit.digest(data))

    def check(self):
        return audit.audit_capture(self.root, self.report)

    def test_counts_each_wave_and_each_rejection(self):
        result = self.check()
        self.assertEqual((result['successful_requests'], result['addressed_quotes'], result['rejected_requests']),
                         (256, 240, 8))

    def test_rejections_cannot_be_relabelled_or_replayed_outside_the_pause(self):
        row = self.report['waves'][5]['observations'][audit.SOLANA]['rejected'][0]
        for change in (dict(sell_token='b'), dict(reply=dict(status=503, body=dict(error='OTHER'))),
                       dict(started_ns=620, finished_ns=621), dict(zero_for_one=1),
                       dict(request_sha256='other'), dict(request_id='a' * 32)):
            with self.subTest(change=change), patch.dict(row, change), self.assertRaises(ValueError):
                self.check()

    def test_rejection_ids_cannot_be_swapped_between_directions(self):
        first, second, *_ = self.report['waves'][4]['observations'][audit.SOLANA]['rejected']
        first['request_id'], second['request_id'] = second['request_id'], first['request_id']
        with self.assertRaisesRegex(ValueError, 'TRACE_MISMATCH'):
            self.check()

    def test_restored_graph_matches_replica_generation_and_server_traces(self):
        state = self.report['waves'][6]['observations'][audit.SOLANA]
        for graph in (True, 1, 3, 2.0):
            state['graph_version'] = graph
            for row in state['rows']:
                row['graph_version'] = graph
            with self.subTest(graph=graph), self.assertRaisesRegex(ValueError, 'PAUSE_GRAPH'):
                self.check()
        for wave in (0, 6):
            state = self.report['waves'][wave]['observations'][audit.SOLANA]
            state['graph_version'] = 7 + wave // 6
            for row in state['rows']:
                row['graph_version'] = state['graph_version']
        with self.assertRaisesRegex(ValueError, 'TRACE_MISMATCH'):
            self.check()

    def test_declared_exact_out_first_applies_to_both_directions(self):
        self.report['exact_out_first'] = True
        with self.assertRaisesRegex(ValueError, 'GRID_ORDER'):
            self.check()

    def test_checks_log_even_with_updated_digest(self):
        path = self.root / audit.LOGS['original']
        raw = path.read_bytes().replace(b'CHAIN_NOT_READY', b'OTHER')
        path.write_bytes(raw)
        self.report['logs']['original']['sha256'] = audit.digest(raw)
        with self.assertRaisesRegex(ValueError, 'PAUSE_503'):
            self.check()

    def test_changed_replica_or_wrong_stage(self):
        with patch.dict(self.report['logs']['original'], pid=3), self.assertRaisesRegex(ValueError, 'PROCESS'):
            self.check()
        self.report['waves'][6]['observations'][audit.SOLANA]['parser_pid'] = 7
        with self.assertRaisesRegex(ValueError, 'BANK_PID'):
            self.check()

    def test_stale_or_missing_evm_grid(self):
        states = self.report['waves'][4]['observations']
        with patch.dict(states['evm:1'], ready=False), self.assertRaisesRegex(ValueError, 'REFERENCE'):
            self.check()
        del states['evm:1']
        with self.assertRaisesRegex(ValueError, 'WAVE'):
            self.check()

    def test_both_replicas_must_match_the_published_owner(self):
        state = self.report['waves'][7]['observations'][audit.SOLANA]
        state['reference']['online_generation'] = 2
        state['view'] = audit.quality.digest(state['reference'])
        with self.assertRaisesRegex(ValueError, 'OWNER_REFERENCE'):
            self.check()


class OwnerHistory(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        ref = dict(owner_service='chain-parser-rust', journal_seq=1, online_generation=1, canonical_epoch=1,
                   writer_epoch=1, schema_version=1, owner_assignment_version=1)
        pools = [dict(pool_id='pool', reserve0='200')]
        snapshot = dict(reference=ref, pools=pools, source='RPC_CONTEXT_SLOT_ACCOUNTS', history_gaps=[])
        self.last = dict(snapshot, reference=dict(ref, journal_seq=3, online_generation=2))
        self.owner = dict(initial=snapshot, resumed=snapshot, journal=[])
        self.events = []
        for seq, generation in ((1, 1), (2, 1), (3, 2)):
            kind = 'ONLINE_SCOPE_REVOKED' if seq == 2 else 'ONLINE_BASELINE_COMMIT'
            self.owner['journal'].append(dict(kind=kind, record_id=f'{audit.SOLANA}/{generation}/{seq}',
                                              reference=dict(ref, journal_seq=seq, online_generation=generation),
                                              pools=pools, payload_hash=audit.quality.digest(pools)))
            if seq == 2:
                self.event('block_pipeline_trace', stage='baseline', outcome='error', reorg=False,
                           error_code='PIPELINE_FAILED', duration_us=15_421_736)
                self.event('scope_revoked')
                self.event('chain_sync_failed', error_code='BASELINE_DEADLINE')
            else:
                self.event('baseline_committed', source=snapshot['source'], journal_seq=seq, online_generation=generation)

    def event(self, name, **fields):
        self.events.append(dict(event=name, service='chain-parser-rust', fields=dict(fields, chain_key=audit.SOLANA)))

    def check(self, force=False):
        raw = b''.join(json.dumps(e).encode() + b'\n' for e in self.events)
        (self.root / 'chain-parser-rust.log').write_bytes(raw)
        self.owner['log_sha256'] = audit.digest(raw)
        return audit._owner_history(self.root, self.owner, force)

    def test_same_generation_requires_unchanged_history(self):
        self.owner['journal'] = self.owner['journal'][:1]
        with self.assertRaisesRegex(ValueError, 'LOG_HISTORY'):
            self.check()
        self.events = self.events[:1]
        self.assertFalse(self.check())
        with self.assertRaisesRegex(ValueError, 'EXPECTED_REVOCATION'):
            self.check(True)

    def test_revocation_requires_matching_pool_barrier_and_next_generation(self):
        with self.assertRaisesRegex(ValueError, 'OWNER_RESUMED'):
            self.check()
        self.owner['resumed'] = self.last
        self.assertTrue(self.check(True))
        for edit in (dict(kind='ONLINE_BASELINE_COMMIT'), dict(record_id='bad'), dict(payload_hash='bad'),
                     dict(pools=[]), dict(reference=self.last['reference'])):
            with patch.dict(self.owner['journal'][1], edit), self.assertRaisesRegex(ValueError, 'JOURNAL'):
                self.check()
        with patch.dict(self.last, pools=[]), self.assertRaisesRegex(ValueError, 'OWNER_RESUMED'):
            self.check()
        self.events[3]['fields']['error_code'] = 'OTHER'
        with self.assertRaisesRegex(ValueError, 'LOG_HISTORY'):
            self.check()

    def test_rpc_error_requires_the_long_failed_baseline_before_revocation(self):
        self.owner['resumed'] = self.last
        self.events[3]['fields']['error_code'] = 'RPC_NETWORK'
        self.assertTrue(self.check(True))
        for edit in (dict(stage='other'), dict(reorg=True), dict(outcome='cancelled'), dict(duration_us=14_999_999),
                     dict(duration_us=15_000_000.0), dict(error_code='OTHER'), dict(chain_key='solana:localnet')):
            with self.subTest(edit=edit), patch.dict(self.events[1]['fields'], edit), self.assertRaises(ValueError):
                self.check(True)
        self.events[1], self.events[2] = self.events[2], self.events[1]
        with self.assertRaisesRegex(ValueError, 'LOG_HISTORY'):
            self.check(True)
        del self.events[2]
        with self.assertRaisesRegex(ValueError, 'LOG_HISTORY'):
            self.check(True)
