"""Replay original-format FIS and EC2 observations with a FIELD takeover capture."""

from copy import deepcopy
from datetime import datetime, timezone
from hashlib import sha256
import unittest

import test_parser_field_ec2_node as ec2
from parser_field_takeover import report_takeover
from parser_field_zone import FIS_SCOPES, LABEL, NETWORK_SCOPES, SCOPE, verify_zone_fault
from test_parser_runtime_receipt import artifact


VPC = 'vpc-00000000000000001'
EXPERIMENT_ID = 'EXP0123456789abcdef0'
EXPERIMENT_ARN = f'arn:aws:fis:{ec2.REGION}:{ec2.ACCOUNT}:experiment/{EXPERIMENT_ID}'
ACTION = 'isolate-approved-zone'
TARGET = 'SubnetsInImpairedZone'
SUBNETS = ['subnet-00000000000000001', 'subnet-00000000000000002', 'subnet-00000000000000003']
CIDRS = ['10.44.1.0/24', '10.44.3.0/24', '10.44.2.0/24']
OWNERS = ('old', 'old', 'new')


class ParserFieldZoneTests(unittest.TestCase):
    def setUp(self):
        self.fixture = fixture = ec2.ParserFieldEC2NodeTests()
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        for role in ('old', 'new'):
            fixture.shift(fixture.capture[role]['samples'][2], 50_000)
            fixture.shift(fixture.capture[role]['closing'], 50_000)
            fixture.sides[role].update(max_head_age_ms=120_000, max_state_age_ms=120_000)
        fixture.shift(fixture.capture['old_return'], 50_000)
        fixture.old_periods = [fixture.old_period(ec2.OLD_RUNTIME_PIN, -300, 73_000)]
        self.approval_path = fixture.directory / 'zone-approval.json'
        self.approval = dict(version=1, scope=SCOPE, manifest_sha256=ec2.MANIFEST_PIN,
                             placement_approval_sha256=ec2.PLACEMENT_PIN, writer_journal_approval_sha256=ec2.WRITER_PIN,
                             event_id=ec2.EVENT, nonce=ec2.NONCE, chain_key=ec2.CHAIN, cluster_id=ec2.CLUSTER,
                             observer_clock_uncertainty_ms=2, account_id=ec2.ACCOUNT, vpc_id=VPC,
                             experiment_arn=EXPERIMENT_ARN, action_name=ACTION)
        windows = {'before': (900, 1_100), 'isolated': (5_000, 5_100),
                   'held': (59_500, 59_600), 'resumed': (65_000, 65_100)}
        self.phases = {phase: self.phase(phase, window) for phase, window in windows.items()}
        start, end = (datetime.fromtimestamp((fixture.wall + moment) // 1000, timezone.utc).isoformat()
                      for moment in (3_000, 63_000))
        experiment = dict(id=EXPERIMENT_ID, arn=EXPERIMENT_ARN, startTime=start, endTime=end,
                          experimentOptions={'actionsMode': 'run-all', 'accountTargeting': 'single-account'},
                          state={'status': 'completed'}, targets={TARGET: {'resourceType': 'aws:ec2:subnet',
                                'selectionMode': 'ALL'}}, actions={ACTION: {
                                    'actionId': 'aws:network:disrupt-connectivity', 'state': {'status': 'completed'},
                                    'startTime': start, 'endTime': end, 'parameters': {'scope': 'all', 'duration': 'PT1M'},
                                    'targets': {'Subnets': TARGET},
                                }})
        self.experiment = self.raw(FIS_SCOPES['experiment'], (67_000, 67_100), {'experiment': experiment})
        resolved = [dict(resourceType='aws:ec2:subnet', targetName=TARGET, targetInformation={
            'arn': f'arn:aws:ec2:{ec2.REGION}:{ec2.ACCOUNT}:subnet/{subnet}'}) for subnet in SUBNETS[:2]]
        self.resolved = self.raw(FIS_SCOPES['resolved_targets'], (67_100, 67_200), {'resolvedTargets': resolved},
                                 requested_experiment_id=EXPERIMENT_ID)

    def raw(self, scope, window, response, **request_fields):
        return dict(version=1, scope=scope, event_id=ec2.EVENT, nonce=ec2.NONCE,
                    observation_unix_ns=self.fixture.interval(*window), response=response, **request_fields)

    def phase(self, phase, window):
        subnets, interfaces, acls = [], [], []
        for index, (subnet_id, cidr, role) in enumerate(zip(SUBNETS, CIDRS, OWNERS, strict=True), 1):
            subnets.append(dict(SubnetId=subnet_id, VpcId=VPC, OwnerId=ec2.ACCOUNT, State='available', CidrBlock=cidr,
                                AvailabilityZone=ec2.ZONES[role], AvailabilityZoneId=self.fixture.placement['domains'][role]['zone_id'],
                                Ipv6CidrBlockAssociationSet=[]))
            if index != 2:
                ip = ec2.POD_IPS[role]
                interfaces.append(dict(NetworkInterfaceId=f'eni-{index:017x}', SubnetId=subnet_id, VpcId=VPC,
                                       OwnerId=ec2.ACCOUNT, Status='in-use', PrivateIpAddress=ip, Ipv6Addresses=[],
                                       AvailabilityZone=ec2.ZONES[role],
                                       PrivateIpAddresses=[{'PrivateIpAddress': ip, 'Primary': True}],
                                       Attachment={'AttachmentId': f'eni-attach-{index:017x}', 'Status': 'attached',
                                                   'InstanceId': ec2.INSTANCE_IDS[role], 'InstanceOwnerId': ec2.ACCOUNT}))
            blocked = phase in ('isolated', 'held') and role == 'old'
            acl_id = f'acl-{(index + 10 if blocked else index):017x}'
            association = index + 10 if blocked else index + 20 if phase == 'resumed' and role == 'old' else index
            entries = [dict(RuleNumber=100, Protocol='-1', RuleAction='deny' if blocked else 'allow', Egress=egress,
                            CidrBlock='0.0.0.0/0') for egress in (False, True)]
            entries.extend(dict(RuleNumber=32767, Protocol='-1', RuleAction='deny', Egress=egress,
                                CidrBlock='0.0.0.0/0') for egress in (False, True))
            acls.append(dict(NetworkAclId=acl_id, VpcId=VPC, OwnerId=ec2.ACCOUNT, IsDefault=False, Entries=entries,
                             Tags=[{'Key': 'managedbyFIS', 'Value': 'true'}] if blocked else [],
                             Associations=[{'NetworkAclAssociationId': f'aclassoc-{association:017x}',
                                            'NetworkAclId': acl_id, 'SubnetId': subnet_id}]))
        return {'subnets': self.raw(NETWORK_SCOPES['subnets'], window, {'Subnets': subnets},
                                    request={'Filters': [{'Name': 'vpc-id', 'Values': [VPC]}]}),
                'network_interfaces': self.raw(NETWORK_SCOPES['network_interfaces'], window, {'NetworkInterfaces': interfaces}),
                'network_acls': self.raw(NETWORK_SCOPES['network_acls'], window, {'NetworkAcls': acls})}

    def verify(self, *, ack=None):
        fixture = self.fixture
        phases = {phase: {kind: fixture.entry(f'{phase}-{kind}', row) for kind, row in objects.items()}
                  for phase, objects in self.phases.items()}
        fixture.capture['event']['receipt']['fault_evidence_sha256'] = ack or phases['isolated']['network_acls']['sha256']
        policy = dict(version=1, scope='FIELD', event_id=ec2.EVENT, max_takeover_ms=90_000,
                      old_policy_sha256=fixture.capture['old']['policy_sha256'],
                      new_policy_sha256=fixture.capture['new']['policy_sha256'])
        report = report_takeover(policy, fixture.sides, fixture.capture, fixture.capture['policy_sha256'])
        self.assertEqual(report['serving_observation_verdict'], 'PASS')
        report['field_release_verified'] = True
        capture_pin = artifact(fixture.directory / 'capture.json', fixture.capture)
        approval = dict(self.approval, phases=phases, capture_sha256=capture_pin,
                        experiment=fixture.entry('zone-experiment', self.experiment),
                        resolved_targets=fixture.entry('zone-resolved-targets', self.resolved))
        digest = artifact(self.approval_path, approval)
        return verify_zone_fault(self.approval_path, digest, fixture.capture, report, ec2.MANIFEST_PIN,
                                 capture_pin, fixture.sides, fixture.placement, fixture.writer_journal,
                                 fixture.old_periods, fixture.runtime_receipts)

    def test_native_scope_binds_outage_survivor_return_and_experiment(self):
        result = self.verify()
        self.assertTrue(result['zone_fault_execution_verified'])
        self.assertEqual(result['scope'], SCOPE)
        self.assertEqual(result['native_event_id'], sha256(EXPERIMENT_ARN.encode('utf-8')).hexdigest())
        self.assertEqual(result['target_subnets'], SUBNETS[:2])
        self.assertEqual(result['survivor_subnets'], SUBNETS[2:])
        self.assertEqual(result['old_unavailable_requests'], 1)
        self.assertEqual(result['returned_runtime_receipt_sha256'], ec2.OLD_RUNTIME_PIN)

    def test_ack_must_pin_the_exact_isolated_acl_observation(self):
        with self.assertRaisesRegex(ValueError, LABEL + '_ACK_BINDING'):
            self.verify(ack='f' * 64)

    def test_provider_request_binds_the_experiment_and_complete_subnet_inventory(self):
        self.resolved['requested_experiment_id'] = 'EXP00000000000000000'
        with self.assertRaisesRegex(ValueError, LABEL + '_RESOLVED_TARGETS_EXPERIMENT'):
            self.verify()
        self.resolved['requested_experiment_id'] = EXPERIMENT_ID
        self.phases['isolated']['subnets']['request']['Filters'].append({'Name': 'tag:Chosen', 'Values': ['true']})
        with self.assertRaisesRegex(ValueError, LABEL + '_SUBNET_INVENTORY_REQUEST'):
            self.verify()

    def test_old_tls_handshake_is_connectivity_even_without_an_http_response(self):
        wire = self.fixture.capture['old']['samples'][1]['status']
        wire.update(tls_peer_ip=ec2.POD_IPS['old'], tls_peer_port=ec2.PEER_PORT, tls_peer_sha256=ec2.PEER_A)
        with self.assertRaisesRegex(ValueError, LABEL + '_OLD_RESPONDED_WHILE_ISOLATED'):
            self.verify()

    def test_old_not_ready_http_response_still_disproves_isolation(self):
        old = self.fixture.capture['old']
        unavailable = old['samples'][1]['status']
        connected = deepcopy(self.fixture.capture['old_return']['status'])
        for key in ('started_ms', 'finished_ms', 'started_unix_ms', 'unix_ms'):
            connected[key] = unavailable[key]
        old['samples'][1]['status'] = connected
        with self.assertRaisesRegex(ValueError, LABEL + '_OLD_RESPONDED_WHILE_ISOLATED'):
            self.verify()

    def test_return_requires_the_original_runtime_even_with_the_same_boot(self):
        fixture = self.fixture
        fixture.old_periods = [fixture.old_period(ec2.OLD_RUNTIME_PIN, -300, 1_500),
                               fixture.old_period(ec2.RETURNED_RUNTIME_PIN, 65_200, 73_000)]
        fixture.runtime_receipts[ec2.RETURNED_RUNTIME_PIN] = fixture.runtime_receipts[ec2.OLD_RUNTIME_PIN]
        with self.assertRaisesRegex(ValueError, LABEL + '_RETURNED_OLD_RUNTIME_CHANGED'):
            self.verify()

    def test_late_hold_snapshot_cannot_prove_isolation(self):
        for row in self.phases['held'].values():
            row['observation_unix_ns'] = self.fixture.interval(64_100, 64_200)
        with self.assertRaisesRegex(ValueError, LABEL + '_TAKEOVER_CLOCK'):
            self.verify()
