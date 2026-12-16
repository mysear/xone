import json
from pathlib import Path
import signal
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_resources as resources


class UpdateResourcesTests(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.samples = self.root / 'samples.jsonl'
        self.logs = {}
        for pid, (role, name) in enumerate(resources.NAMES.items(), 1):
            path = resources.LOGS.get(role, name + '.log')
            log = self.root / path
            log.parent.mkdir(exist_ok=True)
            log.write_bytes(role.encode())
            if role in resources.LOGS:
                self.logs[role] = dict(path=path, pid=pid, sha256=resources.digest(log.read_bytes()))
        self.report = dict(passed=True, owner_pid=1, solana_pid=2, logs=self.logs,
                           waves=[dict(router='primary', observations={'a': dict(rows=[dict(started_ns=10)])}),
                                  dict(router='rebuilt', observations={'a': dict(rows=[dict(finished_ns=80)])})],
                           stopped_ns=20, advances_ns=[30, 50], consumed_ns=[40, 60], rebuilt_ns=70)
        self.rows = [[stamp, [[str(pid), name, f'0:01.{stamp:02}', pid * 100 + stamp]
                              for pid, name in enumerate(resources.NAMES.values(), 1)
                              if pid < 4 or pid == 4 and stamp < 20 or pid == 5 and stamp >= 70]]
                     for stamp in (12, 16, 20, 31, 33, 35, 38, 52, 71, 77)]
        self.rows[4][1].pop()  # Primary is missing in the middle of the first update.

    def audit(self):
        (self.root / 'report.json').write_text(json.dumps(self.report))
        self.samples.write_text(''.join(json.dumps(row) + '\n' for row in self.rows))
        return resources.audit(self.root, self.samples)

    def test_record_sampling_interval(self):
        for interval in (None, 10, 50, 1000):
            argv = ['resources', '--record', str(self.samples)]
            if interval is not None:
                argv += ['--interval-ms', str(interval)]
            with patch.object(sys, 'argv', argv + ['--', 'run', '--flag']), patch.object(resources, 'record') as record:
                resources.main()
                record.assert_called_once_with(self.samples, ['run', '--flag'], interval or 250)

    def test_invalid_sampling_intervals_rejected_before_launch(self):
        for value in ('-1', '0', '9', '1001', '1.5', 'invalid'):
            argv = ['resources', '--interval-ms', value, '--record', str(self.samples), '--', 'run']
            with patch.object(sys, 'argv', argv), patch.object(sys, 'stderr'), patch.object(resources, 'record') as record:
                with self.assertRaises(SystemExit) as error:
                    resources.main()
                self.assertEqual(error.exception.code, 2)
                record.assert_not_called()

    def test_observed_distributions_and_incomplete_phases(self):
        result = self.audit()
        self.assertFalse(result['production_ready'])
        self.assertEqual(result['processes']['primary']['log_bytes'], 7)
        self.assertEqual(result['processes']['primary']['incomplete_samples'], 1)
        self.assertFalse(result['processes']['owner']['log_bound_by_report'])
        phases = result['phases']
        self.assertEqual(phases['initial']['combined']['cpu_delta_ms'], 160)
        self.assertEqual(phases['before_update']['samples'], 1)
        self.assertIsNone(phases['before_update']['combined']['cpu_delta_ms'])
        self.assertEqual(phases['between_updates']['max_gap_ns'], 10)
        self.assertIsNone(phases['between_updates']['combined']['rss_kib']['max'])
        update = phases['update_1']['combined']
        self.assertEqual(update['rss_kib'], dict(count=3, p50=705, p95=714, p99=714, max=714))
        self.assertEqual((update['cpu_delta_ms'], update['cpu_intervals'], update['covered_ns']), (90, 1, 3))
        self.assertEqual(set(phases['rebuild']['per_process']), {'owner', 'solana', 'primary', 'rebuilt'})

    def test_pid_clock_and_cpu_validation(self):
        for key, value, error in [(0, '999', 'PROCESS'), (1, 'dex-router', 'PROCESS'),
                                  (2, '0:00.01', 'CPU_REWIND'), (2, '0:60.00', 'CPU'),
                                  (3, True, 'FIELDS'), (3, -1, 'FIELDS')]:
            row = self.rows[1][1][0]
            old = row[key]
            row[key] = value
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, error):
                self.audit()
            row[key] = old
        self.rows[0][0] = self.rows[1][0]
        with self.assertRaisesRegex(ValueError, 'CLOCK'):
            self.audit()

    def test_phase_order_and_log_digest(self):
        self.report['consumed_ns'][0] = 51
        with self.assertRaisesRegex(ValueError, 'PHASE_ORDER'):
            self.audit()
        self.report['consumed_ns'][0] = 40
        (self.root / 'dex-router.log').write_bytes(b'new')
        with self.assertRaisesRegex(ValueError, 'LOG_DIGEST'):
            self.audit()

    def test_crash_splits_update_without_counting_a_missing_process_as_zero(self):
        self.report.update(stopped_ns=36, crash=dict(pid=4, signal_ns=33, exit_code=-signal.SIGKILL))
        for stamp, processes in self.rows:
            if 20 <= stamp < 35:
                processes.append(['4', 'dex-router', f'0:01.{stamp:02}', 400 + stamp])
        phases = self.audit()['phases']
        self.assertEqual(phases['initial']['end_ns'], 30)
        for phase, left, right in [('before_signal', 30, 33), ('stopping', 33, 36), ('after_exit', 36, 40)]:
            row = phases['update_1_' + phase]
            self.assertEqual((row['start_ns'], row['end_ns']), (left, right))
            self.assertEqual('original' in row['per_process'], phase != 'after_exit')
            self.assertIsNone(row['combined']['cpu_delta_ms'])
        self.assertEqual(phases['update_1_stopping']['combined']['incomplete_samples'], 2)
        self.assertEqual(phases['update_1_after_exit']['combined']['rss_kib']['count'], 1)
        self.rows[6][1].append(['4', 'dex-router', '0:01.38', 438])
        with self.assertRaisesRegex(ValueError, 'RESOURCE_ORIGINAL_AFTER_EXIT'):
            self.audit()

    def test_reject_wrong_kill_target_status_and_crash_boundaries(self):
        self.report['stopped_ns'] = 36
        for patch in [dict(pid=3), dict(exit_code=0), dict(exit_code=-signal.SIGTERM),
                      dict(signal_ns=30), dict(signal_ns=36), dict(signal_ns=True)]:
            self.report['crash'] = dict(dict(pid=4, signal_ns=33, exit_code=-signal.SIGKILL), **patch)
            with self.subTest(patch=patch), self.assertRaisesRegex(ValueError, 'CRASH_PROCESS|PHASE_ORDER'):
                self.audit()

    def test_no_cross_run_or_duplicate_process(self):
        self.rows[0][1].append(self.rows[0][1][0])
        with self.assertRaisesRegex(ValueError, 'PROCESS'):
            self.audit()
        self.rows = self.rows[1:-2]
        with self.assertRaisesRegex(ValueError, 'MISSING_PROCESS'):
            self.audit()

    def test_only_named_descendants_and_ps_units(self):
        self.assertEqual(resources.descendants(5, '6 7 0:03.10 4 /tmp/dex-router\n'
                                               '4 8 0:00.00 1 /tmp/dex-router\n'
                                               '5 6 0:03.10 4 python3'),
                         [['7', 'dex-router', '0:03.10', 4]])
        self.assertEqual(resources.cpu_ms('62:01.25'), 3721250)
        self.assertEqual(resources.cpu_ms('1-03:01:01'), 97261000)

    def test_linux_truncated_name_requires_exact_executable(self):
        listing = '5 7 00:00:01 42 chain-parser-ru'
        with patch.object(sys, 'platform', 'linux'), patch.object(Path, 'readlink', autospec=True) as link:
            link.return_value = Path('/tmp/chain-parser-rust')
            self.assertEqual(resources.descendants(5, listing), [['7', 'chain-parser-rust', '00:00:01', 42]])
            link.assert_called_once_with(Path('/proc/7/exe'))
            for name in ['chain-parser-runner', 'dex-router']:
                link.return_value = Path('/tmp') / name
                self.assertEqual(resources.descendants(5, listing), [])
            for failure in (FileNotFoundError, ProcessLookupError, PermissionError):
                link.side_effect = failure
                self.assertEqual(resources.descendants(5, listing), [])
            link.reset_mock()
            self.assertEqual(resources.descendants(5, listing + 'n'), [])
            self.assertEqual(resources.descendants(6, listing), [])
            link.assert_not_called()
        with patch.object(sys, 'platform', 'darwin'), patch.object(Path, 'readlink') as link:
            self.assertEqual(resources.descendants(5, listing), [])
            link.assert_not_called()
