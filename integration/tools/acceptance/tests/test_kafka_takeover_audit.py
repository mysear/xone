from copy import deepcopy
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import kafka_takeover_audit as audit


class TakeoverAudit(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.out = Path(tmp.name)
        self.logs = {a: [] for a in audit.ROUTERS}
        counts = {k: len(audit.fixture(k)[0]) for k in (audit.EVM, audit.SOLANA)}
        self.report = dict(passed=True, production_ready=False, profile='real-local-pg-kafka-multi-replica',
                           samples=[], takeover_load=[], router_log_sha256={}, fixture_pool_counts=counts)
        for phase, pid, evm, sol in [('initial', 11, 1, 1), ('evm-takeover', 11, 2, 1),
                                     ('router1-recovered', 13, 2, 1), ('solana-takeover', 13, 2, 2)]:
            for alias, process in zip(audit.ROUTERS, [pid, 12]):
                quotes, status = {}, {}
                for key, epoch in ((audit.EVM, evm), (audit.SOLANA, sol)):
                    ref = dict(block=dict(chain_key=key), writer_epoch=epoch, canonical_epoch=1,
                               journal_seq=epoch, online_generation=epoch, owner_assignment_version=1,
                               owner_service=key.split(':')[0])
                    view = key + str(epoch)
                    quotes[key] = dict(snapshotRef=ref, quoteViewId=view, graphVersion=epoch,
                                       consumedIn='10003', grossBuyAmount='23791' if key == audit.EVM else '16952',
                                       refund='0')
                    status[key] = dict(ready=True, snapshot_ref=ref, quote_view_id=view, graph_version=epoch,
                                       scope_pool_count=counts[key])
                self.report['samples'].append(dict(phase=phase, alias=alias, pid=process, status=status, quotes=quotes))
        self.window(audit.EVM, audit.SOLANA, 0, 1000, 'SIGSTOP')
        self.window(audit.SOLANA, audit.EVM, 4, 2000, 'SIGKILL')
        self.write_logs()
        # Match the CLI input: mutating a promotion must not also rewrite
        # a separate Router status that held the same snapshot in memory.
        self.report = json.loads(json.dumps(self.report))

    def write_logs(self):
        for alias, rows in self.logs.items():
            raw = b''.join(json.dumps(dict(event='quote_trace', fields=r)).encode() + b'\n' for r in rows)
            (self.out / f'kafka-{alias}.log').write_bytes(raw)
            self.report['router_log_sha256'][alias] = audit.digest(raw)

    def window(self, target, peer, offset, base, signal):
        samples = self.report['samples'][offset:offset + 4]
        old, new = (samples[i]['status'][target]['snapshot_ref'] for i in (0, 2))
        batches = []
        for index in range(4):
            start = base + 100 * index
            rows = []
            for pos, alias in enumerate(audit.ROUTERS):
                state = samples[pos]['status'][peer]
                for kind in audit.KINDS:
                    req = audit.request_for(peer, 'C' if peer == audit.EVM else 'B', kind, index * 2 + pos)
                    uid = f'{target}-{index}-{alias}-{kind}'
                    result = dict(samples[pos]['quotes'][peer], chainKey=peer, kind=kind, requestHash=uid,
                                  quoteId=uid, onlineGeneration=state['snapshot_ref']['online_generation'])
                    if kind == 'EXACT_OUT':
                        minimum = '3785' if peer == audit.EVM else '5311'
                        result.update(requiredSellAmount=minimum, consumedIn=minimum, grossBuyAmount=req['buyAmount'],
                                      buyAmount=req['buyAmount'])
                    sent = start + 10 * len(rows)
                    rows.append(dict(alias=alias, pid=samples[pos]['pid'], started_ns=sent, finished_ns=sent + 9,
                                     request=req, result=result, request_id=uid))
                    self.logs[alias].append(dict(request_id=uid, requestHash=uid, quote_id=uid, kind=kind,
                        estimate=False, verification='FAST', http_status=200, outcome='success',
                        budget_exhausted=peer == audit.EVM and kind == 'EXACT_OUT',
                        graph_version=state['graph_version'], quote_view_id=state['quote_view_id'],
                        snapshot_ref=state['snapshot_ref'], duration_ns=dict(total=8, search=2, math=2, allocation=2)))
            batches.append(dict(started_ns=start, finished_ns=start + 45, before=dict.fromkeys(audit.ROUTERS, old),
                                after=dict.fromkeys(audit.ROUTERS, old if index < 3 else new),
                                old_on_both=index < 3, rows=rows))
        self.report['takeover_load'].append(dict(target=target, peer=peer, initial=batches[0], batches=batches[1:],
            trigger_ns=base + 46, triggered_ns=base + 47, promoted=new, signal=signal, owner_pid=20 + offset))

    def test_complete_and_mutated_windows(self):
        result = audit.audit_capture(self.out, self.report)
        self.assertTrue(result['passed'])
        self.assertEqual(result['windows'][audit.EVM]['old_on_both'], 2)
        self.assertEqual(result['windows'][audit.SOLANA]['per_router']['router1']['EXACT_OUT']['count'], 3)
        self.assertEqual(result['windows'][audit.SOLANA]['per_router']['router1']['EXACT_OUT']['budget_exhausted'], 3)
        self.assertEqual(result['windows'][audit.EVM]['per_router']['router2']['EXACT_OUT']['budget_exhausted'], 0)
        for field, value in [('trigger_ns', 1001), ('owner_pid', 11), ('signal', 'SIGKILL'), ('batches', [])]:
            with self.subTest(field=field), self.assertRaises(ValueError):
                report = deepcopy(self.report)
                report['takeover_load'][0][field] = value
                audit.audit_capture(self.out, report)
        for field, value in [('started_ns', 1000), ('pid', 12), ('request_id', 'missing')]:
            with self.subTest(field=field), self.assertRaises(ValueError):
                report = deepcopy(self.report)
                report['takeover_load'][0]['batches'][0]['rows'][0][field] = value
                audit.audit_capture(self.out, report)
        report = deepcopy(self.report)
        report['fixture_pool_counts'][audit.EVM] += 1
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_SAMPLE_VIEW'):
            audit.audit_capture(self.out, report)
        report = deepcopy(self.report)
        report['takeover_load'][0]['batches'][0]['rows'][1]['result']['grossBuyAmount'] = '9001'
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_DRIFT'):
            audit.audit_capture(self.out, report)
        report = deepcopy(self.report)
        report['takeover_load'][0]['promoted']['canonical_epoch'] = 2
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_WRITER'):
            audit.audit_capture(self.out, report)

    def test_independent_fixture_amounts(self):
        for chain, exact_in, exact_out in [(audit.EVM, 23791, 3785), (audit.SOLANA, 16952, 5311)]:
            amounts = {'EXACT_IN': ('10003', str(exact_in)), 'EXACT_OUT': (str(exact_out), '9000')}
            quality = audit._quality(chain, amounts)
            self.assertLess(quality['output_one_less'], 9000)
            self.assertGreaterEqual(quality['output_at_minimum'], 9000)
            for kind, changed in [('EXACT_IN', ('10003', str(exact_in - 1))),
                                  ('EXACT_OUT', (str(exact_out + 1), '9000'))]:
                with self.assertRaisesRegex(ValueError, 'TAKEOVER_QUALITY_AMOUNT'):
                    audit._quality(chain, {**amounts, kind: changed})

    def test_fixture_proof_is_direction_and_fee_specific(self):
        pools, pair = audit.fixture(audit.EVM)
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_V2_PATHS'):
            audit._v2(pools, pair[::-1], 10003, 9000, 20000)
        pools, pair = deepcopy(audit.fixture(audit.SOLANA))
        pools[0]['raydium_cpmm']['creator_fee_enabled'] = False
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_RAYDIUM_POOL'):
            audit._raydium(pools, pair, 9000, 20000)

    def test_promoted_before_but_unavailable_after_is_not_a_complete_window(self):
        for unavailable in [audit.ROUTERS, ('router1',), ('router2',)]:
            with self.subTest(unavailable=unavailable), self.assertRaisesRegex(ValueError, 'TAKEOVER_FINAL_PAIR'):
                report = deepcopy(self.report)
                window = report['takeover_load'][0]
                last = window['batches'][-1]
                last['before'] = dict.fromkeys(audit.ROUTERS, window['promoted'])
                for alias in unavailable:
                    last['after'][alias] = None
                audit.audit_capture(self.out, report)

    def test_tampered_trace_and_missing_computation(self):
        self.logs['router1'][2]['duration_ns']['math'] = 0
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_TRACE_WORK'):
            self.write_logs()
            audit.audit_capture(self.out, self.report)
        self.logs['router1'][2]['quote_id'] = 'replaced'
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_TRACE_MISMATCH'):
            self.write_logs()
            audit.audit_capture(self.out, self.report)
        (self.out / 'kafka-router1.log').write_bytes(b'')
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_LOG_DIGEST'):
            audit.audit_capture(self.out, self.report)
