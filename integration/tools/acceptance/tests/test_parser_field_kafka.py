import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from parser_field_kafka import NATIVE_SCOPE, PHASES, SCOPE, verify_field_kafka
from parser_field_zone import SCOPE as ZONE_SCOPE


class TestFieldKafkaRecovery(unittest.TestCase):
    chain = 'evm:1'
    nonce = '0a' * 16
    topic_id = '1a' * 16
    cluster_id = 'AQEBAQEBAQEBAQEBAQEBAQ'
    subnets = ['subnet-00000001', 'subnet-00000002', 'subnet-00000003']
    zones = ['use1-az1', 'use1-az2', 'use1-az3']
    account = '123456789012'
    vpc = 'vpc-11111111'
    origin = 1_700_000_000_000_000_000

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.units = [dict(begin_offset=index * 4, next_offset=index * 4 + 3,
                           reference=dict(block=dict(chain_key=self.chain), journal_seq=index + 1),
                           unit_kind='BLOCK_COMMIT', unit_sha256=f'{index + 1:064x}') for index in range(4)]
        self.zone = dict(scope=ZONE_SCOPE, zone_fault_execution_verified=True, approval_sha256='a' * 64,
                         native_event_id='9' * 64,
                         experiment_arn=f'arn:aws:fis:us-east-1:{self.account}:experiment/EXP01',
                         action_unix_ns=[self.at(2), self.at(6)], action_precision_ns=[1, 1],
                         observer_clock_uncertainty_ns=0, observation_unix_ns={
                             'isolated': [self.at(2), self.at(2, 900)], 'held': [self.at(5), self.at(5, 500)]},
                         vpc_id=self.vpc, region='us-east-1', target_subnets=[self.subnets[0]],
                         zone_ids={'old': self.zones[0], 'new': self.zones[1]})
        self.writer = dict(topic_id=self.topic_id, topic_sha256='b' * 64,
                           reference=self.units[1]['reference'])
        self.release = dict(field_release_verified=True, zone_fault=self.zone,
                            writer_journal_interval=dict(writer_journal_verified=True, version=2,
                                                         evidence_sha256='c' * 64, approval_sha256='d' * 64),
                            writer_checkpoints=dict(checkpoints=dict(new=self.writer)),
                            router_consumption=dict(router_native_topic_identity_verified=True),
                            manifest_sha256='e' * 64, capture_sha256='f' * 64, observation=dict(event_id='zone'))
        self.policy = dict(version=1, scope=SCOPE, chain_key=self.chain, event_id='zone', nonce=self.nonce,
                           manifest_sha256=self.release['manifest_sha256'], capture_sha256=self.release['capture_sha256'],
                           zone_approval_sha256=self.zone['approval_sha256'], journal_approval_sha256='d' * 64,
                           kafka_cluster_id=self.cluster_id, account_id=self.account,
                           observer_clock_uncertainty_ms=1, max_observation_ms=1_000,
                           max_phase_gap_ms=5_000, phases={})

    def at(self, second, ms=0):
        return self.origin + second * 1_000_000_000 + ms * 1_000_000

    def write(self, filename, data):
        payload = json.dumps(data).encode()
        (self.directory / filename).write_bytes(payload)
        return dict(path=filename, sha256=hashlib.sha256(payload).hexdigest())

    def phase(self, index):
        held = 1 <= index <= 2
        second = [1, 3, 4, 7][index]
        brokers = [dict(id=node, host=f'10.{node}.0.10', port=9092) for node in range(1, 4)]
        voters = [dict(id=node + 3, host=f'10.{node}.0.11', port=9093,
                       directory_id=f'{node:032x}', log_end_offset=100 + index,
                       last_caught_up_unix_ms=-1) for node in range(1, 4)]
        partition = dict(cluster_id=self.cluster_id, topic_id=self.topic_id, partition=0,
                         leader_id=2 if held else 1, leader_epoch=[10, 11, 11, 12][index],
                         replicas=[1, 2, 3], isr=[2, 3] if held else [1, 2, 3],
                         offline_replicas=[1] if held else [], min_isr=2)
        quorum = dict(leader_id=5 if held else 4, leader_epoch=[20, 21, 21, 22][index],
                      voters=voters, high_watermark=100 + index)
        common = dict(version=1, event_id='zone', nonce=self.nonce,
                      observation_unix_ns=[self.at(second), self.at(second, 150)])
        topology = dict(common, scope=NATIVE_SCOPE, chain_key=self.chain, topic_sha256=self.writer['topic_sha256'],
                        topology=dict(brokers=brokers[1:] if held else brokers, quorum=quorum, partition=partition),
                        tip=self.units[index].copy())
        regions = ['us-east-1a', 'us-east-1b', 'us-east-1c']
        subnets = [dict(SubnetId=subnet, AvailabilityZoneId=self.zones[i], AvailabilityZone=regions[i],
                        VpcId=self.vpc, OwnerId=self.account, State='available', CidrBlock=f'10.{i + 1}.0.0/24')
                   for i, subnet in enumerate(self.subnets)]
        instances = [dict(InstanceId=f'i-{node["id"]:08x}', SubnetId=self.subnets[i % 3], VpcId=self.vpc,
                          PrivateIpAddress=node['host'], Placement=dict(AvailabilityZone=regions[i % 3]),
                          State=dict(Name='running', Code=16)) for i, node in enumerate(brokers + voters)]
        placement = dict(common, scope='EC2_KAFKA_NODE_PLACEMENT', account_id=self.account, vpc_id=self.vpc,
                         describe_instances=dict(Reservations=[dict(OwnerId=self.account, Instances=instances)]),
                         describe_subnets=dict(Subnets=subnets))
        return topology, placement

    def verify(self, mutate=lambda *_: None):
        for index, name in enumerate(PHASES):
            topology, placement = self.phase(index)
            mutate(index, topology, placement)
            self.policy['phases'][name] = dict(topology=self.write(f'{name}-kafka.json', topology),
                                               ec2_placement=self.write(f'{name}-ec2.json', placement))
        entry = self.write('policy.json', self.policy)
        return verify_field_kafka(
            self.directory / entry['path'], entry['sha256'], self.release, self.units, capture_nonce=self.nonce)

    def test_quorum_and_partition_move_with_a_contiguous_committed_interval(self):
        result = self.verify()
        self.assertEqual(result['verdict'], 'PASS')
        self.assertEqual(result['topic_id'], self.topic_id)
        self.assertEqual(result['evidence_interval_sha256'], 'c' * 64)
        self.assertEqual(result['controller_leaders']['held_open'], 5)

    def test_metadata_with_a_reused_physical_instance_is_invalid(self):
        def share_instance(_, __, placement):
            nodes = placement['describe_instances']['Reservations'][0]['Instances']
            nodes[3]['InstanceId'] = nodes[0]['InstanceId']
        with self.assertRaisesRegex(ValueError, 'FIELD_KAFKA_EC2_PLACEMENT'):
            self.verify(share_instance)

    def test_topology_must_name_the_approved_experiment_nonce_and_aws_account(self):
        for field, value in (('nonce', 'ab' * 16), ('account_id', '999999999999')):
            with self.subTest(field=field):
                original = self.policy[field]
                self.policy[field] = value
                with self.assertRaisesRegex(ValueError, 'FIELD_KAFKA_APPROVAL'):
                    self.verify()
                self.policy[field] = original

    def test_provider_private_dns_can_bind_a_node_but_cannot_hide_a_shared_instance(self):
        def controller_dns(_, topology, placement):
            instance = placement['describe_instances']['Reservations'][0]['Instances'][3]
            instance['PrivateDnsName'] = 'controller-a.ec2.internal'
            topology['topology']['quorum']['voters'][0]['host'] = instance['PrivateDnsName']

        self.assertEqual(self.verify(controller_dns)['verdict'], 'PASS')

        def broker_alias(_, topology, placement):
            instance = placement['describe_instances']['Reservations'][0]['Instances'][0]
            instance['PrivateDnsName'] = 'broker-a.ec2.internal'
            topology['topology']['quorum']['voters'][0]['host'] = instance['PrivateDnsName']

        with self.assertRaisesRegex(ValueError, 'FIELD_KAFKA_UNBOUND_EC2_NODE'):
            self.verify(broker_alias)

    def test_finalized_tip_must_match_the_reverified_journal(self):
        def replace_unit(index, topology, _):
            if index == 1:
                topology['tip']['unit_sha256'] = 'a' * 64
        with self.assertRaisesRegex(ValueError, 'FIELD_KAFKA_TIP_BINDING'):
            self.verify(replace_unit)

    def test_report_distinguishes_controller_membership_from_actual_catchup(self):
        def leave_behind(index, topology, _):
            if index == 3:
                topology['topology']['quorum']['voters'][0]['log_end_offset'] = 100
        result = self.verify(leave_behind)
        self.assertEqual(result['verdict'], 'INCONCLUSIVE')
        self.assertEqual(result['missing'], ['controller_caught_up'])
