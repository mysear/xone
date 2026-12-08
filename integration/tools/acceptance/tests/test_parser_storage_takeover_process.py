"""Run Linux Go owner takeover after a native EFBIG against real TLS PG/Kafka."""

from contextlib import ExitStack
import io
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from urllib.parse import urlencode


TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
from configuration import ROOT
from parser_build_manifest import file_identity
from parser_field_journal import interval_units
from parser_storage_receipt import capture_storage
from parser_tls_process import origin, tls_context
from r04_solana_head_first_recovery import await_http
from test_parser_build_manifest import manifest
from test_parser_field_process import fixture_endpoint
import test_parser_field_takeover_process as takeover_fixture
from test_parser_field_takeover_process import CHAIN, TOPIC, checkpoint_config, go_owner_config, go_reference, owner_read, owner_ready, sha256
from test_parser_runtime_receipt import artifact
from test_parser_storage_fault_process import DiskFaultChain, active_wal, constrain_file_size, is_private_tmpfs, live_go_parser
from tls_authority_fixture import PG_ROLES, TLSAuthorityFixture


DEFAULT_PYTHON_IMAGE = 'python:3.11-slim-bookworm'
ASSETS = Path('/takeover-input')
EVIDENCE = Path('/takeover-evidence')
WORKER = Path('/workspace/integration/tools/acceptance/tests/test_parser_storage_takeover_process.py')


def docker(*arguments, timeout=30, check=True):
    return subprocess.run(['docker', *map(str, arguments)], capture_output=True, text=True, timeout=timeout, check=check)


def capture_with_clock_retry(capture, *args, **kwargs):
    # A VM wall clock can step during a sample. Repeat the observation with
    # unchanged strict bounds while the fixture holds the source head fixed.
    for attempt in (1, 2):
        try:
            return capture(*args, **kwargs)
        except takeover_fixture.WriterObservationClockError as error:
            path = error.path
            path.rename(path.with_name(f'{path.stem}.clock-retry-{attempt}{path.suffix}'))
        except ValueError as error:
            if str(error) != 'PARSER_STORAGE_CLOCK':
                raise
    return capture(*args, **kwargs)


def archive_private(stream, path, content):
    data = content.encode() if isinstance(content, str) else content
    entry = tarfile.TarInfo(str(path).lstrip('/'))
    entry.mode, entry.size = 0o600, len(data)
    stream.addfile(entry, io.BytesIO(data))


def copy_worker_inputs(container, authority, binaries):
    # Send only the controlled client credentials over Docker's archive API.
    # No bind mount or Docker socket is exposed to the Linux worker.
    with subprocess.Popen(['docker', 'cp', '-', f'{container}:/'], stdin=subprocess.PIPE,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as process:
        try:
            with tarfile.open(fileobj=process.stdin, mode='w|', format=tarfile.PAX_FORMAT) as stream:
                sources = list(TOOLS.glob('*.py')) + list(TESTS.glob('*.py'))
                sources.extend((ROOT / 'chain-parser-go/config/config-test.yaml',
                                ROOT / 'integration/test/contracts/receipt-root-fixtures.json'))
                for source in sources:
                    stream.add(source, arcname=f'workspace/{source.relative_to(ROOT)}')
                for role, path in binaries.items():
                    stream.add(path, arcname=f'{str(ASSETS).lstrip("/")}/{role}')
                for name in ('ca.pem', 'go.pem', 'go.key'):
                    archive_private(stream, ASSETS / name, (authority.directory / name).read_bytes())
                for name in ('go-http', 'rust-http', 'router-http'):
                    for extension in ('pem', 'key'):
                        filename = f'{name}.{extension}'
                        archive_private(stream, ASSETS / filename, (authority.http_directory / filename).read_bytes())
                parameters = urlencode(dict(sslmode='verify-full', sslrootcert=str(ASSETS / 'ca.pem'),
                                            sslcert=str(ASSETS / 'go.pem'), sslkey=str(ASSETS / 'go.key')))
                dsn = f'postgresql://{PG_ROLES["go"]}@localhost:{authority.pg_port}/postgres?{parameters}'
                archive_private(stream, ASSETS / 'postgres-dsn', dsn + '\n')
                archive_private(stream, ASSETS / 'authority.json', json.dumps({'broker': authority.broker}))
        finally:
            process.stdin.close()
        if process.wait(timeout=35) != 0:
            raise RuntimeError('copying the isolated Linux worker inputs failed')


@unittest.skipUnless(os.environ.get('XONE_STORAGE_TAKEOVER_TEST') == '1', 'opt in to the Linux Docker takeover fixture')
class StorageTakeoverHostTests(unittest.TestCase):
    def test_live_efbig_fences_old_writer_and_standby_continues_on_linux(self):
        candidate = Path(os.environ['XONE_STORAGE_TAKEOVER_CANDIDATE_DIR']).resolve(strict=True)
        binaries = {}
        for role in ('chain-parser-go', 'source-evidence'):
            names = (f'{role}-linux', role, 'chain-parser') if role == 'chain-parser-go' else (f'{role}-linux', role)
            path = next((candidate / name for name in names if (candidate / name).is_file()), None)
            self.assertIsNotNone(path, f'missing Linux candidate for {role}')
            self.assertTrue(os.access(path, os.X_OK), f'Linux candidate is not executable: {role}')
            binaries[role] = path
        output = Path(os.environ.get('XONE_STORAGE_TAKEOVER_OUTPUT', str(candidate / 'live-storage-takeover')))
        output.mkdir(mode=0o700)
        image = os.environ.get('XONE_STORAGE_TAKEOVER_PYTHON_IMAGE', DEFAULT_PYTHON_IMAGE)
        interpreter = os.environ.get('XONE_STORAGE_TAKEOVER_PYTHON', '/usr/local/bin/python')
        with TLSAuthorityFixture(owner_http_tls=True) as authority:
            container = docker('create', '--pull=never', '--network', 'host', '--user', '0:0', '--cap-drop=ALL',
                               '--tmpfs', '/runtime:rw,nosuid,nodev,size=64m', '--entrypoint', interpreter,
                               image, '-B', WORKER, '--worker').stdout.strip()
            try:
                copy_worker_inputs(container, authority, binaries)
                result = docker('start', '-a', container, timeout=105, check=False)
                (output / 'worker.log').write_text(result.stdout + result.stderr)
                copied = docker('cp', f'{container}:{EVIDENCE}/.', output, check=False)
                self.assertEqual(result.returncode, 0, (result.stdout + result.stderr)[-4300:])
                self.assertEqual(copied.returncode, 0, 'Linux worker did not retain raw evidence')
                summary = json.loads((output / 'summary.json').read_bytes())
                self.assertEqual(summary['verdict'], 'PASS')
            finally:
                docker('rm', '-f', container, check=False)


class CopiedAuthority:
    def __init__(self):
        self.broker = json.loads((ASSETS / 'authority.json').read_bytes())['broker']

    def control_fields(self, _role):
        return dict(backend='postgres', dsn_file=str(ASSETS / 'postgres-dsn'), allow_plaintext_development=False)

    def kafka_fields(self, _role):
        return dict(brokers=[self.broker], topics={CHAIN: TOPIC}, security_protocol='SSL',
                    allow_plaintext_development=False, tls_ca_file=str(ASSETS / 'ca.pem'),
                    tls_cert_file=str(ASSETS / 'go.pem'), tls_key_file=str(ASSETS / 'go.key'))

    def http_fields(self, name):
        return dict(ca_file=str(ASSETS / 'ca.pem'), cert_file=str(ASSETS / f'{name}-http.pem'),
                    key_file=str(ASSETS / f'{name}-http.key'))


class StorageTakeoverWorker:
    def __init__(self, checks):
        self.checks = checks
        self.binary = ASSETS / 'chain-parser-go'
        self.observer = ASSETS / 'source-evidence'
        self.authority = CopiedAuthority()
        self.tls = self.authority.http_fields('router')
        self.candidate = manifest()
        self.candidate['build']['rust_profile'] = 'release'
        self.candidate['build']['platform']['machine'] = platform.machine()
        self.candidate['artifacts']['go-parser'].update(file_identity(self.binary))
        self.manifest_pin = artifact(EVIDENCE / 'controlled-manifest.json', self.candidate)

    def start(self, stack, directory, config, *, file_size_fault=False):
        token = config['api']['auth_token']
        process, faults, diagnostics = stack.enter_context(live_go_parser(self.binary, directory, config, token,
                                                                          file_size_fault=file_size_fault))
        return dict(process=process, faults=faults, diagnostics=diagnostics, url=origin(config), token=token,
                    status_path=f'/internal/chains/{CHAIN}/status', client_tls=self.tls, context=tls_context(self.tls),
                    control=config['control'], journal=config['journal'], chain=config['chains'][0])

    def wait_owner(self, owner, reference=None, *, timeout=25):
        def ready(response):
            qualified = owner_ready(owner, response)
            if reference is None:
                return qualified is False
            return qualified is True and response['body']['snapshot_ref']['block'] == reference

        return await_http(owner['process'], lambda: owner_read(owner, owner['status_path']), ready,
                          time.monotonic() + timeout, 'isolated Linux owner checkpoint')

    def read_fence(self, owner, *, exited=False):
        prefix = f'/internal/chains/{CHAIN}/'
        results = {}
        for name in ('status', 'baseline', 'bootstrap'):
            response = owner_read(owner, prefix + name)
            results[name] = dict(http_status=response.get('http_status'), body_sha256=response.get('body_sha256'),
                                 ready=response.get('body', {}).get('ready'))
        if exited:
            self.checks.assertTrue(all(row['http_status'] is None for row in results.values()))
        else:
            self.checks.assertIs(results['status']['ready'], False)
            self.checks.assertEqual(results['baseline']['http_status'], 503)
            self.checks.assertEqual(results['bootstrap']['http_status'], 503)
        return results

    def read_serving(self, owner, reference):
        prefix = f'/internal/chains/{CHAIN}/'
        baseline = owner_read(owner, prefix + 'baseline')
        bootstrap = owner_read(owner, prefix + 'bootstrap')
        self.checks.assertEqual((baseline.get('http_status'), baseline.get('body', {}).get('reference')),
                                (200, reference))
        self.checks.assertEqual((bootstrap.get('http_status'), bootstrap.get('content_type')),
                                (200, 'application/x-protobuf'))
        return dict(baseline_reference=reference, baseline_body_sha256=baseline['body_sha256'],
                    bootstrap_body_sha256=bootstrap['body_sha256'])

    def checkpoint(self, private, label, owner, reference, *, topic_id=None, require_tip=False):
        config = checkpoint_config(owner)
        if topic_id:
            config['kafka']['expected_topic_id'] = topic_id
        conf, ref = private / f'{label}-config.json', private / f'{label}-reference.json'
        artifact(conf, config)
        artifact(ref, reference)
        path = EVIDENCE / f'{label}-writer-checkpoint.json'
        flags = ('--require-tail-tip',) if require_tip else ()
        raw = capture_with_clock_retry(self.checks.read_writer_observation, self.observer, 'checkpoint',
                                       path, '--config', str(conf), '--reference', str(ref), *flags)['report']
        self.checks.assertEqual(raw['version'], 2 if require_tip else 1)
        self.checks.assertEqual(raw['reference'], reference)
        self.checks.assertEqual(raw['holder_sha256'], sha256(owner['control']['instance_id'].encode()))
        if topic_id:
            self.checks.assertEqual(raw['topic_id'], topic_id)
        self.checks.assertEqual(raw['topic_sha256'], sha256(TOPIC.encode()))
        return dict(path=path, config=conf, raw=raw)

    def receipt(self, label, owner, config):
        address, port = config['api']['listen'].rsplit(':', 1)
        point = capture_with_clock_retry(capture_storage, self.candidate, self.manifest_pin, 'go-parser',
                                         owner['process'].pid, address, int(port), config['state']['path'], chain_key=CHAIN)
        self.checks.assertEqual((point['version'], point['mount_path'], point['kv_lock_kind']), (2, '/runtime', 'POSIX'))
        artifact(EVIDENCE / f'{label}-storage.json', point)
        return point

    def fault(self, owner, config, chain, report):
        process = owner['process']
        wal = active_wal(process, config['state']['path'])
        self.checks.assertGreater(wal['logical_bytes'], 0)
        self.checks.assertEqual(wal['fd_position'], wal['logical_bytes'])
        report['old_active_wal'] = wal
        with constrain_file_size(process, wal['logical_bytes'], report):
            self.checks.assertEqual(active_wal(process, config['state']['path']), wal)
            report['advanced_monotonic_ns'] = time.monotonic_ns()
            chain.failed_window_start = chain.head + 1
            chain.head += 2
            try:
                process.wait(timeout=12)
            except subprocess.TimeoutExpired:
                self.checks.fail('old owner did not exit on the native WAL write failure')
            deadline = time.monotonic() + 2
            while not owner['faults'] and time.monotonic() < deadline:
                time.sleep(0.01)
            report['old_fault_diagnostics'] = list(owner['diagnostics'])
            self.checks.assertEqual(process.returncode, 1)
            self.checks.assertTrue(owner['faults'], 'missing typed active WAL commit EFBIG')
            native = owner['faults'][0]
            self.checks.assertIsNotNone(chain.first_fault_block_rpc)
            self.checks.assertLessEqual(chain.first_fault_block_rpc['monotonic_ns'], native['monotonic_ns'])
            report['native_fault'] = native
            report['old_fault_rpc'] = chain.first_fault_block_rpc
            report['old_exit_status'] = process.returncode
            report['old_reads_after_exit'] = self.read_fence(owner, exited=True)
        return go_reference(chain)

    def run(self, report):
        self.checks.assertTrue(is_private_tmpfs())
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir='/runtime')))
            first_chain, promoted_chain = DiskFaultChain(), DiskFaultChain()
            promoted_chain.timestamp = first_chain.timestamp
            promoted_chain.head = first_chain.head - 1
            configs, owners = {}, {}
            for role, chain, http_role in (('old', first_chain, 'go'), ('new', promoted_chain, 'rust')):
                source = stack.enter_context(fixture_endpoint(chain.provider(False)))
                witness = stack.enter_context(fixture_endpoint(chain.provider(True)))
                config = go_owner_config(root / role, self.authority, source, f'storage-takeover-{role}', secure=True)
                config['chains'][0]['rpc_urls'] = [source, witness]
                config['api']['tls'] = self.authority.http_fields(http_role)
                configs[role] = config
                owners[role] = self.start(stack, root / role, config, file_size_fault=role == 'old')
                reference = go_reference(chain) if role == 'old' else None
                status = self.wait_owner(owners[role], reference)
                artifact(EVIDENCE / f'{role}-initial-status.json', status)
                if role == 'old':
                    old_ref = status['snapshot_ref']
            old, new = (owners[role] for role in ('old', 'new'))
            report['standby_reads_before_fault'] = self.read_fence(new)
            old_mount = self.receipt('old', old, configs['old'])
            points = {'old': self.checkpoint(root, 'old', old, old_ref)}
            topic_id = points['old']['raw']['topic_id']
            target = self.fault(old, configs['old'], first_chain, report)
            deadline = time.monotonic() + 30
            rejection = None
            while rejection is None and time.monotonic() < deadline and new['process'].poll() is None:
                for line in list(new['diagnostics']):
                    if 'FINALIZED_BASELINE_BEHIND' not in line:
                        continue
                    event = json.loads(line)
                    fields = event.get('fields', {})
                    if (event.get('event') == 'chain_sync_failed' and fields.get('chain_key') == CHAIN
                            and fields.get('error_code') == 'FINALIZED_BASELINE_BEHIND'):
                        rejection = event
                        break
                if rejection is None:
                    time.sleep(0.02)
            self.checks.assertIsNotNone(rejection, 'standby never rejected the stale finalized head')
            report['stale_takeover_rejected'] = dict(candidate=go_reference(promoted_chain),
                                                    last_committed=old_ref, diagnostic=rejection,
                                                    reads=self.read_fence(new))
            promoted_chain.head = target['number_or_slot']
            ready = self.wait_owner(new, target, timeout=30)['snapshot_ref']
            report['first_new_ready_monotonic_ns'] = time.monotonic_ns()
            report['first_new_reference'] = ready
            report['first_new_serving'] = self.read_serving(new, ready)
            self.checks.assertGreater(ready['writer_epoch'], old_ref['writer_epoch'])
            self.checks.assertEqual(ready['journal_seq'], old_ref['journal_seq'] + 1)
            points['new'] = self.checkpoint(root, 'new', new, ready, topic_id=topic_id, require_tip=True)
            new_mount = self.receipt('new', new, configs['new'])
            self.checks.assertNotEqual(new_mount['kv_lock_inode'], old_mount['kv_lock_inode'])

            returned = self.start(stack, root / 'old', configs['old'])
            self.wait_owner(returned)
            report['old_reads_after_restart'] = self.read_fence(returned)
            returned_mount = self.receipt('returned', returned, configs['old'])
            self.checks.assertEqual(returned_mount['kv_lock_inode'], old_mount['kv_lock_inode'])
            self.checks.assertNotEqual(returned_mount['runtime']['process'], old_mount['runtime']['process'])
            points['recovered'] = self.checkpoint(root, 'recovered', new, ready, topic_id=topic_id, require_tip=True)

            promoted_chain.head += 1
            first_chain.head = promoted_chain.head
            continued = self.wait_owner(new, go_reference(promoted_chain))['snapshot_ref']
            report['continued_serving'] = self.read_serving(new, continued)
            self.checks.assertEqual(continued['writer_epoch'], ready['writer_epoch'])
            self.checks.assertEqual(continued['journal_seq'], ready['journal_seq'] + 1)
            points['continued'] = self.checkpoint(root, 'continued', new, continued, topic_id=topic_id, require_tip=True)
            report['old_reads_after_continuation'] = self.read_fence(returned)
            end = points['continued']
            interval = capture_with_clock_retry(
                self.checks.read_writer_observation, self.observer, 'journal',
                EVIDENCE / 'writer-journal-interval.json', '--config', str(end['config']),
                '--old-checkpoint', str(points['old']['path']), '--new-checkpoint', str(end['path']),
            )['report']
            pinned = {role: dict(point['raw'], evidence_sha256=sha256(point['path'].read_bytes()))
                      for role, point in points.items()}
            policy = dict(chain_key=CHAIN, scope_hash=old_ref['scope_hash'], adapter_set_hash=old_ref['adapter_set_hash'],
                          assignment_version=old_ref['owner_assignment_version'])
            units = interval_units(interval, pinned, policy)
            report.update(verdict='PASS', continued_reference=continued, committed_units=len(units),
                          previous_writer=old_ref['writer_epoch'], next_writer=ready['writer_epoch'],
                          parser_sha256=self.candidate['artifacts']['go-parser']['sha256'])


def worker():
    EVIDENCE.mkdir(mode=0o700)
    summary = dict(scope='LOCAL_CONTROLLED_LINUX_GO_EFBIG_OWNER_TAKEOVER', verdict='INCONCLUSIVE')
    try:
        StorageTakeoverWorker(takeover_fixture.ParserFieldTakeoverProcessTests()).run(summary)
    finally:
        artifact(EVIDENCE / 'summary.json', summary)
        print(json.dumps(summary), flush=True)


if __name__ == '__main__':
    if sys.argv[1:] == ['--worker']:
        worker()
    else:
        unittest.main()
