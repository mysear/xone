"""Verify sampled dependency margins against authenticated AZ and Kafka evidence."""

from pathlib import Path
import sys
import tempfile
import unittest


TESTS = Path(__file__).resolve().parent
sys.path[:0] = [str(TESTS.parent), str(TESTS)]
from parser_field_capacity import SCOPE as CAPACITY_SCOPE
from parser_field_dependencies import CAPTURE_SCOPE, SCOPE, verify_field_dependencies
from parser_field_fault import NS_PER_MS
from test_parser_runtime_receipt import artifact


BASE_NS = 1_760_000_001_000 * NS_PER_MS
TOPIC_ID = '1' * 32
POSTGRES_CLUSTER = '2' * 64
KAFKA_CLUSTER = 'Hae5CcrCRDSQMhpwipCv8Q'
EVENT_ID = 'approved-zone-drill'
NONCE = '3' * 32
CHAIN = 'evm:8453'
HOLDER = '4' * 64
TOPIC_SHA = '5' * 64


def wall(offset_ms):
    return BASE_NS + offset_ms * NS_PER_MS


def reference(seq):
    return dict(block={'chain_key': CHAIN}, owner_service='chain-parser-go', owner_assignment_version=2,
                writer_epoch=12, canonical_epoch=3, online_generation=6, journal_seq=seq)


def probe(start, state):
    return dict(offset_ns=start * NS_PER_MS, started_unix_ns=wall(start), finished_unix_ns=wall(start + 10),
                elapsed_ns=10 * NS_PER_MS, state=state, error=None)


def kafka():
    return dict(cluster_id=KAFKA_CLUSTER, topic_id=TOPIC_ID, partition=0, leader_id=0, leader_epoch=9,
                replicas=[0, 1, 2], isr=[0, 1, 2], offline_replicas=[], min_isr=2)


def postgres(seq):
    counters = reference(seq)
    del counters['block']
    return dict(chain_key=CHAIN, cluster_id=POSTGRES_CLUSTER, holder_sha256=HOLDER, topic_id=TOPIC_ID,
                topic_sha256=TOPIC_SHA, lease_remaining_ms=8_000, client_connections=60, usable_client_connections=100,
                synchronous_standbys=2, max_flush_lag_bytes=30, **counters)


class ParserFieldDependencyTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.journal = [dict(reference=reference(seq)) for seq in range(6, 11)]
        self.release = dict(
            field_release_verified=True, capture_sha256='6' * 64, manifest_sha256='7' * 64,
            zone_fault=dict(zone_fault_execution_verified=True, native_event_id='8' * 64),
            router_consumption=dict(router_native_topic_identity_verified=True),
            writer_journal_interval=dict(writer_journal_verified=True, version=2, approval_sha256='9' * 64),
            writer_checkpoints={'checkpoints': {'new': dict(reference=reference(6), topic_id=TOPIC_ID,
                                                              topic_sha256=TOPIC_SHA, holder_sha256=HOLDER)}},
        )
        self.release['capacity'] = dict(scope=CAPACITY_SCOPE, verdict='PASS', approval_sha256='a' * 64,
                                        manifest_sha256=self.release['manifest_sha256'], chain_key=CHAIN,
                                        event_id=EVENT_ID, nonce=NONCE, native_event_id='8' * 64,
                                        resource_interval_unix_ns=[wall(200), wall(800)], workload=dict(
                                            capacity_workload_verified=True, router_topic_id=TOPIC_ID, writer_epoch=12,
                                            isolation_interval_unix_ns=[wall(100), wall(950)],
                                            first_journal_seq=6, last_journal_seq=9))
        self.policy = dict(version=1, scope=SCOPE, manifest_sha256=self.release['manifest_sha256'],
                           capture_sha256=self.release['capture_sha256'], capacity_approval_sha256='a' * 64,
                           writer_journal_approval_sha256='9' * 64, event_id=EVENT_ID, nonce=NONCE,
                           native_event_id='8' * 64, chain_key=CHAIN, kafka_cluster_id=KAFKA_CLUSTER,
                           postgres_cluster_id=POSTGRES_CLUSTER, observer_clock_uncertainty_ms=2,
                           min_samples=3, max_sample_gap_ms=200, max_pair_skew_ms=5, max_probe_elapsed_ms=20,
                           kafka_expected_min_isr=2, min_kafka_isr_headroom=1, min_postgres_connection_headroom=10,
                           min_postgres_sync_standbys=1, max_postgres_sync_flush_lag_bytes=500)
        self.capture = dict(version=1, scope=CAPTURE_SCOPE, chain_key=CHAIN, event_id=EVENT_ID, nonce=NONCE, samples=[
            dict(kafka=probe(start, kafka()), postgres=probe(start + 1, postgres(seq)))
            for seq, start in enumerate((220, 400, 580, 760), 6)
        ])

    def verify(self):
        capture = self.root / 'dependencies.json'
        pin = artifact(capture, self.capture)
        approval = self.root / 'approved.json'
        approved = artifact(approval, dict(self.policy, capture={'path': capture.name, 'sha256': pin}))
        return verify_field_dependencies(approval, approved, self.release, self.journal)

    def test_reverifies_progressing_control_projection_and_both_dependency_margins(self):
        result = self.verify()
        self.assertEqual(result['verdict'], 'PASS')
        self.assertEqual(result['complete_samples'], 4)
        self.assertEqual(result['projected_journal_positions'], 4)
        self.assertEqual(result['minimum_observed_isr_headroom'], 1)
        self.assertEqual(result['minimum_observed_connection_headroom'], 40)
        self.assertEqual(result['maximum_observed_sync_flush_lag_bytes'], 30)
        self.assertNotIn('physical_fault_domains_verified', result)
        self.release['capacity']['verdict'] = 'FAIL'
        self.assertEqual(self.verify()['verdict'], 'PASS')
        self.assertEqual(self.release['capacity']['verdict'], 'FAIL')

    def test_topic_min_isr_above_its_replication_factor_is_measured_failure(self):
        state = self.capture['samples'][0]['kafka']['state']
        state.update(replicas=[0], isr=[0])
        result = self.verify()
        self.assertEqual(result['verdict'], 'FAIL')
        self.assertEqual(result['minimum_observed_isr_headroom'], -1)
        self.assertIs(result['checks']['approved_min_isr_met'], True)

    def test_known_margin_breaches_fail_and_probe_timeout_cannot_pass(self):
        first = self.capture['samples'][0]['kafka']
        first.update(state=None, error='EVIDENCE_DEPENDENCY_KAFKA')
        self.assertEqual(self.verify()['verdict'], 'INCONCLUSIVE')
        for probe_name, keys, check in (
            ('kafka', {'isr': [0, 1], 'offline_replicas': [2]}, 'isr_headroom_met'),
            ('kafka', {'min_isr': 1}, 'approved_min_isr_met'),
            ('postgres', {'client_connections': 95}, 'connection_headroom_met'),
            ('postgres', {'synchronous_standbys': 0}, 'synchronous_standbys_met'),
            ('postgres', {'max_flush_lag_bytes': 501}, 'sync_flush_lag_met'),
        ):
            with self.subTest(check=check):
                state = self.capture['samples'][1][probe_name]['state']
                original = state.copy()
                state.update(keys)
                result = self.verify()
                self.assertEqual(result['verdict'], 'FAIL')
                self.assertIs(result['checks'][check], False)
                state.clear()
                state.update(original)

    def test_rejects_wrong_cluster_topic_holder_and_same_sequence_uncommitted_generation(self):
        for service, keys, reason in (
            ('kafka', {'cluster_id': 'another-real-looking-cluster'}, 'KAFKA_IDENTITY'),
            ('kafka', {'topic_id': '0' * 32}, 'KAFKA_IDENTITY'),
            ('postgres', {'cluster_id': 'b' * 64}, 'POSTGRES_IDENTITY'),
            ('postgres', {'holder_sha256': 'c' * 64}, 'POSTGRES_IDENTITY'),
            ('postgres', {'topic_sha256': 'd' * 64}, 'POSTGRES_IDENTITY'),
            ('postgres', {'online_generation': 7}, 'POSTGRES_FENCE'),
            ('postgres', {'journal_seq': 99}, 'POSTGRES_FENCE'),
        ):
            with self.subTest(keys=keys):
                state = self.capture['samples'][1][service]['state']
                original = state.copy()
                state.update(keys)
                with self.assertRaisesRegex(ValueError, f'FIELD_DEPENDENCIES_{reason}'):
                    self.verify()
                state.clear()
                state.update(original)

    def test_repeated_lease_snapshot_cannot_prove_dependency_progress(self):
        for sample in self.capture['samples']:
            sample['postgres']['state']['journal_seq'] = 6
        actual = self.verify()
        self.assertEqual(actual['verdict'], 'INCONCLUSIVE')
        self.assertIs(actual['checks']['postgres_projected_journal_progress'], False)

    def test_refuses_stale_capture_reassignment_and_clock_splicing(self):
        self.capture['nonce'] = 'e' * 32
        with self.assertRaisesRegex(ValueError, 'FIELD_DEPENDENCIES_CAPTURE'):
            self.verify()
        self.capture['nonce'] = NONCE
        self.capture['samples'][1]['postgres']['started_unix_ns'] += 15 * NS_PER_MS
        self.capture['samples'][1]['postgres']['finished_unix_ns'] += 15 * NS_PER_MS
        with self.assertRaisesRegex(ValueError, 'FIELD_DEPENDENCIES_CAPTURE_CLOCK'):
            self.verify()

    def test_short_or_sparse_capture_is_inconclusive_and_outside_isolation_is_rejected(self):
        del self.capture['samples'][1:3]
        actual = self.verify()
        self.assertEqual(actual['verdict'], 'INCONCLUSIVE')
        self.assertIs(actual['checks']['sample_gaps_met'], False)
        self.release['capacity']['workload']['isolation_interval_unix_ns'][1] = wall(768)
        self.release['capacity']['resource_interval_unix_ns'][1] = wall(765)
        with self.assertRaisesRegex(ValueError, 'FIELD_DEPENDENCIES_OUTSIDE_ISOLATION'):
            self.verify()


if __name__ == '__main__':
    unittest.main()
