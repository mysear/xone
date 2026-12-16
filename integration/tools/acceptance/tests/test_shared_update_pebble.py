from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_pebble as pebble


def lines(wal):
    for chain in pebble.CHAINS:
        for key in pebble.FIELDS:
            value = wal if key == 'wal_written_bytes_total' else 0
            if key == 'compaction_ns_total':
                key, value = 'compaction_seconds_total', '1.000000007'
            yield f'xone_pebble_{key}{{chain="{chain}"}} {value}'


class PebbleTests(unittest.TestCase):
    def test_metric_units_and_scope(self):
        data = list(lines(9))
        self.assertEqual(pebble.parse_metrics(data)['evm:56']['compaction_ns_total'], 1000000007)
        for bad in [data[1:], data + data[:1], data + ['xone_pebble_bad 3']]:
            with self.assertRaises(ValueError):
                pebble.parse_metrics(bad)

    def test_samples_order_and_progress(self):
        records = [dict(phase=name, start_ns=n, wall_ns=n+500, clock_end_ns=n+1, finished_ns=n+2,
                        lines=list(lines(i+1))) for i, (name, n) in enumerate(zip(pebble.PHASES, (10, 20, 30, 40)))]
        timing = dict(waves=[dict(router=router, stage=stage, finished_ns=n)
                             for router, stage, n in [('original', 'initial', 8), ('primary', 'stable', 19),
                                                      ('primary', 'stable', 29), ('rebuilt', 'restored', 39)]],
                      recovery=dict(original_stopped_ns=14, rebuild_start_ns=35),
                      actual_overlap=dict(steps=[dict(advance_ns=15), dict(advance_ns=25)]))
        self.assertEqual(pebble.check_samples(records, timing)[1], (499, 500))
        timing['recovery']['original_stopped_ns'] = 18
        self.assertEqual(pebble.check_samples(records, timing)[1], (499, 500))
        for engine in ('rocksdb', 'pebble'):
            with self.assertRaisesRegex(ValueError, engine.upper() + '_SAMPLE_ORDER'):
                pebble.sample_offsets([dict(records[0], finished_ns=16), *records[1:]], timing, engine)
        for patch in [dict(start_ns=1), dict(lines=list(lines(1))), dict(wall_ns=5000000),
                      dict(phase='initial')]:
            changed = records.copy()
            changed[2] = dict(records[2], **patch)
            with self.assertRaises(ValueError):
                pebble.check_samples(changed, timing)

    def test_compaction_callback_intersection(self):
        job = dict(job_id=3, start_unix_ns=121, end_unix_ns=132, duration_ns=8,
                   input_tables=2, output_tables=1, input_bytes=10, output_bytes=6,
                   output_level=6, success=True, reason='default')
        data = dict(schema_version=1, database='evm-56', pid=8, memtable_bytes=65536,
                    l0_threshold=1, events=[job], complete=True)
        def verify(events, count=1):
            samples = [(dict(start_ns=40, finished_ns=50), {'evm:56': dict(compactions_total=count)})]
            return pebble.check_events(dict(data, events=events), 'evm-56', 8, (100, 101), samples, 'evm:56')
        self.assertEqual(verify([job])[1], [(21, 31)])
        self.assertEqual(verify([dict(job, reason='move')])[1], [])
        self.assertEqual(verify([dict(job, input_tables=1)])[1], [])
        for events, count in [([job, job], 2), ([dict(job, success=False)], 1), ([job], 0), ([], 1)]:
            with self.assertRaises(ValueError):
                verify(events, count)

    def test_same_instant_required_for_all_three_intervals(self):
        rows = [dict(started_ns=10, finished_ns=24, bound=dict(started_ns=25, finished_ns=40))]
        wave = dict(stage='updating', step=1, observations={pebble.SOLANA: dict(rows=rows)})
        report = dict(advances_ns=[20], consumed_ns=[32], waves=[wave])
        for segments, expected in [([], 0), ([(12, 20), (24, 25), (32, 36)], 0),
                                   ([(21, 22), (22, 23)], 1), ([(23, 27)], 2)]:
            self.assertEqual(pebble.overlap(report, 1, segments)['requests'], expected)
        for left, right, expected in [(20, 23, 0), (23, 25, 1), (25, 32, 1)]:
            window = pebble.window_overlap(report, 1, [(23, 27)], left, right)
            self.assertEqual(window['per_chain'][pebble.SOLANA], expected)


if __name__ == '__main__':
    unittest.main()
