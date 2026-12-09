"""Verify concrete TCP observations and their exact old-sample projection."""

from copy import deepcopy
import errno
from pathlib import Path
import socket
import sys
import time
import unittest
from unittest.mock import patch


TESTS = Path(__file__).resolve().parent
sys.path[:0] = [str(TESTS.parent), str(TESTS)]
from parser_field_evidence import SAMPLE_FIELDS
from parser_field_takeover_probe import probe_owner_peer, probe_unavailable_sample, verify_old_reachability
from test_parser_field_evidence import EvidenceFixture


WALL = 1_760_000_001_000
IP, PORT = '10.0.0.44', 8443
RETURN_INDEX = 3


class ProbeTransportTests(unittest.TestCase):
    def test_native_loopback_connect_and_refusal_use_no_application_bytes(self):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as occupied:
            occupied.bind(('127.0.0.1', 0))
            ip, port = occupied.getsockname()
            occupied.listen(1)
            occupied.settimeout(1)
            connected = probe_owner_peer(ip, port, started=time.monotonic(), timeout_ms=200)
            self.assertEqual((connected['ip'], connected['port'], connected['outcome']), (ip, port, 'CONNECTED'))
            connection, _ = occupied.accept()
            with connection:
                connection.settimeout(1)
                self.assertEqual(connection.recv(1), b'')
        refused = probe_owner_peer(ip, port, started=time.monotonic(), timeout_ms=200)
        self.assertEqual(refused['outcome'], 'REFUSED')

    def test_native_ipv6_outcomes_and_resource_errors(self):
        errors = (
            (TimeoutError('socket timed out'), 'TIMEOUT'),
            (OSError(errno.ETIMEDOUT, 'kernel timeout'), 'TIMEOUT'),
            (OSError(errno.EHOSTUNREACH, 'host unavailable'), 'HOST_UNREACHABLE'),
            (OSError(errno.ENETUNREACH, 'network unavailable'), 'NETWORK_UNREACHABLE'),
        )
        for error, expected in errors:
            with (self.subTest(expected=expected), patch('parser_field_takeover_probe.socket.socket') as opened,
                  patch('parser_field_takeover_probe.socket.getaddrinfo', side_effect=AssertionError('DNS'))):
                tcp = opened.return_value.__enter__.return_value
                tcp.connect.side_effect = error
                result = probe_owner_peer('2001:db8::1', PORT, started=time.monotonic(), timeout_ms=125)
                self.assertEqual(result['outcome'], expected)
                opened.assert_called_once_with(socket.AF_INET6, socket.SOCK_STREAM, socket.IPPROTO_TCP)
                tcp.connect.assert_called_once_with(('2001:db8::1', PORT, 0, 0))
                tcp.settimeout.assert_called_once_with(0.125)
                tcp.send.assert_not_called()
        with patch('parser_field_takeover_probe.socket.socket', side_effect=OSError(errno.EMFILE, 'too many files')):
            with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_NO_NATIVE_RESULT'):
                probe_owner_peer(IP, PORT, started=time.monotonic(), timeout_ms=125)
        with patch('parser_field_takeover_probe.socket.socket') as opened:
            opened.return_value.__enter__.return_value.connect.side_effect = OSError(errno.EADDRNOTAVAIL, 'no address')
            with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_NO_NATIVE_RESULT'):
                probe_owner_peer(IP, PORT, started=time.monotonic(), timeout_ms=125)

    def test_rejects_dns_alias_and_ambiguous_peer_before_opening_socket(self):
        with patch('parser_field_takeover_probe.socket.socket') as opened:
            for ip, port in (('parser.example', PORT), ('::ffff:10.0.0.44', PORT), ('ff02::1', PORT),
                             ('fe80::1', PORT), ('::', PORT), ('0.0.0.0', PORT), (IP, True), (IP, 0)):
                with self.subTest(ip=ip, port=port), self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_PEER'):
                    probe_owner_peer(ip, port, started=time.monotonic(), timeout_ms=125)
            opened.assert_not_called()

    def test_coordinator_rejects_host_scoped_addresses_before_opening_socket(self):
        with patch('parser_field_takeover_probe.socket.socket') as opened:
            for ip in ('127.0.0.1', '::1', '169.254.10.20'):
                with self.subTest(ip=ip), self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_PEER'):
                    probe_owner_peer(ip, PORT, started=time.monotonic(), timeout_ms=125, off_host=True)
            opened.assert_not_called()


class RawReachabilityTests(unittest.TestCase):
    def setUp(self):
        self.fixture = EvidenceFixture()
        self.route = self.fixture.status_path['path'].removesuffix('/status')
        old = [self.sample(offset) for offset in (10, 40, 60, 80)]
        new = [self.sample(offset) for offset in (20, 50, 70, 90)]
        old[0]['status'].update(tls_peer_sha256='7' * 64, tls_peer_ip=IP, tls_peer_port=PORT,
                                socket_observed_unix_ns=(WALL + 11) * 1_000_000, accepted_socket=dict(
                                    process=dict(pid=7, boot_id='0abcd123-4321-4321-4321-123456abcdef',
                                                 start_ticks=11, network_namespace=12, pid_namespace=13, namespace_pid=14),
                                    socket_inode=100, local=dict(address=IP, port=PORT),
                                    remote=dict(address='10.0.0.25', port=8484)))
        self.capture = dict(version=3, old={'samples': old}, new={'samples': new}, event={'armed_ms': 30},
                            old_reachability=dict(baseline=self.probe(25, 'CONNECTED'), outages=[]))
        for index, at, outcome in ((1, 40, 'TIMEOUT'), (2, 60, 'REFUSED')):
            proof = self.probe(at, outcome)
            self.capture['old_reachability']['outages'].append(dict(sample_index=index, probe=proof))
            old[index] = probe_unavailable_sample(proof, self.route)

    def sample(self, offset):
        self.fixture.offset = offset
        return dict.fromkeys(SAMPLE_FIELDS) | {'status': self.fixture.wire(self.fixture.status_path, self.fixture.ready())}

    @staticmethod
    def probe(offset, outcome):
        return dict(ip=IP, port=PORT, outcome=outcome, started_ms=offset, finished_ms=offset + 2,
                    started_unix_ms=WALL + offset, unix_ms=WALL + offset + 2)

    def verify(self, capture):
        return verify_old_reachability(capture, self.route, 20, 1, RETURN_INDEX)

    def test_pinned_connected_baseline_and_exact_network_failures(self):
        report = self.verify(self.capture)
        self.assertEqual(report, dict(baseline=self.capture['old_reachability']['baseline'], outage_sample_indexes=[1, 2]))
        sample = self.capture['old']['samples'][1]
        self.assertIsNone(sample['status']['status'])
        self.assertEqual(sample['status']['failure'], 'IO')
        self.assertTrue(all(wire is None for key, wire in sample.items() if key != 'status'))

    def test_rejects_wrong_initial_peer_no_accepted_socket_and_bad_baseline_time(self):
        raw = deepcopy(self.capture)
        raw['old_reachability']['baseline']['ip'] = '10.0.0.45'
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_PROBE'):
            self.verify(raw)
        raw = deepcopy(self.capture)
        status = raw['old']['samples'][0]['status']
        del status['accepted_socket'], status['socket_observed_unix_ns']
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_BASELINE_STATUS'):
            self.verify(raw)
        raw = deepcopy(self.capture)
        raw['old_reachability']['baseline'] = self.probe(10, 'CONNECTED')
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_BASELINE_TIME'):
            self.verify(raw)

    def test_replay_rejects_an_authenticated_but_host_scoped_old_peer(self):
        raw = deepcopy(self.capture)
        status = raw['old']['samples'][0]['status']
        status['tls_peer_ip'] = '127.0.0.1'
        status['accepted_socket']['local']['address'] = '127.0.0.1'
        raw['old_reachability']['baseline']['ip'] = '127.0.0.1'
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_PEER'):
            self.verify(raw)

    def test_rejects_duplicate_post_return_and_unattributed_outage_indexes(self):
        for invalid in (0, 1, RETURN_INDEX):
            broken = deepcopy(self.capture)
            broken['old_reachability']['outages'][1]['sample_index'] = invalid
            with self.subTest(invalid=invalid), self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_OUTAGE_INDEX'):
                self.verify(broken)
        broken = deepcopy(self.capture)
        broken['old_reachability']['outages'].pop(0)
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_UNATTRIBUTED_SAMPLE'):
            self.verify(broken)

    def test_failed_probe_cannot_supply_http_or_move_outside_its_round(self):
        broken = deepcopy(self.capture)
        broken['old']['samples'][1] = self.sample(40)
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_OUTAGE_SAMPLE'):
            self.verify(broken)
        broken = deepcopy(self.capture)
        probe = self.probe(52, 'REFUSED')
        broken['old_reachability']['outages'][0]['probe'] = probe
        broken['old']['samples'][1] = probe_unavailable_sample(probe, self.route)
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_OUTAGE_TIME'):
            self.verify(broken)
