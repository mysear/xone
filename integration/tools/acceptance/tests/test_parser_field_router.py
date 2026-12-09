"""Verify retained Router evidence against one independently replayed Parser takeover."""

from base64 import b64encode
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_journal import interval_units
from parser_field_release import instance_key, socket_key
from parser_field_router import SCOPE, verify_router_consumption
from parser_field_router_sampler import CAPTURE_SCOPE, POLICY_SCOPE, replica_path
from parser_runtime_receipt import SCOPE as RUNTIME_SCOPE
from test_parser_build_manifest import manifest
import test_parser_field_continuity as continuity
from test_parser_field_writer import EVENT, NONCE, TOPIC_ID
from test_parser_runtime_receipt import artifact


TOPIC = 'xone.field.mainnet.base'
CHAIN = 'evm:8453'
NS_PER_MS = 1_000_000
PEER = dict(tls_peer_sha256='c' * 64, tls_peer_ip='10.44.3.17', tls_peer_port=9443)


class RouterFieldConsumptionTests(unittest.TestCase):
    def setUp(self):
        fixture = continuity.ParserFieldContinuityTests()
        self.addCleanup(fixture.doCleanups)
        fixture.setUp()
        self.fixture = fixture
        self.root = fixture.directory
        self.candidate = deepcopy(manifest())
        self.candidate['build']['rust_profile'] = 'release'
        self.manifest_pin = artifact(self.root / 'manifest.json', self.candidate)
        self.wall_origin = fixture.fixtures['old'].wall_ms
        self.gaps = {
            'old': [{'from': 19, 'to': 20, 'reason': 'HEAD_FIRST'}],
            'new': [{'from': 19, 'to': 29, 'reason': 'HEAD_FIRST'}],
        }
        for name, side, index in (('old', 'old', 0), ('new', 'new', 1), ('recovered', 'new', 2),
                                  ('continued', 'new', 3)):
            point = fixture.points[name]
            owner = fixture.fixtures[side]
            for status in ('status', 'status_after'):
                reply = owner.ready(point['reference'])
                reply['history_gaps'] = self.gaps[side]
                owner.set_body(fixture.capture[side]['samples'][index][status], reply)
        fixture.replay()
        with (patch.object(continuity, 'MANIFEST_PIN', self.manifest_pin),
              patch.object(continuity, 'TOPIC_PIN', sha256(TOPIC.encode()).hexdigest())):
            self.checkpoints = fixture.writer()
            self.journal = fixture.journal(self.checkpoints)
        interval_path = self.root / 'interval.json'
        self.units = interval_units(json.loads(interval_path.read_bytes()), self.checkpoints['checkpoints'],
                                    fixture.sides['old'])
        self.release = dict(manifest_sha256=self.manifest_pin, capture_sha256=fixture.capture_pin,
                            approval_sha256='9' * 64, observation=fixture.report, writer_checkpoints=self.checkpoints,
                            writer_journal_interval=self.journal)
        self.policy = dict(version=1, scope=POLICY_SCOPE, chain_key=CHAIN, router_url_sha256='8' * 64,
                           config=dict(release='field-release', public_hash='1' * 64, economic_hash='2' * 64),
                           sample_count=5, interval_ms=5, max_sample_ms=80, clock_uncertainty_ms=2,
                           max_sample_gap_ms=500, max_recovery_ms=800, max_reference_lag_ms=1000)

        first_old = fixture.capture['old']['samples'][0]['status']['started_unix_ms'] + 15
        first_new = fixture.capture['new']['samples'][1]['status']['started_unix_ms'] + 15
        first_recovered = fixture.capture['new']['samples'][2]['status']['started_unix_ms'] + 15
        last = fixture.capture['new']['samples'][3]['status']['started_unix_ms'] + 15
        self.samples = [
            self.wire(first_old, self.body('old')),
            self.wire((first_old + first_new) // 2, {'error': 'CHAIN_NOT_READY'}, status=503),
            self.wire(first_new, self.body('new')),
            self.wire(first_recovered, self.body('recovered')),
            self.wire(last, self.body('continued')),
        ]
        self.runtime = self.runtime_receipts(first_old - 100, last + 100)
        self.approval = self.root / 'router-approval.json'
        before = self.router_runtime(first_old - 100)
        self.parser_instances = [
            (instance_key({'process': dict(before['process'], namespace_pid=91)}),
             socket_key({'process': dict(before['process'], socket_inode=92)})),
        ]

    def body(self, name):
        point = self.fixture.points[name]
        return dict(version=1, chain_key=CHAIN, ready=True, readiness_scope='LOCAL_QUOTE_SCOPE',
                    config=deepcopy(self.policy['config']), reference=deepcopy(point['reference']),
                    cursor=dict(topic=TOPIC, partition=0, offset=point['next_offset']),
                    quote_view_id='7' * 64, graph_version=3, scope_pool_count=2,
                    history_gaps=deepcopy(self.gaps['old' if name == 'old' else 'new']))

    def wire(self, wall, body, *, status=200):
        start = wall - self.wall_origin
        return dict(request={'path': replica_path(CHAIN)}, started_ms=start, finished_ms=start + 2,
                    started_unix_ms=wall, unix_ms=wall + 2, status=status, failure=None, **PEER,
                    body_base64=b64encode(json.dumps(body).encode()).decode('ascii'))

    def router_runtime(self, wall):
        artifact_role = self.candidate['artifacts']['dex-router']
        return dict(version=1, scope=RUNTIME_SCOPE, manifest_sha256=self.manifest_pin,
                    source_commit=self.candidate['source']['commit'], role='dex-router',
                    executable={key: artifact_role[key] for key in ('sha256', 'size_bytes')},
                    machine=self.candidate['build']['platform']['machine'],
                    listener=dict(address=PEER['tls_peer_ip'], port=PEER['tls_peer_port']),
                    process=dict(pid=21, namespace_pid=21, start_ticks=63, pid_namespace=13, network_namespace=16,
                                 boot_id='12345678-0000-0000-0000-000000000001', socket_inode=550),
                    observation_unix_ns=[wall * NS_PER_MS, (wall + 3) * NS_PER_MS])

    def runtime_receipts(self, opened, closed):
        before = self.entry('router-before', self.router_runtime(opened))
        after = self.entry('router-after', self.router_runtime(closed))
        return dict(before=before, after=after,
                    instance=dict(PEER, before_sha256=before['sha256'], after_sha256=after['sha256']))

    def add_accepted_socket_evidence(self, samples):
        identity = self.router_runtime(0)['process']
        del identity['socket_inode']
        for index, wire in enumerate(samples):
            if wire['status'] is not None:
                wire.update(accepted_socket=dict(
                    process=identity.copy(), socket_inode=900 + index,
                    local=dict(address=PEER['tls_peer_ip'], port=PEER['tls_peer_port']),
                    remote=dict(address='10.44.3.19', port=16000 + index),
                ), socket_observed_unix_ns=wire['started_unix_ms'] * NS_PER_MS + NS_PER_MS // 2)

    def entry(self, name, value):
        path = self.root / f'{name}.json'
        return dict(path=path.name, sha256=artifact(path, value))

    def pin(self, samples=None, **changes):
        source_rows = self.samples if samples is None else samples
        policy = self.entry('router-policy', self.policy)
        capture = self.entry('router-capture', dict(version=1, scope=CAPTURE_SCOPE, policy_sha256=policy['sha256'],
                                                    samples=source_rows))
        approval = dict(version=1, scope=SCOPE, manifest_sha256=self.manifest_pin,
                        parser_capture_sha256=self.fixture.capture_pin,
                        parser_release_approval_sha256=self.release['approval_sha256'],
                        writer_checkpoint_approval_sha256=self.checkpoints['approval_sha256'],
                        writer_journal_approval_sha256=self.journal['approval_sha256'],
                        event_id=EVENT, nonce=NONCE, policy=policy, capture=capture, runtime=self.runtime)
        approval.update(changes)
        return artifact(self.approval, approval)

    def verify(self, pin):
        return verify_router_consumption(self.approval, pin, self.fixture.capture, self.release, self.units,
                                         self.fixture.sides, self.candidate, self.parser_instances)

    def test_reverifies_exact_before_takeover_and_continued_router_consumption(self):
        original = deepcopy(self.release)
        result = self.verify(self.pin())
        self.assertIs(result['router_consumption_verified'], True)
        self.assertIs(result['router_native_topic_identity_verified'], False)
        self.assertIs(result['router_accepted_sockets_verified'], False)
        self.assertEqual(result['matching_sample_indices'], dict(old=0, new=2, continued=4))
        self.assertEqual(result['observed_samples'], dict(READY=4, NOT_READY=1, UNAVAILABLE=0))
        self.assertEqual(result['checkpoints']['continued']['next_offset'],
                         self.fixture.points['continued']['next_offset'])
        self.assertEqual(result['checkpoints']['continued']['history_gaps'], self.body('continued')['history_gaps'])
        self.assertEqual(result['checkpoints']['continued']['unit_sha256'],
                         self.fixture.points['continued']['unit_sha256'])
        self.assertIsNone(result['kafka_topic_id'])
        self.assertEqual(result['runtime']['role'], 'dex-router')
        self.assertEqual(self.release, original)
        self.assertIs(self.release['observation']['physical_fault_domains_verified'], False)

    def native_samples(self):
        samples = deepcopy(self.samples)
        for index, name in ((0, 'old'), (2, 'new'), (3, 'recovered'), (4, 'continued')):
            samples[index] = self.wire(samples[index]['started_unix_ms'],
                                       dict(self.body(name), version=2, topic_id=TOPIC_ID))
        return samples

    def test_native_topic_id_requires_every_ready_sample_in_the_verified_window(self):
        samples = self.native_samples()
        result = self.verify(self.pin(samples))
        self.assertIs(result['router_native_topic_identity_verified'], True)
        self.assertIs(result['router_consumption_verified'], True)
        self.assertEqual(result['kafka_topic_id'], TOPIC_ID)

        # A READY v1 response between matched anchors still proves its exact
        # cursor, but prevents native identity from being claimed for the window.
        samples[3] = self.samples[3]
        result = self.verify(self.pin(samples))
        self.assertIs(result['router_native_topic_identity_verified'], False)
        self.assertIs(result['router_consumption_verified'], True)

    def test_socket_binding_covers_every_response_including_503(self):
        samples = self.native_samples()
        self.add_accepted_socket_evidence(samples)
        result = self.verify(self.pin(samples))
        self.assertIs(result['router_accepted_sockets_verified'], True)
        self.assertIs(result['router_native_topic_identity_verified'], True)

        del samples[1]['accepted_socket'], samples[1]['socket_observed_unix_ns']
        self.assertIs(self.verify(self.pin(samples))['router_accepted_sockets_verified'], False)

        for key in PEER:
            del samples[1][key]
        samples[1].update(status=None, failure='IO', body_base64=None)
        self.assertIs(self.verify(self.pin(samples))['router_accepted_sockets_verified'], True)

    def test_socket_binding_rejects_another_process_or_reused_connection(self):
        samples = self.native_samples()
        self.add_accepted_socket_evidence(samples)
        current = samples[1]['accepted_socket']
        samples[1]['accepted_socket'] = dict(current, process=dict(current['process'], network_namespace=99))
        with self.assertRaisesRegex(ValueError, 'accepted TCP socket process mismatch'):
            self.verify(self.pin(samples))
        samples[1]['accepted_socket'] = samples[0]['accepted_socket']
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_ACCEPTED_SOCKET_REUSED'):
            self.verify(self.pin(samples))

    def test_rejects_unbound_v2_topic_id_even_in_a_non_anchor_sample(self):
        for topic_id in ('f' * 32, '0' * 32, 'F' * 32, None):
            samples = self.native_samples()
            samples[3] = self.wire(samples[3]['started_unix_ms'],
                                   dict(self.body('recovered'), version=2, topic_id=topic_id))
            with self.subTest(topic_id=topic_id), self.assertRaisesRegex(ValueError, 'FIELD_ROUTER_TOPIC_ID_MISMATCH'):
                self.verify(self.pin(samples))
        samples = self.native_samples()
        samples[2] = self.wire(samples[2]['started_unix_ms'], dict(self.body('new'), version=2))
        with self.assertRaisesRegex(ValueError, 'FIELD_ROUTER_READY_RESPONSE'):
            self.verify(self.pin(samples))

    def test_rejects_unwitnessed_cursor_and_foreign_topic_config_or_history(self):
        cases = (
            (3, 'recovered', 'cursor', dict(topic=TOPIC, partition=0, offset=47),
             'FIELD_ROUTER_UNWITNESSED_READY_REFERENCE'),
            (2, 'new', 'cursor', dict(topic='other.topic', partition=0, offset=33), 'FIELD_ROUTER_APPLIED_CURSOR'),
            (2, 'new', 'config', dict(self.policy['config'], public_hash='4' * 64), 'FIELD_ROUTER_READY_RESPONSE'),
            (2, 'new', 'history_gaps', self.gaps['old'], 'FIELD_ROUTER_HISTORY_MISMATCH'),
        )
        for index, name, field, value, code in cases:
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, code):
                samples = deepcopy(self.samples)
                samples[index] = self.wire(samples[index]['started_unix_ms'], dict(self.body(name), **{field: value}))
                self.verify(self.pin(samples))

    def test_rejects_wrong_tls_peer_and_unapproved_artifacts(self):
        samples = deepcopy(self.samples)
        samples[2]['tls_peer_sha256'] = 'f' * 64
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_TLS_PEER_MISMATCH'):
            self.verify(self.pin(samples))
        with self.assertRaisesRegex(ValueError, 'FIELD_ROUTER_APPROVAL'):
            self.verify(self.pin(writer_journal_approval_sha256='f' * 64))
        pin = self.pin()
        path = self.root / 'router-capture.json'
        path.write_bytes(path.read_bytes() + b'\n')
        with self.assertRaisesRegex(ValueError, 'SHA-256 mismatch'):
            self.verify(pin)

    def test_rejects_live_router_reference_regression_and_premature_continued_sample(self):
        samples = deepcopy(self.samples)
        samples[3] = self.wire(samples[3]['started_unix_ms'], self.body('old'))
        with self.assertRaisesRegex(ValueError, 'FIELD_ROUTER_REFERENCE_REGRESSION'):
            self.verify(self.pin(samples))

        samples = deepcopy(self.samples)
        old_return = min(wire['started_unix_ms'] for wire in self.fixture.capture['old_return'].values())
        samples[4] = self.wire(old_return - 20, self.body('continued'))
        samples.sort(key=lambda wire: wire['started_unix_ms'])
        with self.assertRaisesRegex(ValueError, 'FIELD_ROUTER_MISSING_CONTINUED'):
            self.verify(self.pin(samples))


if __name__ == '__main__':
    unittest.main()
