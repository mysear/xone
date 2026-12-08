"""Bind one EBS data volume detach and attach to a retained FIELD takeover."""

from copy import deepcopy
from datetime import datetime, timezone
from pathlib import Path
import sys
import unittest
from uuid import UUID

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_ebs_volume import verify_ebs_volume_fault
import test_parser_field_ec2_node as ec2
from test_parser_runtime_receipt import artifact


SCOPE = 'FIELD_EBS_VOLUME_DETACH_ATTACH'
VOLUME_IDS = {'old': 'vol-00000000000000011', 'new': 'vol-00000000000000022'}
ROOT_VOLUMES = {'old': 'vol-00000000000000033', 'new': 'vol-00000000000000044'}
DEVICE = '/dev/sdf'
ROOT_DEVICE = '/dev/xvda'
WINDOWS = {'before': (900, 1_100), 'detached': (5_000, 5_100),
           'held': (9_500, 9_600), 'resumed': (15_000, 15_100)}


class ParserFieldEBSVolumeTests(unittest.TestCase):
    def setUp(self):
        # Compose the already proven sampler and timing fixture without registering the node tests here.
        self.fixture = fixture = ec2.ParserFieldEC2NodeTests()
        self.addCleanup(fixture.doCleanups)
        fixture.setUp()
        fixture.placement['ebs_nvme_mounts_verified'] = True
        fixture.placement['volumes'] = {role: dict(csi_driver='ebs.csi.aws.com', volume_handle=volume)
                                        for role, volume in VOLUME_IDS.items()}
        for role, domain in fixture.placement['domains'].items():
            domain['disk_id'] = VOLUME_IDS[role]
        fixture.runtime_receipts[ec2.RETURNED_RUNTIME_PIN]['process']['boot_id'] = (
            fixture.runtime_receipts[ec2.OLD_RUNTIME_PIN]['process']['boot_id'])
        self.approval_path = fixture.directory / 'ebs-approval.json'
        self.phases = {name: self.phase(name, *window) for name, window in WINDOWS.items()}
        self.audit = dict(version=1, scope='AWS_CLOUDTRAIL_MANAGEMENT_AUDIT', event_id=ec2.EVENT, nonce=ec2.NONCE,
                          covered_unix_ns=fixture.interval(0, 25_000), response={'Records': [
                              self.action('DetachVolume', 3_000, 1), self.action('AttachVolume', 12_000, 2),
                          ]})
        detached_pin = fixture.entry('detached-volumes', self.phases['detached']['volumes'])
        fixture.capture['event']['receipt']['fault_evidence_sha256'] = detached_pin['sha256']
        fixture.replay_capture()

    def timestamp(self, millis):
        return datetime.fromtimestamp((self.fixture.wall + millis) // 1000, timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')

    def phase(self, name, started, finished):
        instances = self.fixture.phase('running', started, finished)
        volumes = []
        for role, instance in zip(VOLUME_IDS, instances['response']['Reservations'][0]['Instances'], strict=True):
            volume_id = VOLUME_IDS[role]
            attached = role == 'new' or name in ('before', 'resumed')
            attach_time = self.timestamp(12_000 if name == 'resumed' and role == 'old' else -60_000)
            volumes.append(dict(VolumeId=volume_id, AvailabilityZone=ec2.ZONES[role],
                                MultiAttachEnabled=False, State='in-use' if attached else 'available',
                                Attachments=[dict(VolumeId=volume_id, InstanceId=ec2.INSTANCE_IDS[role], Device=DEVICE,
                                                  State='attached', AttachTime=attach_time)] if attached else []))
            instance.update(RootDeviceName=ROOT_DEVICE, RootDeviceType='ebs', BlockDeviceMappings=[
                dict(DeviceName=ROOT_DEVICE, Ebs=dict(VolumeId=ROOT_VOLUMES[role], Status='attached',
                                                     AttachTime=self.timestamp(-60_000))),
            ])
            if attached:
                instance['BlockDeviceMappings'].append(dict(DeviceName=DEVICE, Ebs=dict(
                    VolumeId=volume_id, Status='attached', AttachTime=attach_time)))
        volume_receipt = dict(instances, scope='AWS_EC2_DESCRIBE_VOLUMES', response={'Volumes': volumes})
        return dict(instances=instances, volumes=volume_receipt)

    def action(self, name, millis, index):
        volume, instance = VOLUME_IDS['old'], ec2.INSTANCE_IDS['old']
        request_id = str(UUID(int=100 + index))
        request = dict(volumeId=volume)
        if name == 'DetachVolume':
            request['force'] = True
            state, attached_ms = 'detaching', -60_000
        else:
            request.update(instanceId=instance, device=DEVICE)
            state, attached_ms = 'attaching', millis
        return dict(eventSource='ec2.amazonaws.com', eventName=name, awsRegion=ec2.REGION, recipientAccountId=ec2.ACCOUNT,
                    eventType='AwsApiCall', managementEvent=True, readOnly=False, eventCategory='Management',
                    eventID=str(UUID(int=index)), requestID=request_id, eventTime=self.timestamp(millis),
                    requestParameters=request, responseElements=dict(requestId=request_id, volumeId=volume,
                        instanceId=instance, device=DEVICE, status=state, attachTime=self.fixture.wall + attached_ms))

    def phase_pins(self, phases):
        return {phase: {kind: self.fixture.entry(f'{phase}-{kind}', payload) for kind, payload in inputs.items()}
                for phase, inputs in phases.items()}

    def pin(self, *, phases=None, audit=None):
        fixture = self.fixture
        approval = dict(version=1, scope=SCOPE, manifest_sha256=ec2.MANIFEST_PIN, capture_sha256=fixture.capture_pin,
                        placement_approval_sha256=ec2.PLACEMENT_PIN, writer_journal_approval_sha256=ec2.WRITER_PIN,
                        event_id=ec2.EVENT, nonce=ec2.NONCE, chain_key=ec2.CHAIN, cluster_id=ec2.CLUSTER,
                        account_id=ec2.ACCOUNT, observer_clock_uncertainty_ms=2,
                        phases=self.phase_pins(self.phases if phases is None else phases),
                        audit=fixture.entry('ebs-audit', self.audit if audit is None else audit))
        return artifact(self.approval_path, approval)

    def verify(self, pin):
        f = self.fixture
        return verify_ebs_volume_fault(self.approval_path, pin, f.capture, f.report, ec2.MANIFEST_PIN, f.capture_pin,
                                      f.sides, f.placement, f.writer_journal, f.old_periods, f.runtime_receipts)

    def test_verifies_same_volume_detach_then_reattach_with_new_writer(self):
        original = deepcopy(self.fixture.report)
        result = self.verify(self.pin())
        self.assertEqual(result['scope'], SCOPE)
        self.assertIs(result['volume_fault_execution_verified'], True)
        self.assertEqual((result['faulted_volume_id'], result['survivor_volume_id']), tuple(VOLUME_IDS.values()))
        self.assertEqual(result['returned_runtime_receipt_sha256'], ec2.RETURNED_RUNTIME_PIN)
        self.assertIs(result.get('physical_fault_domains_verified', False), False)
        self.assertEqual(self.fixture.report, original)
        self.assertEqual(self.fixture.report['verdict'], 'INCONCLUSIVE')

    def test_rejects_missing_kernel_mount_proof_and_faulting_root_volume(self):
        self.fixture.placement['ebs_nvme_mounts_verified'] = False
        with self.assertRaises(ValueError):
            self.verify(self.pin())
        self.fixture.placement['ebs_nvme_mounts_verified'] = True
        before = self.phases['before']['instances']['response']['Reservations'][0]['Instances'][0]
        before['RootDeviceName'] = DEVICE
        with self.assertRaises(ValueError):
            self.verify(self.pin())

    def test_rejects_detaching_volume_or_old_instance_that_is_not_running(self):
        phases = deepcopy(self.phases)
        attachment = deepcopy(phases['before']['volumes']['response']['Volumes'][0]['Attachments'][0])
        attachment['State'] = 'detaching'
        phases['held']['volumes']['response']['Volumes'][0].update(State='in-use', Attachments=[attachment])
        with self.assertRaises(ValueError):
            self.verify(self.pin(phases=phases))
        phases = deepcopy(self.phases)
        phases['held']['instances']['response']['Reservations'][0]['Instances'][0]['State'] = dict(Code=80, Name='stopped')
        with self.assertRaises(ValueError):
            self.verify(self.pin(phases=phases))

    def test_rejects_wrong_reattach_volume_instance_and_changed_survivor_attachment(self):
        for role, changes in (('old', {'VolumeId': ROOT_VOLUMES['old']}), ('old', {'InstanceId': ec2.INSTANCE_IDS['new']}),
                              ('new', {'AttachTime': self.timestamp(12_000)}), ('old', {'AttachTime': self.timestamp(-60_000)})):
            phases = deepcopy(self.phases)
            index = tuple(VOLUME_IDS).index(role)
            resumed = phases['resumed']
            volume = resumed['volumes']['response']['Volumes'][index]
            volume['Attachments'][0].update(changes)
            if 'AttachTime' in changes:
                data_mapping = resumed['instances']['response']['Reservations'][0]['Instances'][index]['BlockDeviceMappings'][1]
                data_mapping['Ebs']['AttachTime'] = changes['AttachTime']
            with self.subTest(role=role, changes=changes), self.assertRaises(ValueError):
                self.verify(self.pin(phases=phases))

    def test_rejects_early_extra_reattach_and_mismatched_ack(self):
        audit = deepcopy(self.audit)
        audit['response']['Records'].append(self.action('AttachVolume', 8_000, 3))
        with self.assertRaises(ValueError):
            self.verify(self.pin(audit=audit))
        instance_pin = self.fixture.entry('detached-instances', self.phases['detached']['instances'])
        self.fixture.capture['event']['receipt']['fault_evidence_sha256'] = instance_pin['sha256']
        self.fixture.replay_capture()
        with self.assertRaises(ValueError):
            self.verify(self.pin())

    def test_requires_audit_through_authenticated_return_and_survivor_followup(self):
        audit = dict(self.audit, covered_unix_ns=self.fixture.interval(0, 16_000))
        with self.assertRaisesRegex(ValueError, '^FIELD_EBS_VOLUME_AUDIT_COVERAGE$'):
            self.verify(self.pin(audit=audit))

    def test_rejects_a_new_qualified_sample_before_detached_ack(self):
        fixture = self.fixture
        for role in ('old', 'new'):
            samples = fixture.capture[role]['samples']
            early = deepcopy(samples[1])
            fixture.shift(early, -3_000)
            samples.insert(1, early)
            fixture.sides[role]['sample_count'] += 1
        fixture.replay_capture(expected_verdict='INCONCLUSIVE')
        early = fixture.report['observations']['new']['samples'][1]
        self.assertEqual(early['result'], 'QUALIFIED')
        self.assertLess(early['started_ms'], fixture.capture['event']['acknowledged_ms'])
        self.assertEqual(fixture.report['reason'], 'NEW_OWNER_PRECEDES_FAULT_ACKNOWLEDGMENT')
        with self.assertRaisesRegex(ValueError, '^FIELD_EBS_VOLUME_REQUIRES_BOUND_TAKEOVER$'):
            self.verify(self.pin())

    def test_allows_not_ready_response_from_surviving_old_process_while_detached(self):
        fixture = self.fixture
        original = fixture.capture['old']['samples'][1]['status']
        refused = deepcopy(fixture.capture['old_return']['status'])
        for field in ('started_ms', 'finished_ms', 'started_unix_ms', 'unix_ms'):
            refused[field] = original[field]
        fixture.capture['old']['samples'][1]['status'] = refused
        fixture.old_periods[0]['closing_unix_ns'] = fixture.interval(10_000, 10_000)[0]
        fixture.replay_capture()
        old = fixture.report['observations']['old']['samples'][1]
        self.assertEqual(old['result'], 'NOT_READY')
        self.assertIs(old['ready'], False)
        self.assertTrue(self.verify(self.pin())['volume_fault_execution_verified'])

    def test_rejects_node_reboot_in_a_volume_only_fault(self):
        self.fixture.runtime_receipts[ec2.RETURNED_RUNTIME_PIN]['process']['boot_id'] = str(UUID(int=802))
        with self.assertRaises(ValueError):
            self.verify(self.pin())


if __name__ == '__main__':
    unittest.main()
