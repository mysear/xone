"""Exercise replica evidence joins without initiating an external fault."""

from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_stage1_field_placement import (
    PLAN_SCOPE, PROVIDER_SCOPE, ROUTER_SCOPE, SCOPE, verify_replica_placement,
)


MANIFEST = 'a' * 64
CAPTURE = 'b' * 64
PARSER_PLACEMENT = 'c' * 64
CLUSTER = 'approved-cluster'
CHAIN = 'evm:1'


class Stage1ReplicaPlacementTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.parser_release = dict(manifest_sha256=MANIFEST, capture_sha256=CAPTURE,
                                   observation=dict(event_id='event-1', chain_key=CHAIN),
                                   placement=dict(scope='FIELD_PARSER_PLACEMENT', parser_placement_verified=True,
                                                  parser_kv_mount_verified=True, approval_sha256=PARSER_PLACEMENT,
                                                  cluster_id=CLUSTER, domains={}, parser_nodes={}))
        self.capture = {'event': {'nonce': '4' * 32}}
        self.instances = {}
        self.nodes = []
        self.routers = {}
        for index, role in enumerate(('first', 'second'), 1):
            boot = f'{index:08d}-dead-beef-dead-123456789abc'
            container = str(index) * 64
            ip = f'10.0.1.{index}'
            node = dict(provider_id=f'provider://instance-{index}', zone=f'zone-{index}', region='region-1')
            self.instances[role] = dict(
                node, namespace='xone', pod_name=f'router-{index}', pod_uid=f'pod-{index}', pod_ip=ip, container='router',
                container_id='containerd://' + container, node_name=f'worker-{index}', node_uid=f'node-{index}', boot_id=boot,
                container_restart_count=0, container_started_unix_ns=800_000_000,
            )
            self.nodes.append(dict(node, host_id=f'host-{index}', zone_id=f'canonical-zone-{index}'))
            side = 'old' if index == 1 else 'new'
            placement = self.parser_release['placement']
            placement['parser_nodes'][side] = dict(
                node, namespace='xone', pod_name=f'parser-{index}', pod_uid=f'parser-uid-{index}', container='parser',
                container_id='containerd://' + str(index + 2) * 64, node_name=f'worker-{index}',
                node_uid=f'node-{index}', boot_id=boot)
            placement['domains'][side] = dict(region='region-1', host_id=f'host-{index}', zone_id=f'canonical-zone-{index}',
                                              disk_id=f'disk-{index}', storage_domain=f'storage-{index}')
            receipt = dict(container_id=container, observation_unix_ns=[850_000_000, 851_000_000],
                           process=dict(boot_id=boot, pid_namespace=index, namespace_pid=index, start_ticks=index,
                                        network_namespace=index, socket_inode=index))
            router = dict(router_consumption_verified=True, router_native_topic_identity_verified=True,
                          router_accepted_sockets_verified=True,
                          approval_sha256=str(index) * 64, capture_sha256=str(index + 4) * 64,
                          kafka_topic_id='9' * 32, kafka_topic_sha256='f' * 64,
                          evidence_interval_sha256='d' * 64, checkpoints={'old': {'next_offset': 7}},
                          runtime=dict(tls_peer_ip=ip, tls_peer_sha256=str(index + 7) * 64))
            self.routers[role] = (router, [{'started': 1_200_000_000, 'ended': 1_300_000_000}],
                                  (receipt, deepcopy(receipt)))
        self.before = dict(version=1, scope=ROUTER_SCOPE, cluster_id=CLUSTER,
                           observation_unix_ns=[1_000_000_000, 1_050_000_000], instances=self.instances)
        self.after = dict(version=1, scope=ROUTER_SCOPE, cluster_id=CLUSTER,
                          observation_unix_ns=[1_400_000_000, 1_450_000_000], instances=deepcopy(self.instances))
        self.inventory = dict(version=1, scope=PROVIDER_SCOPE, cluster_id=CLUSTER,
                              observation_unix_ns=[1_000_000_000, 1_045_000_000], nodes=self.nodes)

    def put(self, filename, obj):
        raw = json.dumps(obj).encode()
        (self.root / filename).write_bytes(raw)
        return dict(path=filename, sha256=sha256(raw).hexdigest())

    def verify(self):
        second = self.put('second.json', {'fixtures_are_routed_to_the_native_verifier': True})
        self.routers['second'][0]['approval_sha256'] = second['sha256']
        approved = self.put('approval.json', dict(
            version=1, scope=PLAN_SCOPE, manifest_sha256=MANIFEST, parser_capture_sha256=CAPTURE,
            event_id='event-1', nonce='4' * 32, parser_placement_approval_sha256=PARSER_PLACEMENT,
            first_router_approval_sha256=self.routers['first'][0]['approval_sha256'], second_router=second,
            observer_clock_uncertainty_ms=10, max_inventory_age_ms=300,
            before=self.put('before.json', self.before), after=self.put('after.json', self.after),
            infrastructure=self.put('provider.json', self.inventory),
        ))
        with patch('parser_stage1_field_placement.replay_router_consumption', return_value=self.routers['second']) as replay:
            result = verify_replica_placement(
                self.root / approved['path'], approved['sha256'], capture=self.capture, parser_release=self.parser_release,
                units=[{'next_offset': 7}], sides={}, candidate={}, parser_instances=(),
                first_router=self.routers['first'])
        self.assertEqual(replay.call_args.args[:2], (self.root / 'second.json', second['sha256']))
        return result

    def test_two_candidate_listeners_consume_same_native_journal_from_separate_zones(self):
        result = self.verify()
        self.assertEqual((result['scope'], result['verdict']), (SCOPE, 'PASS'))
        self.assertEqual(result['chain_key'], CHAIN)
        self.assertEqual(result['router_domains']['second']['zone_id'], 'canonical-zone-2')
        self.assertIs(result['router_accepted_sockets_verified'], True)
        self.routers['second'][0].pop('router_accepted_sockets_verified')
        self.assertIs(self.verify()['router_accepted_sockets_verified'], False)

    def test_second_router_cannot_repeat_first_tls_identity_or_cite_other_journal(self):
        router = self.routers['second'][0]
        old = router['runtime']['tls_peer_sha256']
        router['runtime']['tls_peer_sha256'] = self.routers['first'][0]['runtime']['tls_peer_sha256']
        with self.assertRaisesRegex(ValueError, 'ROUTER_REUSED'):
            self.verify()
        router['runtime']['tls_peer_sha256'] = old
        router['kafka_topic_id'] = '8' * 32
        with self.assertRaisesRegex(ValueError, 'ROUTER_JOURNAL'):
            self.verify()

    def test_provider_aliases_and_pod_identity_are_exact(self):
        self.nodes[1]['zone_id'] = self.nodes[0]['zone_id']
        with self.assertRaisesRegex(ValueError, 'SHARED_PROVIDER_DOMAIN'):
            self.verify()
        self.nodes[1]['zone_id'] = 'canonical-zone-2'
        del self.routers['second'][2][1]['container_id']
        with self.assertRaisesRegex(ValueError, 'RUNTIME_PLACEMENT'):
            self.verify()

    def test_after_snapshot_cannot_precede_last_observation(self):
        self.after['observation_unix_ns'] = [1_290_000_000, 1_450_000_000]
        with self.assertRaisesRegex(ValueError, 'INVENTORY_WINDOW'):
            self.verify()

    def test_same_node_cannot_report_a_different_host_or_physical_zone(self):
        for key in ('host_id', 'zone_id'):
            with self.subTest(key=key), patch.dict(self.nodes[0], {key: 'different'}):
                with self.assertRaisesRegex(ValueError, 'REPLICA_NODE_CONFLICT'):
                    self.verify()
        self.parser_release['placement']['parser_nodes']['new']['zone'] = 'different'
        with self.assertRaisesRegex(ValueError, 'REPLICA_NODE_CONFLICT'):
            self.verify()

    def test_four_independent_nodes_can_report_separate_domains(self):
        placement = self.parser_release['placement']
        for index, side in enumerate(('old', 'new'), 3):
            placement['parser_nodes'][side].update(
                node_name=f'worker-{index}', node_uid=f'node-{index}', provider_id=f'provider://instance-{index}',
                boot_id=f'{index:08d}-dead-beef-dead-123456789abc', zone=f'zone-{index}')
            placement['domains'][side].update(host_id=f'host-{index}', zone_id=f'canonical-zone-{index}')
        self.assertEqual(self.verify()['verdict'], 'PASS')

    def test_distinct_nodes_may_share_a_host_only_in_the_same_zone(self):
        placement = self.parser_release['placement']
        old = placement['parser_nodes']['old']
        old.update(node_name='worker-3', node_uid='node-3', provider_id='provider://instance-3',
                   boot_id='00000003-dead-beef-dead-123456789abc')
        self.assertEqual(self.verify()['verdict'], 'PASS')
        self.nodes[0]['zone_id'] = 'canonical-zone-3'
        with self.assertRaisesRegex(ValueError, 'REPLICA_NODE_CONFLICT'):
            self.verify()
        self.nodes[0]['host_id'] = 'host-3'
        old['zone'] = 'zone-3'
        self.assertEqual(self.verify()['verdict'], 'PASS')
        for key in ('node_name', 'node_uid', 'provider_id', 'boot_id'):
            with self.subTest(key=key), patch.dict(old, {key: self.instances['first'][key]}):
                with self.assertRaisesRegex(ValueError, 'REPLICA_NODE_CONFLICT'):
                    self.verify()

    def test_missing_parser_nodes_cannot_establish_independence(self):
        del self.parser_release['placement']['parser_nodes']
        with self.assertRaisesRegex(ValueError, 'REPLICA_PARSER_PLACEMENT'):
            self.verify()
