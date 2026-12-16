from concurrent.futures import Future
from contextlib import redirect_stderr
import io
from pathlib import Path
import signal
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_replay as replay


@unittest.skipUnless(hasattr(signal, 'SIGKILL'), 'POSIX only')
class CrashReplayTests(unittest.TestCase):
    def test_crash_needs_distinct_rebuild_and_cannot_pause_owner(self):
        args = ['replay', '--solana-case', 'cpmm', '--word-sha256', 'a', '--bsc-sha256', 'b',
                '--crash-during-update']
        for name in ('reports', 'go-parser', 'router', 'solana-parser', 'out', 'bsc-archive',
                     'base-directory', 'word-archive'):
            args.extend(['--' + name, 'unused'])
        for flags in (['--distinct-requests'], ['--rebuild-load'],
                      ['--distinct-requests', '--rebuild-load', '--owner-pause']):
            with patch.object(sys, 'argv', args + flags), redirect_stderr(io.StringIO()) as err:
                with self.assertRaises(SystemExit):
                    replay.main()
                self.assertIn('--crash-during-update requires', err.getvalue())

    @patch('shared_evm_replay.free_port', return_value=19001)
    @patch('shared_evm_replay.subprocess.Popen')
    def test_only_original_can_expect_the_exact_exit(self, popen, _port):
        for instance, crash, code, error in [
            ('primary', True, -signal.SIGKILL, 'SHARED_CRASH_TARGET'),
            ('original', False, -signal.SIGKILL, 'dex-router exited'),
            ('original', True, 0, 'SHARED_CRASH_EXIT'),
            ('original', True, -signal.SIGTERM, 'SHARED_CRASH_EXIT'),
            ('original', True, -signal.SIGKILL, None),
        ]:
            with self.subTest(instance=instance, crash=crash, code=code), tempfile.TemporaryDirectory() as tmp:
                popen.return_value.poll.return_value = code
                service = replay.service('router', 'dex-router', [], Path(tmp), Path(tmp), 'local',
                                         'http://127.0.0.1:19002', instance=instance, expect_crash=crash)
                if error:
                    with self.assertRaisesRegex(ValueError, error), service:
                        pass
                else:
                    with service:
                        pass

    @patch('shared_update_replay.time.sleep')
    def test_dead_process_is_never_signalled_and_another_exit_fails(self, _sleep):
        proc = Mock()
        proc.poll.return_value = 0
        with self.assertRaisesRegex(ValueError, 'UPDATE_ORIGINAL_EXITED_BEFORE_CRASH'):
            replay.crash_original(proc)
        proc.kill.assert_not_called()
        proc.poll.return_value = None
        proc.wait.return_value = -signal.SIGTERM
        with self.assertRaisesRegex(ValueError, 'UPDATE_CRASH_EXIT'):
            replay.crash_original(proc)
        proc.kill.assert_called_once_with()

    def exercise(self, sent=15, stopped=19, interval=(12, 17), target=42, bound=None):
        proc = Mock(pid=42)
        proc.poll.return_value = None
        report = dict(advances_ns=[], consumed_ns=[], logs={'original': {'pid': target}})
        events = []
        active = Mock()
        active.advance.side_effect = lambda: events.append('advance')

        def batch(router, stage, step, release=None):
            self.assertEqual((router, step), ('primary', 1))
            events.append(stage)
            if release:
                release()
            row = dict(started_ns=interval[0], finished_ns=interval[1])
            if bound is not None:
                row['bound'] = dict(started_ns=bound[0], finished_ns=bound[1])
            return {'solana:mainnet': dict(rows=[row])}

        def submit(fn, *args):
            job = Future()
            if fn is replay.crash_original:
                self.assertEqual(args, (proc,))
                events.append('kill')
                job.set_result((dict(pid=42, signal_ns=sent, exit_code=-signal.SIGKILL), stopped))
            else:
                job.set_result(21)
            return job

        with patch.object(replay.time, 'monotonic_ns', return_value=10):
            replay.update(1, batch, active, self.fail, report, Mock(submit=submit), original=proc)
        self.assertEqual(events, ['updating', 'updating', 'advance', 'kill', 'stable'])
        self.assertEqual(report['crash'], dict(pid=42, signal_ns=sent, exit_code=-signal.SIGKILL))
        self.assertEqual(report['stopped_ns'], stopped)
        self.assertEqual(report['consumed_ns'], [21])

    def test_bound_only_overlap_counts_but_the_gap_after_estimate_does_not(self):
        self.exercise(interval=(11, 13), bound=(14, 18))
        for bound in [(16, 18), (15, 18), (14, 15)]:
            with self.assertRaisesRegex(ValueError, 'UPDATE_NO_CRASH_OVERLAP'):
                self.exercise(interval=(11, 13), bound=bound)

    def test_crash_must_be_inside_http_call_and_update(self):
        self.exercise()
        for interval in [(15, 17), (12, 15), (16, 20)]:
            with self.assertRaisesRegex(ValueError, 'UPDATE_NO_CRASH_OVERLAP'):
                self.exercise(interval=interval)
        for sent, stopped in [(10, 19), (15, 15), (15, 21)]:
            with self.assertRaisesRegex(ValueError, 'UPDATE_CRASH_ORDER'):
                self.exercise(sent=sent, stopped=stopped, interval=(9, 20))
        with self.assertRaisesRegex(ValueError, 'UPDATE_CRASH_TARGET'):
            self.exercise(target=43)
