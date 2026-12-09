"""Exercise bounded stdio framing and timeline alignment for remote Parser samples."""

from pathlib import Path
import sys
import tempfile
import time
import unittest
from unittest.mock import patch


TESTS = Path(__file__).resolve().parent
sys.path[:0] = [str(TESTS.parent), str(TESTS)]
from parser_field_takeover_client import RemoteTakeoverSampler, read_observer_command
from test_parser_field_evidence import EvidenceFixture


PIN = '1' * 64
PEER = '2' * 64
WORKER = '''
import json, sys, time
mode, pin, peer = sys.argv[1:]
started = time.monotonic() - 50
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
                    accepted_socket={'socket_inode': 25}, socket_observed_unix_ns=wall * 1000000)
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
            with self.subTest(mode=mode), self.assertRaisesRegex(ValueError, message):
                with sampler:
                    self.fail('untrusted observer started')
            self.assertIsNone(sampler.process)

    def test_operation_deadline_frame_limit_and_fabricated_time_fail_closed(self):
        for mode, message in (('slow-sample', 'TAKEOVER_OBSERVER_TIMEOUT'),
                              ('oversized', 'TAKEOVER_OBSERVER_FRAME_LIMIT'),
                              ('wrong-timing', 'TAKEOVER_OBSERVER_WIRE_TIME')):
            with self.subTest(mode=mode), self.sampler(mode, max_sample_ms=200) as sampler:
                process = sampler.process
                with (patch('parser_field_takeover_client.MAX_REPLY_BYTES', 1024),
                      self.assertRaisesRegex(ValueError, message)):
                    sampler.sample()
            self.assertIsNotNone(process.poll())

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
