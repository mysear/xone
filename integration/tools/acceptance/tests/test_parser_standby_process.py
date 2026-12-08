"""Verify durable standby following and lease takeover using normal Parser binaries."""
from contextlib import ExitStack, contextmanager
import copy
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
from threading import Thread
import time
import unittest


TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
from configuration import ROOT
from infrastructure import port
from parser_field_sampler import atomic_json
from r01_public_catalog_solana_process import archived_live_bank_inputs
from r01_public_catalog_solana_rebuild import VerificationError
from r01_r04_recovery_process import owner_cursor
from r04_solana_head_first_recovery import await_http
from r04_verified_recovery_process import stop
from reorg_smoke import Chain
from test_parser_field_process import FinalizedBankRPC
from test_parser_field_takeover_process import (
    go_owner_config, go_reference, owner_read, owner_ready, rpc_endpoint, rust_owner_config, rust_reference,
    signal_receipt, start_owner,
)
from tls_authority_fixture import TLSAuthorityFixture


def unavailable_rpc(stack):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            self.send_error(503)

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    Thread(target=server.serve_forever, daemon=True).start()
    return stack.enter_context(rpc_endpoint(server))


@contextmanager
def controlled_chain(family, infra, root, stack):
    identities = {'primary': infra.http_tls_fields('go'), 'standby': infra.http_tls_fields('rust')}
    if family == 'go':
        source = Chain()
        url = stack.enter_context(rpc_endpoint(source.provider(False)))
        configs = {role: go_owner_config(root / role, infra, url, f'standby-go-{role}', secure=True)
                   for role in identities}
        for role, identity in identities.items():
            configs[role]['api']['tls'] = identity

        def advance():
            source.head += 1
            return go_reference(source)
    else:
        inputs = stack.enter_context(archived_live_bank_inputs())
        source = FinalizedBankRPC('cpmm', **inputs)
        source.advance(1)
        url = stack.enter_context(rpc_endpoint(source.serve()))
        configs = {role: rust_owner_config(root / role, infra, url, f'standby-rust-{role}', source, identity)
                   for role, identity in identities.items()}
        chain_key = configs['primary']['chains'][0]['key']

        def advance():
            source.advance(1)
            return rust_reference(source, chain_key)
    for config in configs.values():
        config['logging']['level'] = 'debug'
    yield configs, advance


def digest_binary(path):
    with path.open('rb') as binary:
        return hashlib.file_digest(binary, 'sha256').hexdigest()


@contextmanager
def paused_owner(owner):
    process = owner['process']
    receipts = {'paused': signal_receipt(process, signal.SIGSTOP)}
    try:
        yield receipts
    finally:
        if process.poll() is None:
            receipts['restored'] = signal_receipt(process, signal.SIGCONT)


def recent_status_errors(path, chain_key):
    """Return only deduplicated event names and error codes from this one-chain process."""
    unique = {}
    if not path.is_file():
        return []
    with path.open('rb') as stream:
        stream.seek(max(0, path.stat().st_size - (64 << 10)))
        for line in stream.read(64 << 10).splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if not isinstance(row, dict):
                continue
            event, fields = row.get('event'), row.get('fields')
            if not isinstance(event, str) or not re.fullmatch(r'[a-z][a-z0-9_]{0,95}', event) or not isinstance(fields, dict):
                continue
            if fields.get('chain_key', chain_key) != chain_key:
                continue
            code = fields.get('error_code')
            if not isinstance(code, str) or not re.fullmatch(r'[A-Z][A-Z0-9_]{0,95}', code):
                continue
            unique.pop((event, code), None)
            unique[(event, code)] = dict(event=event, error_code=code)
    return list(unique.values())[-8:]


@unittest.skipUnless(os.environ.get('XONE_PARSER_STANDBY_PROCESS_TEST') == '1',
                     'set XONE_PARSER_STANDBY_PROCESS_TEST=1 to run both normal standby process cases')
class ParserStandbyProcessTests(unittest.TestCase):
    def start_observed(self, stack, binary, directory, config, ready, client):
        try:
            return start_owner(stack, binary, directory, config, ready=ready, client_tls=client)
        except VerificationError as error:
            chain, = config['chains']
            self.fail(f'{chain["key"]}:{error}; recent_status_errors={recent_status_errors(directory / "process.log", chain["key"])}')

    def await_ready_ref(self, owner, block, label, timeout=20):
        try:
            result = await_http(
                owner['process'], lambda: owner_read(owner, owner['status_path']),
                lambda response: owner_ready(owner, response) is True
                and response['body']['snapshot_ref']['block'] == block, time.monotonic() + timeout, label,
            )
        except VerificationError as error:
            self.fail(f'{error}; recent_status_errors={recent_status_errors(owner["log"], block["chain_key"])}')
        return result['snapshot_ref']

    def assert_fenced(self, owner, label):
        path = owner['status_path'].removesuffix('/status')
        status = owner_read(owner, owner['status_path'])
        self.assertIs(owner_ready(owner, status), False, f'{label} served or lacked a valid fence status')
        baseline = owner_read(owner, path + '/baseline')
        bootstrap = owner_read(owner, path + '/bootstrap')
        live = owner_read(owner, '/health/live')
        self.assertEqual((baseline['http_status'], bootstrap['http_status']), (503, 503), label)
        self.assertEqual(live['http_status'], 200, label)
        self.assertIs(live['body'].get('live'), True, label)
        return dict(live_http=200, status_http=status['http_status'], baseline_http=503, bootstrap_http=503)

    def await_standby_event(self, owner, name, expected, *, anchor_scan=False):
        deadline = time.monotonic() + 20
        seen = []
        with owner['log'].open('rb') as stream:
            while time.monotonic() < deadline:
                self.assertIsNone(owner['process'].poll(), f'{name}: standby exited')
                offset = stream.tell()
                line = stream.readline(64 << 10)
                if not line.endswith(b'\n'):
                    stream.seek(offset)
                    time.sleep(0.05)
                    continue
                try:
                    record = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(record, dict) or record.get('event') != name:
                    continue
                fields = record.get('fields', {})
                if fields.get('chain_key') != expected['chain_key']:
                    continue
                observed = {key: fields.get(key) for key in expected}
                seen.append({key: value for key, value in observed.items()
                             if key in ('journal_seq', 'writer_epoch', 'offset') and type(value) is int})
                if observed['journal_seq'] == expected['journal_seq']:
                    self.assertEqual(observed, expected, f'{name} disagreed with the owner checkpoint')
                    if anchor_scan:
                        begin = fields.get('scan_start')
                        self.assertIs(type(begin), int)
                        self.assertGreater(begin, 0)
                        self.assertLess(begin, expected['anchor_offset'])
                        observed['scan_start'] = begin
                    return observed
        self.fail(f'{name} missing {expected}, saw {seen[-5:]}; '
                  f'recent_status_errors={recent_status_errors(owner["log"], expected["chain_key"])}')

    def authority_cursor(self, owner, topic):
        return owner_cursor(owner['url'], owner['token'], chain=owner['chain']['key'], topic=topic,
                            context=owner['context'])

    def assert_same_scope(self, new, previous):
        for field in ('schema_version', 'owner_service', 'owner_assignment_version', 'scope_hash', 'adapter_set_hash',
                      'canonical_epoch'):
            self.assertEqual(new[field], previous[field], field)

    def commit_step(self, primary, topic, advance, previous, kind):
        expected_block = advance()
        reference = self.await_ready_ref(primary, expected_block, 'primary next block')
        self.assert_same_scope(reference, previous['reference'])
        self.assertEqual(reference['writer_epoch'], previous['reference']['writer_epoch'])
        generation = previous['reference']['online_generation']
        if kind == 'ONLINE_BASELINE_COMMIT':
            generation += 1
        self.assertEqual(reference['online_generation'], generation)
        self.assertEqual(reference['journal_seq'], previous['reference']['journal_seq'] + 1)
        offset = self.authority_cursor(primary, topic)
        self.assertGreater(offset, previous['offset'])
        expected = dict(chain_key=expected_block['chain_key'], journal_seq=reference['journal_seq'],
                        writer_epoch=reference['writer_epoch'], offset=offset, kind=kind)
        return dict(reference=reference, offset=offset, unit=expected)

    def follow_step(self, primary, standby, topic, advance, previous, kind):
        point = self.commit_step(primary, topic, advance, previous, kind)
        observed = self.await_standby_event(standby, 'standby_checkpoint_applied', point['unit'])
        fenced = self.assert_fenced(standby, 'standby after applying owner commit')
        return dict(reference=point['reference'], offset=point['offset'], applied=observed, standby_fence=fenced)

    def await_lease_expiry(self, infra, config, reference):
        chain_key = reference['block']['chain_key']
        holder = config['control']['instance_id']
        epoch = reference['writer_epoch']
        statement = ("SELECT expires_at <= clock_timestamp() FROM xone.chain_lease "
                     "WHERE chain_key = :'chain' AND holder = :'holder' AND writer_epoch = :'epoch'::bigint;\n")
        command = ['docker', 'exec', '-i', infra.pg, 'psql', '-XAt', '-U', 'postgres', '--set=ON_ERROR_STOP=1',
                   '--set=chain=' + chain_key, '--set=holder=' + holder, f'--set=epoch={epoch}']
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            observed = subprocess.run(command, input=statement, text=True, capture_output=True, timeout=4)
            self.assertEqual(observed.returncode, 0, 'isolated PostgreSQL lease observation failed')
            value = observed.stdout.strip()
            self.assertIn(value, ('f', 't'), 'expected the exact previous holder and epoch')
            if value == 't':
                return dict(chain_key=chain_key, writer_epoch=epoch, expired=True)
            time.sleep(0.25)
        self.fail(f'{chain_key} writer epoch {epoch} did not expire in controlled PostgreSQL')

    def assert_promoted(self, owner, expected_block, previous, topic):
        reference = self.await_ready_ref(owner, expected_block, 'standby promoted', timeout=30)
        self.assert_same_scope(reference, previous['reference'])
        self.assertGreaterEqual(reference['online_generation'], previous['reference']['online_generation'])
        self.assertGreater(reference['writer_epoch'], previous['reference']['writer_epoch'])
        self.assertGreater(reference['journal_seq'], previous['reference']['journal_seq'])
        offset = self.authority_cursor(owner, topic)
        self.assertGreater(offset, previous['offset'])
        return reference, offset

    def assert_recovered_fence(self, owner, label):
        self.assertIsNone(owner['process'].poll(), f'{label}: old owner must return alive')
        await_http(owner['process'], lambda: owner_read(owner, owner['status_path']),
                   lambda response: owner_ready(owner, response) is False,
                   time.monotonic() + 10, label)
        return self.assert_fenced(owner, label)

    def cold_fallback(self, family, binary, infra, root, stack, standby, config, previous, topic, advance, client):
        cold_config = copy.deepcopy(config)
        cold_state = root / 'cold-state'
        self.assertFalse(cold_state.exists())
        cold_config['state']['path'] = str(cold_state)
        cold_config['api']['listen'] = f'127.0.0.1:{port()}'
        cold_config['control']['instance_id'] = f'standby-{family}-cold'
        cold_config['journal']['kafka']['replica_id'] = f'standby-{family}-cold'

        def start_cold():
            lease = self.await_lease_expiry(infra, config, previous['reference'])
            expected_block = advance()
            cold = self.start_observed(stack, binary, root / 'cold-owner', cold_config, True, client)
            promoted, offset = self.assert_promoted(cold, expected_block, previous, topic)
            tail = self.await_standby_event(cold, 'standby_takeover_full_tail', dict(
                chain_key=previous['reference']['block']['chain_key'], journal_seq=previous['reference']['journal_seq'],
                offset=previous['offset'],
            ))
            return dict(empty_local_state=True, prior_lease=lease, recovered_tail=tail, promoted=promoted, offset=offset)

        # Preserve the exact committed tail while the lease expires. Shutdown
        # may append a scope revocation before the lease is released.
        with paused_owner(standby) as receipts:
            result = start_cold()
        result['previous_owner_fence'] = self.assert_recovered_fence(standby, 'resumed owner after cold fallback')
        return dict(**result, **receipts)

    def run_family(self, family, binary, infra, root):
        original_binary = digest_binary(binary)
        with ExitStack() as stack, controlled_chain(family, infra, root, stack) as (configs, advance):
            client = infra.http_tls_fields('router')
            primary = self.start_observed(stack, binary, root / 'primary', configs['primary'], True, client)
            initial_standby = dict(configs['standby'], chains=[
                dict(configs['standby']['chains'][0], rpc_urls=[unavailable_rpc(stack)]),
            ])
            standby = self.start_observed(stack, binary, root / 'standby', initial_standby, False, client)
            chain_key = primary['chain']['key']
            topic = configs['primary']['journal']['kafka']['topics'][chain_key]
            # The finalized Solana RPC owner publishes a new Bank baseline.
            # The EVM owner advances the existing generation with block commits.
            kind = 'BLOCK_COMMIT' if family == 'go' else 'ONLINE_BASELINE_COMMIT'
            initial = dict(reference=primary['status_before']['snapshot_ref'], offset=self.authority_cursor(primary, topic),
                           standby_fence=self.assert_fenced(standby, 'fresh standby'))
            first = self.follow_step(primary, standby, topic, advance, initial, kind)
            second = self.follow_step(primary, standby, topic, advance, first, kind)
            state = Path(configs['standby']['state']['path'])
            self.assertTrue(state.is_dir())

            stop(standby['process'])
            restarted = self.start_observed(stack, binary, root / 'standby-restarted', configs['standby'], False, client)
            self.assertNotEqual(standby['process'].pid, restarted['process'].pid)
            resumed = self.await_standby_event(restarted, 'standby_checkpoint_resumed', second['applied'])
            restarted_fence = self.assert_fenced(restarted, 'standby restart with reverified cursor')
            self.assertEqual(self.await_ready_ref(primary, second['reference']['block'], 'primary during standby restart'),
                             second['reference'])
            third = self.follow_step(primary, restarted, topic, advance, second, kind)
            stop(restarted['process'])
            # The standby cannot mirror this additional complete Unit while its process is stopped.
            suffix = self.commit_step(primary, topic, advance, third, kind)

            with paused_owner(primary) as receipts:
                lease = self.await_lease_expiry(infra, configs['primary'], suffix['reference'])
                expected_block = advance()
                promoted_owner = self.start_observed(stack, binary, root / 'standby-promoted', configs['standby'], True, client)
                promoted, promoted_offset = self.assert_promoted(promoted_owner, expected_block, suffix, topic)
                anchor = self.await_standby_event(promoted_owner, 'standby_takeover_anchor_verified', dict(
                    chain_key=chain_key, anchor_offset=third['offset'], journal_seq=suffix['reference']['journal_seq'],
                    offset=suffix['offset'],
                ), anchor_scan=True)
                promotion_observed_ns = time.monotonic_ns()
            restored_fence = self.assert_recovered_fence(primary, 'resumed old owner')
            self.assertEqual(self.await_ready_ref(promoted_owner, expected_block, 'new owner remains authoritative'), promoted)
            self.assertEqual(self.authority_cursor(promoted_owner, topic), promoted_offset)
            stop(primary['process'])
            cold = self.cold_fallback(family, binary, infra, root, stack, promoted_owner, configs['standby'],
                                      dict(reference=promoted, offset=promoted_offset), topic, advance, client)
        self.assertEqual(digest_binary(binary), original_binary)
        return dict(chain_key=chain_key, kafka_topic=topic, parser_binary_sha256=original_binary,
                    standby_rpc_unavailable_before_restart=True,
                    initial=initial, followed_before_restart=[first, second],
                    restart=dict(resumed=resumed, standby_fence=restarted_fence), followed_after_restart=third,
                    takeover=dict(prior_lease=lease, committed_suffix=suffix, anchor_verified=anchor,
                                  promoted=promoted, offset=promoted_offset,
                                  promotion_observed_monotonic_ns=promotion_observed_ns,
                                  old_owner_fence=restored_fence, **receipts), cold_fallback=cold)

    def test_go_and_rust_standbys_follow_restart_and_promote_over_mtls(self):
        paths = {'go': ('XONE_FIELD_GO_PARSER', 'chain-parser-go/bin/chain-parser-go'),
                 'rust': ('XONE_FIELD_RUST_PARSER', 'chain-parser-rust/target/debug/chain-parser-rust')}
        binaries = {family: Path(os.environ.get(variable, str(ROOT / default))).resolve()
                    for family, (variable, default) in paths.items()}
        for family, binary in binaries.items():
            self.assertTrue(binary.is_file() and os.access(binary, os.X_OK), f'normal {family} Parser unavailable: {binary}')
        with tempfile.TemporaryDirectory(prefix='xone-standby-follow-') as temporary, TLSAuthorityFixture(
            owner_http_tls=True, parser_standby=True,
        ) as infra:
            root = Path(temporary)
            cases = {}
            for family, binary in binaries.items():
                with self.subTest(family=family):
                    cases[family] = self.run_family(family, binary, infra, root / family)
        if cases.keys() != binaries.keys():
            return
        report = dict(version=1, scope='LOCAL_CONTROLLED_PARSER_STANDBY_MTLS', verdict='PASS', cases=cases)
        artifact_root = os.environ.get('XONE_FIELD_ARTIFACTS')
        if artifact_root:
            destination = Path(artifact_root) / 'standby-follow'
            destination.mkdir(mode=0o700, parents=True)
            atomic_json(destination / 'report.json', report)
        print(json.dumps(report, separators=(',', ':')))


if __name__ == '__main__':
    unittest.main()
