import hashlib
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_replay_latency as latency


class ReplayLatencyTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        self.traces = []
        self.fault = latency.CHAINS[0]
        self.report = dict(passed=True, fault_chain=self.fault, joint=dict(windows={}))
        self.report['initial'] = self.phase(1)
        for name, start in [('offline', 2), ('single_source', 3)]:
            self.report[name] = self.phase(start, offline=True)
        self.report['recovered'] = self.phase(4)
        delivery = dict(held_ns=dict.fromkeys(latency.SCOPE, 4), release_ns=10)
        self.report['replica'] = dict(load_waves=2, delivery=delivery, hold_started_ns=5, hold_ns=4,
                                      healthy_during=self.phase(5), healthy_extra=[self.phase(7)],
                                      healthy_after=self.phase(10))
        for label, start in [('replica.healthy_during', 5), ('replica.healthy_during.2', 7)]:
            self.report['joint']['windows'][label] = dict(started_ns=start, finished_ns=start + 1, elapsed_ns=1)

    def trace(self, **row):
        self.traces.append(dict(request_id=str(len(self.traces)), verification='FAST',
                                duration_ns=dict(total=123), **row))

    def phase(self, start, offline=False):
        phase = {}
        for chain in sorted(latency.SCOPE):
            if offline and chain == self.fault:
                phase[chain] = dict(ready=False, rejected=[dict(reply=dict(status=503)) for _ in range(4)])
                for _ in range(4):
                    self.trace(http_status=503, error_code='CHAIN_NOT_READY')
                continue
            reference = dict(block=dict(chain_key=chain))
            rows = []
            for i, (kind, direction) in enumerate(latency.QUOTE_DIRECTIONS):
                key = f'{chain}-{i}' if chain == latency.SOLANA else f'{chain}-{i}-{start}'
                fields = dict(snapshot_ref=reference, quote_view_id='view', kind=kind,
                              outcome='success', http_status=200)
                row = dict(kind=kind, zero_for_one=direction, quote_id=key, request_hash=key,
                           started_ns=start, finished_ns=start + 1)
                if chain == latency.SOLANA:
                    row.update(estimate_request_hash='e' + key, bound=dict(started_ns=start + 1, finished_ns=start + 2))
                    self.trace(estimate=True, requestHash='e' + key, **fields)
                self.trace(estimate=False, requestHash=key, quote_id=key, **fields)
                rows.append(row)
            phase[chain] = dict(ready=True, reference=reference, view='view', rows=rows)
        return phase

    def check(self):
        log = b''.join(json.dumps(dict(event='quote_trace', fields=r)).encode() + b'\n' for r in self.traces)
        (self.directory / 'dex-router.log').write_bytes(log)
        self.report['replica']['primary_log_sha256'] = hashlib.sha256(log).hexdigest()
        (self.directory / 'report.json').write_text(json.dumps(self.report))
        return latency.audit(self.directory)

    def test_repeated_requests_count_as_distinct_measurements(self):
        self.traces[:36] = reversed(self.traces[:36])
        result = self.check()
        self.assertTrue(result['passed'])
        self.assertEqual(result['overall']['count'], 244)
        self.assertEqual(result['during']['count'], 72)
        self.assertEqual(result['during']['repeated_requests'], 8)
        self.assertEqual(result['during']['repeated_quote_ids'], 4)
        self.assertEqual(result['outage_503'], 8)

    def test_held_tail_fails_even_when_overall_passes(self):
        self.traces[-37]['duration_ns']['total'] = 500_000_001
        result = self.check()
        self.assertTrue(result['overall']['passed'])
        self.assertFalse(result['passed'])
        self.assertEqual(result['during']['p99_ns'], 500_000_001)

    def test_log_changed_after_capture(self):
        self.check()
        with (self.directory / 'dex-router.log').open('ab') as log:
            log.write(b' ')
        with self.assertRaisesRegex(ValueError, 'PRIMARY_LOG_DIGEST'):
            latency.audit(self.directory)

    def test_missing_success(self):
        self.traces.pop()
        with self.assertRaisesRegex(ValueError, 'TRACE_MISMATCH'):
            self.check()

    def test_corrupted_estimate(self):
        next(r for r in self.traces if r.get('estimate'))['requestHash'] = 'other'
        with self.assertRaisesRegex(ValueError, 'TRACE_MISMATCH'):
            self.check()

    def test_replayed_trace(self):
        self.traces[-1] = self.traces[-2]
        with self.assertRaisesRegex(ValueError, 'DUPLICATE_REQUEST_ID'):
            self.check()

    def test_503_outside_fault(self):
        self.trace(http_status=503, error_code='CHAIN_NOT_READY')
        with self.assertRaisesRegex(ValueError, 'UNEXPECTED_REFUSAL'):
            self.check()

    def test_truncated_hold(self):
        self.report['replica']['hold_ns'] = 3
        with self.assertRaisesRegex(ValueError, 'REPLICA_LOAD_TIME'):
            self.check()

    def test_invalid_latency(self):
        self.traces[0]['duration_ns']['total'] = True
        with self.assertRaisesRegex(ValueError, 'TRACE_DURATION'):
            self.check()
