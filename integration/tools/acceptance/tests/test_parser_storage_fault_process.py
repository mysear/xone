"""Observe Go Parser storage faults on a disposable Linux mount."""

from collections import deque
from contextlib import contextmanager
import errno
import json
import os
from pathlib import Path
import platform
import re
import resource
import secrets
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from urllib.parse import urlsplit


TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
from configuration import ROOT, config_for, save_config
from parser_build_manifest import file_identity
from parser_storage_receipt import capture_storage
from parser_tls_process import origin
from r01_public_catalog_solana_process import read_http
from r04_solana_head_first_recovery import await_http
from r04_verified_recovery_process import stop
from reorg_smoke import Chain, GENESIS, POOL, TOKEN0, TOKEN1
from test_parser_build_manifest import manifest
from test_parser_field_process import fixture_endpoint, free_port
from test_parser_runtime_receipt import artifact


CHAIN = 'evm:31337'
MOUNT = Path('/runtime')
MIB = 1 << 20
ENOSPC = re.compile(r'no space left on device|\bENOSPC\b', re.IGNORECASE)


class DiskFaultChain(Chain):
    def __init__(self):
        super().__init__()
        self.failed_window_start = None
        self.first_fault_block_rpc = None

    def block(self, number, secondary=False):
        if (self.failed_window_start is not None and number >= self.failed_window_start
                and self.first_fault_block_rpc is None):
            self.first_fault_block_rpc = {'height': number, 'monotonic_ns': time.monotonic_ns()}
        return super().block(number, secondary)


def mount_bytes(path):
    usage = os.statvfs(path)
    return usage.f_blocks * usage.f_frsize, usage.f_bavail * usage.f_frsize


def is_private_tmpfs():
    with Path('/proc/self/mountinfo').open(encoding='utf-8', errors='surrogateescape') as stream:
        rows = [line.split() for line in stream]
    matching = [row for row in rows if row[4] == str(MOUNT)]
    return len(matching) == 1 and matching[0][matching[0].index('-') + 1] == 'tmpfs'


def fill_until_enospc(filler, capacity, *, refill=False):
    block = bytes(MIB)
    with filler.open('ab' if refill else 'xb', buffering=0) as stream:
        written = initial = os.fstat(stream.fileno()).st_size
        while written < capacity + len(block):
            try:
                amount = stream.write(block)
            except OSError as error:
                if error.errno != errno.ENOSPC:
                    raise
                return dict(errno=error.errno, bytes_written=written - initial, allocated_bytes=written,
                            monotonic_ns=time.monotonic_ns(),
                            free_bytes=mount_bytes(filler.parent)[1])
            if not amount:
                raise RuntimeError('tmpfs filler made no progress')
            written += amount
    raise RuntimeError('tmpfs did not return ENOSPC within its measured capacity')


@contextmanager
def controlled_config(root):
    chain = DiskFaultChain()
    with fixture_endpoint(chain.provider(False)) as rpc, fixture_endpoint(chain.provider(True)) as witness:
        token = secrets.token_urlsafe(32)
        config = config_for('chain-parser-go', root, token, free_port())
        config['chains'][0].update(genesis_hash=GENESIS, confirmation_tag='finalized', rpc_urls=[rpc, witness],
                                   pools=[dict(id=POOL, protocol='uniswap-v2', token0=TOKEN0, token1=TOKEN1,
                                               fee_numerator=3, fee_denominator=1000, program_id='', accounts=[])])
        config['history']['enabled'] = False
        yield chain, config, token


def active_wal(process, state_path):
    chain_directory = Path(state_path) / CHAIN.replace(':', '-')
    proc = Path(f'/proc/{process.pid}')
    writers = {}
    for descriptor in (proc / 'fd').iterdir():
        try:
            path = Path(os.readlink(descriptor))
            if not path.is_relative_to(chain_directory) or not re.fullmatch(r'[0-9]+\.log', path.name):
                continue
            fdinfo = dict(line.split(':', 1) for line in (proc / 'fdinfo' / descriptor.name).read_text().splitlines())
            flags = int(fdinfo['flags'], 8)
            if (flags & os.O_ACCMODE) not in (os.O_WRONLY, os.O_RDWR):
                continue
            info = descriptor.stat()
            actual = path.stat(follow_symlinks=False)
        except FileNotFoundError:
            continue
        if stat.S_ISREG(actual.st_mode) and (info.st_dev, info.st_ino) == (actual.st_dev, actual.st_ino):
            writers[path] = dict(path=str(path), inode=info.st_ino, logical_bytes=info.st_size,
                                 fd_position=int(fdinfo['pos']), allocated_bytes=info.st_blocks * 512)
    if len(writers) != 1:
        raise RuntimeError(f'expected one active writable Pebble WAL descriptor, found {len(writers)}')
    return next(iter(writers.values()))


@contextmanager
def constrain_file_size(process, limit, report):
    if process.poll() is not None:
        raise RuntimeError('the controlled Go Parser exited before applying the file size limit')
    old = resource.prlimit(process.pid, resource.RLIMIT_FSIZE)
    if old[0] != resource.RLIM_INFINITY and old[0] <= limit:
        raise RuntimeError('fixture requires an initial file size limit greater than the WAL size')
    limited = (limit, old[1])
    resource.prlimit(process.pid, resource.RLIMIT_FSIZE, limited)
    try:
        applied = resource.prlimit(process.pid, resource.RLIMIT_FSIZE)
        if applied != limited:
            raise RuntimeError('kernel did not apply the requested process file size limit')
        report['file_size_limit'] = dict(pid=process.pid, original=list(old), applied=list(applied),
                                         monotonic_ns=time.monotonic_ns())
        yield old
    finally:
        report['file_size_limit_restored_in_old_process'] = process.poll() is None
        if report['file_size_limit_restored_in_old_process']:
            resource.prlimit(process.pid, resource.RLIMIT_FSIZE, old)
            if resource.prlimit(process.pid, resource.RLIMIT_FSIZE) != old:
                raise RuntimeError('original file size limit was not restored on the controlled process')


@contextmanager
def live_go_parser(binary, root, config, token, *, file_size_fault=False):
    config_path = root / 'config-test.yaml'
    if not config_path.is_file():
        config_path = save_config(root, config)
    with subprocess.Popen([str(binary), '--config', str(config_path)], cwd=ROOT, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, errors='replace', bufsize=1) as process:
        faults = []
        diagnostics = deque(maxlen=10)

        def read_native_errors():
            for line in process.stdout:
                clean = line.rstrip().replace(token, '[redacted]')[:520]
                diagnostics.append(clean)
                if file_size_fault:
                    try:
                        event = json.loads(line)
                    except ValueError:
                        continue
                    if not isinstance(event, dict) or event.get('event') != 'state_store_fatal':
                        continue
                    fields = event.get('fields', {})
                    if (isinstance(fields, dict) and fields.get('error_code') == 'STATE_STORE_FATAL'
                            and fields.get('io_errno') == 'EFBIG' and fields.get('storage_operation') == 'commit'
                            and len(faults) < 8):
                        faults.append(dict(monotonic_ns=time.monotonic_ns(), event=event['event'],
                                           fields={key: fields[key] for key in ('error_code', 'io_errno', 'storage_operation')}))
                elif ENOSPC.search(line) and len(faults) < 8:
                    faults.append(dict(monotonic_ns=time.monotonic_ns(), line=clean))

        watcher = threading.Thread(target=read_native_errors, daemon=True)
        watcher.start()
        try:
            yield process, faults, diagnostics
        finally:
            stop(process)
            watcher.join(timeout=3)


def read_owner(url, token, route):
    response = read_http(f'{url}/internal/chains/{CHAIN}/{route}', token, timeout=0.5)
    body = response.get('body')
    body = body if isinstance(body, dict) else {}
    return dict(http_status=response['http_status'], ready=body.get('ready'),
                reference=body.get('snapshot_ref') or body.get('reference'),
                reason=body.get('reason_code') or body.get('reason') or body.get('error'))


def observe_failure(process, faults, chain, url, token, report):
    candidates = deque(maxlen=12)
    deadline = time.monotonic() + 12
    ready_after_failure = None
    outcome = 'INCONCLUSIVE_NO_FAIL_CLOSED_RESPONSE'
    while time.monotonic() < deadline:
        started = time.monotonic_ns()
        status = read_owner(url, token, 'status')
        baseline = read_owner(url, token, 'baseline')
        returncode = process.poll()
        _, free_bytes = mount_bytes(MOUNT)
        sample = dict(monotonic_ns=started, status=status, baseline=baseline, process_returncode=returncode,
                      free_bytes=free_bytes)
        candidates.append(sample)
        requested = chain.first_fault_block_rpc
        native = next((fault for fault in faults if requested and fault['monotonic_ns'] >= requested['monotonic_ns']), None)
        if native is not None and started >= native['monotonic_ns']:
            report['native_write_error'] = native
            if returncode is not None and status['http_status'] is None and baseline['http_status'] is None:
                outcome = ('PARSER_EXITED_AFTER_WRITE_FAILURE' if ready_after_failure is None
                           else 'PARSER_SERVED_AFTER_WRITE_FAILURE_THEN_EXITED')
                break
            if status['ready'] is False and status['http_status'] in (200, 503) and baseline['http_status'] == 503:
                outcome = ('PARSER_WITHDREW_AFTER_WRITE_FAILURE' if ready_after_failure is None
                           else 'PARSER_SERVED_AFTER_WRITE_FAILURE_THEN_WITHDREW')
                break
            if status['ready'] is True or baseline['http_status'] == 200:
                if ready_after_failure is None:
                    ready_after_failure = sample
                elif started >= ready_after_failure['monotonic_ns'] + 2_000_000_000:
                    outcome = 'PARSER_STILL_SERVING_AFTER_WRITE_FAILURE'
                    break
        elif (native is None and not faults and free_bytes == 0 and status['ready'] is True
              and baseline['http_status'] == 200 and status['reference'] == baseline['reference']
              and (status['reference'] or {}).get('block') == report['expected_head']):
            report['at_capacity_live_reference'] = status['reference']
            outcome = 'INCONCLUSIVE_DISK_FULL_BUT_LIVE_PROGRESS'
            break
        time.sleep(0.08)
    if 'native_write_error' not in report and 'at_capacity_live_reference' not in report:
        outcome = 'INCONCLUSIVE_NO_LINKED_NATIVE_WRITE_FAILURE'
    report.update(live_outcome=outcome, fault_block_rpc=chain.first_fault_block_rpc, observed_native_errors=list(faults),
                  first_ready_after_write_failure=ready_after_failure, observations=list(candidates))
    return outcome


def observe_full_restart(process, faults, url, token):
    samples = deque(maxlen=12)
    deadline = time.monotonic() + 12
    outcome = 'INCONCLUSIVE_NO_NATIVE_STARTUP_FAILURE'
    while time.monotonic() < deadline:
        started = time.monotonic_ns()
        status = read_owner(url, token, 'status')
        baseline = read_owner(url, token, 'baseline')
        returncode = process.poll()
        samples.append(dict(monotonic_ns=started, status=status, baseline=baseline, process_returncode=returncode))
        if status['ready'] is True or baseline['http_status'] == 200:
            outcome = 'PARSER_PUBLISHED_ON_FULL_RESTART'
            break
        if faults and started >= faults[0]['monotonic_ns']:
            if returncode is not None and status['http_status'] is None and baseline['http_status'] is None:
                outcome = 'PARSER_EXITED_AFTER_STARTUP_ENOSPC'
                break
            if status['ready'] is False and status['http_status'] in (200, 503) and baseline['http_status'] == 503:
                outcome = 'PARSER_REJECTED_READS_AFTER_STARTUP_ENOSPC'
                break
        time.sleep(0.08)
    return dict(outcome=outcome, native_errors=list(faults), samples=list(samples))


def observe_file_size_failure(process, faults, chain, url, token):
    samples = deque(maxlen=12)
    deadline = time.monotonic() + 12
    outcome = 'INCONCLUSIVE_NO_TYPED_ACTIVE_COMMIT_FAILURE'
    typed_fault = None
    while time.monotonic() < deadline:
        started = time.monotonic_ns()
        status, baseline, bootstrap = (read_owner(url, token, route) for route in ('status', 'baseline', 'bootstrap'))
        returncode = process.poll()
        samples.append(dict(monotonic_ns=started, status=status, baseline=baseline, bootstrap=bootstrap,
                            process_returncode=returncode))
        requested = chain.first_fault_block_rpc
        typed_fault = next((fault for fault in faults if requested and fault['monotonic_ns'] >= requested['monotonic_ns']),
                           None)
        if typed_fault is None or started < typed_fault['monotonic_ns']:
            if returncode == -signal.SIGXFSZ:
                outcome = 'INCONCLUSIVE_SIGXFSZ_WITHOUT_TYPED_EFBIG'
                break
        else:
            unavailable = all(row['http_status'] is None for row in (status, baseline, bootstrap))
            if returncode is not None and unavailable:
                outcome = 'PARSER_EXITED_AFTER_ACTIVE_COMMIT_EFBIG'
                break
            if status['ready'] is False and status['http_status'] in (200, 503) and all(
                    row['http_status'] == 503 for row in (baseline, bootstrap)):
                outcome = 'PARSER_WITHDREW_AFTER_ACTIVE_COMMIT_EFBIG'
                break
            if status['ready'] is True or any(row['http_status'] == 200 for row in (baseline, bootstrap)):
                outcome = 'PARSER_SERVED_AFTER_ACTIVE_COMMIT_EFBIG'
                break
            outcome = 'INCONCLUSIVE_NO_HTTP_FENCE_AFTER_ACTIVE_COMMIT_EFBIG'
        time.sleep(0.08)
    return dict(outcome=outcome, typed_fault=typed_fault, fault_block_rpc=chain.first_fault_block_rpc,
                observations=list(samples))


@unittest.skipUnless(platform.system() == 'Linux', 'requires a Linux /proc and resource.prlimit')
class ParserStorageFaultProcessTests(unittest.TestCase):
    def fixture_binary(self):
        executable = os.environ.get('XONE_STORAGE_FAULT_GO_PARSER')
        self.assertTrue(executable, 'set XONE_STORAGE_FAULT_GO_PARSER to a normal Linux Go Parser binary')
        binary = Path(executable).resolve(strict=True)
        self.assertTrue(is_private_tmpfs() and os.path.ismount(MOUNT) and not any(MOUNT.iterdir()),
                        'only use an empty private /runtime tmpfs mount')
        return binary

    @unittest.skipUnless(os.environ.get('XONE_PARSER_STORAGE_FAULT_TEST') == '1', 'opt in to the disk-full fixture')
    def test_go_parser_fences_when_disposable_kv_mount_cannot_accept_a_write(self):
        binary = self.fixture_binary()
        capacity, _ = mount_bytes(MOUNT)
        self.assertTrue(32 * MIB <= capacity <= 96 * MIB, 'fixture requires a 32–96 MiB private mount')
        report = dict(scope='LOCAL_CONTROLLED_LINUX_GO_PARSER_STORAGE_FAULT', capacity_bytes=capacity,
                      parser_executable=file_identity(binary), manifest_source='CONTROLLED_LOCAL_FIXTURE')
        try:
            self.exercise_disk_fault(binary, capacity, report)
        finally:
            print(json.dumps(report, sort_keys=True), flush=True)
        self.assertIn(report['outcome'], ('LIVE_ENOSPC_FENCED_AND_RECOVERED', 'STARTUP_ENOSPC_FENCED_AND_RECOVERED'))

    @unittest.skipUnless(os.environ.get('XONE_PARSER_FSIZE_FAULT_TEST') == '1', 'opt in to the active WAL EFBIG fixture')
    def test_go_parser_rejects_reads_after_active_wal_file_size_limit(self):
        binary = self.fixture_binary()
        report = dict(scope='LOCAL_CONTROLLED_LINUX_GO_PARSER_ACTIVE_WAL_EFBIG',
                      parser_executable=file_identity(binary), manifest_source='CONTROLLED_LOCAL_FIXTURE')
        try:
            self.exercise_file_size_fault(binary, report)
        finally:
            print(json.dumps(report, sort_keys=True), flush=True)
        self.assertEqual(report['outcome'], 'ACTIVE_WAL_EFBIG_FENCED_AND_RECOVERED')

    def exercise_file_size_fault(self, binary, report):
        with tempfile.TemporaryDirectory(prefix='xone-fsize-fault-', dir=MOUNT) as temporary:
            root = Path(temporary)
            with controlled_config(root) as (chain, config, token):
                url = origin(config)
                listen = urlsplit(url)
                state_path = config['state']['path']
                candidate, manifest_pin = self.fixture_candidate(root, report['parser_executable'])
                with live_go_parser(binary, root, config, token, file_size_fault=True) as (process, faults, diagnostics):
                    self.observe_healthy_store(process, chain, url, token, listen, state_path, candidate,
                                               manifest_pin, report)
                    report['bootstrap_before'] = read_owner(url, token, 'bootstrap')
                    wal = active_wal(process, state_path)
                    self.assertGreater(wal['logical_bytes'], 0)
                    self.assertEqual(wal['fd_position'], wal['logical_bytes'], 'the WAL is not appending at logical EOF')
                    report['wal_before'] = wal
                    with constrain_file_size(process, wal['logical_bytes'], report) as original_limit:
                        self.assertEqual(active_wal(process, state_path), wal)
                        self.advance_fault_window(chain, report, blocks=2)
                        report['active_fault'] = observe_file_size_failure(process, faults, chain, url, token)
                        report['active_fault']['diagnostics'] = list(diagnostics)
                    self.assertIn(report['active_fault']['outcome'], ('PARSER_EXITED_AFTER_ACTIVE_COMMIT_EFBIG',
                                                                     'PARSER_WITHDREW_AFTER_ACTIVE_COMMIT_EFBIG'))
                self.verify_same_volume_recovery(binary, root, config, token, url, listen, state_path,
                                                 candidate, manifest_pin, report, expected_file_size_limit=original_limit)
                report['outcome'] = 'ACTIVE_WAL_EFBIG_FENCED_AND_RECOVERED'

    def fixture_candidate(self, root, executable):
        candidate = manifest()
        candidate['build']['rust_profile'] = 'release'
        candidate['build']['platform']['machine'] = platform.machine()
        candidate['artifacts']['go-parser'].update(executable)
        return candidate, artifact(root / 'manifest.json', candidate)

    def exercise_disk_fault(self, binary, capacity, report):
        with tempfile.TemporaryDirectory(prefix='xone-storage-fault-', dir=MOUNT) as temporary:
            root = Path(temporary)
            with controlled_config(root) as (chain, config, token):
                url = origin(config)
                listen = urlsplit(url)
                state_path = config['state']['path']
                candidate, manifest_pin = self.fixture_candidate(root, report['parser_executable'])
                filler = root / 'private-enospc-filler'
                try:
                    outcome = self.exercise_live_parser(binary, root, config, token, url, listen, state_path,
                                                        candidate, manifest_pin, chain, filler, capacity, report)
                    if outcome == 'INCONCLUSIVE_DISK_FULL_BUT_LIVE_PROGRESS':
                        report['startup_allocation_fault'] = fill_until_enospc(filler, capacity, refill=True)
                        self.assertEqual(report['startup_allocation_fault']['free_bytes'], 0)
                        with live_go_parser(binary, root, config, token) as (process, faults, diagnostics):
                            report['full_restart'] = observe_full_restart(process, faults, url, token)
                            report['full_restart']['diagnostics'] = list(diagnostics)
                        self.assertIn(report['full_restart']['outcome'], ('PARSER_EXITED_AFTER_STARTUP_ENOSPC',
                                                                         'PARSER_REJECTED_READS_AFTER_STARTUP_ENOSPC'))
                    else:
                        self.assertIn(outcome, ('PARSER_EXITED_AFTER_WRITE_FAILURE', 'PARSER_WITHDREW_AFTER_WRITE_FAILURE'))
                finally:
                    filler.unlink(missing_ok=True)
                    report['free_bytes_after_filler_removed'] = mount_bytes(root)[1]

                self.assertGreater(report['free_bytes_after_filler_removed'], 0)
                self.verify_same_volume_recovery(binary, root, config, token, url, listen, state_path,
                                                 candidate, manifest_pin, report)
                report['outcome'] = ('STARTUP_ENOSPC_FENCED_AND_RECOVERED' if 'full_restart' in report
                                     else 'LIVE_ENOSPC_FENCED_AND_RECOVERED')

    def exercise_live_parser(self, binary, root, config, token, url, listen, state_path, candidate,
                             manifest_pin, chain, filler, capacity, report):
        with live_go_parser(binary, root, config, token) as (process, faults, _):
            self.observe_healthy_store(process, chain, url, token, listen, state_path, candidate, manifest_pin, report)
            empty = root / 'without-kv'
            empty.mkdir()
            with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_LOCK_PATH'):
                capture_storage(candidate, manifest_pin, 'go-parser', process.pid, listen.hostname,
                                listen.port, str(empty), chain_key=CHAIN)
            report['missing_kv_lock_rejected'] = True

            report['allocation_fault'] = fill_until_enospc(filler, capacity)
            self.assertEqual(report['allocation_fault']['free_bytes'], 0)
            # An allocated WAL page can still accept writes while the mount is full.
            self.advance_fault_window(chain, report, blocks=8)
            return observe_failure(process, faults, chain, url, token, report)

    def observe_healthy_store(self, process, chain, url, token, listen, state_path, candidate, manifest_pin, report):
        ready = await_http(process, lambda: read_http(f'{url}/internal/chains/{CHAIN}/status', token),
                           lambda response: response.get('http_status') == 200
                           and response.get('body', {}).get('ready') is True,
                           time.monotonic() + 20, 'normal Go Parser before storage fault')
        report['before_reference'] = ready['snapshot_ref']
        self.assertEqual(ready['snapshot_ref']['block']['number_or_slot'], chain.head)
        baseline = read_owner(url, token, 'baseline')
        self.assertEqual((baseline['http_status'], baseline['reference']), (200, ready['snapshot_ref']))

        receipt = capture_storage(candidate, manifest_pin, 'go-parser', process.pid, listen.hostname,
                                  listen.port, state_path, chain_key=CHAIN)
        report['storage_receipt'] = receipt
        self.assertEqual((receipt['version'], receipt['chain_key']), (2, CHAIN))
        self.assertEqual((receipt['filesystem'], receipt['mount_path']), ('tmpfs', str(MOUNT)))
        self.assertEqual(receipt['kv_lock_kind'], 'POSIX')
        self.assertGreater(receipt['kv_lock_inode'], 0)

    def advance_fault_window(self, chain, report, *, blocks):
        old_head = chain.head
        target = old_head + blocks
        native_head = Chain.block(chain, target)
        report['expected_head'] = dict(chain_key=CHAIN, number_or_slot=target, hash=native_head['hash'],
                                       parent_hash=native_head['parentHash'],
                                       timestamp_ms=int(native_head['timestamp'], 16) * 1000)
        report['advanced_monotonic_ns'] = time.monotonic_ns()
        chain.failed_window_start = old_head + 1
        chain.head = target

    def verify_same_volume_recovery(self, binary, root, config, token, url, listen, state_path,
                                    candidate, manifest_pin, report, *, expected_file_size_limit=None):
        expected = report['expected_head']
        started = time.monotonic_ns()
        with live_go_parser(binary, root, config, token) as (process, _, diagnostics):
            try:
                if expected_file_size_limit is not None:
                    restored = resource.prlimit(process.pid, resource.RLIMIT_FSIZE)
                    self.assertEqual(restored, expected_file_size_limit)
                    report['reopened_file_size_limit'] = list(restored)

                def ready_exact(probe):
                    body = probe.get('body') or {}
                    return (probe.get('http_status') == 200 and body.get('ready') is True
                            and body['snapshot_ref']['block'] == expected)

                ready = await_http(process, lambda: read_http(f'{url}/internal/chains/{CHAIN}/status', token),
                                   ready_exact, time.monotonic() + 20, 'Go Parser same-volume recovery')
                baseline = read_owner(url, token, 'baseline')
                self.assertEqual((baseline['http_status'], baseline['reference']), (200, ready['snapshot_ref']))
                recovered = capture_storage(candidate, manifest_pin, 'go-parser', process.pid, listen.hostname,
                                             listen.port, state_path, chain_key=CHAIN)
                initial = report['storage_receipt']
                for key in initial.keys() - {'runtime', 'observation_unix_ns'}:
                    self.assertEqual(recovered[key], initial[key], key)
                self.assertNotEqual(recovered['runtime']['process'], initial['runtime']['process'])
                report['same_volume_recovery'] = dict(started_monotonic_ns=started, ready_monotonic_ns=time.monotonic_ns(),
                                                       reference=ready['snapshot_ref'], storage_receipt=recovered)
            finally:
                if 'same_volume_recovery' not in report:
                    report['recovery_error'] = dict(process_returncode=process.poll(), diagnostics=list(diagnostics))


if __name__ == '__main__':
    unittest.main()
