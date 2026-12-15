import copy
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_stage1_solana_rwx import (CHAIN, ROLES, SCOPE, SOURCES, collector_module,
                                      verify_stage1_solana_rwx)


def pin(path, document):
    raw = json.dumps(document).encode()
    path.write_bytes(raw)
    return dict(path=path.name, sha256=hashlib.sha256(raw).hexdigest())


def container_id(name):
    return f'containerd://{hashlib.sha256(name.encode()).hexdigest()}'


class FixturePeer:
    """Supply deterministic example responses to the real collector state machine."""

    def __init__(self, role, effects, transcript, clock, observed):
        self.role, self.effects, self.transcript, self.clock, self.observed = role, effects, transcript, clock, observed
        self.held = None

    def ask(self, operation, **args):
        if operation in ('configure', 'attest'):
            result = self.observed
        elif operation == 'cleanup':
            result = dict(removed=True)
        else:
            result = {}
            if operation == 'hold':
                self.held = [args['mode'], args['nonce']]
                self.effects['holder'] = self.held
                result['result'] = 'acquired'
            elif operation == 'release':
                self.held = self.effects['holder'] = None
            elif operation == 'probe':
                owner = self.effects['holder']
                result['result'] = ('conflict' if owner and (owner[0] == 'exclusive' or args['mode'] == 'exclusive')
                                    else 'acquired')
            elif operation == 'update':
                self.effects['value'] = args['value'].encode()
            result.update(sha256=hashlib.sha256(self.effects['value']).hexdigest(), held=self.held,
                          inode=[self.observed['probe_root_inode'][0], 99])
        self.clock[0] += 2
        self.transcript.append(dict(actor=self.role, operation=operation, args=args, started_ns=self.clock[0],
                                    finished_ns=self.clock[0] + 1, response=dict(ok=True, result=copy.deepcopy(result))))
        return result

    def close(self):
        pass


class SolanaBankRwx(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.build_fixture()

    def build_fixture(self, **parser_view):
        self.manifest, self.targets, self.capture = 'a' * 64, 'b' * 64, 'c' * 64
        self.start = 100_000_000_000
        self.clock = [100]
        self.sequence = 0
        self.plan = dict(version=1, scope='site', volumes={})
        self.report = dict(version=1, verdict='PASS', scope='site', plan_sha256=None,
                           independently_attested_topology=False, volumes={}, observation={
                               'started_unix_ns': self.start, 'ended_unix_ns': self.start + 5000,
                               'started_monotonic_ns': 100, 'ended_monotonic_ns': 5100})
        between = [self.start - 5000, self.start + 10000]
        self.kube = dict(version=1, scope='SOLANA_BANK_KUBERNETES_INVENTORY', cluster_id='cluster-a',
                         observation_unix_ns=between, nodes=[], pods=[], pvs=[], pvcs=[])
        self.provider = dict(version=1, scope='INDEPENDENT_SOLANA_BANK_RWX_TOPOLOGY', cluster_id='cluster-a',
                             observation_unix_ns=between, nodes=[], volumes={})
        self.case = dict(event_id='event-a', capture_sha256=self.capture, chain_key=CHAIN,
                         router_handoff=dict(kafka_topic_id='1' * 32, kafka_topic_sha256='2' * 64),
                         observation_window={'start_unix_ms': 101_000}, replica_placement=dict(
                             verdict='PASS', manifest_sha256=self.manifest, parser_cluster_id='cluster-a',
                             parser_nodes={}, parser_domains={}, parser_container_ids={}))
        self.source_transition = dict(verdict='PASS', manifest_sha256=self.manifest, targets_sha256=self.targets,
                                      approval_sha256='3' * 64, chain_key=CHAIN, raw_kafka_payloads_verified=True,
                                      checkpoints={})
        for checkpoint, source, pin_byte in (('primary', 'primary', '4'), ('backup_first', 'backup', '5'),
                                             ('backup_continued', 'backup', '5')):
            self.source_transition['checkpoints'][checkpoint] = dict(source=dict(source_id=source),
                endpoint_sha256=pin_byte * 64, topic_id='1' * 32, topic_sha256='2' * 64)
        self.field = {'observed_zone_outages': ['case-a'], 'replica_placement': {CHAIN: ['case-a']}}
        self.operational = {'cases': {'case-a': self.case}}
        self.approval = dict(version=1, scope=SCOPE, manifest_sha256=self.manifest, targets_sha256=self.targets,
                             case='case-a', event_id='event-a', capture_sha256=self.capture, clock_uncertainty_ms=0,
                             preflight_window_unix_ns=between, source_transition_approval_sha256='3' * 64, exporters={})
        self.runtimes = {}
        self.add_nodes()
        self.add_volumes(parser_view)
        self.write_approval()

    def add_nodes(self):
        self.boots = [f'00000000-0000-0000-0000-{i + 1:012}' for i in range(2)]
        for i, boot in enumerate(self.boots):
            zone, actual = f'zone-{i}', f'provider-{i}'
            self.kube['nodes'].append(dict(kind='Node', metadata=dict(name=f'node-{i}', uid=f'node-uid-{i}', labels={
                'topology.kubernetes.io/region': 'region-a', 'topology.kubernetes.io/zone': zone}),
                spec={'providerID': actual}, status={'nodeInfo': {'bootID': boot}}))
            self.provider['nodes'].append(dict(provider_id=actual, host_id=f'host-{i}', region='region-a',
                                               zone=zone, zone_id=f'zone-id-{i}'))
            side = ('old', 'new')[i]
            placement = self.case['replica_placement']
            placement['parser_nodes'][side] = dict(namespace='test', pod_name=f'parser-{i}', pod_uid=f'parser-uid-{i}',
                                                  node_name=f'node-{i}', node_uid=f'node-uid-{i}', provider_id=actual,
                                                  boot_id=boot, region='region-a', zone=zone, container='main',
                                                  container_id=container_id(f'parser-{i}'))
            placement['parser_container_ids'][side] = container_id(f'parser-{i}').split('://')[1]
            placement['parser_domains'][side] = dict(region='region-a', zone_id=f'zone-id-{i}', host_id=f'host-{i}')

    def pod_mount(self, actor, source, mount_path):
        pod = next((p for p in self.kube['pods'] if p['metadata']['name'] == actor['pod_name']), None)
        if pod is None:
            pod = dict(kind='Pod', metadata=dict(namespace='test', name=actor['pod_name'], uid=actor['pod_uid']),
                       spec=dict(nodeName=actor['node_name'], volumes=[], containers=[dict(name='main', volumeMounts=[])],
                                 securityContext={'runAsUser': 501, 'runAsGroup': 1000}),
                       status=dict(phase='Running', containerStatuses=[dict(name='main', state={'running': {}},
                                   containerID=container_id(actor['pod_name']), imageID='sha256:' + 'e' * 64)]))
            self.kube['pods'].append(pod)
        pod['spec']['volumes'].append(dict(name=source, persistentVolumeClaim=dict(claimName=source)))
        pod['spec']['containers'][0]['volumeMounts'].append(dict(name=source, mountPath=mount_path))

    def add_volumes(self, parser_view):
        peers = {}
        for index, source in enumerate(SOURCES, 1):
            uid, pv_uid, handle = f'pvc-{source}', f'pv-uid-{source}', f'nfs.example#/{source}#banks'
            self.kube['pvcs'].append(dict(kind='PersistentVolumeClaim', metadata=dict(namespace='test', name=source, uid=uid),
                                          spec=dict(volumeName=source, accessModes=['ReadWriteMany']), status=dict(phase='Bound')))
            self.kube['pvs'].append(dict(kind='PersistentVolume', metadata=dict(name=source, uid=pv_uid),
                                         spec=dict(claimRef=dict(namespace='test', name=source, uid=uid),
                                                   csi=dict(driver='nfs.csi.example', volumeHandle=handle),
                                                   accessModes=['ReadWriteMany']), status=dict(phase='Bound')))
            volume = self.provider['volumes'][source] = dict(namespace='test', claim=source, claim_uid=uid, pv_uid=pv_uid,
                                                             csi_driver='nfs.csi.example', volume_handle=handle,
                                                             storage_id=f'storage-{source}', zone_ids=['zone-id-0', 'zone-id-1'], actors={})
            self.plan['volumes'][source] = dict(volume_id=uid, gid=1000, actors={})
            report = self.report['volumes'][source] = dict(volume_id=uid, name=f'.xone-rwx-probe-{index:032x}',
                                                            timeout_seconds=8, events=[], pairs=[], removed=False,
                                                            actor_observations={}, actors={})
            peers[source] = {}
            effects = {'value': b'', 'holder': None}
            for role_index, role in enumerate(ROLES):
                node = role_index % 2
                view = parser_view if (source, role) == ('primary', 'parser-a') else {}
                mount_path = view.get('mount_path', f'/exchange/{source}')
                mount = dict(point=mount_path, source=f'nfs:/{source}', root='/', fstype='nfs4',
                             options='rw,nosuid', super_options='rw')
                plan_actor = dict(node=f'node-{node}', zone=f'zone-{node}', boot_id=self.boots[node], uid=501,
                                  command=['approved-peer'], manifest_dir=mount_path + '/' + view.get('manifest', 'manifests'),
                                  probe_dir=mount_path + '/' + view.get('probe', 'probes'))
                self.plan['volumes'][source]['actors'][role] = plan_actor
                report['actors'][role] = {k: v for k, v in plan_actor.items() if k != 'command'}
                workload = (dict(pod_name=f'parser-{node}', pod_uid=f'parser-uid-{node}') if role != 'exporter'
                            else dict(pod_name=f'exporter-{source}', pod_uid=f'exporter-uid-{source}'))
                workload.update(namespace='test', node_name=f'node-{node}', container='main', manifest_dir=plan_actor['manifest_dir'])
                helper = dict(namespace='test', pod_name=f'helper-{role}-{source}', pod_uid=f'helper-uid-{role}-{source}',
                              node_name=f'node-{node}', container='main', mount_path=mount_path, mount_source=mount['source'],
                              mount_root=mount['root'], workload=workload)
                volume['actors'][role] = helper
                for participant in (workload, helper):
                    self.pod_mount(participant, source, mount_path)
                if role == 'exporter':
                    runtime = dict(version=2, scope='INDEPENDENT_SOLANA_BANK_EXPORTER_RUNTIME', manifest_sha256=self.manifest,
                                   observation_unix_ns=self.approval['preflight_window_unix_ns'], boot_id=self.boots[node],
                                   pid_namespace=index, namespace_pid=1, start_ticks=10, pod_uid=workload['pod_uid'],
                                   container_id=container_id(workload['pod_name']), image_id='sha256:' + 'e' * 64,
                                   agave_sha256='a' * 64, yellowstone_sha256='b' * 64, endpoint_sha256=('4' if index == 1 else '5') * 64,
                                   native_config_sha256='6' * 64, geyser_config_sha256='7' * 64, source_role=source,
                                   process_credentials=dict(effective_uid=501, filesystem_uid=501, effective_gid=1,
                                                            filesystem_gid=1, groups=[1000]), manifest_inode=[index, 1],
                                   native_config=dict(chain_key=CHAIN, source_id=source, manifest_directory=plan_actor['manifest_dir'],
                                                      shared_reclamation=True))
                    self.runtimes[source] = runtime
                observed = dict(boot_id=self.boots[node], uid=501, groups=[1000], mount=mount, manifest_gid=1000,
                                manifest_mode=0o2770, probe_root_mode=0o2770, manifest_inode=[index, 1], probe_root_inode=[index, 2])
                report['actor_observations'][role] = observed
                peer = peers[source][role] = FixturePeer(role, effects, report['events'], self.clock, observed)
                peer.ask('configure', manifest_dir=plan_actor['manifest_dir'], probe_dir=plan_actor['probe_dir'],
                         name=report['name'], gid=1000)
        collector = collector_module()
        for source in SOURCES:
            for exchange in SOURCES:
                for peer in peers[exchange].values():
                    peer.ask('attest')
            collector.exercise(self.plan['volumes'][source]['actors'], peers[source], self.report['volumes'][source], token=self.token)

    def token(self, width):
        self.sequence += 1
        return f'{self.sequence:0{width * 2}x}'

    def write_approval(self):
        self.approval['rwx_plan'] = pin(self.root / 'plan.json', self.plan)
        self.report['plan_sha256'] = self.approval['rwx_plan']['sha256']
        for name, document in (('lock_report', self.report), ('kubernetes', self.kube), ('provider', self.provider)):
            self.approval[name] = pin(self.root / f'{name}.json', document)
        for source, runtime in self.runtimes.items():
            runtime.setdefault('lock_report_sha256', self.approval['lock_report']['sha256'])
            self.approval['exporters'][source] = dict(runtime=pin(self.root / f'{source}-runtime.json', runtime),
                agave_sha256='a' * 64, yellowstone_sha256='b' * 64, image_id='sha256:' + 'e' * 64,
                native_config_sha256='6' * 64, geyser_config_sha256='7' * 64)
        self.approval_pin = pin(self.root / 'approval.json', self.approval)['sha256']

    def verify(self, present=True):
        return verify_stage1_solana_rwx(self.root / 'approval.json' if present else None,
                                       self.approval_pin if present else None, manifest_sha256=self.manifest,
                                       targets_sha256=self.targets, field=self.field, operational=self.operational,
                                       source_transition=self.source_transition)

    def test_site_replays_approved_raw_topology_and_locks(self):
        self.assertEqual(self.verify()['verdict'], 'PASS')

    def repin_lock_evidence(self):
        for runtime in self.runtimes.values():
            runtime.pop('lock_report_sha256', None)
        self.write_approval()

    def test_backup_configure_cannot_overlap_primary_configure(self):
        primary = self.report['volumes']['primary']['events']
        backup = self.report['volumes']['backup']['events']
        boundary = primary[len(ROLES) - 1]['finished_ns']
        backup[0]['started_ns'] = boundary - 1
        self.repin_lock_evidence()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_CONFIGURE_ORDER'):
            self.verify()
        backup[0]['started_ns'] = boundary
        self.repin_lock_evidence()
        self.assertEqual(self.verify()['verdict'], 'PASS')

    def test_probe_identity_is_shared_only_on_the_same_kernel_and_directory(self):
        events = self.report['volumes']['primary']['events']
        for role in ('parser-b', 'exporter'):
            for event in events:
                result = event['response']['result']
                if event['actor'] == role and 'inode' in result:
                    result['inode'][1] += 1
            self.repin_lock_evidence()
            if role == 'parser-b':
                self.assertEqual(self.verify()['verdict'], 'PASS')
            else:
                with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_PROBE_INODE'):
                    self.verify()

    def test_cleanup_requires_all_three_detach_events(self):
        events = self.report['volumes']['backup']['events']
        self.assertEqual([(e['actor'], e['operation']) for e in events[-4:]],
                         [(role, 'detach') for role in ROLES] + [('parser-a', 'cleanup')])
        for role in ROLES:
            with self.subTest(role=role):
                index = next(i for i, e in enumerate(events) if e['actor'] == role and e['operation'] == 'detach')
                detached = events.pop(index)
                self.repin_lock_evidence()
                with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_EVENT_REQUEST'):
                    self.verify()
                events.insert(index, detached)
        del events[-2]['response']['result']['held']
        self.repin_lock_evidence()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_DETACH'):
            self.verify()

    def test_nested_mount_cannot_replace_exchange_data_or_locks(self):
        for pod_name, path in (
                ('parser-0', 'manifests'), ('parser-1', 'manifests/.xone-retention-locks'),
                ('exporter-primary', 'manifests/.xone-retention-locks/00.lock'),
                ('helper-parser-a-primary', 'probes/'), ('helper-exporter-primary', './manifests'),
                ('parser-0', ''), ('parser-0', 'manifests-old')):
            with self.subTest(pod=pod_name, path=path):
                spec = next(p['spec'] for p in self.kube['pods'] if p['metadata']['name'] == pod_name)
                mounts = spec['containers'][0]['volumeMounts']
                spec['volumes'].append(dict(name='local', emptyDir={}))
                mounts.append(dict(name='local', mountPath=f'/exchange/primary/{path}'))
                try:
                    self.write_approval()
                    if path == 'manifests-old':
                        self.assertEqual(self.verify()['verdict'], 'PASS')
                    else:
                        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_MOUNT_SHADOWED'):
                            self.verify()
                finally:
                    spec['volumes'].pop()
                    mounts.pop()

    def test_same_directories_with_a_different_mount_point(self):
        self.build_fixture(mount_path='/different')
        self.assertEqual(self.verify()['verdict'], 'PASS')

    def test_all_clients_must_use_same_volume_relative_directories(self):
        for changed in (dict(manifest='private'), dict(probe='private')):
            with self.subTest(changed=changed):
                self.build_fixture(**changed)
                with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_VOLUME_DIRECTORIES'):
                    self.verify()

    def test_missing_approval_or_verified_placement_inconclusive(self):
        self.assertEqual(self.verify(present=False)['verdict'], 'INCONCLUSIVE')
        self.field['observed_zone_outages'] = []
        self.assertEqual(self.verify()['verdict'], 'INCONCLUSIVE')

    def test_altered_lock_response_rejected_even_if_repinned(self):
        event = next(x for x in self.report['volumes']['primary']['events']
                     if x['operation'] == 'probe' and x['response']['result']['result'] == 'conflict')
        event['response']['result']['result'] = 'acquired'
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'expected lock conflict'):
            self.verify()

    def test_component_scope_is_not_field_acceptance(self):
        self.report['scope'] = 'component'
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_LOCK_REPORT'):
            self.verify()

    def test_approved_provider_cannot_reuse_two_storage_volumes(self):
        self.provider['volumes']['backup']['storage_id'] = self.provider['volumes']['primary']['storage_id']
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_SHARED_CSI_VOLUME'):
            self.verify()

    def test_parser_pod_cannot_bind_the_probe_as_live_mount(self):
        self.provider['volumes']['backup']['actors']['parser-a']['workload']['pod_uid'] = 'helper-uid-parser-a-backup'
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_POD_BINDING'):
            self.verify()

    def test_exporter_cannot_bind_the_parser_workload(self):
        actors = self.provider['volumes']['primary']['actors']
        actors['exporter']['workload'] = copy.deepcopy(actors['parser-a']['workload'])
        self.runtimes['primary'].update(pod_uid='parser-uid-0', container_id=container_id('parser-0'))
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_EXPORTER_PARSER_ALIAS'):
            self.verify()

    def test_exporter_cannot_swap_field_source(self):
        self.runtimes['primary']['native_config']['source_id'] = 'backup'
        self.runtimes['primary']['endpoint_sha256'] = '5' * 64
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_EXPORTER_SOURCE'):
            self.verify()

    def test_exporter_receipt_cannot_be_reused_with_another_lock_report_or_role(self):
        for key, value in [('lock_report_sha256', '0' * 64), ('source_role', 'backup')]:
            with self.subTest(key=key):
                runtime = self.runtimes['primary']
                original = runtime[key]
                runtime[key] = value
                self.write_approval()
                with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_EXPORTER_LOCK_BINDING'):
                    self.verify()
                runtime[key] = original

    def test_exporter_receipt_must_match_lock_actor_and_full_config(self):
        runtime = self.runtimes['primary']
        self.assertEqual(self.verify()['verdict'], 'PASS')
        for key, value in [('manifest_inode', [1, 2]),
                           ('process_credentials', dict(runtime['process_credentials'], groups=[])),
                           ('process_credentials', dict(runtime['process_credentials'], filesystem_uid=502)),
                           ('geyser_config_sha256', '0' * 64), ('version', 1)]:
            with self.subTest(key=key):
                original = runtime[key]
                runtime[key] = value
                self.write_approval()
                with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_EXPORTER_(LOCK_ACTOR|RUNTIME)'):
                    self.verify()
                runtime[key] = original

    def test_one_exporter_process_cannot_cover_both_sources(self):
        source = self.provider['volumes']['primary']['actors']['exporter']['workload']
        dest = self.provider['volumes']['backup']['actors']['exporter']['workload']
        dest.update(pod_name=source['pod_name'], pod_uid=source['pod_uid'])
        self.pod_mount(dest, 'backup', '/exchange/backup')
        runtime = self.runtimes['primary']
        for key in ('pod_uid', 'pid_namespace', 'namespace_pid', 'start_ticks', 'container_id'):
            self.runtimes['backup'][key] = runtime[key]
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_EXPORTER_ALIAS'):
            self.verify()

    def test_workload_uid_and_shared_group_must_match_probe(self):
        parser = next(pod for pod in self.kube['pods'] if pod['metadata']['name'] == 'parser-0')
        parser['spec']['securityContext'].update(runAsUser=65532, runAsGroup=65532, fsGroup=65532)
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_POD_EXECUTION_IDENTITY'):
            self.verify()

    def test_parser_sidecar_with_correct_mount_cannot_replace_verified_container(self):
        parser = next(pod for pod in self.kube['pods'] if pod['metadata']['name'] == 'parser-0')
        sidecar = copy.deepcopy(parser['spec']['containers'][0])
        sidecar['name'] = 'sidecar'
        parser['spec']['containers'].append(sidecar)
        parser['status']['containerStatuses'].append(dict(name='sidecar', state={'running': {}},
                                                          containerID=container_id('sidecar')))
        self.provider['volumes']['primary']['actors']['parser-a']['workload']['container'] = 'sidecar'
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_PARSER_FENCE'):
            self.verify()

    def test_duplicate_kubernetes_immutable_uid_is_rejected(self):
        repeated = copy.deepcopy(self.kube['pods'][0])
        repeated['metadata']['name'] = 'different-name'
        self.kube['pods'].append(repeated)
        self.write_approval()
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_RWX_KUBE_OBJECT'):
            self.verify()


if __name__ == '__main__':
    unittest.main()
