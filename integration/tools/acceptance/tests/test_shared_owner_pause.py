from pathlib import Path
import signal
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_owner_pause as pause
import shared_update_replay as replay


class OwnerPauseTest(unittest.TestCase):
    def setUp(self):
        process = Mock(pid=17)
        process.poll.return_value = None
        self.bank = SimpleNamespace(process=process, pid=17, chain={'key': 'solana:mainnet'}, ready=Mock(),
                                    owner_recovery=Mock(return_value={}))
        self.routers = {}
        for i, name in enumerate(pause.REPLICAS, 20):
            router = Mock(pid=i)
            router.poll.return_value = None
            self.routers[name] = (name, router)
        self.ready = dict(status=200, body=dict(chain_key='solana:mainnet', ready=True))
        self.rejected = dict(status=503, body=dict(error='CHAIN_NOT_READY'))

    @unittest.skipUnless(hasattr(signal, 'SIGSTOP'), 'requires POSIX child control')
    def test_real_child_resumed_after_probe_failure(self):
        child = subprocess.Popen([sys.executable, '-c', 'input();print("resumed")'],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        try:
            evidence = {}
            with self.assertRaisesRegex(ValueError, 'failed probe'):
                with pause.stopped_owner(SimpleNamespace(process=child, pid=child.pid), evidence):
                    raise ValueError('failed probe')
            self.assertLess(evidence['stopped_ns'], evidence['resumed_ns'])
            self.assertEqual(child.communicate('\n', timeout=5)[0], 'resumed\n')
        finally:
            if child.poll() is None:
                child.kill()
            child.wait()

    def test_never_signals_wrong_process_or_treats_exit_as_stop(self):
        self.bank.pid += 1
        with self.assertRaisesRegex(ValueError, 'PAUSE_OWNER_EXITED'):
            with pause.stopped_owner(self.bank, {}):
                self.fail('wrong process')
        self.bank.process.send_signal.assert_not_called()
        self.bank.pid -= 1
        with patch.object(pause.os, 'waitpid', return_value=(17, 0)), \
                self.assertRaisesRegex(ValueError, 'PAUSE_OWNER_NOT_STOPPED'):
            with pause.stopped_owner(self.bank, {}):
                self.fail('unexpected stop')
        self.assertEqual(self.bank.process.send_signal.call_args_list,
                         [call(signal.SIGSTOP), call(signal.SIGCONT)])

    def test_health_checks_must_distinguish_router_loss_from_solana_loss(self):
        for response in (dict(status=None), dict(status=503, body=dict(error='BUSY')),
                         dict(status=200, body=dict(chain_key='solana:mainnet', ready=False))):
            with patch.object(pause, 'read_http', return_value=response), \
                    self.assertRaisesRegex(ValueError, 'PAUSE_UNEXPECTED_STATUS'):
                pause.observe_status(self.bank, self.routers, 'token', pending=False)
        with patch.object(pause, 'read_http', return_value=self.rejected), \
                self.assertRaisesRegex(ValueError, 'PAUSE_NO_PENDING_WINDOW'):
            pause.observe_status(self.bank, self.routers, 'token', pending=True)

    def test_both_routers_must_recover_before_any_resumed_wave(self):
        events = []
        self.bank.ready.side_effect = lambda url, **kw: events.append(('ready', url))
        self.bank.process.send_signal.side_effect = events.append
        with patch.object(pause.os, 'waitpid', return_value=(17, (signal.SIGSTOP << 8) | 127)), \
                patch.object(pause, 'read_http', side_effect=[self.ready, self.ready,
                                                            self.rejected, self.ready, self.rejected]):
            result, _ = pause.exercise(self.bank, self.routers, 'token',
                                       lambda name, stage, step: events.append((stage, name)))
        self.assertEqual(events, [signal.SIGSTOP, ('pending', 'primary'), ('pending', 'original'),
                                  ('paused', 'primary'), ('paused', 'original'), signal.SIGCONT,
                                  ('ready', 'primary'), ('ready', 'original'),
                                  ('resumed', 'primary'), ('resumed', 'original')])
        self.assertLess(max(result['unready_ns'].values()), result['resumed_ns'])
        self.assertGreater(min(result['ready_ns'].values()), result['resumed_ns'])

    def test_republication_requires_exact_revoke_pair_and_unchanged_writer(self):
        ref = dict(block=dict(chain_key='solana:mainnet'), journal_seq=1, online_generation=1,
                   writer_epoch=1, canonical_epoch=1)
        initial = dict(reference=ref, pools=[dict(id='test')])
        resumed = dict(initial, reference=dict(ref, journal_seq=3, online_generation=2))
        journal = []
        for reference, kind in [(ref, 'ONLINE_BASELINE_COMMIT'), (dict(ref, journal_seq=2), 'ONLINE_SCOPE_REVOKED'),
                                (resumed['reference'], 'ONLINE_BASELINE_COMMIT')]:
            journal.append(dict(reference=reference, kind=kind, pools=initial['pools'],
                                payload_hash=pause.digest(initial['pools']),
                                record_id=f"solana:mainnet/{reference['online_generation']}/{reference['journal_seq']}"))
        pause.validate_publications(initial, initial, journal[:1], require_republication=False)
        pause.validate_publications(initial, resumed, journal, require_republication=True)
        with self.assertRaisesRegex(ValueError, 'PAUSE_JOURNAL_LENGTH'):
            pause.validate_publications(initial, initial, journal[:1], require_republication=True)
        for change in (dict(writer_epoch=2), dict(canonical_epoch=2), dict(journal_seq=4), dict(online_generation=3)):
            changed = dict(resumed, reference=dict(resumed['reference'], **change))
            with self.assertRaisesRegex(ValueError, 'PAUSE_BASELINE_DRIFT'):
                pause.validate_publications(initial, changed, journal, require_republication=False)
        for change in (dict(record_id='wrong'), dict(kind='ONLINE_BASELINE_COMMIT'),
                       dict(pools=[]), dict(payload_hash='bad')):
            with self.assertRaisesRegex(ValueError, 'PAUSE_JOURNAL_MISMATCH'):
                pause.validate_publications(initial, resumed, [journal[0], dict(journal[1], **change), journal[2]],
                                            require_republication=True)

    def test_rpc_hook_is_always_released_on_failure(self):
        self.bank.fixture = Mock()
        self.bank.fixture.refresh_started.wait.return_value = False
        with self.assertRaisesRegex(ValueError, 'PAUSE_RPC_NOT_OBSERVED'):
            with pause.stop_for_probe(self.bank, {}, True):
                self.fail('unexpected stop')
        self.bank.fixture.release_refresh.set.assert_called_once()
        self.bank.process.send_signal.assert_not_called()

    def test_owner_pause_never_publishes_before_offline_audit(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            argv = ['shared_update_replay.py', '--owner-pause', '--solana-case', 'cpmm',
                    '--word-sha256', 'a', '--bsc-sha256', 'b']
            for name in ('go-parser', 'router', 'solana-parser', 'reports', 'bsc-archive',
                         'base-directory', 'word-archive'):
                (root / name).touch()
                argv.extend(['--' + name, str(root / name)])
            out = root / 'capture'
            argv.extend(['--out', str(out)])
            with patch.object(sys, 'argv', argv), patch.object(replay, 'inputs', return_value=({}, {})), \
                    patch.object(replay, 'run', return_value={}) as run, \
                    patch('shared_owner_pause_audit.audit_capture', side_effect=ValueError('bad trace')) as check:
                with self.assertRaisesRegex(ValueError, 'bad trace'):
                    replay.main()
            self.assertTrue(run.call_args.args[0].distinct_requests)
            self.assertEqual(run.return_value['scope'], pause.SCOPE)
            check.assert_called_once_with(out, run.return_value)
            self.assertFalse((out / 'report.json').exists())
