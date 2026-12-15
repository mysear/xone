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


if __name__ == '__main__':
    unittest.main()
