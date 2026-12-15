import json
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_rocksdb as rocks


def lines(**overrides):
    fields = dict(metrics_available=1, wal_written_bytes_total=64, flush_written_bytes_total=20,
                  compaction_read_bytes_total=12, compaction_written_bytes_total=9,
                  sst_bytes=10, compaction_debt_bytes=1, flushes_in_progress=1, compactions_in_progress=0)
    fields.update(overrides)
    return [f'xone_rocksdb_{name}{{chain="solana:mainnet-beta"}} {value}' for name, value in fields.items()]


class RocksDBTests(unittest.TestCase):
    def setUp(self):
        self.timing = dict(waves=[dict(router=router, stage=stage, finished_ns=n)
                                  for router, stage, n in [('original', 'initial', 8), ('primary', 'stable', 19),
                                                          ('primary', 'stable', 29), ('rebuilt', 'restored', 39)]],
                           recovery=dict(original_stopped_ns=14, rebuild_start_ns=35),
                           actual_overlap=dict(steps=[dict(advance_ns=15), dict(advance_ns=25)]))
        phases = [('initial', 10), ('stable_1', 20), ('stable_2', 30), ('restored', 40)]
        self.samples = [dict(phase=phase, parser_pid=27, start_ns=n, wall_ns=n+500, clock_end_ns=n+1,
                             finished_ns=n+2, lines=lines()) for phase, n in phases]
        self.report = dict(rocksdb=self.samples, solana_pid=27, owner_pid=28,
                           waves=[dict(observations={rocks.SOLANA: dict(parser_pid=27)}) for _ in phases])

    def test_fixed_bank_allows_idle_counters_and_decreasing_gauges(self):
        self.samples[-1]['lines'] = lines(sst_bytes=0, compaction_debt_bytes=0, flushes_in_progress=0)
        snapshots, offsets = rocks.check_samples(self.report, self.timing)
        self.assertEqual(offsets, (499, 500))
        self.assertEqual(snapshots['restored']['wal_written_bytes_total'], 64)

    def test_unavailable_or_incomplete_never_counts_as_zero(self):
        for bad in [lines(metrics_available=0)[:1], lines(metrics_available=0), lines(wal_written_bytes_total=0),
                    lines()[:-1], lines() + lines()[:1], lines(unknown=5), lines(sst_bytes=-1),
                    [row.replace(rocks.SOLANA, 'evm:56') for row in lines()]]:
            with self.assertRaises(ValueError):
                rocks.parse_metrics(bad)

    def test_rejects_counter_rewind_and_unrelated_samples(self):
        for fields in [dict(lines=lines(**{key: 0})) for key in rocks.COUNTERS] + [
                dict(parser_pid=28), dict(phase='initial'), dict(start_ns=18), dict(finished_ns=26)]:
            with patch.dict(self.samples[1], fields), self.assertRaises(ValueError):
                rocks.check_samples(self.report, self.timing)
        self.report['waves'][2]['observations'][rocks.SOLANA]['parser_pid'] = 29
        with self.assertRaisesRegex(ValueError, 'ROCKSDB_PID'):
            rocks.check_samples(self.report, self.timing)

    @patch('shared_update_rocksdb.collect_metrics', return_value=dict(lines=lines()))
    def test_live_parser_required_throughout_scrape(self, scrape):
        bank = SimpleNamespace(url='http://127.0.0.1:10001', process=Mock(pid=27))
        bank.process.poll.side_effect = [None, None, None, 0]
        self.assertEqual(rocks.collect(bank, 'initial')['parser_pid'], 27)
        scrape.assert_called_once_with(bank.url, 'initial', 'rocksdb')
        with self.assertRaisesRegex(ValueError, 'ROCKSDB_PARSER_EXIT'):
            rocks.collect(bank, 'initial')

    @patch('shared_update_rocksdb.time.sleep')
    @patch('shared_update_rocksdb.collect_metrics')
    def test_only_single_busy_marker_retries_and_keeps_each_attempt(self, scrape, sleep):
        bank = SimpleNamespace(url='http://127.0.0.1:10001', process=Mock(pid=27))
        bank.process.poll.return_value = None
        busy = lines(metrics_available=0)[:1]
        attempts = [dict(lines=busy, start_ns=n) for n in range(3)]
        scrape.side_effect = [*attempts[:2], dict(lines=lines())]
        result = rocks.collect(bank, 'stable_2')
        self.assertEqual(result['unavailable_samples'], [dict(a, parser_pid=27) for a in attempts[:2]])
        self.assertEqual(scrape.call_count, 3)
        self.assertEqual(sleep.call_count, 2)
        sleep.assert_called_with(.02)
        scrape.reset_mock()
        sleep.reset_mock()
        scrape.side_effect = attempts
        with self.assertRaisesRegex(ValueError, 'ROCKSDB_UNAVAILABLE') as failure:
            rocks.collect(bank, 'stable_2')
        self.assertEqual(json.loads(str(failure.exception).split(':', 1)[1]),
                         [dict(a, parser_pid=27) for a in attempts])
        self.assertEqual(sleep.call_count, 2)
        for bad in [[], busy * 2, lines(metrics_available=0), lines()[:-1], [busy[0] + '0'],
                    [busy[0].replace(rocks.SOLANA, 'evm:56')]]:
            scrape.side_effect = [dict(lines=bad)]
            with self.assertRaises(ValueError):
                rocks.collect(bank, 'stable_2')
        self.assertEqual(sleep.call_count, 2)
        bank.process.poll.side_effect = [None, None, 0]
        scrape.side_effect = attempts
        with self.assertRaisesRegex(ValueError, 'ROCKSDB_PARSER_EXIT'):
            rocks.collect(bank, 'stable_2')

    def test_retries_must_match_parser_phase_clock_and_minimum_spacing(self):
        sample = self.samples[-1]

        def record(n):
            return dict(phase='restored', parser_pid=27, start_ns=n, wall_ns=n+500,
                        clock_end_ns=n+1, finished_ns=n+2, lines=lines(metrics_available=0)[:1])

        first = record(40)
        second = record(first['finished_ns'] + rocks.RETRY_NS)
        sample.update(record(second['finished_ns'] + rocks.RETRY_NS))
        sample.update(lines=lines(), unavailable_samples=[first, second])
        self.assertEqual(rocks.check_samples(self.report, self.timing)[1], (499, 500))
        for attempts in [[second, first], [first, second, second], [record(38)], [record(second['start_ns'] + 1)],
                         [dict(first, phase='stable_2')], [dict(first, parser_pid=28)],
                         [dict(first, wall_ns=4_000_000)], [dict(first, lines=[])],
                         [dict(first, lines=lines(metrics_available=0))], None]:
            with patch.dict(sample, unavailable_samples=attempts), self.assertRaises(ValueError):
                rocks.check_samples(self.report, self.timing)


if __name__ == '__main__':
    unittest.main()
