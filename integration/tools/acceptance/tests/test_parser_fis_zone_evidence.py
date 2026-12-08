import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_fis_zone_evidence import PHASES, aws_time, verify_zone_evidence


ACCOUNT = '123456789012'
REGION = 'us-east-1'
VPC = 'vpc-00000001'
ARN = f'arn:aws:fis:{REGION}:{ACCOUNT}:experiment/EXPA004'
ZONES = {'old': 'use1-az1', 'new': 'use1-az2'}
INSTANCES = {'old': 'i-00000001', 'new': 'i-00000002'}
IPS = {'old': '10.0.1.10', 'new': '10.0.3.10'}
ACTION = 'Isolate'


def subnet_id(number):
    return f'subnet-{number:08x}'


def rule(number, egress, action, cidr, *, protocol='-1'):
    return dict(RuleNumber=number, Egress=egress, RuleAction=action, Protocol=protocol,
                **{'Ipv6CidrBlock' if ':' in cidr else 'CidrBlock': cidr})


def subnet(number, dual_stack):
    role = 'old' if number <= 2 else 'new'
    return dict(SubnetId=subnet_id(number), VpcId=VPC, OwnerId=ACCOUNT, State='available',
                AvailabilityZoneId=ZONES[role], AvailabilityZone=REGION + ('a' if role == 'old' else 'b'),
                CidrBlock=f'10.0.{number}.0/24', Ipv6CidrBlockAssociationSet=(
                    [dict(Ipv6CidrBlock=f'2001:db8:0:{number}::/64', Ipv6CidrBlockState={'State': 'associated'})]
                    if dual_stack else []))


def eni(role, number, dual_stack):
    return dict(NetworkInterfaceId=f'eni-{number:08x}', Status='in-use', SubnetId=subnet_id(number),
                VpcId=VPC, OwnerId=ACCOUNT, AvailabilityZone=REGION + ('a' if role == 'old' else 'b'),
                PrivateIpAddresses=[dict(PrivateIpAddress=IPS[role], Primary=True)],
                Ipv6Addresses=[dict(Ipv6Address=f'2001:db8:0:{number}::10')] if dual_stack else [],
                Attachment=dict(InstanceId=INSTANCES[role], InstanceOwnerId=ACCOUNT, Status='attached',
                                AttachmentId=f'eni-attach-{number:08x}'))


def acl(number, phase, dual_stack):
    isolated = number <= 2 and phase in ('isolated', 'held')
    acl_id = f'acl-{(number + 10 if isolated else number):08x}'
    assoc = number + (10 if isolated else 20 if number <= 2 and phase == 'resumed' else 0)
    rules = []
    for egress in (True, False):
        networks = [(f'10.0.{number}.0/24', '0.0.0.0/0', 32767)]
        if dual_stack:
            networks.append((f'2001:db8:0:{number}::/64', '::/0', 32768))
        for own, universe, default in networks:
            family = 10 if default == 32768 else 0
            if isolated:
                rules.extend((rule(family + 1, egress, 'allow', own), rule(family + 2, egress, 'deny', universe)))
            rules.extend((rule(100 + family, egress, 'allow', universe), rule(default, egress, 'deny', universe)))
    return dict(NetworkAclId=acl_id, VpcId=VPC, OwnerId=ACCOUNT, Entries=rules,
                Tags=[dict(Key='managedbyFIS', Value='true')] if isolated else [],
                Associations=[dict(NetworkAclId=acl_id, NetworkAclAssociationId=f'aclassoc-{assoc:08x}',
                                   SubnetId=subnet_id(number))])


def fixture(dual_stack=True):
    phases = {phase: {
        'subnets': {'Subnets': [subnet(n, dual_stack) for n in (1, 2, 3)]},
        'network_interfaces': {'NetworkInterfaces': [eni('old', 1, dual_stack), eni('new', 3, dual_stack)]},
        'network_acls': {'NetworkAcls': [acl(n, phase, dual_stack) for n in (1, 2, 3)]},
    } for phase in PHASES}
    experiment = {'experiment': dict(
        arn=ARN, id='EXPA004', state={'status': 'completed'}, startTime='2026-01-02T03:00:00Z',
        endTime='2026-01-02T03:10:00Z', experimentOptions=dict(actionsMode='run-all', accountTargeting='single-account'),
        actions={ACTION: dict(actionId='aws:network:disrupt-connectivity', parameters=dict(scope='all', duration='PT2M'),
                              targets={'Subnets': 'WorkloadSubnets'}, state={'status': 'completed'},
                              startTime='2026-01-02T03:01:00.000Z', endTime='2026-01-02T04:03:00.000+01:00')},
        targets={'WorkloadSubnets': dict(resourceType='aws:ec2:subnet', selectionMode='ALL')})}
    resolved = {'resolvedTargets': [dict(targetName='WorkloadSubnets', resourceType='aws:ec2:subnet',
                                         targetInformation={'arn': f'arn:aws:ec2:{REGION}:{ACCOUNT}:subnet/{subnet_id(n)}'})
                                    for n in (1, 2)]}
    return phases, experiment, resolved


def verify(args):
    return verify_zone_evidence(*args, account_id=ACCOUNT, region=REGION, vpc_id=VPC, zone_ids=ZONES,
                                instances=INSTANCES, parser_ips=IPS, experiment_arn=ARN, action_name=ACTION)


class NativeFisEvidenceTests(unittest.TestCase):
    def test_verifies_every_target_including_a_subnet_without_a_parser_eni(self):
        result = verify(fixture())
        self.assertEqual(result['experiment_arn'], ARN)
        self.assertEqual(result['target_subnets'], [subnet_id(1), subnet_id(2)])
        self.assertEqual(result['survivor_subnets'], [subnet_id(3)])
        self.assertEqual(result['action_end_unix_ns'] - result['action_start_unix_ns'], 120_000_000_000)
        self.assertEqual(result['action_end_precision_ns'], 1_000_000)
        self.assertEqual(result['addresses']['held']['new'], {'10.0.3.10', '2001:db8:0:3::10'})
        self.assertEqual(verify(fixture(dual_stack=False))['addresses']['held']['new'], {'10.0.3.10'})

    def test_first_rule_allow_and_default_deny_cannot_substitute_for_fis_deny(self):
        for malformed in ('earlier_allow', 'missing_ipv6_ingress', 'default_ipv6_wrong_number'):
            args = fixture()
            for phase in ('isolated', 'held'):
                entries = args[0][phase]['network_acls']['NetworkAcls'][0]['Entries']
                if malformed == 'earlier_allow':
                    entries.append(rule(1, False, 'allow', '10.0.2.0/24'))
                    next(row for row in entries if row.get('CidrBlock') == '10.0.1.0/24'
                         and row['Egress'] is False)['RuleNumber'] = 9
                elif malformed == 'missing_ipv6_ingress':
                    entries[:] = [row for row in entries if row['Egress'] or row['RuleNumber'] not in (12, 110)]
                else:
                    next(row for row in entries if row['RuleNumber'] == 32768)['RuleNumber'] = 32767
            code = {'earlier_allow': 'FIELD_FIS_ACL_ROUTED_ALLOW', 'missing_ipv6_ingress': 'FIELD_FIS_ACL_ROUTED_DENY',
                    'default_ipv6_wrong_number': 'FIELD_FIS_ACL_RULE'}[malformed]
            with self.subTest(malformed=malformed), self.assertRaisesRegex(ValueError, '^' + code + '$'):
                verify(args)

    def test_rejects_omitted_or_paginated_targets_and_wrong_native_arn(self):
        args = fixture()
        args[2]['resolvedTargets'].pop()
        with self.assertRaisesRegex(ValueError, '^FIELD_FIS_TARGET_SET$'):
            verify(args)
        args = fixture()
        args[2]['nextToken'] = 'unseen-page'
        with self.assertRaisesRegex(ValueError, '^FIELD_FIS_TARGET_SET$'):
            verify(args)
        args = fixture()
        args[1]['experiment']['arn'] += 'tampered'
        with self.assertRaisesRegex(ValueError, '^FIELD_FIS_EXPERIMENT$'):
            verify(args)

    def test_rejects_skipped_run_invalid_duration_and_contradictory_actions(self):
        for case in ('skip', 'short', 'extra'):
            args = fixture()
            experiment = args[1]['experiment']
            if case == 'skip':
                experiment['experimentOptions']['actionsMode'] = 'skip-all'
            elif case == 'short':
                experiment['actions'][ACTION]['parameters']['duration'] = 'PT0S'
            else:
                experiment['actions']['AlsoStopHost'] = {}
            code = {'skip': 'FIELD_FIS_EXPERIMENT', 'short': 'FIELD_FIS_ACTION_DURATION', 'extra': 'FIELD_FIS_ACTION'}[case]
            with self.subTest(case=case), self.assertRaisesRegex(ValueError, '^' + code + '$'):
                verify(args)

    def test_rejects_survivor_association_change_and_incomplete_restore(self):
        args = fixture()
        args[0]['held']['network_acls']['NetworkAcls'][2]['Associations'][0]['NetworkAclAssociationId'] = 'aclassoc-00000024'
        with self.assertRaisesRegex(ValueError, '^FIELD_FIS_ACL_SURVIVOR_CHANGED$'):
            verify(args)
        args = fixture()
        args[0]['resumed']['network_acls']['NetworkAcls'][0]['Entries'].pop()
        with self.assertRaisesRegex(ValueError, '^FIELD_FIS_ACL_NOT_RESTORED$'):
            verify(args)

    def test_rejects_same_node_claim_without_a_direct_eni_address(self):
        args = fixture()
        args[0]['before']['network_interfaces']['NetworkInterfaces'][0]['PrivateIpAddresses'][0]['PrivateIpAddress'] = '10.0.1.15'
        with self.assertRaisesRegex(ValueError, '^FIELD_FIS_ENI_ADDRESS$'):
            verify(args)

    def test_native_epoch_timestamp_preserves_a_conservative_rounding_interval(self):
        expected = aws_time('2026-01-02T03:01:00.125Z')[0]
        lower, precision = aws_time(expected / 1_000_000_000)
        self.assertLessEqual(lower, expected)
        self.assertGreater(lower + precision, expected)
        with self.assertRaisesRegex(ValueError, '^FIELD_FIS_ACTION_TIME$'):
            aws_time('2026-01-02T03:01:00.125')


if __name__ == '__main__':
    unittest.main()
