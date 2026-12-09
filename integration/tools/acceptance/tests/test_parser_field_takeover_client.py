"""Exercise bounded stdio framing and timeline alignment for remote Parser samples."""

from pathlib import Path
import sys
import tempfile
import time
import unittest
from unittest.mock import patch


TESTS = Path(__file__).resolve().parent
sys.path[:0] = [str(TESTS.parent), str(TESTS)]
from parser_field_takeover_client import ObserverUnavailable, RemoteTakeoverSampler, read_observer_command
from test_parser_field_evidence import EvidenceFixture


PIN = '1' * 64
PEER = '2' * 64
WORKER = '''
import json, sys, time
from pathlib import Path
mode, pin, peer = sys.argv[1:]
launches = 1
if mode in ('disconnect-once', 'changed-on-reconnect'):
    counter = Path(__file__).with_suffix('.launches')
    if counter.exists():
        launches = int(counter.read_text()) + 1
    counter.write_text(str(launches))
    if mode == 'changed-on-reconnect' and launches > 1:
        peer = 'f' * 64
started = time.monotonic() - (50 if launches == 1 else 3)
time.sleep(0.12)
for raw in sys.stdin:
    req = json.loads(raw)
    op = req['op']
    if op == 'hello':
        if mode == 'slow-calibration' and req['id'] == 2:
            time.sleep(0.25)
        result = dict(offset_ms=int((time.monotonic() - started) * 1000),
                      sampler_policy_sha256=pin, endpoint_sha256=peer)
        if mode == 'wrong-policy':
            result['sampler_policy_sha256'] = 'f' * 64
        if mode == 'changed-endpoint' and req['id'] == 2:
            result['endpoint_sha256'] = 'f' * 64
    else:
        if op == 'sample' and mode in ('disconnect-once', 'changed-on-reconnect') and launches == 1:
            sys.exit(0)
        if mode == 'truncated':
            sys.stdout.write('{"id":')
            sys.stdout.flush()
            sys.exit(0)
        if mode == 'malformed':
            print('bad frame', flush=True)
            continue
        if mode == 'slow-sample':
            time.sleep(2)
        if mode == 'delivery-after-budget':
            time.sleep(0.25)
        if mode == 'oversized':
            sys.stdout.write('x' * 2048)
            sys.stdout.flush()
            continue
        wall = time.time_ns() // 1000000
        offset = int((time.monotonic() - started) * 1000)
        wire = dict(request={'path': '/example'}, started_ms=offset, finished_ms=offset,
                    started_unix_ms=wall, unix_ms=wall, failure=None, status=200, body_base64='e30=',
                    tls_peer_sha256=peer, tls_peer_ip='10.0.0.1', tls_peer_port=8443,
                    accepted_socket={'socket_inode': 24 + launches}, socket_observed_unix_ns=wall * 1000000)
        if mode == 'wrong-timing':
            wire.update(started_ms=offset + 60000, finished_ms=offset + 60000)
        if op == 'identity':
            result = dict(config=wire, source_evidence=wire, chain_id=wire, genesis=wire)
        elif op == 'sample':
            result = dict(status=wire, head_slot=None, head=None, anchor=None, status_after=None, head_recheck=None)
        else:
            result = dict(live=wire, status=wire, baseline=wire, bootstrap=wire)
    print(json.dumps(dict(id=req['id'] + (mode == 'wrong-id'), result=result)), flush=True)
'''


class RemoteTakeoverSamplerTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.worker_file = Path(directory.name) / 'worker.py'
        self.worker_file.write_text(WORKER, encoding='ascii')

    def sampler(self, mode='normal', *, max_sample_ms=600):
        policy = dict(EvidenceFixture().policy, max_sample_ms=max_sample_ms, clock_uncertainty_ms=50)
        return RemoteTakeoverSampler([sys.executable, str(self.worker_file), mode, PIN, PEER], policy, PIN,
                                     started=time.monotonic())

    def test_bounded_startup_and_real_stdio_align_three_operation_shapes(self):
        with self.sampler() as sampler:
            process = sampler.process
            self.assertEqual(sampler.endpoint_sha256, PEER)
            self.assertEqual(sampler.chain_route, '/internal/chains/' + sampler.policy['chain_key'])
            for operation in (sampler.identity, sampler.sample, sampler.old_return):
                started = sampler.offset()
                group = operation()
                finished = sampler.offset()
                for wire in group.values():
                    if wire is not None:
                        self.assertLessEqual(started, wire['started_ms'])
                        self.assertLessEqual(wire['finished_ms'], finished)
                        self.assertEqual(wire['body_base64'], 'e30=')
                        self.assertEqual(wire['accepted_socket'], {'socket_inode': 25})
                        self.assertEqual(wire['socket_observed_unix_ns'], wire['started_unix_ms'] * 1_000_000)
        self.assertIsNotNone(process.poll())

    def test_bad_hello_identity_and_unbounded_clock_do_not_leave_a_child_running(self):
        for mode, message in (('wrong-policy', 'TAKEOVER_OBSERVER_HELLO'),
                              ('changed-endpoint', 'TAKEOVER_OBSERVER_HELLO_CHANGED'),
                              ('wrong-id', 'TAKEOVER_OBSERVER_REPLY_ID'),
                              ('slow-calibration', 'TAKEOVER_OBSERVER_CLOCK_ALIGNMENT')):
            sampler = self.sampler(mode)
            with self.subTest(mode=mode), self.assertRaisesRegex(ValueError, message) as failure:
                with sampler:
                    self.fail('untrusted observer started')
            self.assertNotIsInstance(failure.exception, ObserverUnavailable)
            self.assertIsNone(sampler.process)

    def test_operation_deadline_frame_limit_and_fabricated_time_fail_closed(self):
        for mode, message in (('oversized', 'TAKEOVER_OBSERVER_FRAME_LIMIT'),
                              ('truncated', 'TAKEOVER_OBSERVER_FRAME'), ('malformed', 'TAKEOVER_OBSERVER_FRAME'),
                              ('wrong-timing', 'TAKEOVER_OBSERVER_WIRE_TIME')):
            with self.subTest(mode=mode), self.sampler(mode, max_sample_ms=200) as sampler:
                process = sampler.process
                with (patch('parser_field_takeover_client.MAX_REPLY_BYTES', 1024),
                      self.assertRaisesRegex(ValueError, message) as failure):
                    sampler.sample()
                self.assertNotIsInstance(failure.exception, ObserverUnavailable)
            self.assertIsNotNone(process.poll())

    def test_timeout_and_transport_error_before_reply_are_unavailable(self):
        with self.sampler('slow-sample', max_sample_ms=200) as sampler:
            with self.assertRaisesRegex(ObserverUnavailable, '^TAKEOVER_OBSERVER_TIMEOUT$'):
                sampler.sample()
        with self.sampler() as sampler:
            with (patch('parser_field_takeover_client._write', side_effect=OSError('private path')),
                  self.assertRaisesRegex(ObserverUnavailable, '^TAKEOVER_OBSERVER_TRANSPORT$')):
                sampler.sample()

    def test_reconnect_keeps_endpoint_and_recalibrates_after_disconnect(self):
        with self.sampler('disconnect-once') as sampler:
            old_process = sampler.process
            first = sampler.identity()['config']
            with self.assertRaisesRegex(ObserverUnavailable, '^TAKEOVER_OBSERVER_TRANSPORT$'):
                sampler.sample()
            sampler.close()
            self.assertIsNotNone(old_process.poll())
            self.assertIs(sampler.reconnect(), sampler)
            self.assertIsNot(sampler.process, old_process)
            self.assertEqual(sampler.endpoint_sha256, PEER)
            second = sampler.sample()['status']
            self.assertLessEqual(first['finished_ms'], second['started_ms'])
            self.assertEqual(second['accepted_socket'], {'socket_inode': 26})

    def test_reconnect_rejects_replacement_endpoint_and_closes_process(self):
        with self.sampler('changed-on-reconnect') as sampler:
            with self.assertRaises(ObserverUnavailable):
                sampler.sample()
            sampler.close()
            with self.assertRaisesRegex(ValueError, 'TAKEOVER_OBSERVER_RECONNECT_ENDPOINT') as failure:
                sampler.reconnect()
            self.assertNotIsInstance(failure.exception, ObserverUnavailable)
            self.assertIsNone(sampler.process)
            self.assertEqual(sampler.endpoint_sha256, PEER)

    def test_reconnect_retains_capture_budget_and_counts_its_replies(self):
        with self.sampler('disconnect-once') as sampler:
            sampler.identity()
            with self.assertRaises(ObserverUnavailable):
                sampler.sample()
            before = sampler._received_bytes
            sampler.close()
            with (patch('parser_field_takeover_client.MAX_CAPTURE_BYTES', before + 1),
                  self.assertRaisesRegex(ValueError, 'TAKEOVER_OBSERVER_CAPTURE_LIMIT') as failure):
                sampler.reconnect()
            self.assertNotIsInstance(failure.exception, ObserverUnavailable)
            self.assertIsNone(sampler.process)
            self.assertEqual(sampler.endpoint_sha256, PEER)

    def test_operator_argv_is_a_bounded_json_array_not_a_shell_string(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'command.json'
            path.write_bytes(b'["observer", "--policy", "/a path/approved.json"]')
            self.assertEqual(read_observer_command(path), ['observer', '--policy', '/a path/approved.json'])
            link = path.with_name('symlink.json')
            link.symlink_to(path)
            with self.assertRaisesRegex(ValueError, 'TAKEOVER_OBSERVER_COMMAND'):
                read_observer_command(link)
            for raw in (b'"observer --policy x"', b'["observer", "\\u0000"]', b'[]', b'[' + b' ' * 33000 + b']'):
                path.write_bytes(raw)
                with self.subTest(size=len(raw)), self.assertRaisesRegex(ValueError, 'TAKEOVER_OBSERVER_COMMAND'):
                    read_observer_command(path)

    def test_response_delivery_can_outlast_the_local_sampling_budget(self):
        with self.sampler('delivery-after-budget', max_sample_ms=200) as sampler:
            self.assertEqual(sampler.sample()['status']['body_base64'], 'e30=')

    def test_independent_rounding_can_make_the_remote_interval_one_ms_wider(self):
        sampler = self.sampler()
        sampler._shift_bounds_ms = (179, 182)
        sampler._shift_ms = 180
        wall_start = 1_796_790_942_554
        wire = dict(request={'path': '/internal/chains/evm:1/status'}, started_ms=866, finished_ms=875,
                    started_unix_ms=wall_start, unix_ms=wall_start + 9, status=None, failure='IO', body_base64=None)
        group = dict(status=wire, head_slot=None, head=None, anchor=None, status_after=None, head_recheck=None)
        with patch.object(sampler, '_exchange', return_value=(group, (1047, wall_start), (1055, wall_start + 9))):
            measured = sampler.sample()['status']
        self.assertEqual((measured['started_ms'], measured['finished_ms']), (1047, 1055))
        self.assertEqual((measured['started_unix_ms'], measured['unix_ms']), (wall_start, wall_start + 9))
