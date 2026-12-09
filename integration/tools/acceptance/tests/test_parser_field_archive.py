"""Verify the private archive receipt against pinned manifest and committed journal anchors."""

from base64 import b64encode
from copy import deepcopy
from datetime import datetime, timezone
from hashlib import sha256
from pathlib import Path
import sys
import unittest

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_archive import RECEIPT_SCOPE, SCOPE, verify_archive_recovery
from parser_field_router_sampler import ARCHIVE_CAPTURE_SCOPE, archive_path
from parser_field_zone import SCOPE as ZONE_SCOPE
from parser_s3_archive_evidence import HEAD_SCOPE, PROVIDER_SCOPE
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
                approval_changes=None, wrong_tls=False, unavailable_status=0, sample_delay=0, provider=None,
                socket_bound=False):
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
        extra_approval = provider(body, manifest, manifest_pin) if provider else {}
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
        if socket_bound:
            context.add_accepted_socket_evidence(samples)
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
        approval.update(extra_approval)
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
                self.assertIs(result['router_accepted_sockets_verified'], False)
                self.assertEqual(result['activated_reference'], self.anchor(finish)[0])
                self.assertEqual(result['topic_id'], router.TOPIC_ID)
                self.assertEqual(result['recovery_upper_ms'], 24)
                self.assertEqual(result['matched_sample_index'], 2)
        self.assertIs(self.release['observation']['physical_fault_domains_verified'], False)

    def test_archive_replays_the_same_accepted_socket_evidence(self):
        result = self.verify(self.prepare(socket_bound=True))
        self.assertEqual(result['verdict'], 'PASS')
        self.assertIs(result['router_accepted_sockets_verified'], True)
        result = self.verify(self.prepare(socket_bound=True, unavailable_status='IO'))
        self.assertEqual(result['verdict'], 'INCONCLUSIVE')
        self.assertIs(result['router_accepted_sockets_verified'], False)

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

    def aws_provider(self, body, manifest, manifest_pin, *, missing=False, corrupt=None):
        self.release['zone_fault']['observation_unix_ns'] = dict(
            isolated=[(self.wall - 2100) * NS, (self.wall - 2000) * NS],
            held=[(self.wall + 2100) * NS, (self.wall + 2200) * NS])
        endpoint = 'https://private-archive.example:443/a'
        bucket, region, account = 'prod-checkpoints', 'us-east-1', '123456789012'
        principal = f'arn:aws:iam::{account}:role/PrivateCheckpointGateway'
        base = f'public-v2/{body["payload_sha256"]}'
        policy = dict(scope=PROVIDER_SCOPE, region=region, account_id=account, bucket=bucket,
                      prefix='dex/', gateway_base_url=endpoint, principal_arn=principal,
                      clock_uncertainty_ms=2, objects={})
        records, reads = [], {}
        event_time = datetime.fromtimestamp((self.wall + 16) // 1000, timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')
        manifest_size = (self.root / manifest_pin['path']).stat().st_size
        for i, (role, leaf, size) in enumerate((('manifest', 'manifest.json', manifest_size),
                                                 ('payload', 'bootstrap.pb', manifest['size']))):
            version = f'demonstration-version-{i}'
            key = f'dex/{base}/{leaf}'
            request_id, host_id = f'0ABCD{i:012d}', f'AwsExampleHost{i}+/='
            reads[role] = dict(url_sha256=sha256(f'https://private-archive.example/a/{base}/{leaf}'.encode()).hexdigest(),
                               request_id=request_id, host_id_sha256=sha256(host_id.encode()).hexdigest(),
                               version_id=version, size=size, storage_class=None,
                               read_unix_ns=[(self.wall + 12 + i * 5) * NS, (self.wall + 15 + i * 5) * NS])
            records.append(dict(eventSource='s3.amazonaws.com', eventName='GetObject', eventType='AwsApiCall',
                                eventCategory='Data', managementEvent=False, readOnly=True, recipientAccountId=account,
                                awsRegion=region, eventTime=event_time, eventID=f'aaaaaaaa-1111-2222-3333-{i:012d}',
                                requestID=request_id, requestParameters=dict(bucketName=bucket, key=key,
                                                                             versionId=version,
                                                                             Host=f'{bucket}.s3.{region}.amazonaws.com'),
                                userIdentity=dict(type='AssumedRole', accountId=account,
                                                  sessionContext=dict(sessionIssuer=dict(type='Role', accountId=account,
                                                                                       arn=principal))),
                                resources=[dict(type='AWS::S3::Bucket', accountId=account, ARN=f'arn:aws:s3:::{bucket}'),
                                           dict(type='AWS::S3::Object', ARN=f'arn:aws:s3:::{bucket}/{key}')],
                                additionalEventData={'SignatureVersion': 'SigV4', 'bytesTransferredOut': size,
                                                     'x-amz-id-2': host_id}))
            head = dict(version=1, scope=HEAD_SCOPE, region=region, expected_bucket_owner=account, bucket=bucket,
                        key=key, version_id=version,
                        response=dict(VersionId=version, ContentLength=size, ChecksumType='FULL_OBJECT',
                                      ChecksumSHA256=b64encode(bytes.fromhex(body[f'{role}_sha256'])).decode('ascii')))
            if corrupt == 'storage' and role == 'payload':
                head['response']['StorageClass'] = 'ONEZONE_IA'
            if corrupt == 'digest' and role == 'payload':
                head['response']['ChecksumSHA256'] = b64encode(bytes(32)).decode('ascii')
            policy['objects'][role] = self.context.entry(f'native-head-{role}', head)
        if corrupt == 'endpoint':
            reads['payload']['url_sha256'] = 'c' * 64
        if missing:
            records.pop()
        if corrupt == 'version':
            records[1]['requestParameters']['versionId'] += '-different'
        policy['cloudtrail'] = self.context.entry('native-get-object', dict(Records=records))
        body.update(version=2, object_reads=reads)
        return dict(version=2, provider=policy)

    def test_exact_versioned_provider_reads_add_physical_scope(self):
        report = self.verify(self.prepare(provider=self.aws_provider))
        self.assertEqual(report['verdict'], 'PASS')
        self.assertIs(report['archive_independent_fault_domain_verified'], True)
        self.assertEqual(report['evidence_interval_sha256'], self.release['writer_journal_interval']['evidence_sha256'])
        self.assertEqual(report['archive_provider']['storage_classes'], {'manifest': 'STANDARD', 'payload': 'STANDARD'})
        legacy = self.verify(self.prepare())
        self.assertEqual(legacy['verdict'], 'PASS')
        self.assertIs(legacy['archive_independent_fault_domain_verified'], False)

    def test_provider_ids_alone_do_not_prove_placement(self):
        def missing(*args):
            return self.aws_provider(*args, missing=True)
        result = self.verify(self.prepare(provider=missing))
        self.assertEqual(result['verdict'], 'INCONCLUSIVE')
        self.assertEqual(result['reason'], 'FIELD_ARCHIVE_PROVIDER_GET_OBJECT_MISSING')
        self.assertIs(result['archive_independent_fault_domain_verified'], False)

    def test_wrong_provider_object_or_one_zone_storage_is_rejected(self):
        for kind, code in (('storage', 'STORAGE_CLASS'), ('digest', 'HEAD_CHECKSUM'),
                           ('version', 'CLOUDTRAIL'), ('endpoint', 'OBJECT_READS')):
            def corrupt(*args):
                return self.aws_provider(*args, corrupt=kind)
            with self.subTest(kind=kind), self.assertRaisesRegex(ValueError, f'FIELD_ARCHIVE_PROVIDER_{code}'):
                self.verify(self.prepare(provider=corrupt))
