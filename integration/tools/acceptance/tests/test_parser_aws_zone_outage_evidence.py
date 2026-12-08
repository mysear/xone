"""Replay native-shaped AWS Health and EC2 evidence for a physical incident."""

from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_aws_zone_outage_evidence import IMPACTED, PHASES, verify_aws_zone_outage


ACCOUNT = '123456789012'
REGION = 'us-east-1'
VPC = 'vpc-12345678'
OLD = 'i-12345678'
NEW = 'i-87654321'
OLD_SUBNET = 'subnet-11111111'
OLD_SECONDARY = 'subnet-11221122'
NEW_SUBNET = 'subnet-22222222'
OTHER_SUBNET = 'subnet-33333333'
ZONES = {'old': 'use1-az1', 'new': 'use1-az2'}
EVENT_TYPE = 'AWS_EC2_OPERATIONAL_ISSUE'
EVENT_ARN = f'arn:aws:health:{REGION}::event/EC2/{EVENT_TYPE}/{EVENT_TYPE}_ABC123'
OLD_UNAVAILABLE = '2026-12-01T00:00:21.123Z'


def subnet(id_, name, zone_id, network):
    return dict(SubnetId=id_, AvailabilityZone=REGION + name, AvailabilityZoneId=zone_id, CidrBlock=network,
                VpcId=VPC, OwnerId=ACCOUNT, State='available')


def instance(id_, zone, zone_id, subnet_id, ip):
    return dict(InstanceId=id_, VpcId=VPC, SubnetId=subnet_id, PrivateIpAddress=ip,
                Placement=dict(AvailabilityZone=REGION + zone, AvailabilityZoneId=zone_id),
                State=dict(Name='running', Code=16))


def status(instance_, impairment=False):
    placement = instance_['Placement']
    reachability = dict(Name='reachability', Status='failed' if impairment else 'passed')
    if impairment:
        reachability['ImpairedSince'] = OLD_UNAVAILABLE
    return dict(InstanceId=instance_['InstanceId'], AvailabilityZone=placement['AvailabilityZone'],
                InstanceState=instance_['State'], SystemStatus=dict(Status='impaired' if impairment else 'ok',
                                                                   Details=[reachability]),
                InstanceStatus={'Status': 'impaired' if impairment else 'ok'})


class AWSZoneOutageEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.event = dict(arn=EVENT_ARN, service='EC2', eventTypeCode=EVENT_TYPE, eventTypeCategory='issue',
                          eventScopeCode='ACCOUNT_SPECIFIC', statusCode='closed', region=REGION,
                          availabilityZone=REGION + 'a', startTime='2026-12-01T00:00:20.000Z',
                          endTime='2026-12-01T00:01:20.000Z', lastUpdatedTime='2026-12-01T00:01:21.000Z')
        self.health = {'events': [self.event]}
        self.affected_row = dict(eventArn=EVENT_ARN, awsAccountId=ACCOUNT, entityValue=OLD,
                                 statusCode='IMPAIRED', lastUpdatedTime='2026-12-01T00:00:23.000Z')
        self.affected = {'entities': [self.affected_row]}
        subnets = [
            subnet(OLD_SUBNET, 'a', ZONES['old'], '10.10.1.0/24'),
            subnet(OLD_SECONDARY, 'a', ZONES['old'], '10.10.11.0/24'),
            subnet(NEW_SUBNET, 'b', ZONES['new'], '10.10.2.0/24'),
            subnet(OTHER_SUBNET, 'c', 'use1-az3', '10.10.3.0/24'),
        ]
        self.old_instance = instance(OLD, 'a', ZONES['old'], OLD_SUBNET, '10.10.1.5')
        self.new_instance = instance(NEW, 'b', ZONES['new'], NEW_SUBNET, '10.10.2.5')
        self.phases = {
            phase: dict(
                subnets={'Subnets': deepcopy(subnets)},
                instances={'Reservations': [{'OwnerId': ACCOUNT, 'Instances': [deepcopy(self.old_instance),
                                                                                deepcopy(self.new_instance)]}]},
                status={'InstanceStatuses': [status(self.old_instance, phase in IMPACTED), status(self.new_instance)]},
            ) for phase in PHASES
        }

    def verify(self):
        return verify_aws_zone_outage(self.health, self.affected, self.phases, account_id=ACCOUNT, region=REGION,
                                      vpc_id=VPC, zone_ids=ZONES, instances={'old': OLD, 'new': NEW}, event_arn=EVENT_ARN)

    def test_native_issue_binds_complete_zonal_subnets_and_exact_instances(self):
        result = self.verify()
        self.assertEqual(result['event_arn'], EVENT_ARN)
        self.assertEqual(result['target_subnets'], [OLD_SUBNET, OLD_SECONDARY])
        self.assertEqual(result['survivor_subnets'], [NEW_SUBNET])
        self.assertEqual(result['addresses']['held'], {'old': {'10.10.1.5'}, 'new': {'10.10.2.5'}})
        self.assertEqual(result['impaired_since_unix_ns']['held'], result['impaired_since_unix_ns']['impaired'])
        self.assertEqual(result['outage_precision_ns'], [1_000_000, 1_000_000])

    def test_public_planned_or_wrong_zonal_issue_cannot_substitute_for_an_incident(self):
        for field, bogus in (('eventScopeCode', 'PUBLIC'), ('eventTypeCategory', 'scheduledChange'),
                             ('availabilityZone', REGION + 'b'), ('statusCode', 'upcoming')):
            with self.subTest(field=field):
                prior = self.event[field]
                self.event[field] = bogus
                with self.assertRaisesRegex(ValueError, 'HEALTH_EVENT'):
                    self.verify()
                self.event[field] = prior

    def test_affected_entity_requires_native_account_exact_target_and_complete_page(self):
        del self.affected_row['awsAccountId']
        with self.assertRaisesRegex(ValueError, 'HEALTH_ENTITY_ACCOUNT'):
            self.verify()
        self.affected_row['entityArn'] = f'arn:aws:health:{REGION}:{ACCOUNT}:entity/native-id'
        self.verify()
        self.affected['nextToken'] = 'more-pages'
        with self.assertRaisesRegex(ValueError, 'HEALTH_INCOMPLETE'):
            self.verify()
        self.affected.pop('nextToken')
        self.affected_row['entityValue'] = NEW
        with self.assertRaisesRegex(ValueError, 'HEALTH_ENTITY_STATUS'):
            self.verify()

    def test_system_status_not_guest_status_controls_native_impairment(self):
        row = self.phases['held']['status']['InstanceStatuses'][0]
        row['SystemStatus'] = status(self.old_instance)['SystemStatus']
        with self.assertRaisesRegex(ValueError, 'EC2_SYSTEM_IMPAIRMENT'):
            self.verify()
        row['SystemStatus'] = status(self.old_instance, True)['SystemStatus']
        row['SystemStatus']['Details'][0]['ImpairedSince'] = '2026-12-01T00:00:35Z'
        with self.assertRaisesRegex(ValueError, 'EC2_IMPAIRMENT_TIME'):
            self.verify()

    def test_detects_placement_drift_even_when_status_looks_correct(self):
        alternate = self.phases['resumed']['instances']['Reservations'][0]['Instances'][0]
        alternate['SubnetId'] = OLD_SECONDARY
        alternate['PrivateIpAddress'] = '10.10.11.5'
        with self.assertRaisesRegex(ValueError, 'EC2_PLACEMENT_CHANGED'):
            self.verify()
