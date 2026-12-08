"""Replay a provider outage through the normal zonal takeover verifier."""

from datetime import datetime, timezone
from hashlib import sha256
import unittest

from parser_field_takeover import report_takeover
from parser_field_zone import OUTAGE_SCOPE, verify_zone_fault
from parser_field_zone_outage import LABEL, PROVIDER_SCOPES, STATUS_SCOPES
import test_parser_field_zone as zone_fixture
from test_parser_field_zone import SUBNETS, VPC, ec2
from test_parser_runtime_receipt import artifact


EVENT_TYPE = 'AWS_EC2_OPERATIONAL_ISSUE'
EVENT_ARN = f'arn:aws:health:{ec2.REGION}::event/EC2/{EVENT_TYPE}/1234-incident'


class ParserFieldObservedZoneOutageTests(unittest.TestCase):
    def setUp(self):
        fis = zone_fixture.ParserFieldZoneTests()
        fis.setUp()
        self.addCleanup(fis.doCleanups)
        self.fis = fis
        self.fixture = fixture = fis.fixture
        fixture.writer_journal['evidence_sha256'] = 'b' * 64
        fixture.old_periods = [fixture.old_period(ec2.OLD_RUNTIME_PIN, -300, 63_000),
                               fixture.old_period(ec2.RETURNED_RUNTIME_PIN, 65_200, 73_000)]
        event = dict(arn=EVENT_ARN, service='EC2', eventTypeCode=EVENT_TYPE, eventTypeCategory='issue',
                     eventScopeCode='ACCOUNT_SPECIFIC', statusCode='closed', region=ec2.REGION,
                     availabilityZone=ec2.ZONES['old'], startTime=self.timestamp(3_000),
                     endTime=self.timestamp(63_000), lastUpdatedTime=self.timestamp(64_000))
        entity = dict(eventArn=EVENT_ARN, entityValue=ec2.INSTANCE_IDS['old'], awsAccountId=ec2.ACCOUNT,
                      statusCode='IMPAIRED', lastUpdatedTime=self.timestamp(3_700))
        self.provider = dict(health=fis.raw(PROVIDER_SCOPES['health'], (67_000, 67_100), {'events': [event]}),
                             affected=fis.raw(PROVIDER_SCOPES['affected'], (5_200, 5_300), {'entities': [entity]}))
        phases = {'before': (900, 1_100), 'impaired': (5_000, 5_100),
                  'held': (59_500, 59_600), 'resumed': (65_000, 65_100)}
        self.phases = {name: self.phase(name, window) for name, window in phases.items()}

    def timestamp(self, millis):
        return datetime.fromtimestamp((self.fixture.wall + millis) / 1_000, timezone.utc).isoformat()

    def phase(self, name, window):
        nodes = self.fixture.phase('running', *window)
        statuses = []
        for role, subnet, instance in zip(('old', 'new'), (SUBNETS[0], SUBNETS[2]),
                                          nodes['response']['Reservations'][0]['Instances'], strict=True):
            instance.update(SubnetId=subnet, VpcId=VPC)
            impaired = role == 'old' and name in ('impaired', 'held')
            reachability = dict(Name='reachability', Status='failed' if impaired else 'passed')
            if impaired:
                reachability['ImpairedSince'] = self.timestamp(4_100)
            state = 'impaired' if impaired else 'ok'
            statuses.append(dict(InstanceId=instance['InstanceId'], AvailabilityZone=ec2.ZONES[role],
                                 InstanceState=instance['State'], InstanceStatus={'Status': state},
                                 SystemStatus={'Status': state, 'Details': [reachability]}))
        return dict(subnets=self.fis.phase('before', window)['subnets'], instances=nodes,
                    status=self.fis.raw(STATUS_SCOPES['status'], window, {'InstanceStatuses': statuses}))

    def verify(self, *, ack=None):
        fixture = self.fixture
        phases = {name: {kind: fixture.entry(f'{name}-{kind}', row) for kind, row in data.items()}
                  for name, data in self.phases.items()}
        fixture.capture['event']['receipt']['fault_evidence_sha256'] = ack or phases['impaired']['status']['sha256']
        policy = dict(version=1, scope='FIELD', event_id=ec2.EVENT, max_takeover_ms=90_000,
                      old_policy_sha256=fixture.capture['old']['policy_sha256'],
                      new_policy_sha256=fixture.capture['new']['policy_sha256'])
        report = report_takeover(policy, fixture.sides, fixture.capture, fixture.capture['policy_sha256'])
        self.assertEqual(report['serving_observation_verdict'], 'PASS')
        report['field_release_verified'] = True
        capture_pin = artifact(fixture.directory / 'capture.json', fixture.capture)
        approval = {key: value for key, value in self.fis.approval.items()
                    if key not in ('experiment_arn', 'action_name')}
        approval.update(scope=OUTAGE_SCOPE, capture_sha256=capture_pin, phases=phases, event_arn=EVENT_ARN)
        approval.update({key: fixture.entry(key, row) for key, row in self.provider.items()})
        approval_path = fixture.directory / 'outage-approval.json'
        pin = artifact(approval_path, approval)
        return verify_zone_fault(approval_path, pin, fixture.capture, report, ec2.MANIFEST_PIN, capture_pin,
                                 fixture.sides, fixture.placement, fixture.writer_journal, fixture.old_periods,
                                 fixture.runtime_receipts)

    def test_native_observation_binds_takeover_and_fenced_return_after_reboot(self):
        result = self.verify()
        self.assertEqual(result['scope'], OUTAGE_SCOPE)
        self.assertEqual(result['native_event_id'], sha256(EVENT_ARN.encode()).hexdigest())
        self.assertEqual(result['returned_runtime_receipt_sha256'], ec2.RETURNED_RUNTIME_PIN)
        self.assertEqual(result['evidence_interval_sha256'], self.fixture.writer_journal['evidence_sha256'])
        self.assertEqual(result['old_unavailable_requests'], 1)

    def test_ack_must_pin_the_impaired_status_observation(self):
        with self.assertRaisesRegex(ValueError, LABEL + '_ACK_BINDING'):
            self.verify(ack='f' * 64)

    def test_provider_cannot_report_an_impairment_or_entity_update_from_the_future(self):
        entity = self.provider['affected']['response']['entities'][0]
        original = entity['lastUpdatedTime']
        entity['lastUpdatedTime'] = self.timestamp(5_400)
        with self.assertRaisesRegex(ValueError, LABEL + '_AFFECTED_CLOCK'):
            self.verify()
        entity['lastUpdatedTime'] = original
        for name in ('impaired', 'held'):
            self.phases[name]['status']['response']['InstanceStatuses'][0]['SystemStatus']['Details'][0][
                'ImpairedSince'] = self.timestamp(5_300)
        with self.assertRaisesRegex(ValueError, LABEL + '_IMPAIRED_CLOCK'):
            self.verify()
