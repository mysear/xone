"""Verify the node-local observer's fixed protocol and PID handoff rules."""

from hashlib import sha256
from io import BytesIO, StringIO
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
import parser_field_takeover_observer as observer
from test_parser_field_release import field_fixture


POLICY_PIN = 'a' * 64
ENDPOINT_PIN = 'b' * 64


def messages(*operations):
    return b''.join(json.dumps(dict(id=index * 2, op=name)).encode() + b'\n'
                    for index, name in enumerate(operations, 1))


class TakeoverObserverTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.pid = self.root / 'pid'
        self.pid.write_bytes(b'100\n')
        self.sampler = Mock(owner_pid=100, policy={'sample_count': 4})
        self.sampler.offset.return_value = 21
        self.sampler.identity.return_value = {'config': {'status': 200}}
        self.sampler.sample.return_value = {'status': {'failure': 'IO', 'status': None}}

    def serve(self, body, role='old', sink=None):
        if sink is None:
            sink = BytesIO()
        observer.serve(self.sampler, role, POLICY_PIN, ENDPOINT_PIN, self.pid, BytesIO(body), sink)
        return [json.loads(line) for line in sink.getvalue().splitlines()]

    def test_hello_and_group_replies_retain_sampler_wires_during_pid_replacement(self):
        observed = []

        def opening():
            observed.append(self.sampler.owner_pid)
            self.pid.unlink()
            return self.sampler.identity.return_value

        def sample():
            observed.append(self.sampler.owner_pid)
            replacement = self.root / 'pid.tmp'
            replacement.write_bytes(b'101\n')
            replacement.replace(self.pid)
            return self.sampler.sample.return_value

        def old_return(sampler):
            observed.append(sampler.owner_pid)
            return {'baseline': {'status': 503}}

        self.sampler.identity.side_effect = opening
        self.sampler.sample.side_effect = sample
        with patch('parser_field_takeover.observe_old_return', side_effect=old_return):
            replies = self.serve(messages('hello', 'identity', 'sample', 'old_return'))
        self.assertEqual(observed, [100, 100, 101])
        self.assertEqual(replies, [
            dict(id=2, result=dict(offset_ms=21, sampler_policy_sha256=POLICY_PIN, endpoint_sha256=ENDPOINT_PIN)),
            dict(id=4, result=self.sampler.identity.return_value),
            dict(id=6, result=self.sampler.sample.return_value),
            dict(id=8, result={'baseline': {'status': 503}}),
        ])

    def test_denies_request_parameters_bad_order_and_operations_before_sampling(self):
        hello = messages('hello')
        invalid = (
            (messages('sample'), 'HELLO_REQUIRED'),
            (messages('hello', 'hello', 'hello'), 'OPERATION'),
            (messages('hello', 'old_return'), 'OPERATION'),
            (hello + b'{"id":2,"op":"sample"}\n', 'REQUEST'),
            (hello + b'{"id":true,"op":"sample"}\n', 'REQUEST'),
            (hello + b'{"id":4,"id":5,"op":"sample"}\n', 'duplicate'),
            (hello + b'{"id":4,"op":"sample","url":"https://wrong.test"}\n', 'REQUEST'),
            (hello + b'{"id":4,"op":"sample"}', 'REQUEST_LIMIT'),
            (b' ' * observer.MAX_REQUEST_BYTES + hello, 'REQUEST_LIMIT'),
        )
        for body, code in invalid:
            with self.subTest(code=code), self.assertRaisesRegex(ValueError, code):
                self.serve(body, role='new')
        self.sampler.identity.assert_not_called()
        self.sampler.sample.assert_not_called()

    def test_repeated_calibration_is_allowed_only_before_observations(self):
        self.sampler.offset.side_effect = [21, 22, 23]
        responses = self.serve(messages('hello', 'hello', 'identity'))
        self.assertEqual([row['result']['offset_ms'] for row in responses[:2]], [21, 22])
        with self.assertRaisesRegex(ValueError, 'OPERATION'):
            self.serve(messages('hello', 'identity', 'hello'))

    def test_caps_reply_and_session_requests(self):
        sink = BytesIO()
        self.sampler.sample.return_value = {'status': 'x' * 300}
        with patch.object(observer, 'MAX_REPLY_BYTES', 256), self.assertRaisesRegex(ValueError, 'REPLY_LIMIT'):
            self.serve(messages('hello', 'sample'), sink=sink)
        self.assertEqual(len(sink.getvalue().splitlines()), 1)
        self.sampler.sample.reset_mock()
        count = self.sampler.policy['sample_count'] + 5
        with self.assertRaisesRegex(ValueError, 'REQUEST_LIMIT'):
            self.serve(messages('hello', *(['sample'] * count)))
        self.assertEqual(self.sampler.sample.call_count, count - 1)

    def test_pid_file_can_be_absent_only_after_start_and_cannot_select_invalid_pid(self):
        self.pid.unlink()
        with self.assertRaisesRegex(ValueError, 'OWNER_PID_UNAVAILABLE'):
            observer.read_owner_pid(self.pid)
        for invalid in (b'', b'0\n', b'-2', b'2.00', b'1' * 33, b'2147483648'):
            with self.subTest(invalid=invalid), self.assertRaisesRegex(ValueError, 'OWNER_PID'):
                self.pid.write_bytes(invalid)
                observer.read_owner_pid(self.pid, previous=100)
        with self.assertRaisesRegex(ValueError, 'OWNER_PID'):
            self.serve(messages('hello', 'sample'))
        self.sampler.sample.assert_not_called()

    def test_requires_pinned_policy_origin_and_mtls_for_field_and_local_modes(self):
        parser_url = 'https://parser.example:443/'
        witness_url = 'https://witness.example/rpc'
        args = SimpleNamespace(policy=self.root / 'policy', parser_url_file=self.root / 'parser',
                               witness_url_file=self.root / 'witness', owner_pid_file=self.pid,
                               parser_token_file=self.root / 'private-token')
        args.parser_url_file.write_text(parser_url + '\n', encoding='ascii')
        args.witness_url_file.write_text(witness_url + '\n', encoding='ascii')
        policy = field_fixture().policy
        policy.update(parser_url_sha256=sha256(parser_url.encode()).hexdigest(),
                      witness_url_sha256=sha256(witness_url.encode()).hexdigest())
        tls = object()
        for scope in ('FIELD', 'LOCAL_CONTROLLED'):
            with self.subTest(scope=scope):
                policy['scope'] = scope
                if scope == 'LOCAL_CONTROLLED':
                    del policy['source_operators']
                raw = json.dumps(policy).encode()
                args.policy.write_bytes(raw)
                args.policy_sha256 = sha256(raw).hexdigest()
                with (patch.object(observer, 'parser_tls_from_args', return_value=tls),
                      patch.object(observer, 'configured_sampler', return_value=self.sampler) as configured):
                    sampler, pin = observer.load_observer(args)
                self.assertIs(sampler, self.sampler)
                self.assertEqual(pin, sha256(b'["parser.example",443]').hexdigest())
                configured.assert_called_once_with(policy, parser_url, witness_url, args.parser_token_file,
                                                   parser_tls=tls, owner_pid=100)

        with self.assertRaisesRegex(ValueError, 'MTLS_REQUIRED'):
            observer.load_observer(args)
        with (patch.object(observer, 'parser_tls_from_args', return_value=tls),
              patch.object(observer, 'configured_sampler') as configured):
            args.parser_url_file.write_text('https://foreign.example/', encoding='ascii')
            with self.assertRaisesRegex(ValueError, 'approved URL digest'):
                observer.load_observer(args)
            configured.assert_not_called()

    def test_cli_error_omits_private_details_and_produces_no_protocol_reply(self):
        stdout, stderr = StringIO(), StringIO()
        with (patch.object(sys, 'argv', ['observer', '--role', 'old', '--policy', 'policy', '--policy-sha256', POLICY_PIN,
                                        '--parser-url-file', 'parser', '--witness-url-file', 'witness',
                                        '--owner-pid-file', 'pid']),
              patch.object(observer, 'load_observer', side_effect=ValueError('private detail')),
              patch.object(sys, 'stdout', stdout), patch.object(sys, 'stderr', stderr)):
            self.assertEqual(observer.main(), 2)
        self.assertEqual(stdout.getvalue(), '')
        self.assertNotIn('private detail', stderr.getvalue())
