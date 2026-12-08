"""Apply an ENOSPC fault to a normal Linux Go Parser in a disposable tmpfs."""

from collections import deque
from contextlib import contextmanager
import errno
import json
import os
from pathlib import Path
import platform
import re
import secrets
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
def live_go_parser(binary, root, config, token):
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
                if ENOSPC.search(line) and len(faults) < 8:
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


@unittest.skipUnless(platform.system() == 'Linux' and os.environ.get('XONE_PARSER_STORAGE_FAULT_TEST') == '1',
                     'requires opt-in Linux fixture with an empty disposable /runtime tmpfs')
class ParserStorageFaultProcessTests(unittest.TestCase):
    def test_go_parser_fences_when_disposable_kv_mount_cannot_accept_a_write(self):
        executable = os.environ.get('XONE_STORAGE_FAULT_GO_PARSER')
        self.assertTrue(executable, 'set XONE_STORAGE_FAULT_GO_PARSER to a normal Linux Go Parser binary')
        binary = Path(executable).resolve(strict=True)
        self.assertTrue(is_private_tmpfs() and os.path.ismount(MOUNT) and not any(MOUNT.iterdir()),
                        'only use an empty private /runtime tmpfs mount')
        capacity, _ = mount_bytes(MOUNT)
        self.assertTrue(32 * MIB <= capacity <= 96 * MIB, 'fixture requires a 32–96 MiB private mount')
        report = dict(scope='LOCAL_CONTROLLED_LINUX_GO_PARSER_STORAGE_FAULT', capacity_bytes=capacity,
                      parser_executable=file_identity(binary), manifest_source='CONTROLLED_LOCAL_FIXTURE')
        try:
            self.exercise_disk_fault(binary, capacity, report)
        finally:
            print(json.dumps(report, sort_keys=True), flush=True)
        self.assertIn(report['outcome'], ('LIVE_ENOSPC_FENCED_AND_RECOVERED', 'STARTUP_ENOSPC_FENCED_AND_RECOVERED'))

    def exercise_disk_fault(self, binary, capacity, report):
        with tempfile.TemporaryDirectory(prefix='xone-storage-fault-', dir=MOUNT) as temporary:
            root = Path(temporary)
            chain = DiskFaultChain()
            with fixture_endpoint(chain.provider(False)) as rpc, fixture_endpoint(chain.provider(True)) as witness:
                token = secrets.token_urlsafe(32)
                config = config_for('chain-parser-go', root, token, free_port())
                config['chains'][0].update(genesis_hash=GENESIS, confirmation_tag='finalized', rpc_urls=[rpc, witness],
                                           pools=[dict(id=POOL, protocol='uniswap-v2', token0=TOKEN0, token1=TOKEN1,
                                                       fee_numerator=3, fee_denominator=1000, program_id='', accounts=[])])
                config['history']['enabled'] = False
                url = origin(config)
                listen = urlsplit(url)
                state_path = config['state']['path']
                candidate = manifest()
                candidate['build']['rust_profile'] = 'release'
                candidate['build']['platform']['machine'] = platform.machine()
                candidate['artifacts']['go-parser'].update(report['parser_executable'])
                manifest_pin = artifact(root / 'manifest.json', candidate)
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
            ready = await_http(process, lambda: read_http(f'{url}/internal/chains/{CHAIN}/status', token),
                               lambda response: response.get('http_status') == 200
                               and response.get('body', {}).get('ready') is True,
                               time.monotonic() + 20, 'normal Go Parser before disk fault')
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
            empty = root / 'without-kv'
            empty.mkdir()
            with self.assertRaisesRegex(ValueError, 'PARSER_STORAGE_LOCK_PATH'):
                capture_storage(candidate, manifest_pin, 'go-parser', process.pid, listen.hostname,
                                listen.port, str(empty), chain_key=CHAIN)
            report['missing_kv_lock_rejected'] = True

            report['allocation_fault'] = fill_until_enospc(filler, capacity)
            self.assertEqual(report['allocation_fault']['free_bytes'], 0)
            # An allocated WAL page can still accept writes while the mount is full.
            old_head = chain.head
            target = old_head + 8
            native_head = Chain.block(chain, target)
            report['expected_head'] = dict(chain_key=CHAIN, number_or_slot=target, hash=native_head['hash'],
                                           parent_hash=native_head['parentHash'],
                                           timestamp_ms=int(native_head['timestamp'], 16) * 1000)
            report['advanced_monotonic_ns'] = time.monotonic_ns()
            chain.failed_window_start = old_head + 1
            chain.head = target
            return observe_failure(process, faults, chain, url, token, report)

    def verify_same_volume_recovery(self, binary, root, config, token, url, listen, state_path,
                                    candidate, manifest_pin, report):
        expected = report['expected_head']
        started = time.monotonic_ns()
        with live_go_parser(binary, root, config, token) as (process, _, diagnostics):
            try:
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
