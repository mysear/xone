"""Exercise the projection of live Kubernetes objects into placement evidence."""

from copy import deepcopy
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_kubernetes_placement import KubernetesReader, capture_placement, capture_router_placement, project_instance


class ParserKubernetesPlacementTests(unittest.TestCase):
    def setUp(self):
        self.mount_path = '/var/lib/xone'
        self.secret = 'FIXTURE-DO-NOT-EXPORT-ENV-CREDENTIAL'
        self.container_id = 'containerd://' + '9' * 64
        self.claim_uid = '03b5349f-e24e-4a63-b94f-d060fe4798d9'
        self.node_name = 'worker-use1a'
        self.provider_id = 'aws:///us-east-1a/i-038b1ae36ccabb982'
        self.driver = 'ebs.csi.aws.com'
        self.volume_handle = 'vol-09c2da07337f0dc6e'
        self.pod = dict(apiVersion='v1', kind='Pod', metadata=dict(
            name='chain-parser-go-0', namespace='xone', uid='df6039fc-586b-482f-b282-b16da59117ea',
            resourceVersion='702', annotations={'fixture.io/credential': self.secret}), spec=dict(
                nodeName=self.node_name,
                containers=[dict(name='parser', image='example.test/parser:fixture',
                                 env=[dict(name='PARSE_TOKEN', value=self.secret)], volumeMounts=[
                                     dict(name='state', mountPath=self.mount_path),
                                     dict(name='other', mountPath='/var/lib/xone-other', readOnly=True)])],
                volumes=[dict(name='state', persistentVolumeClaim=dict(claimName='state-chain-parser-go-0')),
                         dict(name='other', emptyDir={})]),
            status=dict(phase='Running', podIP='10.40.1.17', containerStatuses=[dict(
                name='parser', containerID=self.container_id, restartCount=1, ready=False,
                state=dict(running=dict(startedAt='2025-01-01T00:00:00.123456789Z')))]))
        self.node = dict(apiVersion='v1', kind='Node', metadata=dict(
            name=self.node_name, uid='ba5cc17e-e5d4-4a98-a5a2-62b91d764ee4', resourceVersion='692',
            labels={'topology.kubernetes.io/region': 'us-east-1', 'topology.kubernetes.io/zone': 'us-east-1a'}),
            spec=dict(providerID=self.provider_id), status=dict(nodeInfo=dict(bootID='3c7538f6-599e-4fbe-a69e-697745d8778c')))
        self.pvc = dict(apiVersion='v1', kind='PersistentVolumeClaim', metadata=dict(
            name='state-chain-parser-go-0', namespace='xone', uid=self.claim_uid, resourceVersion='602'),
            spec=dict(volumeName='parser-pv', accessModes=['ReadWriteOnce'], volumeMode='Filesystem'),
            status=dict(phase='Bound'))
        self.pv = dict(apiVersion='v1', kind='PersistentVolume', metadata=dict(
            name='parser-pv', uid='ab4abe74-6beb-46e0-b15c-d93ed01dda9d', resourceVersion='601'),
            spec=dict(claimRef=dict(kind='PersistentVolumeClaim', namespace='xone', name='state-chain-parser-go-0',
                                    uid=self.claim_uid), accessModes=['ReadWriteOnce'], volumeMode='Filesystem',
                      csi=dict(driver=self.driver, volumeHandle=self.volume_handle, volumeAttributes={'opaque': self.secret})),
            status=dict(phase='Bound'))
        self.attachment = dict(apiVersion='storage.k8s.io/v1', kind='VolumeAttachment', metadata=dict(
            name='csi-parser', uid='85a989e4-927f-47cb-b6aa-f419f40843ae', resourceVersion='620'),
            spec=dict(attacher=self.driver, nodeName=self.node_name, source=dict(persistentVolumeName='parser-pv')),
            status=dict(attached=True, attachmentMetadata={'opaque': self.secret}))

    def project(self):
        return project_instance(self.pod, self.node, self.pvc, self.pv, [self.attachment], 'parser', self.mount_path)

    def test_projects_bound_read_write_state_for_running_standby_and_omits_credentials(self):
        result = self.project()
        self.assertEqual(result, dict(
            namespace='xone', pod_name='chain-parser-go-0', pod_uid=self.pod['metadata']['uid'], pod_ip='10.40.1.17',
            container='parser', container_id=self.container_id, container_restart_count=1,
            container_started_unix_ns=1735689600123456789, node_name=self.node_name, node_uid=self.node['metadata']['uid'],
            provider_id=self.provider_id, boot_id=self.node['status']['nodeInfo']['bootID'], region='us-east-1',
            zone='us-east-1a', mount_path=self.mount_path, claim_name='state-chain-parser-go-0', claim_uid=self.claim_uid,
            pv_name='parser-pv', pv_uid=self.pv['metadata']['uid'], csi_driver=self.driver,
            volume_handle=self.volume_handle, attachment_uid=self.attachment['metadata']['uid'],
        ))
        self.assertNotIn(self.secret, json.dumps(result))

    def test_rejects_a_recreated_claim_with_the_same_name(self):
        self.pvc['metadata']['uid'] = '60e126a6-b030-4d86-a44d-c7aebebc5c24'
        with self.assertRaisesRegex(ValueError, 'PARSER_PLACEMENT_CLAIM_BINDING'):
            self.project()

    def test_rejects_lone_or_second_active_attachment_on_another_node(self):
        other = dict(self.attachment, spec=dict(self.attachment['spec'], nodeName='worker-use1b'))
        for attached in ([other], [self.attachment, other]):
            with self.subTest(attachments=len(attached)), self.assertRaisesRegex(ValueError, 'PARSER_PLACEMENT_CSI_ATTACHMENT'):
                project_instance(self.pod, self.node, self.pvc, self.pv, attached, 'parser', self.mount_path)
        other['status'] = {'attached': False}
        with self.assertRaisesRegex(ValueError, 'PARSER_PLACEMENT_CSI_ATTACHMENT'):
            project_instance(self.pod, self.node, self.pvc, self.pv, [other], 'parser', self.mount_path)
        self.assertEqual(project_instance(self.pod, self.node, self.pvc, self.pv, [self.attachment, other],
                                          'parser', self.mount_path), self.project())

    def test_rejects_subpaths_and_overlapping_mounts(self):
        mounts = self.pod['spec']['containers'][0]['volumeMounts']
        for key in ('subPath', 'subPathExpr'):
            with self.subTest(key=key):
                mounts[0][key] = 'possibly-shared'
                with self.assertRaisesRegex(ValueError, 'PARSER_PLACEMENT_STATE_MOUNT'):
                    self.project()
                del mounts[0][key]
        for overlapping in ('/var/lib', '/var/lib/xone/shadow'):
            with self.subTest(overlapping=overlapping):
                mounts[1]['mountPath'] = overlapping
                with self.assertRaisesRegex(ValueError, 'PARSER_PLACEMENT_OVERLAPPING_MOUNT'):
                    self.project()

    def test_rejects_privileged_sibling_container(self):
        self.pod['spec']['containers'].append(dict(name='sidecar', securityContext=dict(privileged=True)))
        with self.assertRaisesRegex(ValueError, 'PARSER_PLACEMENT_PRIVILEGED_CONTAINER'):
            self.project()

    def test_router_projects_pod_and_node_without_a_persistent_volume(self):
        # Router replicas do not depend on a local KV volume.
        self.pod['spec'].pop('volumes')
        second = deepcopy(self.pod)
        second['metadata'].update(name='router-1', uid='second-router')
        second['status']['podIP'] = '10.40.1.18'
        paths = {
            ('/api/v1/namespaces/xone/pods/chain-parser-go-0', 'Pod'): self.pod,
            ('/api/v1/namespaces/xone/pods/router-1', 'Pod'): second,
            ('/api/v1/nodes/' + self.node_name, 'Node'): self.node,
        }
        instances = [('first', 'xone', 'chain-parser-go-0', 'parser'), ('second', 'xone', 'router-1', 'parser')]
        with patch.object(KubernetesReader, 'get', side_effect=lambda path, kind: paths[path, kind]) as get:
            observed = capture_router_placement('field-context', 'field-cluster', instances)
        self.assertEqual(observed['scope'], 'KUBERNETES_ROUTER_PLACEMENT')
        self.assertEqual(observed['instances']['second']['pod_ip'], '10.40.1.18')
        self.assertNotIn('mount_path', observed['instances']['first'])
        self.assertNotIn(self.secret, json.dumps(observed))
        self.assertEqual(get.call_count, 8)

    def test_capture_reads_exact_resources_twice_and_rejects_pod_version_drift(self):
        pod = ('/api/v1/namespaces/xone/pods/chain-parser-go-0', 'Pod')
        routes = {
            pod: self.pod,
            (f'/api/v1/nodes/{self.node_name}', 'Node'): self.node,
            ('/api/v1/namespaces/xone/persistentvolumeclaims/state-chain-parser-go-0', 'PersistentVolumeClaim'): self.pvc,
            ('/api/v1/persistentvolumes/parser-pv', 'PersistentVolume'): self.pv,
            ('/apis/storage.k8s.io/v1/volumeattachments?limit=128', 'VolumeAttachmentList'): dict(
                apiVersion='storage.k8s.io/v1', kind='VolumeAttachmentList', metadata=dict(resourceVersion='751'),
                items=[self.attachment]),
        }
        selection = [('new', 'xone', 'chain-parser-go-0', 'parser', self.mount_path)]
        for drift in (False, True):
            visited = []

            def get(path, kind):
                route = (path, kind)
                self.assertIn(route, routes)
                obj = deepcopy(routes[route])
                if drift and route == pod and pod in visited:
                    obj['metadata']['resourceVersion'] = '703'
                visited.append(route)
                return obj

            with self.subTest(drift=drift), patch.object(KubernetesReader, 'get', side_effect=get):
                if drift:
                    with self.assertRaisesRegex(ValueError, 'PARSER_PLACEMENT_CHANGED'):
                        capture_placement('fixture-context', 'fixture-cluster', selection)
                else:
                    capture = capture_placement('fixture-context', 'fixture-cluster', selection)
                    self.assertEqual(capture['instances'], {'new': self.project()})
                self.assertEqual(visited, list(routes) * 2)


if __name__ == '__main__':
    unittest.main()
