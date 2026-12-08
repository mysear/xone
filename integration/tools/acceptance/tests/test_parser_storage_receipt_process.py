"""Exercise Parser state mount capture against a controlled Linux listener."""

from contextlib import nullcontext
import io
import json
import os
from pathlib import Path
import platform
import select
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
import parser_storage_receipt as storage
from parser_build_manifest import file_identity
from parser_storage_receipt import fdinfo_lock_kind, mount_record, process_container_id
from test_parser_build_manifest import manifest
from test_parser_fault_receipt_process import ADDRESS, LISTENER, ROLE
from test_parser_runtime_receipt import artifact


class StorageMountKernelProjectionTests(unittest.TestCase):
    def test_fdinfo_requires_a_writable_whole_file_lock_bound_to_process_and_mount(self):
        raw = (b'pos:\t0\nflags:\t0100002\nmnt_id:\t63\nino:\t80314\n'
               b'lock:\t1: POSIX ADVISORY WRITE 213 103:02:80314 0 EOF\n')
        expected = (213, 63, (259, 2), 80314)
        self.assertEqual(fdinfo_lock_kind(raw, *expected), {'POSIX'})
        self.assertEqual(fdinfo_lock_kind(raw.replace(b'POSIX', b'FLOCK'), *expected), {'FLOCK'})
        replacements = {
            'foreign PID': (b'WRITE 213', b'WRITE 214'),
            'partial lock': (b'0 EOF', b'0 4095'),
            'read lock': (b'ADVISORY WRITE', b'ADVISORY READ'),
            'read-only descriptor': (b'0100002', b'0100000'),
            'other mount of the same file': (b'mnt_id:\t63', b'mnt_id:\t64'),
            'other lock device': (b'103:02:', b'103:03:'),
            'other lock inode': (b'103:02:80314', b'103:02:80315'),
            'duplicate mount metadata': (b'mnt_id:\t63', b'mnt_id:\t63\nmnt_id:\t63'),
            'invalid flags': (b'0100002', b'0100008'),
        }
        for description, (original, replacement) in replacements.items():
            with self.subTest(description=description):
                self.assertEqual(fdinfo_lock_kind(raw.replace(original, replacement), *expected), set())

    def test_mount_paths_decode_kernel_escapes_and_both_layers_must_be_writable(self):
        line = r'42 31 0:15 /root\040source /mount\040with\134slash rw,nosuid - tmpfs none rw,size=100' + '\n'
        state_path = '/mount with\\slash/parser'
        path, filesystem, _ = mount_record(io.StringIO(line), 42, state_path, (0, 15))
        self.assertEqual((path, filesystem), ('/mount with\\slash', 'tmpfs'))
        for options in ('rw,nosuid', 'rw,size=100'):
            with self.subTest(options=options), self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_MOUNT_READ_ONLY'):
                mount_record(io.StringIO(line.replace(options, 'ro')), 42, state_path, (0, 15))
        with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_MOUNT_PATH'):
            mount_record(io.StringIO(line), 42, '/mount with\\slash-other/parser', (0, 15))
        with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_MOUNT_DEVICE'):
            mount_record(io.StringIO(line), 42, state_path, (0, 16))

    def test_container_identity_comes_only_from_an_unambiguous_cgroup_leaf(self):
        container = 'a' * 64
        other = 'b' * 64
        with tempfile.TemporaryDirectory() as temporary:
            process = Path(temporary)
            cgroup = process / 'cgroup'
            for leaf in (container, f'docker-{container}.scope', f'cri-containerd-{container}.scope',
                         f'crio-{container}.scope'):
                with self.subTest(leaf=leaf):
                    cgroup.write_text(f'0::/container-group/{leaf}\n')
                    self.assertEqual(process_container_id(process), container)
            cgroup.write_text(f'0::/docker/{container}/unidentified-leaf\n')
            self.assertIsNone(process_container_id(process))
            cgroup.write_text('0::/\n')
            self.assertIsNone(process_container_id(process))
            cgroup.write_text(f'1:cpu:/docker/{container}\n2:memory:/other/{other}\n')
            with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_CGROUP_AMBIGUOUS'):
                process_container_id(process)


class StorageEbsNvmeTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.sysfs = Path(temporary.name) / 'sys'
        self.controller = self.sysfs / 'devices/pci0000:00/0000:00:17.0/nvme/nvme0'
        self.namespace = self.controller / 'nvme0n1'
        self.partition = self.namespace / 'nvme0n1p2'
        self.partition.mkdir(parents=True)
        self.model = self.controller / 'model'
        self.model.write_bytes(b'Amazon Elastic Block Store               \n')
        self.serial = self.controller / 'serial'
        self.serial.write_bytes(b'vol01324f611e2463981\n')
        (self.partition / 'partition').write_bytes(b'2\n')
        self.links = self.sysfs / 'dev/block'
        self.links.mkdir(parents=True)
        self.add_device('259:0', self.namespace)
        self.add_device('259:2', self.partition)

    def add_device(self, number, device):
        device.mkdir(parents=True, exist_ok=True)
        (device / 'dev').write_text(number + '\n', encoding='ascii')
        (self.links / number).symlink_to(device, target_is_directory=True)

    def test_projects_direct_namespace_and_its_partition_using_the_same_ebs_serial(self):
        for minor in (0, 2):
            with self.subTest(minor=minor):
                volume, _ = storage.observe_ebs_nvme_volume(self.sysfs, 259, minor)
                self.assertEqual(volume, 'vol-01324f611e2463981')
        self.serial.write_bytes(b'vol-01234567\n')
        self.assertEqual(storage.observe_ebs_nvme_volume(self.sysfs, 259, 2)[0], 'vol-01234567')

    def test_rejects_layered_devices_wrong_sysfs_device_and_unbound_partition(self):
        self.add_device('253:0', self.sysfs / 'devices/virtual/block/dm-0')
        (self.links / '259:3').symlink_to(self.partition, target_is_directory=True)
        (self.partition / 'partition').write_bytes(b'3\n')
        for device in ((253, 0), (259, 3), (259, 2)):
            with self.subTest(device=device), self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_EBS_NVME_DEVICE'):
                storage.observe_ebs_nvme_volume(self.sysfs, *device)

    def test_rejects_instance_storage_and_invalid_serial(self):
        self.model.write_bytes(b'Amazon EC2 NVMe Instance Storage\n')
        with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_EBS_NVME_MODEL'):
            storage.observe_ebs_nvme_volume(self.sysfs, 259, 0)
        self.model.write_bytes(b'Amazon Elastic Block Store\n')
        self.serial.write_bytes(b'vol-01234g67\n')
        with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_EBS_NVME_VOLUME_ID'):
            storage.observe_ebs_nvme_volume(self.sysfs, 259, 0)

    def capture(self, enabled, *, replace_serial=False):
        identity = {'boot_id': 'candidate-process'}
        mount = {'device_major': 259, 'device_minor': 2}
        observe = storage.observe_ebs_nvme_volume

        def observed_volume(_, major, minor):
            return observe(self.sysfs, major, minor)

        def runtime(*_):
            if replace_serial:
                self.serial.write_bytes(b'vol01324f611e2463982\n')
            return dict(process=dict(pid=21, **identity), observation_unix_ns=[100, 110])

        with (patch.object(storage.platform, 'system', return_value='Linux'),
              patch.object(storage.time, 'time_ns', side_effect=[90, 120]),
              patch.object(storage, 'process_identity', return_value=identity),
              patch.object(storage, 'open_state_directory', side_effect=lambda *_: nullcontext((1, 2))),
              patch.object(storage, 'open_chain_lock', side_effect=lambda *_: nullcontext((3, 4))),
              patch.object(storage, 'observe_mount', return_value=(mount, 'same mount')),
              patch.object(storage, 'observe_chain_lock', return_value=(10, 11, 'POSIX')),
              patch.object(storage, 'observe_ebs_nvme_volume', side_effect=observed_volume) as nvme,
              patch.object(storage, 'capture_runtime', side_effect=runtime)):
            receipt = storage.capture_storage(None, '', ROLE, 21, ADDRESS, 9443, '/var/lib/xone',
                                              chain_key='evm:8453', ebs_nvme=enabled)
        self.assertEqual(nvme.call_count, 2 if enabled else 0)
        return receipt

    def test_opt_in_adds_v3_identity_and_rechecks_it_across_the_lock_observation(self):
        legacy = self.capture(False)
        self.assertEqual(legacy['version'], 2)
        self.assertNotIn('ebs_nvme_volume_id', legacy)
        versioned = self.capture(True)
        self.assertEqual(versioned, dict(legacy, version=3, ebs_nvme_volume_id='vol-01324f611e2463981'))
        with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_EBS_NVME_CHANGED'):
            self.capture(True, replace_serial=True)

    def test_opt_in_requires_a_chain_lock(self):
        with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_EBS_NVME_CHAIN_REQUIRED'):
            storage.capture_storage(None, '', ROLE, 21, ADDRESS, 9443, '/var/lib/xone', ebs_nvme=True)


@unittest.skipUnless(platform.system() == 'Linux', 'live state mount capture requires Linux /proc')
class ParserStorageReceiptProcessTests(unittest.TestCase):
    def cli(self, pid, port, state_path):
        return subprocess.run(
            [sys.executable, '-B', str(TOOLS / 'parser_storage_receipt.py'),
             '--manifest', str(self.manifest), '--manifest-sha256', self.manifest_sha,
             '--role', ROLE, '--pid', str(pid), '--address', ADDRESS, '--port', str(port),
             '--state-path', str(state_path)], capture_output=True, text=True, timeout=10,
        )

    def assert_rejected(self, result, reason):
        self.assertEqual((result.returncode, result.stdout), (1, ''))
        self.assertIn(reason, result.stderr)

    def test_state_mount_of_real_listener_rejects_symlinks_missing_directory_and_other_pid(self):
        mount_path = Path('/dev/shm')
        if not os.path.ismount(mount_path) or not os.access(mount_path, os.W_OK):
            self.skipTest('fixture requires the writable Linux /dev/shm mount')
        with tempfile.TemporaryDirectory(prefix='xone state ', dir=mount_path) as temporary:
            root = Path(temporary)
            state = root / 'parser state'
            state.mkdir()
            (root / 'state alias').symlink_to(state, target_is_directory=True)
            (root / 'parent alias').symlink_to(root, target_is_directory=True)
            candidate = manifest()
            candidate['build']['rust_profile'] = 'release'
            candidate['build']['platform']['machine'] = platform.machine()
            executable = file_identity(Path(sys.executable).resolve())
            candidate['artifacts'][ROLE].update(executable)
            self.manifest = root / 'manifest.json'
            self.manifest_sha = artifact(self.manifest, candidate)

            listener = subprocess.Popen([sys.executable, '-B', '-c', LISTENER], cwd=state,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            try:
                ready, _, _ = select.select([listener.stdout], [], [], 8)
                self.assertTrue(ready, 'fixture did not report its loopback listener')
                port = int(listener.stdout.readline())
                result = self.cli(listener.pid, port, state)
                self.assertEqual(result.returncode, 0, result.stderr)
                receipt = json.loads(result.stdout)
                self.assertEqual(set(receipt), {'version', 'scope', 'runtime', 'state_path', 'mount_path', 'mount_id',
                                                'mount_namespace', 'device_major', 'device_minor', 'filesystem',
                                                'container_id', 'observation_unix_ns'})
                self.assertEqual((receipt['version'], receipt['scope']), (1, 'LINUX_PARSER_STATE_MOUNT'))
                self.assertEqual((receipt['state_path'], receipt['mount_path']), (str(state), str(mount_path)))
                runtime = receipt['runtime']
                self.assertEqual(runtime['process']['pid'], listener.pid)
                self.assertEqual(runtime['listener'], {'address': ADDRESS, 'port': port})
                self.assertEqual(runtime['executable'], executable)
                self.assertEqual(runtime['manifest_sha256'], self.manifest_sha)
                proc = Path('/proc') / str(listener.pid)
                self.assertEqual(receipt['mount_namespace'], (proc / 'ns/mnt').stat().st_ino)
                self.assertEqual(receipt['container_id'], process_container_id(proc))
                device = state.stat().st_dev
                self.assertEqual((receipt['device_major'], receipt['device_minor']), (os.major(device), os.minor(device)))
                mounts = (proc / 'mountinfo').read_text().splitlines()
                row, = (line.split() for line in mounts if line.split()[4] == str(mount_path))
                self.assertEqual(receipt['mount_id'], int(row[0]))
                self.assertEqual(receipt['filesystem'], row[row.index('-') + 1])
                before, after = receipt['observation_unix_ns']
                runtime_before, runtime_after = runtime['observation_unix_ns']
                self.assertLessEqual(before, runtime_before)
                self.assertLessEqual(runtime_after, after)

                for path in (root / 'state alias', root / 'parent alias' / state.name, root / 'missing'):
                    with self.subTest(path=path.name):
                        self.assert_rejected(self.cli(listener.pid, port, path), 'PARSER_STORAGE_STATE_DIRECTORY')
                self.assert_rejected(self.cli(os.getpid(), port, state), 'process does not hold the selected listener')
            finally:
                listener.stdin.close()
                try:
                    listener.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    listener.kill()
                    listener.wait(timeout=4)
                finally:
                    listener.stdout.close()


if __name__ == '__main__':
    unittest.main()
