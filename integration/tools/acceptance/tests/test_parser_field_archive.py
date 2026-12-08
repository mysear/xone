"""Verify the private archive receipt against pinned manifest and committed journal anchors."""

from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_archive import RECEIPT_SCOPE, SCOPE, verify_archive_recovery
from parser_field_router_sampler import ARCHIVE_CAPTURE_SCOPE, archive_path
from parser_field_zone import SCOPE as ZONE_SCOPE
import test_parser_field_router as router


NS = router.NS_PER_MS
PAYLOAD_PIN = 'a' * 64
NATIVE_EVENT = 'b' * 64


class ParserFieldArchiveTests(unittest.TestCase):
    def setUp(self):
        self.context = router.RouterFieldConsumptionTests()
        self.addCleanup(self.context.doCleanups)
        self.context.setUp()
        self.root = self.context.root
        self.release = self.context.release
        self.policy = self.context.policy
        self.wall = self.context.samples[2]['started_unix_ms']
        self.runtime = self.context.runtime_receipts(self.wall - 40, self.wall + 155)
        self.release['zone_fault'] = dict(
            scope=ZONE_SCOPE, zone_fault_execution_verified=True, approval_sha256='c' * 64,
            native_event_id=NATIVE_EVENT, observer_clock_uncertainty_ns=NS,
            observation_unix_ns=dict(isolated=[(self.wall - 15) * NS, (self.wall - 10) * NS],
                                     held=[(self.wall + 120) * NS, (self.wall + 125) * NS]))
        self.recovery = [(self.wall + 10) * NS, (self.wall + 30) * NS]
        self.approval = self.root / 'archive-approval.json'

    def anchor(self, point):
        row = self.context.fixture.points[point]
        return deepcopy(row['reference']), dict(topic=router.TOPIC, partition=0, offset=row['next_offset'])

    def prepare(self, *, starting='new', activated='recovered', body_changes=None, manifest_changes=None,
                approval_changes=None, wrong_tls=False, unavailable_status=0, sample_delay=0):
        context = self.context
        initial_ref, initial_cursor = self.anchor(starting)
        active_ref, active_cursor = self.anchor(activated)
        cursor = dict(topic=router.TOPIC, partition=0, next_offset=str(initial_cursor['offset']))
        manifest = dict(schema_version=2, codec='dex.v1.OwnerBootstrap/protobuf', reference=initial_ref, cursor=cursor,
                        payload='bootstrap.pb', sha256=PAYLOAD_PIN, size=415)
        manifest.update(manifest_changes or {})
        manifest_pin = context.entry('archive-manifest', manifest)
        body = dict(version=1, scope=RECEIPT_SCOPE, chain_key=router.CHAIN, config=self.policy['config'],
                    manifest_sha256=manifest_pin['sha256'], payload_sha256=PAYLOAD_PIN,
                    checkpoint_reference=initial_ref, checkpoint_cursor=initial_cursor,
                    activated_reference=active_ref, activated_cursor=active_cursor, topic_id=router.TOPIC_ID,
                    recovery_unix_ns=self.recovery)
        body.update(body_changes or {})
        unavailable = {'error': 'ARCHIVE_RECOVERY_EVIDENCE_UNAVAILABLE'}
        samples = [context.wire(self.wall + delay + sample_delay, unavailable if index < 2 or unavailable_status else body,
                                status=503 if index < 2 or unavailable_status else 200)
                   for index, delay in enumerate((0, 9, 45, 70, 95))]
        for wire in samples:
            wire['request'] = {'path': archive_path(router.CHAIN)}
            if unavailable_status == 'IO':
                for name in router.PEER:
                    del wire[name]
                wire.update(status=None, failure='IO', body_base64=None)
        if wrong_tls:
            samples[2]['tls_peer_sha256'] = 'f' * 64
        policy = context.entry('archive-policy', self.policy)
        capture = context.entry('archive-capture', dict(version=1, scope=ARCHIVE_CAPTURE_SCOPE,
                                                        policy_sha256=policy['sha256'], samples=samples))
        approval = dict(version=1, scope=SCOPE, manifest_sha256=context.manifest_pin,
                        parser_capture_sha256=context.fixture.capture_pin,
                        parser_release_approval_sha256=self.release['approval_sha256'],
                        writer_checkpoint_approval_sha256=context.checkpoints['approval_sha256'],
                        writer_journal_approval_sha256=context.journal['approval_sha256'],
                        zone_approval_sha256=self.release['zone_fault']['approval_sha256'], native_event_id=NATIVE_EVENT,
                        event_id=router.EVENT, nonce=router.NONCE, recovery_clock_uncertainty_ms=2,
                        checkpoint=dict(manifest=manifest_pin, payload_sha256=PAYLOAD_PIN),
                        policy=policy, capture=capture, runtime=self.runtime)
        approval.update(approval_changes or {})
        return router.artifact(self.approval, approval)

    def verify(self, pin):
        context = self.context
        return verify_archive_recovery(self.approval, pin, parser_release=self.release, candidate=context.candidate,
                                       capture=context.fixture.capture, journal_units=context.units,
                                       parser_instances=context.parser_instances)

    def test_replays_endpoint_anchors_and_allows_exact_archive_tip(self):
        for finish in ('new', 'recovered'):
            with self.subTest(finish=finish):
                result = self.verify(self.prepare(activated=finish))
                self.assertEqual(result['verdict'], 'PASS')
                self.assertIs(result['router_archive_recovery_verified'], True)
                self.assertEqual(result['activated_reference'], self.anchor(finish)[0])
                self.assertEqual(result['topic_id'], router.TOPIC_ID)
                self.assertEqual(result['recovery_upper_ms'], 24)
                self.assertEqual(result['matched_sample_index'], 2)
        self.assertIs(self.release['observation']['physical_fault_domains_verified'], False)

    def test_rejects_unbound_checkpoint_or_activated_journal_position(self):
        cases = (
            (dict(body_changes={'topic_id': 'f' * 32}), 'FIELD_ARCHIVE_TOPIC_IDENTITY'),
            (dict(body_changes={'activated_reference': self.anchor('continued')[0]}), 'FIELD_ARCHIVE_JOURNAL_ANCHOR'),
            (dict(starting='old'), 'FIELD_ARCHIVE_CURSOR'),
            (dict(starting='recovered', activated='new'), 'FIELD_ARCHIVE_JOURNAL_ORDER'),
            (dict(body_changes={'payload_sha256': 'f' * 64}), 'FIELD_ARCHIVE_CHECKPOINT_DIGEST'),
            (dict(manifest_changes={'reference': self.anchor('recovered')[0]}), 'FIELD_ARCHIVE_CHECKPOINT_MANIFEST'),
        )
        for changes, error in cases:
            with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                self.verify(self.prepare(**changes))

    def test_requires_attested_attempt_and_sample_inside_isolation(self):
        cases = (
            (dict(wrong_tls=True), 'FIELD_RELEASE_TLS_PEER_MISMATCH'),
            (dict(approval_changes={'native_event_id': 'f' * 64}), 'FIELD_ARCHIVE_APPROVAL'),
            (dict(body_changes={'recovery_unix_ns': [(self.wall - 10) * NS, self.recovery[1]]}),
             'FIELD_ARCHIVE_RECOVERY_TIME'),
        )
        for changes, error in cases:
            with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                self.verify(self.prepare(**changes))

        for status in (503, 'IO'):
            with self.subTest(status=status):
                report = self.verify(self.prepare(unavailable_status=status))
                self.assertEqual(report['verdict'], 'INCONCLUSIVE')
                self.assertEqual(report['reason'], 'FIELD_ARCHIVE_RECEIPT_MISSING')
                self.assertIs(report['router_archive_recovery_verified'], False)

        self.release['zone_fault']['observation_unix_ns']['held'] = [(self.wall + 44) * NS, (self.wall + 49) * NS]
        report = self.verify(self.prepare())
        self.assertEqual(report['verdict'], 'INCONCLUSIVE')
        self.assertEqual(report['reason'], 'FIELD_ARCHIVE_OBSERVATION_OUTSIDE_ISOLATION')

    def test_recovery_budget_and_runtime_receipt_boundaries(self):
        for budget, verdict in ((23, 'INCONCLUSIVE'), (15, 'FAIL')):
            self.policy['max_recovery_ms'] = budget
            with self.subTest(budget=budget):
                report = self.verify(self.prepare())
                self.assertEqual(report['verdict'], verdict)
                self.assertEqual(report['reason'], 'FIELD_ARCHIVE_RECOVERY_BUDGET')
                self.assertIs(report['router_archive_recovery_verified'], False)
        self.policy['max_recovery_ms'] = 800
        self.runtime = self.context.runtime_receipts(self.wall + 12, self.wall + 155)
        with self.assertRaisesRegex(ValueError, 'FIELD_ARCHIVE_RECOVERY_TIME'):
            self.verify(self.prepare(sample_delay=23))
