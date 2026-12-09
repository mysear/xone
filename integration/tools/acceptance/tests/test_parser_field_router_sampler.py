"""Exercise Router FIELD collection without using a live Router or credentials."""

from base64 import b64encode
from contextlib import redirect_stderr, redirect_stdout
from hashlib import sha256
from io import StringIO
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import parser_field_router_sampler as router


URL = 'https://router.private.example:9443'
TOKEN = 'test-router-private-peer-token'
ROUTE = '/internal/chains/evm:8453/replica-evidence'


class RouterFieldSamplerTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.policy = dict(version=1, scope=router.POLICY_SCOPE, chain_key='evm:8453',
                           router_url_sha256=sha256(URL.encode()).hexdigest(),
                           config=dict(release='release', public_hash='1' * 64, economic_hash='2' * 64),
                           sample_count=3, interval_ms=100, max_sample_ms=1000, clock_uncertainty_ms=5,
                           max_sample_gap_ms=2000, max_recovery_ms=30_000, max_reference_lag_ms=500)
        self.args = SimpleNamespace(policy_sha256='3' * 64, output=self.root / 'capture', **{
            field: self.root / field for field in ('router_url_file', 'router_token_file',
                                                   'router_tls_ca_file', 'router_tls_cert_file', 'router_tls_key_file')
        })
        self.args.router_url_file.write_text(URL + '\n', encoding='ascii')
        self.args.router_token_file.write_text(TOKEN + '\n', encoding='ascii')

    def wire(self, body=None):
        return dict(request={'path': ROUTE}, started_ms=0, finished_ms=2, started_unix_ms=1000, unix_ms=1002,
                    status=200 if body is not None else None, failure=None if body is not None else 'IO',
                    body_base64=b64encode(body).decode('ascii') if body is not None else None)

    def test_policy_requires_exact_configuration_and_bounded_before_after_samples(self):
        self.assertIs(router.validate_router_policy(self.policy), self.policy)
        for change in (dict(sample_count=2), dict(max_sample_ms=True), dict(max_sample_gap_ms=99),
                       dict(config=dict(self.policy['config'], extra='field')), dict(chain_key='evm:08453')):
            with self.subTest(change=change), self.assertRaises(ValueError):
                router.validate_router_policy(dict(self.policy, **change))

    def test_only_the_private_router_route_is_sampled_and_raw_failures_are_retained(self):
        wires = [self.wire(b'{"ready":true}'), self.wire(), self.wire(b'{"ready":true}')]
        with (patch.object(router, 'Sampler') as sampler, patch.object(router.time, 'sleep') as sleep,
              patch.object(router.time, 'monotonic', side_effect=(10, 11, 12))):
            sampler.return_value.owner_read.side_effect = [(wire, {}) for wire in wires]
            result = router.collect(self.args, self.policy)
        policy, url, witness, token = sampler.call_args.args
        self.assertEqual((policy, url, witness, token), (self.policy, URL, '', TOKEN))
        self.assertIsNone(sampler.call_args.kwargs['owner_pid'])
        tls = sampler.call_args.kwargs['parser_tls']
        self.assertEqual((tls.ca_file, tls.cert_file, tls.key_file),
                         (self.args.router_tls_ca_file, self.args.router_tls_cert_file, self.args.router_tls_key_file))
        self.assertEqual(sampler.return_value.mock_calls, [call.owner_read(ROUTE, 11), call.owner_read(ROUTE, 12),
                                                          call.owner_read(ROUTE, 13)])
        self.assertEqual(sleep.call_args_list, [call(.1), call(.1)])
        raw = (self.args.output / 'capture.json').read_bytes()
        self.assertEqual(result, dict(capture_sha256=sha256(raw).hexdigest(), sample_count=3))
        self.assertEqual(json.loads(raw), dict(version=1, scope=router.CAPTURE_SCOPE,
                                              policy_sha256=self.args.policy_sha256, samples=wires))
        self.assertNotIn(URL.encode(), raw)
        self.assertNotIn(TOKEN.encode(), raw)

    def test_rejects_an_unapproved_endpoint_and_plain_http_before_authentication(self):
        self.args.router_url_file.write_text('https://wrong.private.example:9443', encoding='ascii')
        with patch.object(router, 'Sampler') as sampler:
            with self.assertRaisesRegex(ValueError, 'approved URL digest'):
                router.collect(self.args, self.policy)
        sampler.assert_not_called()
        plaintext = 'http://127.0.0.1:9443'
        self.args.router_url_file.write_text(plaintext, encoding='ascii')
        with patch.object(router, 'Sampler') as sampler:
            with self.assertRaisesRegex(ValueError, 'FIELD_ROUTER_HTTPS_REQUIRED'):
                router.collect(self.args, dict(self.policy, router_url_sha256=sha256(plaintext.encode()).hexdigest()))
        sampler.assert_not_called()
        self.assertFalse(self.args.output.exists())

    def test_archive_capture_uses_only_the_private_archive_route_and_preserves_failures(self):
        self.args.archive_recovery = True
        self.args.owner_pid = 41
        wires = [self.wire(), self.wire(b'{"scope":"ROUTER_ARCHIVE_RECOVERY"}'), self.wire()]
        with (patch.object(router, 'Sampler') as sampler, patch.object(router.time, 'sleep'),
              patch.object(router.time, 'monotonic', side_effect=(10, 11, 12))):
            sampler.return_value.owner_read.side_effect = [(wire, {}) for wire in wires]
            router.collect(self.args, self.policy)
        self.assertEqual(sampler.call_args.kwargs['owner_pid'], 41)
        route = '/internal/chains/evm:8453/archive-recovery-evidence'
        self.assertEqual(sampler.return_value.mock_calls, [call.owner_read(route, 11), call.owner_read(route, 12),
                                                          call.owner_read(route, 13)])
        raw = json.loads((self.args.output / 'capture.json').read_bytes())
        self.assertEqual(raw['scope'], router.ARCHIVE_CAPTURE_SCOPE)
        self.assertEqual(raw['samples'], wires)

    def test_rejects_an_echoed_bearer_without_writing_it_to_the_capture(self):
        with patch.object(router, 'Sampler') as sampler:
            sampler.return_value.owner_read.return_value = self.wire(TOKEN.encode()), {}
            with self.assertRaisesRegex(ValueError, 'FIELD_ROUTER_CAPTURE_PRIVATE_BODY'):
                router.collect(self.args, self.policy)
        self.assertFalse((self.args.output / 'capture.json').exists())

    def test_cli_pins_policy_and_prints_collect_result_without_input_paths(self):
        policy_file = self.root / 'policy.json'
        raw = json.dumps(self.policy).encode()
        policy_file.write_bytes(raw)
        argv = ['sampler', '--policy', str(policy_file), '--policy-sha256', sha256(raw).hexdigest(),
                '--output', str(self.args.output), '--owner-pid', '41']
        for key, value in vars(self.args).items():
            if key not in ('policy_sha256', 'output'):
                argv.extend(['--' + key.replace('_', '-'), str(value)])
        result = {'capture_sha256': '4' * 64, 'sample_count': 2}
        stdout, stderr = StringIO(), StringIO()
        with (patch.object(sys, 'argv', argv), patch.object(router, 'collect', return_value=result) as collect,
              redirect_stdout(stdout), redirect_stderr(stderr)):
            self.assertEqual(router.main(), 0)
        self.assertEqual(collect.call_args.args[1], self.policy)
        self.assertEqual(collect.call_args.args[0].owner_pid, 41)
        self.assertEqual(json.loads(stdout.getvalue()), result)
        self.assertEqual(stderr.getvalue(), '')


if __name__ == '__main__':
    unittest.main()
