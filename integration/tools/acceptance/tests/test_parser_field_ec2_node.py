"""Bind one EC2 node stop and start to a retained FIELD takeover."""

from copy import deepcopy
from datetime import datetime, timezone
from pathlib import Path
import sys
import tempfile
import unittest
from uuid import UUID

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_ec2_node import verify_ec2_node_fault
from parser_field_takeover import report_takeover
from test_parser_field_release import NS_PER_MS, PEER_A, PEER_B, PEER_PORT, owner_wires
from test_parser_field_writer import EVENT, MANIFEST_PIN, NONCE, takeover_capture
from test_parser_runtime_receipt import artifact


ACCOUNT = '123456789012'
REGION = 'us-east-1'
CLUSTER = 'parser-acceptance'
CHAIN = 'evm:8453'
SCOPE = 'FIELD_EC2_NODE_STOP_START'
PLACEMENT_PIN = 'c' * 64
WRITER_PIN = 'd' * 64
OLD_RUNTIME_PIN = '5' * 64
RETURNED_RUNTIME_PIN = '6' * 64
INSTANCE_IDS = {'old': 'i-00000000000000001', 'new': 'i-00000000000000002'}
ZONES = {'old': 'us-east-1a', 'new': 'us-east-1b'}
POD_IPS = {'old': '10.44.1.17', 'new': '10.44.2.17'}
STATE_CODES = {'pending': 0, 'running': 16, 'stopping': 64, 'stopped': 80}


class ParserFieldEC2NodeTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.approval_path = self.directory / 'node-approval.json'
        self.capture, _, self.sides, fixtures = takeover_capture()
        self.wall = fixtures['old'].wall_ms
        # Leave whole seconds between the AWS actions and the observations that
        # bracket them. CloudTrail management events carry second precision.
        for role in ('old', 'new'):
            side = self.capture[role]
            self.shift(side['samples'][1], 7_500)
            self.shift(side['samples'][2], 16_500)
            self.shift(side['closing'], 16_500)
            self.sides[role].update(max_head_age_ms=60_000, max_state_age_ms=60_000)
            groups = [side['opening'], *side['samples'], side['closing']]
            if role == 'old':
                groups.append(self.capture['old_return'])
            for wire in owner_wires(*groups):
                wire.update(tls_peer_ip=POD_IPS[role], tls_peer_port=PEER_PORT,
                            tls_peer_sha256=PEER_A if role == 'old' else PEER_B)
        self.shift(self.capture['old_return'], 16_500)
        offline = self.capture['old']['samples'][1]['status']
        for field in ('tls_peer_ip', 'tls_peer_port', 'tls_peer_sha256'):
            del offline[field]
        offline.update(status=None, failure='IO', body_base64=None)
        self.capture['event']['acknowledged_ms'] = 6_500
        self.phases = {
            'before': self.phase('running', 900, 1_100),
            'stopped': self.phase('stopped', 5_000, 5_100),
            'held': self.phase('stopped', 9_500, 9_600),
            'resumed': self.phase('running', 15_000, 15_100),
        }
        self.audit = dict(version=1, scope='AWS_CLOUDTRAIL_MANAGEMENT_AUDIT', event_id=EVENT, nonce=NONCE,
                          covered_unix_ns=self.interval(0, 25_000), response={'Records': [
                              self.action('StopInstances', 3_000, 'running', 'stopping', 1),
                              self.action('StartInstances', 12_000, 'stopped', 'pending', 2),
                          ]})
        self.placement = dict(version=2, scope='FIELD_PARSER_PLACEMENT', approval_sha256=PLACEMENT_PIN,
                              parser_placement_verified=True, parser_kv_mount_verified=True, cluster_id=CLUSTER,
                              runtime_receipt_sha256={'old': OLD_RUNTIME_PIN, 'new': '7' * 64},
                              provider_ids={role: f'aws:///{ZONES[role]}/{instance_id}'
                                            for role, instance_id in INSTANCE_IDS.items()},
                              pod_ips=POD_IPS.copy(), domains={
                                  role: dict(region=REGION, host_id=f'host-{role}', zone_id=f'use1-az{index}',
                                             disk_id=f'disk-{role}', storage_domain=f'storage-{role}')
                                  for index, role in enumerate(INSTANCE_IDS, 1)
                              })
        self.writer_journal = dict(version=2, scope='FIELD_PARSER_COMMITTED_JOURNAL_INTERVAL',
                                   approval_sha256=WRITER_PIN, writer_journal_verified=True, post_return_units=1)
        self.old_periods = [
            self.old_period(OLD_RUNTIME_PIN, -300, 1_500),
            self.old_period(RETURNED_RUNTIME_PIN, 15_200, 23_000),
        ]
        self.runtime_receipts = {
            OLD_RUNTIME_PIN: {'process': {'boot_id': str(UUID(int=801))}},
            RETURNED_RUNTIME_PIN: {'process': {'boot_id': str(UUID(int=802))}},
        }
        self.capture['event']['receipt']['fault_evidence_sha256'] = self.entry('stopped', self.phases['stopped'])['sha256']
        self.replay_capture()

    @staticmethod
    def shift(group, delay):
        for wire in group.values():
            if wire is not None:
                for field in ('started_ms', 'finished_ms', 'started_unix_ms', 'unix_ms'):
                    wire[field] += delay

    def interval(self, started, finished):
        return [(self.wall + time) * NS_PER_MS for time in (started, finished)]

    def old_period(self, receipt, opened, closed):
        opened_ns, closed_ns = self.interval(opened, closed)
        return dict(opening_unix_ns=opened_ns, closing_unix_ns=closed_ns, before_sha256=receipt,
                    tls_peer_ip=POD_IPS['old'], tls_peer_port=PEER_PORT, tls_peer_sha256=PEER_A)

    def phase(self, old_state, started, finished):
        instances = []
        for index, (role, instance_id) in enumerate(INSTANCE_IDS.items(), 1):
            state = old_state if role == 'old' else 'running'
            instances.append(dict(InstanceId=instance_id, Placement={'AvailabilityZone': ZONES[role]},
                                  State={'Code': STATE_CODES[state], 'Name': state}, PrivateIpAddress=f'10.44.{index}.10',
                                  NetworkInterfaces=[{'Attachment': {'Status': 'attached'},
                                                      'PrivateIpAddresses': [{'PrivateIpAddress': POD_IPS[role]}]}]))
        return dict(version=1, scope='AWS_EC2_DESCRIBE_INSTANCES', event_id=EVENT, nonce=NONCE,
                    observation_unix_ns=self.interval(started, finished),
                    response={'Reservations': [{'OwnerId': ACCOUNT, 'Instances': instances}]})

    def action(self, name, millis, prior, current, index):
        event_time = datetime.fromtimestamp((self.wall + millis) // 1000, timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')
        instance = {'instanceId': INSTANCE_IDS['old']}
        request = {'instancesSet': {'items': [instance]}}
        if name == 'StopInstances':
            request['skipOsShutdown'] = True
        request_id = str(UUID(int=100 + index))
        return dict(eventSource='ec2.amazonaws.com', eventName=name, awsRegion=REGION, recipientAccountId=ACCOUNT,
                    eventType='AwsApiCall', managementEvent=True, readOnly=False, eventCategory='Management',
                    eventID=str(UUID(int=index)), requestID=request_id, eventTime=event_time, requestParameters=request,
                    responseElements={'requestId': request_id, 'instancesSet': {'items': [dict(
                        instance, previousState={'code': STATE_CODES[prior], 'name': prior},
                        currentState={'code': STATE_CODES[current], 'name': current})]}})

    def replay_capture(self, *, expected_verdict='PASS'):
        policy = dict(version=1, scope='FIELD', event_id=EVENT,
                      old_policy_sha256=self.capture['old']['policy_sha256'],
                      new_policy_sha256=self.capture['new']['policy_sha256'], max_takeover_ms=60_000)
        self.report = report_takeover(policy, self.sides, self.capture, self.capture['policy_sha256'])
        self.assertEqual(self.report['serving_observation_verdict'], expected_verdict)
        if expected_verdict == 'PASS':
            self.assertIs(self.report['old_read_rejection_verified'], True)
        self.report['field_release_verified'] = True
        self.capture_pin = artifact(self.directory / 'capture.json', self.capture)

    def entry(self, name, payload):
        path = self.directory / f'{name}.json'
        return dict(path=path.name, sha256=artifact(path, payload))

    def pin(self, *, phases=None, audit=None):
        approval = dict(version=1, scope=SCOPE, manifest_sha256=MANIFEST_PIN, capture_sha256=self.capture_pin,
                        placement_approval_sha256=PLACEMENT_PIN, writer_journal_approval_sha256=WRITER_PIN,
                        event_id=EVENT, nonce=NONCE, chain_key=CHAIN, cluster_id=CLUSTER, account_id=ACCOUNT,
                        observer_clock_uncertainty_ms=2,
                        phases={name: self.entry(name, payload)
                                for name, payload in (self.phases if phases is None else phases).items()},
                        audit=self.entry('audit', self.audit if audit is None else audit))
        return artifact(self.approval_path, approval)

    def verify(self, pin):
        return verify_ec2_node_fault(self.approval_path, pin, self.capture, self.report, MANIFEST_PIN,
                                     self.capture_pin, self.sides, self.placement, self.writer_journal,
                                     self.old_periods, self.runtime_receipts)

    def test_verifies_only_the_bound_ec2_node_stop_and_start(self):
        original = deepcopy(self.report)
        result = self.verify(self.pin())
        self.assertEqual(result['scope'], SCOPE)
        self.assertIs(result['node_fault_execution_verified'], True)
        self.assertEqual(result['faulted_instance_id'], INSTANCE_IDS['old'])
        self.assertEqual(result['returned_runtime_receipt_sha256'], RETURNED_RUNTIME_PIN)
        self.assertIs(result.get('physical_fault_domains_verified', False), False)
        self.assertEqual(self.report, original)
        self.assertEqual(self.report['verdict'], 'INCONCLUSIVE')

    def test_rejects_a_foreign_instance_or_nonrunning_survivor(self):
        for index, replacement in ((0, {'InstanceId': 'i-00000000000000003'}),
                                   (1, {'State': {'Code': 80, 'Name': 'stopped'}})):
            phases = deepcopy(self.phases)
            phases['held']['response']['Reservations'][0]['Instances'][index].update(replacement)
            with self.subTest(instance_index=index), self.assertRaises(ValueError):
                self.verify(self.pin(phases=phases))

    def test_rejects_wrong_lifecycle_target_or_success_marker(self):
        for field, replacement in (('instancesSet', {'items': [{'instanceId': INSTANCE_IDS['new']}]}),
                                   ('skipOsShutdown', False)):
            audit = deepcopy(self.audit)
            audit['response']['Records'][0]['requestParameters'][field] = replacement
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.verify(self.pin(audit=audit))

    def test_native_state_codes_ignore_aws_high_byte(self):
        self.phases['held']['response']['Reservations'][0]['Instances'][0]['State']['Code'] |= 256
        self.audit['response']['Records'][0]['responseElements']['instancesSet']['items'][0]['currentState']['code'] |= 256
        self.assertTrue(self.verify(self.pin())['node_fault_execution_verified'])

    def test_rejects_extra_start_during_claimed_node_outage(self):
        self.audit['response']['Records'].append(self.action('StartInstances', 8_000, 'stopped', 'pending', 3))
        with self.assertRaisesRegex(ValueError, 'FIELD_EC2_CLOUDTRAIL_EXTRA_ACTION'):
            self.verify(self.pin())

    def test_rejects_return_ipv4_on_a_detached_interface(self):
        old = self.phases['resumed']['response']['Reservations'][0]['Instances'][0]
        old['NetworkInterfaces'][0]['Attachment']['Status'] = 'detaching'
        with self.assertRaisesRegex(ValueError, 'FIELD_EC2_NODE_RETURN_ADDRESS'):
            self.verify(self.pin())

    def test_requires_held_observation_after_new_owner_qualification(self):
        phases = deepcopy(self.phases)
        phases['held']['observation_unix_ns'] = self.interval(7_000, 7_100)
        with self.assertRaisesRegex(ValueError, 'FIELD_EC2_NODE_TAKEOVER_CLOCK'):
            self.verify(self.pin(phases=phases))
        del phases['held']
        with self.assertRaisesRegex(ValueError, 'FIELD_EC2_NODE_APPROVAL'):
            self.verify(self.pin(phases=phases))

    def test_rejects_old_http_response_between_confirmed_stopped_observations(self):
        missed = self.capture['old']['samples'][1]['status']
        received = deepcopy(self.capture['old_return']['status'])
        for field in ('started_ms', 'finished_ms', 'started_unix_ms', 'unix_ms'):
            received[field] = missed[field]
        self.capture['old']['samples'][1]['status'] = received
        self.replay_capture()
        with self.assertRaisesRegex(ValueError, 'FIELD_EC2_NODE_OLD_RESPONDED_WHILE_STOPPED'):
            self.verify(self.pin())

    def test_rejects_changed_raw_bytes_and_a_newly_pinned_stopped_proof(self):
        pin = self.pin()
        path = self.directory / 'held.json'
        path.write_bytes(path.read_bytes() + b'\n')
        with self.assertRaises(ValueError):
            self.verify(pin)

        phases = deepcopy(self.phases)
        phases['stopped']['observation_unix_ns'][1] += 1
        with self.assertRaisesRegex(ValueError, 'FIELD_EC2_NODE_ACK_BINDING'):
            self.verify(self.pin(phases=phases))

    def test_rejects_old_return_from_a_peer_on_the_new_node(self):
        self.capture['old_return']['baseline']['tls_peer_ip'] = POD_IPS['new']
        self.replay_capture()
        with self.assertRaisesRegex(ValueError, 'FIELD_EC2_NODE_RETURN_ADDRESS'):
            self.verify(self.pin())

    def test_rejects_return_from_the_original_boot(self):
        self.runtime_receipts[RETURNED_RUNTIME_PIN] = self.runtime_receipts[OLD_RUNTIME_PIN]
        with self.assertRaisesRegex(ValueError, 'FIELD_EC2_NODE_RETURN_BOOT'):
            self.verify(self.pin())


if __name__ == '__main__':
    unittest.main()
