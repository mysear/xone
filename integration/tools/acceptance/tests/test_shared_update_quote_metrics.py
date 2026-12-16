from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_quote_metrics as metrics


class QuoteMetricsTests(unittest.TestCase):
    def setUp(self):
        self.groups = {}
        self.traces = []
        for i, key in enumerate(sorted(metrics.SCOPE)):
            times = [1000000, 1000001, 999999, 2000999 + i * 1000] * (2 if key == metrics.SOLANA else 1)
            self.groups[key] = times
            for j, ns in enumerate(times):
                self.traces.append(dict(kind=metrics.KINDS[j % 2], snapshot_ref=dict(block=dict(chain_key=key)),
                                        metered_duration_ns=ns, duration_ns=dict(total=ns + 1000000)))
        self.lines = list(metrics.expected_lines(self.groups))

    def check(self, lines, pid=17):
        sample = dict(lines=lines, phase='primary', pid=pid)
        waves = [dict(observations={metrics.SOLANA: dict(router_pid=17)})]
        return metrics.check_router(sample, 'primary', 17, waves, self.traces)

    def test_bucket_boundaries_and_sum_truncation(self):
        self.assertEqual(self.check(self.lines)['per_chain'][metrics.SOLANA], 8)
        label = 'chain="evm:1",verification="FAST"'
        self.assertIn(f'xone_quote_chain_mode_duration_seconds_bucket{{{label},le="0.001"}} 2', self.lines)
        self.assertIn(f'xone_quote_chain_mode_duration_seconds_sum{{{label}}} 0.004999', self.lines)
        self.assertIn('xone_quote_mode_requests_total{verification="FAST"} 36', self.lines)

    def test_missing_duplicate_failure_and_tampered_buckets(self):
        for lines in (self.lines[:-1], self.lines + self.lines[:1]):
            with self.assertRaisesRegex(ValueError, 'QUOTE_METRICS_MISMATCH'):
                self.check(lines)
        for field in ('result="cancelled"', 'result="failed"', 'le="0.001"', 'le="+Inf"',
                      'kind="EXACT_OUT"', 'xone_quote_mode_duration_seconds_count'):
            changed = self.lines.copy()
            i = next(i for i, line in enumerate(changed) if field in line)
            changed[i] = changed[i].rsplit(' ', 1)[0] + ' 99'
            with self.assertRaisesRegex(ValueError, 'QUOTE_METRICS_MISMATCH'):
                self.check(changed)

    def test_same_count_chain_swap_and_pid_substitution(self):
        groups = self.groups.copy()
        groups['evm:56'], groups['evm:1'] = groups['evm:1'], groups['evm:56']
        with self.assertRaisesRegex(ValueError, 'QUOTE_METRICS_MISMATCH'):
            self.check(list(metrics.expected_lines(groups)))
        with self.assertRaisesRegex(ValueError, 'QUOTE_METRICS_PID'):
            self.check(self.lines, pid=18)

    def test_trace_requires_inner_duration_and_matching_directions(self):
        self.traces[0]['kind'] = 'EXACT_OUT'
        with self.assertRaisesRegex(ValueError, 'QUOTE_METRICS_GRID'):
            self.check(self.lines)
        self.traces[0]['metered_duration_ns'] = self.traces[0]['duration_ns']['total'] + 1
        with self.assertRaisesRegex(ValueError, 'QUOTE_METRICS_TIME'):
            self.check(self.lines)

    def test_original_metrics_cannot_extend_into_first_advance_before_crash(self):
        sample = dict(start_ns=10, finished_ns=16)
        report = dict(stopped_ns=18, advances_ns=[15, 25],
                      quote_metrics=dict.fromkeys(metrics.LOGS, sample))
        timing = dict(passed=True, report_sha256='abc', waves=[dict(router='original', finished_ns=9)])
        with patch.object(metrics, 'audit', return_value=timing), \
                patch.object(metrics, 'read', return_value=(report, 'abc')):
            with self.assertRaisesRegex(ValueError, 'QUOTE_METRICS_ORDER'):
                metrics.verify(Path('.'))


if __name__ == '__main__':
    unittest.main()
