"""Replay approved passive Linux exit and native block error records."""

import base64
from hashlib import sha256
import json
from pathlib import Path
import select
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_terminal_fault import DISK_SCOPE, EXIT_SCOPE, FAULT_SCOPES, KMSG_SCOPE, verify_terminal_fault
from parser_runtime_receipt import SCOPE
from test_parser_build_manifest import manifest


EPOCH = 1_735_689_600_000
BOOT_OFFSET = 10_000_000_000
CHAIN = 'evm:1'
MANIFEST = '1' * 64
CAPTURE = '2' * 64
EVENT = 'terminal-exercise'
NONCE = '3' * 32
TOPIC = '4' * 32
BOOT = '01234567-89ab-cdef-0123-456789abcdef'
PEER = {'tls_peer_ip': '10.30.1.4', 'tls_peer_port': 9443, 'tls_peer_sha256': 'a' * 64}
VOLUME = 'vol-1234567890abcdef0'


def wall(ms):
    return (EPOCH + ms) * 1_000_000


def monotonic(ms):
    return BOOT_OFFSET + ms * 1_000_000


def wire(start, finish):
    return dict(PEER, status=200, started_ms=start, finished_ms=finish, started_unix_ms=EPOCH + start,
                unix_ms=EPOCH + finish)


class Stage1TerminalFaultTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.candidate = manifest()
        self.candidate['build']['rust_profile'] = 'release'
        self.capture = {side: dict(opening={'config': wire(50, 55)}, samples=[{'status': wire(60, 65)}],
                                   closing={'config': wire(600, 610)}) for side in ('old', 'new')}
        self.capture['old_return'] = {key: wire(time, time + 1)
                                      for key, time in (('live', 500), ('status', 502), ('baseline', 504), ('bootstrap', 506))}
        self.capture['event'] = dict(armed_ms=100, acknowledged_ms=250, nonce=NONCE, receipt={})
        self.sides = {side: {'clock_uncertainty_ms': 1} for side in ('old', 'new')}
        self.bindings = {'old': [
            dict(PEER, before_sha256='7' * 64, opening_unix_ns=wall(35), closing_unix_ns=wall(165)),
            dict(PEER, before_sha256='8' * 64, opening_unix_ns=wall(420), closing_unix_ns=wall(700)),
        ]}
        self.receipts = {'7' * 64: self.runtime(21, 100, 35), '8' * 64: self.runtime(27, 105, 420)}
        states = {}
        self.units = []
        for index, phase in enumerate(('old', 'new', 'continued'), 1):
            unit = dict(reference=dict(journal_seq=10 + index), next_offset=index * 5, unit_sha256=f'{index:064x}')
            self.units.append(unit)
            states[phase] = dict(unit, topic_id=TOPIC)
        self.release = dict(field_release_verified=True, manifest_sha256=MANIFEST, capture_sha256=CAPTURE,
                            observation=dict(scope='FIELD', serving_observation_verdict='PASS', old_read_rejection_verified=True,
                                             event_id=EVENT, chain_key=CHAIN, old_return={'started_ms': 500},
                                             observations={'new': {'samples': [dict(result='QUALIFIED', started_ms=300,
                                                                                  sample_elapsed_ms=20)]}}),
                            writer_checkpoints=dict(version=2, writer_checkpoint_evidence_verified=True, checkpoints=states),
                            writer_journal_interval=dict(version=2, writer_journal_verified=True, post_return_units=1,
                                                         evidence_sha256='5' * 64, approval_sha256='6' * 64),
                            placement=dict(parser_placement_verified=True, parser_kv_mount_verified=True,
                                           approval_sha256='9' * 64, ebs_nvme_mounts_verified=True,
                                           provider_ids={'old': 'provider-1', 'new': 'provider-2'},
                                           pod_ips={'old': PEER['tls_peer_ip'], 'new': '10.30.8.4'},
                                           runtime_receipt_sha256={'old': '7' * 64, 'new': 'd' * 64},
                                           volumes={'old': {'csi_driver': 'ebs.csi.aws.com', 'volume_handle': VOLUME}}))
        self.exit = dict(self.native(EXIT_SCOPE), runtime=self.runtime(21, 100, 138),
                         alive_checked_unix_ns=wall(142), exit_observed_unix_ns=wall(195), poll_mask=select.POLLIN)
        self.device = dict(name='nvme1n1p1', disk_name='nvme1n1', device_major=259, device_minor=2, diskseq=42,
                           ebs_nvme_volume_id=VOLUME, start_sector=2048, sectors=4096)
        self.mount = dict(version=3, scope='LINUX_PARSER_STATE_MOUNT', runtime=self.runtime(21, 100, 40),
                          state_path='/state/xone', mount_path='/state', mount_id=30, mount_namespace=11,
                          device_major=259, device_minor=2, filesystem='ext4', observation_unix_ns=[wall(39), wall(42)],
                          container_id='a' * 64, chain_key=CHAIN, kv_lock_inode=111, kv_lock_kind='FLOCK',
                          ebs_nvme_volume_id=VOLUME)
        self.kernel_message = b'I/O error, dev nvme1n1, sector 3000 op 0x1:(WRITE) flags 0x800 phys_seg 1 prio class 0'
        self.kernel_priority = 3
        self.held_device = None

    def native(self, scope):
        return dict(version=1, scope=scope, event_id=EVENT, nonce=NONCE, boot_id=BOOT)

    def runtime(self, pid, birth, at):
        role = 'go-parser'
        artifact = self.candidate['artifacts'][role]
        return dict(version=1, scope=SCOPE, manifest_sha256=MANIFEST, source_commit=self.candidate['source']['commit'],
                    role=role, executable={key: artifact[key] for key in ('sha256', 'size_bytes')},
                    machine=self.candidate['build']['platform']['machine'],
                    process=dict(pid=pid, boot_id=BOOT, start_ticks=birth, network_namespace=11, pid_namespace=12,
                                 namespace_pid=pid, socket_inode=100 + pid),
                    listener=dict(address=PEER['tls_peer_ip'], port=PEER['tls_peer_port']),
                    observation_unix_ns=[wall(at), wall(at + 1)])

    def put(self, name, value):
        raw = json.dumps(value).encode()
        (self.root / name).write_bytes(raw)
        return dict(path=name, sha256=sha256(raw).hexdigest())

    @staticmethod
    def clocked(start, end):
        return dict(observation_unix_ns=[wall(start), wall(end)], monotonic_ns=[monotonic(start), monotonic(end)])

    def approve(self, mode, include_fault):
        fault = None
        if include_fault and mode == 'process_exit':
            fault = {'exit': self.put('pidfd.json', self.exit)}
            self.capture['event']['receipt']['fault_evidence_sha256'] = fault['exit']['sha256']
        if include_fault and mode == 'local_disk_fault':
            mount_pin = self.put('mount.json', self.mount)
            self.release['placement']['mount_sha256'] = {'old': mount_pin['sha256']}
            def disk(name, start, end, device):
                return self.put(name, dict(self.native(DISK_SCOPE), **self.clocked(start, end),
                                           mount_sha256=mount_pin['sha256'], device=device))
            record = f'{self.kernel_priority},42,{monotonic(190) // 1000},-;'.encode() + self.kernel_message + b'\n'
            kernel = self.put('kernel.json', dict(
                self.native(KMSG_SCOPE), **self.clocked(210, 220), mount_sha256=mount_pin['sha256'],
                records_base64=[base64.b64encode(record).decode()],
            ))
            fault = dict(mount=mount_pin, kernel=kernel, before=disk('before.json', 130, 136, self.device),
                         held=disk('held.json', 360, 366, self.held_device or self.device))
            self.capture['event']['receipt']['fault_evidence_sha256'] = kernel['sha256']
        return self.put('approval.json', dict(
            version=1, scope=FAULT_SCOPES[mode][0], manifest_sha256=MANIFEST, capture_sha256=CAPTURE,
            event_id=EVENT, nonce=NONCE, chain_key=CHAIN, placement_approval_sha256='9' * 64,
            writer_journal_approval_sha256='6' * 64, observer_clock_uncertainty_ms=1, fault=fault,
        ))

    def verify(self, mode, *, include_fault=True):
        pin = self.approve(mode, include_fault)
        return verify_terminal_fault(
            self.root / pin['path'], pin['sha256'], mode=mode, capture=self.capture, parser_release=self.release,
            sides=self.sides, candidate=self.candidate, bindings=self.bindings, receipts=self.receipts,
            journal_units=self.units,
        )

    def test_terminal_pidfd_requires_a_different_process_on_old_boot(self):
        result = self.verify('process_exit')
        self.assertTrue(result['terminal_exit_verified'])
        self.assertEqual(result['capture_sha256'], CAPTURE)
        self.receipts['8' * 64] = self.receipts['7' * 64]
        with self.assertRaisesRegex(ValueError, 'PIDFD_IDENTITY'):
            self.verify('process_exit')

    def test_terminal_pidfd_cannot_substitute_hup_or_no_kernel_evidence(self):
        self.exit['poll_mask'] = select.POLLHUP
        with self.assertRaisesRegex(ValueError, 'PIDFD_EXIT_WINDOW'):
            self.verify('process_exit')
        self.assertEqual(self.verify('process_exit', include_fault=False)['verdict'], 'INCONCLUSIVE')

    def test_write_error_and_storage_continuity_require_original_partition_and_diskseq(self):
        result = self.verify('local_disk_fault')
        self.assertTrue(result['block_io_fault_verified'])
        self.assertEqual(result['native_operations'], ['WRITE'])
        self.held_device = dict(self.device, diskseq=self.device['diskseq'] + 1)
        with self.assertRaisesRegex(ValueError, 'BLOCK_DEVICE_CHANGED'):
            self.verify('local_disk_fault')
        self.held_device = None
        self.kernel_message = self.kernel_message.replace(b'sector 3000', b'sector 100')
        with self.assertRaisesRegex(ValueError, 'BLOCK_RECORDS'):
            self.verify('local_disk_fault')

    def test_userspace_log_and_non_io_event_cannot_qualify_a_disk_fault(self):
        self.kernel_priority = 11  # LOG_USER with the same syslog severity.
        with self.assertRaisesRegex(ValueError, 'BLOCK_RECORDS'):
            self.verify('local_disk_fault')
        self.kernel_priority = 3
        self.kernel_message = self.kernel_message.replace(b'I/O error', b'EFBIG file too large')
        with self.assertRaisesRegex(ValueError, 'BLOCK_RECORDS'):
            self.verify('local_disk_fault')
