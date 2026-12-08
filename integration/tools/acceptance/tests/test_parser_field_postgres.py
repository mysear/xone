"""Reconstruct PostgreSQL promotion and PITR from pinned native-shaped observations."""

from copy import deepcopy
from datetime import datetime, timezone
from hashlib import sha256
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_postgres import (
    FENCE_FIELDS, ISOLATION_SCOPE, OBSERVATION_SCOPE, PROMOTION_PHASES, SCOPE, TOPOLOGY_SCOPE,
    verify_postgres_recovery,
)


CHAIN = 'evm:1'
MANIFEST = 'a' * 64
CAPTURE = 'b' * 64
TOPIC = '7' * 32
NONCE = '1' * 32
EVENT = 'postgres-exercise'
SYSTEM = '7453923696304232451'
CLUSTER = sha256(SYSTEM.encode()).hexdigest()
EPOCH = 1_735_689_600_000


class FieldPostgresRecoveryTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.points = {}
        self.units = []
        for offset, (role, writer, sequence, time) in enumerate((('old', 3, 10, 1_000), ('new', 4, 11, 2_000),
                                                                 ('continued', 4, 12, 3_000)), 1):
            reference = dict(block={'chain_key': CHAIN, 'number_or_slot': 100 + sequence},
                             owner_service='chain-parser-go', owner_assignment_version=1, writer_epoch=writer,
                             canonical_epoch=1, online_generation=writer, journal_seq=sequence)
            unit = dict(reference=reference, unit_sha256=f'{sequence:064x}', begin_offset=offset * 4,
                        next_offset=offset * 4 + 3)
            self.units.append(unit)
            self.points[role] = dict(**unit, holder_sha256=hex(writer)[-1] * 64, topic_id=TOPIC, topic_sha256='8' * 64,
                                     observation_unix_ms=[EPOCH + time, EPOCH + time + 1])
        self.release = dict(
            manifest_sha256=MANIFEST, capture_sha256=CAPTURE, field_release_verified=True,
            observation=dict(scope='FIELD', event_id=EVENT, chain_key=CHAIN, serving_observation_verdict='PASS',
                             old_read_rejection_verified=True),
            writer_checkpoints=dict(version=2, writer_checkpoint_evidence_verified=True, approval_sha256='4' * 64,
                                    checkpoints=self.points),
            writer_journal_interval=dict(version=2, writer_journal_verified=True, post_return_units=1,
                                         evidence_sha256='5' * 64, approval_sha256='6' * 64),
        )
        self.capture = {role: dict(opening={'config': {'started_unix_ms': EPOCH + 900}},
                                   closing={'config': {'unix_ms': EPOCH + 3_150}})
                        for role in ('old', 'new')}
        self.capture['event'] = {'nonce': NONCE}
        self.sides = {role: {'clock_uncertainty_ms': 1} for role in ('old', 'new')}
        self.endpoints = {role: dict(endpoint_sha256=str(index) * 64, server_socket_sha256=str(index + 3) * 64,
                                     instance_id=role + '-instance', host_id=role + '-host', disk_id=role + '-disk',
                                     zone_id=role + '-zone', network_id=role + '-network')
                          for index, role in enumerate(('primary', 'standby', 'restore'), 1)}
        self.topology = dict(version=1, scope=TOPOLOGY_SCOPE, event_id=EVENT, nonce=NONCE, cluster_id=CLUSTER,
                             observation_unix_ms=[EPOCH + 800, EPOCH + 3_300],
                             endpoints={role: self.endpoints[role] for role in ('primary', 'standby')})
        self.timeline = '1\t0/2002000\tno recovery target specified\n'
        self.phases = {}
        for (phase, (endpoint, anchor, recovery)), (time, timeline, lsn) in zip(
                PROMOTION_PHASES.items(), ((1_010, 1, '0/2001000'), (1_030, 1, '0/2001100'),
                                           (2_010, 2, '0/2002100'), (2_030, 2, '0/2002200'),
                                           (3_010, 2, '0/2003100'), (3_030, 2, '0/2003200')), strict=True):
            self.phases[phase] = self.state(endpoint, anchor, time, timeline, lsn, recovery)
        self.pitr = self.state('restore', 'old', 8_200, 1, '0/2001F20', True)
        self.pitr['state'].update(wal_receiver_count=0, upstream_configured=False, target_lsn='0/2001F00',
                                  target_action='pause', target_timeline='1', replay_pause_state='paused',
                                  postmaster_started_unix_ms=EPOCH + 7_900)
        self.isolation = dict(version=1, scope=ISOLATION_SCOPE, event_id=EVENT, nonce=NONCE, cluster_id=CLUSTER,
                              observation_unix_ms=[EPOCH + 7_800, EPOCH + 8_300], restore_endpoint=self.endpoints['restore'],
                              network_policy_id='restore-only-firewall', connections=dict(
                                  default_ingress='deny', default_egress='deny',
                                  ingress=[dict(purpose='observer', port=5432, peer_id='observer-network')],
                                  egress=[dict(purpose='archive', port=443, peer_id='archive-network')],
                              ))
        self.logs = [
            ('starting backup recovery with redo LSN 0/2000008, checkpoint LSN 0/2000010, on timeline ID 1', 8_000),
            ('starting point-in-time recovery to WAL location (LSN) "0/02001F00"', 8_001),
            ('restored log file "000000010000000000000002" from archive', 8_010),
            ('completed backup recovery with redo LSN 0/2000008 and end LSN 0/2000080', 8_020),
            ('recovery stopping after WAL location (LSN) "0/02001F00"', 8_030),
            ('pausing at the end of recovery', 8_031),
        ]

    def state(self, endpoint, role, time, timeline, lsn, recovery):
        point = self.points[role]
        lease = {key: point['reference'][key] for key in FENCE_FIELDS}
        lease.update(chain_key=CHAIN, topic_id=TOPIC, topic_sha256=point['topic_sha256'], holder_sha256=point['holder_sha256'],
                     expires_unix_ms=EPOCH + 7_000, audit_id=100 + point['reference']['writer_epoch'])
        return dict(version=1, scope=OBSERVATION_SCOPE, event_id=EVENT, nonce=NONCE,
                    endpoint_sha256=self.endpoints[endpoint]['endpoint_sha256'],
                    observation_unix_ms=[EPOCH + time, EPOCH + time + 1], state=dict(
                        system_identifier=SYSTEM, server_socket_sha256=self.endpoints[endpoint]['server_socket_sha256'],
                        timeline_id=timeline, in_recovery=recovery, read_only=recovery, fsync=True,
                        checkpoint_lsn='0/2000000' if timeline == 1 else '0/2002000',
                        flush_lsn=None if recovery else lsn, replay_lsn=lsn if recovery else None,
                        replay_pause_state='not paused' if recovery else None, wal_receiver_count=int(recovery),
                        upstream_configured=recovery, target_lsn=None, target_action='pause', target_inclusive=True,
                        target_timeline='latest', wal_segment_bytes=1 << 24, server_unix_ms=EPOCH + time,
                        postmaster_started_unix_ms=EPOCH + 800, lease=lease))

    def put(self, filename, obj):
        raw = obj if isinstance(obj, bytes) else json.dumps(obj).encode()
        (self.root / filename).write_bytes(raw)
        return dict(path=filename, sha256=sha256(raw).hexdigest())

    def inputs(self, *, backup=True):
        restored = None
        if backup:
            manifest = dict(**{'PostgreSQL-Backup-Manifest-Version': 2, 'System-Identifier': int(SYSTEM),
                               'Files': [{'Path': 'global/pg_control'}, {'Path': 'backup_label'}],
                               'WAL-Ranges': [{'Timeline': 1, 'Start-LSN': '0/2000008', 'End-LSN': '0/2000080'}]})
            prefix = (json.dumps(manifest)[:-1] + ',\n').encode()
            raw_manifest = prefix + ('"Manifest-Checksum": "' + sha256(prefix).hexdigest() + '"}\n').encode()
            lines = []
            for message, moment in self.logs:
                timestamp = datetime.fromtimestamp((EPOCH + moment) / 1000, tz=timezone.utc)
                lines.append(json.dumps(dict(timestamp=timestamp.strftime('%Y-%m-%d %H:%M:%S.%f')[:-3] + ' UTC',
                                             message=message, error_severity='LOG', backend_type='startup', session_id='ab.cd')))
            restored = dict(backup_manifest=self.put('backup_manifest', raw_manifest),
                            recovery_jsonlog=self.put('postgres.json', ('\n'.join(lines) + '\n').encode()),
                            pitr_observation=self.put('restore.json', self.pitr), isolation=self.put('isolation.json', self.isolation),
                            target_lsn='0/2001F00', max_restore_ms=500)
        return self.put('approval.json', dict(
            version=1, scope=SCOPE, manifest_sha256=MANIFEST, capture_sha256=CAPTURE, event_id=EVENT, nonce=NONCE,
            chain_key=CHAIN, writer_checkpoint_approval_sha256='4' * 64, writer_journal_approval_sha256='6' * 64,
            cluster_id=CLUSTER, observer_clock_uncertainty_ms=0, max_sample_distance_ms=100,
            topology=self.put('topology.json', self.topology), backup_restore=restored,
            promotion=dict(timeline_history=self.put('00000002.history', self.timeline.encode()),
                           observations={phase: self.put(phase + '.json', row) for phase, row in self.phases.items()}),
        ))

    def verify(self, *, backup=True):
        approved = self.inputs(backup=backup)
        return verify_postgres_recovery(self.root / approved['path'], approved['sha256'], parser_release=self.release,
                                        capture=self.capture, sides=self.sides, journal_units=self.units)

    def test_physical_promotion_and_isolated_pitr_share_exact_kafka_and_native_system_id(self):
        report = self.verify()
        self.assertEqual(report['verdict'], 'PASS')
        self.assertEqual(report['topic_id'], TOPIC)
        self.assertEqual(report['promotion']['timeline_after'], 2)
        self.assertEqual(report['backup_restore']['target_lsn'], int('2001F00', 16))

    def test_promotion_without_independent_restore_remains_inconclusive(self):
        report = self.verify(backup=False)
        self.assertEqual((report['verdict'], report['promotion']['verdict']), ('INCONCLUSIVE', 'PASS'))
        self.assertIn('pitr_observation', report['backup_restore']['missing'])

    def test_same_endpoint_and_forged_commit_or_wal_switch_are_rejected(self):
        phase = self.phases['promoted']['state']
        original = deepcopy(phase)
        phase['server_socket_sha256'] = self.endpoints['primary']['server_socket_sha256']
        with self.assertRaisesRegex(ValueError, 'NATIVE_STATE'):
            self.verify()
        phase.update(deepcopy(original))
        phase['lease']['journal_seq'] += 1
        with self.assertRaisesRegex(ValueError, 'KAFKA_FENCE'):
            self.verify()
        phase.update(original)
        self.timeline = '1\t0/2000800\tno recovery target specified\n'
        with self.assertRaisesRegex(ValueError, 'WAL_CONTINUITY'):
            self.verify()

    def test_pitr_cannot_use_healthy_standby_or_unrelated_archive_segment(self):
        self.pitr['state']['wal_receiver_count'] = 1
        with self.assertRaisesRegex(ValueError, 'PITR_TARGET'):
            self.verify()
        self.pitr['state']['wal_receiver_count'] = 0
        self.logs[2] = ('restored log file "000000010000000000000003" from archive', 8_010)
        with self.assertRaisesRegex(ValueError, 'PITR_WAL_FROM_ARCHIVE'):
            self.verify()
