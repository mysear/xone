"""Bound cold broker readiness without retrying authority changes."""

from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import tls_authority_fixture as tls


class ReadinessTests(unittest.TestCase):
    def setUp(self):
        self.fixture = tls.TLSAuthorityFixture()
        self.fixture.kafka = 'test-broker'
        self.fixture.broker = 'localhost:9092'
        self.now = 10
        clock = self.enterContext(patch.object(tls, 'time'))
        clock.monotonic.side_effect = lambda: self.now
        clock.sleep.side_effect = self.advance

    def advance(self, seconds):
        self.now += seconds

    def test_cold_start_retries_authenticated_list_with_remaining_budget(self):
        calls = []

        def run(args, *, timeout, check, data):
            calls.append(timeout)
            self.assertFalse(check)
            self.assertIn('--list', args)
            self.assertIn('/fixture/admin.properties', args)
            if len(calls) == 1:
                self.advance(timeout)
                raise subprocess.TimeoutExpired(args, timeout)
            return subprocess.CompletedProcess(args, 0, stdout='ready')

        with patch.object(tls, 'run', run):
            self.fixture._await_kafka()
        self.assertEqual(calls, [30, 29.5])

    def test_deadline_keeps_last_timeout_diagnostic(self):
        def probe(budget):
            self.advance(budget)
            raise subprocess.TimeoutExpired('probe', budget, output=b'broker unavailable')

        with self.assertRaisesRegex(RuntimeError, 'Kafka mutual TLS.*29.50s.*broker unavailable'):
            self.fixture._await('Kafka mutual TLS', probe, timeout=60, attempt_timeout=30)
        self.assertEqual(self.now, 70)

    def test_late_success_does_not_pass_readiness(self):
        def probe(budget):
            self.advance(budget + 1)
            return subprocess.CompletedProcess('probe', 0, stdout='ready')

        with self.assertRaisesRegex(RuntimeError, 'after deadline'):
            self.fixture._await('Kafka mutual TLS', probe, timeout=1, attempt_timeout=30)

    def test_nonzero_exit_preserves_error_and_caps_poll_delay(self):
        def probe(budget):
            return subprocess.CompletedProcess('probe', 1, stdout='TLS failed')

        with self.assertRaisesRegex(RuntimeError, 'exit 1: TLS failed'):
            self.fixture._await('Kafka mutual TLS', probe, timeout=0.25, attempt_timeout=30)
        self.assertEqual(self.now, 10.25)


if __name__ == '__main__':
    unittest.main()
