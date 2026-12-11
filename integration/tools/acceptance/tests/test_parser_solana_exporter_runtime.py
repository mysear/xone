"""Exercise the collector against an owned Linux process and the R116 report contract."""
import _ssl
from copy import deepcopy
import hashlib
import json
import os
from pathlib import Path
import platform
import select
import shutil
import subprocess
import sys
import tempfile
import time
import unittest


sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import parser_solana_exporter_runtime as collector


PIN = 'f' * 64
BOOT = '10000000-0000-0000-0000-000000000001'
PRIVATE = 'application-config-token'


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def artifact(path, document):
    raw = json.dumps(document).encode()
    path.write_bytes(raw)
    return sha(raw)


def plan(root, site=False):
    return dict(version=1, scope=collector.SITE_APPROVAL if site else collector.LOCAL_APPROVAL,
                manifest_sha256='a' * 64, source_role='primary', boot_id=BOOT, window_unix_ns=[1, 1000],
                listener=dict(address='127.0.0.1', port=10000), endpoint_sha256='b' * 64,
                native_config_path=str(root / 'native.json'), geyser_config_path=str(root / 'geyser.json'),
                plugin_path=str(root / 'yellowstone.so'), agave_sha256='c' * 64, yellowstone_sha256='d' * 64,
                native_config_sha256='1' * 64, geyser_config_sha256='2' * 64,
                native_config=dict(chain_key='solana:mainnet-beta' if site else 'solana:localnet',
                                   source_id='node-primary', manifest_directory=str(root), shared_reclamation=True),
                pod=None)


def lock_report(config, sample, site, started, ended):
    mount = sample['runtime']['mount']
    credentials = sample['runtime']['credentials']
    exporter = dict(boot_id=config['boot_id'], mount=dict(point=mount['mount_path'], fstype=mount['filesystem']),
                    manifest_inode=mount['manifest_inode'].copy(), uid=credentials['effective_uid'],
                    manifest_gid=credentials['filesystem_gid'])
    row = dict(actors=dict(exporter=dict(manifest_dir=config['native_config']['manifest_directory'])),
               actor_observations=dict(exporter=exporter))
    return dict(version=1, scope='site' if site else 'component', verdict='PASS',
                observation=dict(started_unix_ns=started, ended_unix_ns=ended), volumes=dict(primary=row))


class ExporterRuntimeSealTests(unittest.TestCase):
    def setUp(self):
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.root = Path(workspace.name).resolve()
        self.plan = plan(self.root, site=True)
        self.pod = dict(pod_uid='10000000-0000-0000-0000-000000000007',
                        image_id='registry/xone@sha256:' + '7' * 64, container_id='containerd://' + '8' * 64)
        status = dict(apiVersion='v1', kind='Pod', metadata=dict(uid=self.pod['pod_uid']),
                      status=dict(phase='Running', containerStatuses=[
                          dict(name='validator', containerID=self.pod['container_id'], imageID=self.pod['image_id'],
                               state=dict(running=dict(startedAt='2026-01-01T00:00:00Z')))]))
        self.pod_path = self.root / 'pod.json'
        self.plan['pod'] = dict(self.pod, container='validator', snapshot_sha256=artifact(self.pod_path, status))
        self.approval_path = self.root / 'approval.json'
        self.approval_sha = artifact(self.approval_path, self.plan)
        identity = dict(boot_id=BOOT, pid_namespace=2, namespace_pid=3, start_ticks=4, socket_inode=8,
                        network_namespace=7)
        mount = dict(mount_path='/mnt', filesystem='nfs4', manifest_inode=[9, 1], mount_id=2, mount_namespace=3,
                     state_path=str(self.root), container_id='8' * 64, device_major=1, device_minor=3)
        credentials = dict(effective_uid=501, filesystem_uid=501, effective_gid=34, filesystem_gid=34, groups=[1000])
        runtime = dict(pid=9, identity=identity, credentials=credentials, mount=mount, mount_stamp_sha256=PIN,
                       container='8' * 64, pod=self.pod, agave=dict(sha256=self.plan['agave_sha256'], stamp=[1, 2, 3, 4, 5]),
                       yellowstone=dict(sha256=self.plan['yellowstone_sha256'], stamp=[1, 3, 3, 4, 5]),
                       config_stamps=[[1, 4, 3, 4, 5, self.plan['native_config_sha256']],
                                      [1, 5, 3, 4, 5, self.plan['geyser_config_sha256']]])
        self.before = dict(version=1, scope=collector.SAMPLE_SCOPE, observation_unix_ns=[10, 20],
                           approval_sha256=self.approval_sha, runtime=runtime)
        self.after = dict(deepcopy(self.before), observation_unix_ns=[300, 320])
        self.lock = lock_report(self.plan, self.before, True, 80, 90)

    def test_seal_cli_matches_strict_site_fields_and_pins_each_input(self):
        args = ['--approval', str(self.approval_path), '--approval-sha256', self.approval_sha, 'seal']
        for name, document in [('before', self.before), ('after', self.after), ('lock-report', self.lock)]:
            path = self.root / f'{name}.json'
            args.extend([f'--{name}', str(path), f'--{name}-sha256', artifact(path, document)])
        output = self.root / 'result.json'
        args.extend(['--output', str(output)])
        script = [sys.executable, str(Path(collector.__file__))]
        result = subprocess.run(script + args, capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        row = json.loads(output.read_bytes())
        self.assertEqual(row['scope'], collector.SITE_SCOPE)
        self.assertEqual(row['version'], 2)
        self.assertEqual(row['source_role'], 'primary')
        self.assertEqual(row['lock_report_sha256'], sha((self.root / 'lock-report.json').read_bytes()))
        self.assertEqual(row['observation_unix_ns'], [10, 320])
        self.assertEqual(set(row), {'version', 'scope', 'manifest_sha256', 'observation_unix_ns', 'boot_id',
                                    'pid_namespace', 'namespace_pid', 'start_ticks', 'pod_uid', 'container_id',
                                    'image_id', 'agave_sha256', 'yellowstone_sha256', 'endpoint_sha256', 'native_config',
                                    'lock_report_sha256', 'source_role', 'process_credentials', 'manifest_inode',
                                    'native_config_sha256', 'geyser_config_sha256'})
        for name in ('before', 'after', 'lock-report'):
            broken = args.copy()
            broken[broken.index(f'--{name}-sha256') + 1] = PIN
            result = subprocess.run(script + broken, capture_output=True, timeout=5)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stderr.strip(), b'EXPORTER_INPUT_SHA256_MISMATCH')

    def test_rejects_changed_file_or_listener_and_different_probe_directory(self):
        for field, key, value in [('yellowstone', 'stamp', [1, 9, 3, 4, 5]), ('identity', 'socket_inode', 9),
                                  ('credentials', 'filesystem_uid', 9)]:
            with self.subTest(field=field):
                after = deepcopy(self.after)
                after['runtime'][field][key] = value
                with self.assertRaisesRegex(ValueError, 'EXPORTER_RUNTIME_CHANGED_BETWEEN_SAMPLES'):
                    collector.seal(self.plan, self.approval_sha, self.before, after, self.lock, PIN)
        self.lock['volumes']['primary']['actor_observations']['exporter']['manifest_inode'][1] = 99
        with self.assertRaisesRegex(ValueError, 'EXPORTER_LOCK_REPORT_ACTOR'):
            collector.seal(self.plan, self.approval_sha, self.before, self.after, self.lock, PIN)

    def test_helper_credentials_must_match_actual_exporter(self):
        exporter = self.lock['volumes']['primary']['actor_observations']['exporter']
        exporter['manifest_gid'] = 1000
        collector.seal(self.plan, self.approval_sha, self.before, self.after, self.lock, PIN)
        for key, value in [('uid', 502), ('manifest_gid', 1234)]:
            with self.subTest(key=key):
                report = deepcopy(self.lock)
                report['volumes']['primary']['actor_observations']['exporter'][key] = value
                with self.assertRaisesRegex(ValueError, 'EXPORTER_LOCK_REPORT_CREDENTIALS'):
                    collector.seal(self.plan, self.approval_sha, self.before, self.after, report, PIN)

    def test_process_credentials_reject_missing_malformed_or_duplicate_fields(self):
        status = self.root / 'status'
        for raw in (b'Uid:\t1 1 1 1\nGid:\t1 1 1 1\n',
                    b'Uid:\t1 1 1 1\nGid:\t1 1 1 1\nGroups:\t-1\n',
                    b'Uid:\t1 1 1 1\nGid:\t1 1 1 1\nGroups:\t1\nGroups:\t1\n'):
            status.write_bytes(raw)
            with self.assertRaisesRegex(ValueError, 'EXPORTER_PROCESS_CREDENTIALS'):
                collector.process_credentials(self.root)

    def test_rejects_probe_outside_samples_and_component_report_at_site(self):
        self.lock['observation']['ended_unix_ns'] = 310
        with self.assertRaisesRegex(ValueError, 'EXPORTER_RUNTIME_DOES_NOT_BRACKET_LOCK_PROBE'):
            collector.seal(self.plan, self.approval_sha, self.before, self.after, self.lock, PIN)
        self.lock['scope'] = 'component'
        with self.assertRaisesRegex(ValueError, 'EXPORTER_LOCK_REPORT_SCOPE'):
            collector.seal(self.plan, self.approval_sha, self.before, self.after, self.lock, PIN)

    def test_requires_original_pod_status_and_running_image(self):
        self.assertEqual(collector.pod_binding(self.plan, self.pod_path), self.pod)
        original = json.loads(self.pod_path.read_bytes())
        row = original['status']['containerStatuses'][0]
        for field, value in [('imageID', 'another-image'), ('state', dict(terminated={}))]:
            with self.subTest(field=field):
                modified = deepcopy(original)
                modified['status']['containerStatuses'][0] = dict(row, **{field: value})
                pin = artifact(self.pod_path, modified)
                with self.assertRaisesRegex(ValueError, 'EXPORTER_INPUT_SHA256_MISMATCH'):
                    collector.pod_binding(self.plan, self.pod_path)
                modified_plan = deepcopy(self.plan)
                modified_plan['pod']['snapshot_sha256'] = pin
                with self.assertRaisesRegex(ValueError, 'EXPORTER_POD_CONTAINER'):
                    collector.pod_binding(modified_plan, self.pod_path)


@unittest.skipUnless(platform.system() == 'Linux', 'needs Linux procfs')
class LinuxExporterRuntimeTests(unittest.TestCase):
    def setUp(self):
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.root = Path(workspace.name).resolve()
        self.plan = plan(self.root)
        self.plugin = Path(self.plan['plugin_path'])
        shutil.copyfile(_ssl.__file__, self.plugin)
        program = """
import ctypes
import os
import socket
import sys
lib = ctypes.CDLL(os.environ['FIXTURE_PLUGIN'])
with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    listener.listen()
    print(listener.getsockname()[1], flush=True)
    sys.stdin.readline()
"""
        environment = dict(os.environ, XONE_BANK_SOURCE_CONFIG=self.plan['native_config_path'],
                           FIXTURE_PLUGIN=str(self.plugin), PRIVATE_TOKEN=PRIVATE)
        self.process = subprocess.Popen([sys.executable, '-c', program, '--geyser-plugin-config',
                                         self.plan['geyser_config_path']], env=environment,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.addCleanup(self.stop)
        self.assertTrue(select.select([self.process.stdout], [], [], 5)[0], 'listener did not start')
        port = int(self.process.stdout.readline())
        self.plan['listener']['port'] = port
        self.plan['native_config_sha256'] = artifact(Path(self.plan['native_config_path']),
                                                     dict(self.plan['native_config'], token=PRIVATE))
        self.plan['geyser_config_sha256'] = artifact(
            Path(self.plan['geyser_config_path']),
            dict(libpath=str(self.plugin), grpc=dict(listen=[dict(address=f'127.0.0.1:{port}')]), token=PRIVATE))
        self.endpoint = self.root / 'endpoint'
        self.url = f'http://127.0.0.1:{port}/confidential'
        self.endpoint.write_text(self.url + '\n')
        self.endpoint.chmod(0o600)
        self.plan.update(agave_sha256=sha(Path(f'/proc/{self.process.pid}/exe').read_bytes()),
                         yellowstone_sha256=sha(self.plugin.read_bytes()), endpoint_sha256=sha(self.url.encode()),
                         boot_id=Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
                         window_unix_ns=[time.time_ns() - 1, time.time_ns() + 15_000_000_000])
        approval = self.root / 'approval.json'
        self.pin = artifact(approval, self.plan)
        self.plan = collector.approval(approval, self.pin)

    def stop(self):
        self.process.stdin.close()
        self.process.stdout.close()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=5)

    def observe(self):
        collector.endpoint_file(self.endpoint, self.plan)
        return collector.observe(self.plan, self.pin, self.process.pid, None)

    def test_actual_observations_bracket_local_probe_and_keep_private_data_out(self):
        before = self.observe()
        started = time.time_ns()
        while (ended := time.time_ns()) <= started:
            pass
        after = self.observe()
        sealed = collector.seal(self.plan, self.pin, before, after,
                                lock_report(self.plan, before, False, started, ended), PIN)
        self.assertEqual(sealed['scope'], collector.LOCAL_SCOPE)
        self.assertNotIn('pod_uid', sealed)
        self.assertGreater(before['runtime']['identity']['socket_inode'], 0)
        self.assertEqual(before['runtime']['credentials'],
                         dict(effective_uid=os.geteuid(), filesystem_uid=os.geteuid(), effective_gid=os.getegid(),
                              filesystem_gid=os.getegid(), groups=os.getgroups()))
        for document in (before, after, sealed):
            raw = json.dumps(document)
            self.assertNotIn(PRIVATE, raw)
            self.assertNotIn(self.url, raw)

    def test_rejects_replacement_with_identical_plugin_bytes(self):
        self.observe()
        replacement = self.root / 'replacement.so'
        shutil.copyfile(self.plugin, replacement)
        self.assertEqual(sha(replacement.read_bytes()), self.plan['yellowstone_sha256'])
        os.replace(replacement, self.plugin)
        with self.assertRaisesRegex(ValueError, 'EXPORTER_MAPPED_PLUGIN_DELETED|EXPORTER_BINARY_INODE'):
            self.observe()

    def test_rejects_approved_endpoint_on_wrong_port(self):
        self.plan['listener']['port'] = 2 if self.plan['listener']['port'] == 1 else 1
        with self.assertRaisesRegex(ValueError, 'EXPORTER_ENDPOINT_PORT'):
            self.observe()

    def test_rejects_other_config_bytes_with_the_same_projection(self):
        self.observe()
        path = Path(self.plan['native_config_path'])
        amended = json.loads(path.read_bytes())
        amended['refs_endpoint'] = 'https://different.invalid'
        artifact(path, amended)
        with self.assertRaisesRegex(ValueError, 'EXPORTER_CONFIG_SHA256'):
            self.observe()


if __name__ == '__main__':
    unittest.main()
