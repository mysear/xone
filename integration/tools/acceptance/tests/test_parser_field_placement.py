"""Bind FIELD Parser instances to independently documented Pod placement."""

from copy import deepcopy
from pathlib import Path
import sys
import tempfile
import unittest
from uuid import UUID

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_placement import verify_parser_placement
from parser_field_release import NS_PER_MS, bind_instance
from parser_field_takeover import report_takeover
from parser_runtime_receipt import SCOPE, read_runtime_receipt
from test_parser_build_manifest import manifest
from test_parser_field_release import PEER_A, PEER_B, PEER_PORT, owner_wires
from test_parser_field_writer import EVENT, NONCE, takeover_capture
from test_parser_runtime_receipt import artifact


def uid(value):
    return str(UUID(int=value))


class ParserFieldPlacementTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.approval_path = self.directory / 'placement-approval.json'
        self.candidate = deepcopy(manifest())
        self.candidate['build']['rust_profile'] = 'release'
        self.manifest_pin = artifact(self.directory / 'manifest.json', self.candidate)
        self.capture, _, self.sides, fixtures = takeover_capture()
        self.wall = fixtures['old'].wall_ms
        self.cluster = uid(1)
        self.receipts = {}
        self.bindings = {}
        self.instances = {}
        self.mounts = {}

        for index, role, peer in ((1, 'old', PEER_A), (2, 'new', PEER_B)):
            self.bind_role(index, role, peer)
        policy = dict(version=1, scope='FIELD', event_id=EVENT,
                      old_policy_sha256=self.capture['old']['policy_sha256'],
                      new_policy_sha256=self.capture['new']['policy_sha256'], max_takeover_ms=60_000)
        self.report = report_takeover(policy, self.sides, self.capture, self.capture['policy_sha256'])
        self.assertEqual(self.report['serving_observation_verdict'], 'PASS')
        self.report['field_release_verified'] = True
        self.capture_pin = artifact(self.directory / 'capture.json', self.capture)

        self.closing = max(wire['unix_ms'] for role in ('old', 'new')
                           for wire in self.capture[role]['closing'].values() if wire is not None)
        self.pre = self.kube(self.instances, self.wall - 250, self.wall - 240)
        self.survivor = self.kube({'new': self.instances['new']}, self.closing + 180, self.closing + 190)
        self.infrastructure = dict(version=1, scope='INDEPENDENT_PARSER_INFRASTRUCTURE', cluster_id=self.cluster,
                                   observation_unix_ns=self.interval(self.wall - 300, self.wall - 290),
                                   nodes=[], volumes=[])
        for index, instance in enumerate(self.instances.values(), 1):
            placement = {key: instance[key] for key in ('provider_id', 'region', 'zone')}
            placement['zone_id'] = f'use1-az{index}'
            self.infrastructure['nodes'].append(dict(placement, host_id=f'physical-host-{index}'))
            self.infrastructure['volumes'].append(dict(placement, csi_driver=instance['csi_driver'],
                                                       volume_handle=instance['volume_handle'],
                                                       disk_id=f'media-{index}', storage_domain=f'domain-{index}'))

    @staticmethod
    def interval(start, finish):
        return [start * NS_PER_MS, finish * NS_PER_MS]

    def kube(self, instances, start, finish):
        return dict(version=1, scope='KUBERNETES_PARSER_PLACEMENT', cluster_id=self.cluster, instances=instances,
                    observation_unix_ns=self.interval(start, finish))

    def bind_role(self, index, role, peer):
        capture = self.capture[role]
        returned = self.capture['old_return'] if role == 'old' else None
        groups = [capture['opening'], *capture['samples'], capture['closing']]
        if returned is not None:
            groups.append(returned)
        wires = owner_wires(*groups)
        ip = f'10.44.{index}.17'
        peer_fields = dict(tls_peer_sha256=peer, tls_peer_ip=ip, tls_peer_port=PEER_PORT)
        for wire in wires:
            wire.update(peer_fields)
        container_id = str(index) * 64
        node_boot = uid(110 + index)
        zone = f'us-east-1{"ab"[index - 1]}'
        self.instances[role] = dict(
            namespace='xone', pod_name=f'parser-{role}', pod_uid=uid(10 + index), pod_ip=ip, container='parser',
            container_id=f'containerd://{container_id}', container_restart_count=0,
            container_started_unix_ns=(self.wall - 60_000) * NS_PER_MS, node_name=f'worker-{index}',
            node_uid=uid(20 + index), provider_id=f'aws:///{zone}/i-{index:017x}',
            boot_id=node_boot, region='us-east-1', zone=zone, mount_path='/var/lib/xone',
            claim_name=f'parser-state-{index}', claim_uid=uid(30 + index), pv_name=f'volume-{index}', pv_uid=uid(40 + index),
            csi_driver='ebs.csi.aws.com', volume_handle=f'vol-{index:017x}', attachment_uid=uid(50 + index),
        )
        owner_role = 'go-parser'
        executable = {key: self.candidate['artifacts'][owner_role][key] for key in ('sha256', 'size_bytes')}
        runtime = dict(version=1, scope=SCOPE, manifest_sha256=self.manifest_pin,
                       source_commit=self.candidate['source']['commit'], role=owner_role, executable=executable,
                       machine=self.candidate['build']['platform']['machine'],
                       process=dict(pid=100 + index, boot_id=node_boot, start_ticks=1000 + index,
                                    network_namespace=40 + index, pid_namespace=10 + index, namespace_pid=1,
                                    socket_inode=300 + index), listener=dict(address='0.0.0.0', port=PEER_PORT))
        last_wire = max(wire['unix_ms'] for wire in wires)
        before_window = self.interval(self.wall - 500, self.wall - 490)
        after_window = self.interval(last_wire + 460, last_wire + 470)
        before = self.put_runtime(role, 'before', dict(runtime, observation_unix_ns=before_window))
        after = self.put_runtime(role, 'after', dict(runtime, observation_unix_ns=after_window))
        approved = [dict(peer_fields, before_sha256=before, after_sha256=after)]
        self.bindings[role] = bind_instance(self.sides[role], capture, approved, self.receipts, returned=returned)
        self.mounts[role] = dict(version=1, scope='LINUX_PARSER_STATE_MOUNT', container_id=container_id,
                                 runtime=dict(runtime, observation_unix_ns=self.interval(self.wall - 132, self.wall - 128)),
                                 state_path='/var/lib/xone/parser', mount_path='/var/lib/xone', mount_id=30 + index,
                                 mount_namespace=80 + index, device_major=259, device_minor=index, filesystem='ext4',
                                 observation_unix_ns=self.interval(self.wall - 140, self.wall - 120))

    def put_runtime(self, role, moment, runtime):
        path = self.directory / f'{role}-{moment}-runtime.json'
        pin = artifact(path, runtime)
        self.receipts[pin] = read_runtime_receipt(path, pin, self.candidate, self.manifest_pin)
        return pin

    def pin(self, *, version=1, **substitutions):
        def entry(name, data):
            path = self.directory / f'{name}.json'
            return dict(path=path.name, sha256=artifact(path, data))

        documents = dict(pre=self.pre, survivor=self.survivor, infrastructure=self.infrastructure)
        documents.update({name: substitutions[name] for name in documents if name in substitutions})
        mounts = substitutions.get('mounts', self.mounts)
        approval = dict(version=version, manifest_sha256=self.manifest_pin, capture_sha256=self.capture_pin,
                        event_id=EVENT, nonce=NONCE, max_inventory_age_ms=5000, observer_clock_uncertainty_ms=2,
                        cluster_id=self.cluster, instances={role: dict(pod_uid=self.instances[role]['pod_uid'],
                                                                       state_path=self.mounts[role]['state_path'])
                                                            for role in ('old', 'new')},
                        mounts={role: entry(f'{role}-mount', doc) for role, doc in mounts.items()},
                        **{name: entry(name, doc) for name, doc in documents.items()})
        return artifact(self.approval_path, approval)

    def verify(self, pin):
        return verify_parser_placement(self.approval_path, pin, self.capture, self.report, self.manifest_pin,
                                       self.capture_pin, self.sides, self.candidate, self.bindings, self.receipts)

    def kv_mounts(self):
        mounts = deepcopy(self.mounts)
        for inode, mount in enumerate(mounts.values(), 1001):
            mount.update(version=2, chain_key=self.report['chain_key'], kv_lock_kind='POSIX', kv_lock_inode=inode)
        survivor = deepcopy(mounts['new'])
        self.survivor_mount_at(survivor, self.closing + 210)
        return dict(mounts, survivor=survivor)

    def survivor_mount_at(self, mount, started):
        mount['observation_unix_ns'] = self.interval(started, started + 10)
        mount['runtime']['observation_unix_ns'] = self.interval(started + 2, started + 8)

    def test_binds_both_runtime_placements_and_reports_survivor_without_promoting_fault_domains(self):
        original = deepcopy(self.report)
        result = self.verify(self.pin())
        self.assertEqual(result['scope'], 'FIELD_PARSER_PLACEMENT')
        self.assertIs(result['parser_placement_verified'], True)
        self.assertIs(result['parser_kv_mount_verified'], False)
        self.assertEqual(self.report, original)
        self.assertIs(self.report['physical_fault_domains_verified'], False)

    def test_rejects_independent_inventory_reusing_physical_domains_or_misattaching_disk(self):
        for group, field in (('nodes', 'host_id'), ('nodes', 'zone_id'), ('volumes', 'storage_domain'),
                             ('volumes', 'disk_id'), ('volumes', 'provider_id')):
            inventory = deepcopy(self.infrastructure)
            inventory[group][1][field] = inventory[group][0][field]
            with self.subTest(group=group, field=field), self.assertRaises(ValueError):
                self.verify(self.pin(infrastructure=inventory))

    def test_rejects_restarted_survivor_and_mount_using_a_different_process_or_state_path(self):
        restarted = deepcopy(self.survivor)
        restarted['instances']['new']['container_restart_count'] += 1
        with self.assertRaises(ValueError):
            self.verify(self.pin(survivor=restarted))

        replaced = deepcopy(self.mounts)
        replaced['old']['runtime']['process']['start_ticks'] += 1
        with self.assertRaises(ValueError):
            self.verify(self.pin(mounts=replaced))

        decoy = deepcopy(self.mounts)
        decoy['old']['state_path'] = '/var/lib/xone/decoy'
        with self.assertRaises(ValueError):
            self.verify(self.pin(mounts=decoy))

    def test_rejects_early_survivor_capture_and_unpinned_inventory_bytes(self):
        early = dict(self.survivor, observation_unix_ns=self.interval(self.closing - 20, self.closing - 10))
        with self.assertRaises(ValueError):
            self.verify(self.pin(survivor=early))

        pin = self.pin()
        path = self.directory / 'infrastructure.json'
        path.write_bytes(path.read_bytes() + b'\n')
        with self.assertRaises(ValueError):
            self.verify(pin)

    def test_binds_both_chain_locks_and_the_unchanged_survivor_mount(self):
        result = self.verify(self.pin(version=2, mounts=self.kv_mounts()))
        self.assertIs(result['parser_placement_verified'], True)
        self.assertIs(result['parser_kv_mount_verified'], True)
        self.assertIs(result['ebs_nvme_mounts_verified'], False)
        self.assertEqual(result['container_ids'], {'old': '1' * 64, 'new': '2' * 64})
        self.assertIs(self.report['physical_fault_domains_verified'], False)

    def test_binds_ebs_nvme_serial_to_approved_csi_volume_on_all_three_mounts(self):
        mounts = self.kv_mounts()
        for name, mount in mounts.items():
            role = 'old' if name == 'old' else 'new'
            mount.update(version=3, ebs_nvme_volume_id=self.instances[role]['volume_handle'])
        result = self.verify(self.pin(version=2, mounts=mounts))
        self.assertIs(result['ebs_nvme_mounts_verified'], True)
        self.assertEqual(result['volumes']['old'], dict(csi_driver='ebs.csi.aws.com',
                                                        volume_handle=self.instances['old']['volume_handle']))
        for name in mounts:
            changed = deepcopy(mounts)
            changed[name]['ebs_nvme_volume_id'] = 'vol-000000000000000ff'
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, 'FIELD_PLACEMENT_EBS_NVME_VOLUME'):
                self.verify(self.pin(version=2, mounts=changed))
        mounts['survivor'] = self.kv_mounts()['survivor']
        with self.assertRaisesRegex(ValueError, 'FIELD_PLACEMENT_SURVIVOR_KV_CHANGED'):
            self.verify(self.pin(version=2, mounts=mounts))

    def test_legacy_approval_can_verify_placement_with_a_single_v2_mount(self):
        mounts = dict(self.mounts, old=self.kv_mounts()['old'])
        result = self.verify(self.pin(mounts=mounts))
        self.assertIs(result['parser_placement_verified'], True)
        self.assertIs(result['parser_kv_mount_verified'], False)

    def test_rejects_wrong_chain_bad_inode_and_unrecognized_kernel_lock_kind(self):
        for field, bad in (('chain_key', 'evm:1'), ('kv_lock_inode', 0), ('kv_lock_kind', 'READ')):
            mounts = self.kv_mounts()
            mounts['old'][field] = bad
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.verify(self.pin(version=2, mounts=mounts))

        mounts = dict(self.mounts, old=dict(self.kv_mounts()['old'], chain_key='solana:mainnet-beta'))
        with self.assertRaises(ValueError):
            self.verify(self.pin(mounts=mounts))

    def test_rejects_changed_survivor_inode_and_observations_outside_its_approved_period(self):
        mounts = self.kv_mounts()
        mounts['survivor']['kv_lock_inode'] += 1
        with self.assertRaises(ValueError):
            self.verify(self.pin(version=2, mounts=mounts))

        after_period = self.bindings['new'][0]['closing_unix_ns'] // NS_PER_MS + 10
        for started in (self.closing - 30, after_period):
            mounts = self.kv_mounts()
            self.survivor_mount_at(mounts['survivor'], started)
            with self.subTest(started=started), self.assertRaises(ValueError):
                self.verify(self.pin(version=2, mounts=mounts))


if __name__ == '__main__':
    unittest.main()
