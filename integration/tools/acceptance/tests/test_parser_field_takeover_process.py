"""Observe controlled takeovers between normal Go or Rust Parser processes."""
import base64
from contextlib import contextmanager, ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
from configuration import ROOT, config_for
from infrastructure import Infrastructure, port
from parser_field_evidence import owner_status
from parser_field_journal import interval_units
from parser_field_sampler import atomic_json
from parser_tls_process import origin, parser_config, tls_context, verified_http
from r01_r04_recovery_process import owner_cursor
from r01_public_catalog_solana_process import archived_live_bank_inputs, make_configs, read_http
from r04_solana_head_first_recovery import await_http, running
from r04_verified_recovery_process import stop
from reorg_smoke import Chain, GENESIS, POOL, TOKEN0, TOKEN1, await_condition
from test_parser_field_process import FinalizedBankRPC
from tls_authority_fixture import TLSAuthorityFixture


CHAIN = 'evm:31337'
TOPIC = 'canonical.evm-31337.v1'


@contextmanager
def rpc_endpoint(server):
    try:
        yield f'http://127.0.0.1:{server.server_port}'
    finally:
        try:
            server.shutdown()
        finally:
            server.server_close()


def go_owner_config(directory, infra, source, instance, *, secure=False):
    config = config_for('chain-parser-go', directory, secrets.token_urlsafe(32), port())
    config['history']['enabled'] = False
    config['startup']['max_baseline_age_ms'] = 120_000
    if secure:
        parser_config(config, infra, 'go')
    else:
        config['control'].update(backend='postgres', dsn_file=str(infra.dsnfile))
        config['journal']['kafka'].update(brokers=[infra.broker], topics={CHAIN: TOPIC})
    config['control'].update(
        instance_id=instance, lease_ttl_ms=12_000 if secure else 8000,
        renewal_ms=1000 if secure else 500, min_commit_remaining_ms=7000 if secure else 3000,
    )
    config['journal'].update(
        transport='kafka', source_urls=[], poll_interval_ms=100, request_timeout_ms=10000,
    )
    config['journal']['kafka'].update(
        replica_id=instance, transaction_timeout_ms=4000 if secure else 2000,
    )
    config['chains'][0].update(
        genesis_hash=GENESIS, confirmation_tag='finalized', auto_reorg_window=2, rpc_urls=[source],
        pools=[dict(id=POOL, protocol='uniswap-v2', token0=TOKEN0, token1=TOKEN1,
                    fee_numerator=3, fee_denominator=1000, program_id='', accounts=[])],
    )
    return config


def owner_read(owner, path, timeout=0.5):
    url = owner['url'] + path
    if owner['client_tls'] is not None:
        return verified_http(url, owner['token'], owner['context'])
    return read_http(url, owner['token'], timeout=timeout)


def owner_ready(owner, result):
    return owner_status({'status': result.get('http_status')}, result.get('body'),
                        owner['chain']['key'].startswith('solana:'))[0]


def start_owner(stack, binary, directory, config, *, ready, client_tls=None):
    chain, = config['chains']
    owner = dict(process=stack.enter_context(running(str(binary), directory, config)),
                 url=origin(config), token=config['api']['auth_token'], chain=chain,
                 status_path=f"/internal/chains/{chain['key']}/status", client_tls=client_tls,
                 context=tls_context(client_tls) if client_tls else None, log=directory / 'process.log',
                 control=config['control'], journal=config['journal'])
    owner['status_before'] = await_http(
        owner['process'], lambda: owner_read(owner, owner['status_path']),
        lambda result: owner_ready(owner, result) is ready,
        time.monotonic() + 25, directory.name,
    )
    return owner


def start_owners(stack, binary, root, configs, client_tls=None):
    return {role: start_owner(stack, binary, root / role, config, ready=role == 'old', client_tls=client_tls)
            for role, config in configs.items()}


def go_reference(chain):
    block = chain.block(chain.head)
    return dict(chain_key=CHAIN, number_or_slot=chain.head, hash=block['hash'],
                parent_hash=block['parentHash'], timestamp_ms=int(block['timestamp'], 16) * 1000)


def rust_reference(bank, chain_key):
    return dict(chain_key=chain_key, number_or_slot=bank.slot, hash=bank.block['blockhash'],
                parent_hash=bank.block['previousBlockhash'], timestamp_ms=bank.block['blockTime'] * 1000)


@contextmanager
def go_takeover_fixture(binary, root):
    secure = bool(os.environ.get('XONE_WRITER_CHECKPOINT_BIN'))
    infrastructure = TLSAuthorityFixture(owner_http_tls=True) if secure else Infrastructure(topics=(TOPIC,))
    with infrastructure as infra, ExitStack() as stack:
        chain = Chain()
        source = stack.enter_context(rpc_endpoint(chain.provider(False)))
        witness = stack.enter_context(rpc_endpoint(chain.provider(True)))
        configs = {role: go_owner_config(root / role, infra, source, f'field-{role}', secure=secure)
                   for role in ('old', 'new')}
        client_tls = None
        if secure:
            for config in configs.values():
                config['api']['tls'] = infra.http_tls_fields('go')
            client_tls = infra.http_tls_fields('router')

        def advance():
            chain.head = 102 if chain.head == 100 else chain.head + 1
            return go_reference(chain)

        yield advance, witness, start_owners(stack, binary, root, configs, client_tls)


def rust_owner_config(directory, infra, source, instance, bank, identity):
    parser = make_configs(bank, directory, source, port(), port(), secrets.token_urlsafe(32))['parser']
    parser_config(parser, infra, 'rust')
    parser['api']['tls'] = identity
    parser['control'].update(instance_id=instance, lease_ttl_ms=12_000, renewal_ms=1000, min_commit_remaining_ms=7000)
    parser['journal']['poll_interval_ms'] = 200
    parser['journal']['kafka'].update(replica_id=instance, transaction_timeout_ms=4000)
    return parser


class AdvancingFinalizedBankRPC(FinalizedBankRPC):
    def advance(self, slots):
        with self.lock:
            super().advance(slots)

    def dispatch(self, method, params):
        with self.lock:
            return super().dispatch(method, params)


@contextmanager
def rust_takeover_fixture(binary, root):
    with TLSAuthorityFixture(owner_http_tls=True) as infra, archived_live_bank_inputs() as inputs, ExitStack() as stack:
        rpc = AdvancingFinalizedBankRPC if os.environ.get('XONE_WRITER_CONTINUITY_TEST') == '1' else FinalizedBankRPC
        bank = rpc('cpmm', **inputs)
        bank.advance(1)
        source = stack.enter_context(rpc_endpoint(bank.serve()))
        witness = stack.enter_context(rpc_endpoint(bank.serve()))
        # Both fixture server profiles identify localhost and have different private keys.
        identities = {'old': infra.http_tls_fields('rust'), 'new': infra.http_tls_fields('go')}
        configs = {role: rust_owner_config(root / role, infra, source, f'field-rust-{role}', bank, identity)
                   for role, identity in identities.items()}
        chain_key = configs['old']['chains'][0]['key']

        def advance():
            bank.advance(1)
            return rust_reference(bank, chain_key)

        yield advance, witness, start_owners(stack, binary, root, configs, infra.http_tls_fields('router'))


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def write_evidence(path, value):
    atomic_json(path, value)
    return sha256(path.read_bytes())


def signal_receipt(process, action):
    started = time.monotonic_ns()
    process.send_signal(action)
    return dict(signal=action.name, pid=process.pid, started_monotonic_ns=started,
                finished_monotonic_ns=time.monotonic_ns())


def write_policies(root, owners, witness, sample_count, *, post_return_samples=0):
    old_ref = owners['old']['status_before']['snapshot_ref']
    side_policies = {}
    tokens = {}
    digests = {}
    for role, owner in owners.items():
        config = owner_read(owner, '/internal/config', timeout=2)
        if config['http_status'] != 200:
            raise RuntimeError(f'{role} Parser configuration is unavailable')
        identity = config['body']
        side_policies[role] = root / f'{role}-policy.json'
        digests[role] = write_evidence(side_policies[role], dict(
            version=1, scope='LOCAL_CONTROLLED', chain_key=owner['chain']['key'], genesis_hash=owner['chain']['genesis_hash'],
            confirmation_tag='finalized', parser_url_sha256=sha256(owner['url'].encode('utf-8')),
            witness_url_sha256=sha256(witness.encode('utf-8')), config_public_hash=identity['public_hash'],
            config_release=identity['release'], assignment_version=old_ref['owner_assignment_version'],
            scope_hash=old_ref['scope_hash'], adapter_set_hash=old_ref['adapter_set_hash'],
            sample_count=sample_count, interval_ms=250, max_sample_ms=500 if role == 'old' else 1000,
            max_state_age_ms=60_000, max_head_age_ms=60_000, max_block_lag=int(post_return_samples > 0),
            max_future_skew_ms=1000, clock_uncertainty_ms=5, min_qualified_samples=1,
        ))
        token = root / f'{role}-token'
        fd = os.open(token, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'w', encoding='utf-8') as stream:
            stream.write(owner['token'] + '\n')
        tokens[role] = token
    policy = root / 'policy.json'
    event_id = 'controlled-owner-stop-and-resume'
    takeover = dict(
        version=1, scope='LOCAL_CONTROLLED', event_id=event_id,
        old_policy_sha256=digests['old'], new_policy_sha256=digests['new'], max_takeover_ms=60_000,
    )
    if post_return_samples:
        takeover.update(version=2, post_return_samples=post_return_samples)
    digest = write_evidence(policy, takeover)
    args = ['--policy', str(policy), '--policy-sha256', digest,
            '--old-policy', str(side_policies['old']), '--new-policy', str(side_policies['new'])]
    return args, tokens, event_id


def parser_tls_arguments(owners):
    return [arg for role, owner in owners.items() if owner['client_tls'] is not None
            for field in ('ca_file', 'cert_file', 'key_file')
            for arg in (f'--{role}-parser-tls-{field.replace("_", "-")}', owner['client_tls'][field])]


def checkpoint_config(owner):
    journal, control = owner['journal'], owner['control']
    kafka = journal['kafka']
    transport = kafka['security_protocol']
    options = dict(brokers=kafka['brokers'], topic=kafka['topics'][owner['chain']['key']], security_protocol=transport,
                   max_payload_bytes=journal['max_payload_bytes'], max_tail_records=kafka['max_tail_records'])
    if transport == 'SSL':
        options.update({key: kafka[key] for key in ('tls_ca_file', 'tls_cert_file', 'tls_key_file')})
    return dict(version=1, postgres_dsn_file=control['dsn_file'], timeout_ms=3500,
                allow_plaintext_development=transport == 'PLAINTEXT' and control['allow_plaintext_development']
                and kafka['allow_plaintext_development'], kafka=options)


class WriterObservationClockError(AssertionError):
    def __init__(self, path, message):
        super().__init__(message)
        self.path = path


class ParserFieldTakeoverProcessTests(unittest.TestCase):
    @unittest.skipUnless(os.environ.get('XONE_PARSER_FIELD_TAKEOVER_TEST') == '1',
                         'set XONE_PARSER_FIELD_TAKEOVER_TEST=1 to run the local Go PG/Kafka takeover')
    def test_go_owner_takeover_collects_and_replays(self):
        self.assert_takeover(go_takeover_fixture, 'XONE_FIELD_GO_PARSER', 'chain-parser-go/bin/chain-parser-go',
                             'takeover', sample_count=32, standby_timeout=18)

    @unittest.skipUnless(os.environ.get('XONE_PARSER_FIELD_RUST_TAKEOVER_TEST') == '1',
                         'set XONE_PARSER_FIELD_RUST_TAKEOVER_TEST=1 to run the local Rust mTLS PG/Kafka takeover')
    def test_rust_owner_mtls_takeover_collects_and_replays(self):
        self.assert_takeover(rust_takeover_fixture, 'XONE_FIELD_RUST_PARSER', 'chain-parser-rust/target/debug/chain-parser-rust',
                             'takeover-rust', sample_count=44, standby_timeout=25)

    def read_writer_observation(self, observer, mode, output, *arguments):
        started_ns, started_unix_ms = time.monotonic_ns(), time.time_ns() // 1_000_000
        result = subprocess.run([str(observer), f'--observe-parser-{mode}', *arguments, '--out', str(output)],
                                capture_output=True, text=True, timeout=6, cwd=ROOT)
        finished_ns, finished_unix_ms = time.monotonic_ns(), time.time_ns() // 1_000_000
        # Connection diagnostics may contain configuration values. Expose only a stable evidence code.
        error = result.stderr.strip()
        self.assertEqual(result.returncode, 0, error if re.fullmatch(r'EVIDENCE_[A-Z0-9_]{1,96}', error)
                         else f'writer {mode} observer failed')
        report = json.loads(output.read_bytes())
        before, after = report['observation_unix_ms']
        if not started_unix_ms <= before <= after <= finished_unix_ms:
            raise WriterObservationClockError(
                output, f'writer {mode} clock: {started_unix_ms} <= {before} <= {after} <= {finished_unix_ms}')
        return dict(path=output, report=report, started_ns=started_ns, finished_ns=finished_ns)

    def observe_checkpoint(self, observer, root, role, owner, reference, *, expected_topic_id=None, tail_tip=False):
        config = checkpoint_config(owner)
        if expected_topic_id is not None:
            config['kafka']['expected_topic_id'] = expected_topic_id
        config_path = root / f'{role}-checkpoint-config.json'
        reference_path = root / f'{role}-checkpoint-reference.json'
        output = root / f'{role}-writer-checkpoint.json'
        atomic_json(config_path, config)
        atomic_json(reference_path, reference)

        tail_flags = ('--require-tail-tip',) if tail_tip else ()
        observation = self.read_writer_observation(observer, 'checkpoint', output, '--config', str(config_path),
                                                   '--reference', str(reference_path), *tail_flags)
        report = observation['report']
        self.assertEqual((report['version'], report['scope']), (2 if tail_tip else 1, 'PARSER_COMMITTED_CHECKPOINT'))
        self.assertEqual(report['reference'], reference)
        self.assertEqual(report['holder_sha256'], sha256(owner['control']['instance_id'].encode()))
        topic = config['kafka']['topic']
        self.assertEqual(report['topic_sha256'], sha256(topic.encode()))
        self.assertRegex(report['topic_id'], r'^[a-f0-9]{32}$')
        self.assertNotEqual(report['topic_id'], '0' * 32)
        self.assertEqual(report['partition'], 0)
        self.assertGreaterEqual(report['begin_offset'], 0)
        self.assertGreater(report['next_offset'], report['begin_offset'])
        self.assertEqual(report['next_offset'], owner_cursor(owner['url'], owner['token'], chain=owner['chain']['key'],
                                                             topic=topic, context=owner['context']))
        self.assertIn(report['unit_kind'], ('ONLINE_BASELINE_COMMIT', 'BLOCK_COMMIT', 'REORG_COMMIT'))
        self.assertRegex(report['unit_sha256'], r'^[a-f0-9]{64}$')
        return dict(observation, config_path=config_path)

    def assert_checkpoint_transition(self, old, new, *, fault):
        self.assertLessEqual(old['finished_ns'], fault['started_monotonic_ns'])
        self.assertLessEqual(fault['finished_monotonic_ns'], new['started_ns'])
        before, after = old['report'], new['report']
        self.assertEqual((before['topic_id'], before['topic_sha256']), (after['topic_id'], after['topic_sha256']))
        self.assertLessEqual(before['next_offset'], after['begin_offset'])
        self.assertNotEqual(before['holder_sha256'], after['holder_sha256'])
        self.assertNotEqual(before['unit_sha256'], after['unit_sha256'])

    def observe_journal_interval(self, observer, root, checkpoints, *, restored, old_return):
        old, new = (checkpoints[role] for role in ('old', 'new'))
        endpoint = checkpoints.get('continued', new)
        output = root / 'writer-journal-interval.json'
        interval = self.read_writer_observation(observer, 'journal', output, '--config', str(endpoint['config_path']),
                                                '--old-checkpoint', str(old['path']),
                                                '--new-checkpoint', str(endpoint['path']))
        report = interval['report']
        self.assertEqual((report['version'], report['scope']),
                         (endpoint['report']['version'], 'PARSER_COMMITTED_JOURNAL_INTERVAL'))
        self.assertLessEqual(restored['finished_monotonic_ns'], interval['started_ns'])
        last_old_response = max(wire['unix_ms'] for wire in old_return.values() if wire is not None)
        self.assertLessEqual(last_old_response, report['observation_unix_ms'][0])
        points = {role: dict(point['report'], evidence_sha256=sha256(point['path'].read_bytes()))
                  for role, point in checkpoints.items()}
        side = json.loads((root / 'old-policy.json').read_bytes())
        interval_units(report, points, side)

        partial = root / 'partial-checkpoint.json'
        atomic_json(partial, dict(new['report'], next_offset=new['report']['next_offset'] - 1))
        rejected = root / 'partial-journal-interval.json'
        result = subprocess.run([str(observer), '--observe-parser-journal', '--config', str(new['config_path']),
                                 '--old-checkpoint', str(old['path']), '--new-checkpoint', str(partial),
                                 '--out', str(rejected)], capture_output=True, text=True, timeout=6, cwd=ROOT)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('ANALYTICS_INCOMPLETE_UNIT', result.stderr)
        self.assertFalse(rejected.exists())
        return output

    def observe_writer_continuity(self, observer, root, owner, advance, first, *, collector, marker, arm, initial):
        def returned():
            if collector.poll() is not None:
                self.fail('collector exited before observing the returned old owner')
            return json.loads(marker.read_bytes()) if marker.is_file() else None

        qualified = await_condition(returned, 'no qualified new owner after the returned old owner', timeout=35)
        self.assertEqual(qualified, dict(arm, sample_index=qualified['sample_index']))
        available = owner_read(owner, owner['status_path'])
        self.assertTrue(owner_ready(owner, available))
        self.assertEqual(available['body']['snapshot_ref'], first)
        topic_id = initial['report']['topic_id']
        recovered = self.observe_checkpoint(observer, root, 'recovered', owner, first,
                                            expected_topic_id=topic_id, tail_tip=True)
        for key in ('holder_sha256', 'begin_offset', 'next_offset', 'unit_sha256'):
            self.assertEqual(recovered['report'][key], initial['report'][key])

        expected = advance()
        self.assertEqual(expected['number_or_slot'], first['block']['number_or_slot'] + 1)
        self.assertEqual(expected['parent_hash'], first['block']['hash'])
        continued = await_http(
            owner['process'], lambda: owner_read(owner, owner['status_path']),
            lambda value: owner_ready(owner, value) is True and value['body']['snapshot_ref']['block'] == expected,
            time.monotonic() + 10, 'new owner continued after old read rejection',
        )['snapshot_ref']
        for key in ('writer_epoch', 'canonical_epoch', 'owner_service', 'owner_assignment_version',
                    'scope_hash', 'adapter_set_hash'):
            self.assertEqual(continued[key], first[key])
        self.assertEqual(continued['journal_seq'], first['journal_seq'] + 1)
        solana = expected['chain_key'].startswith('solana:')
        self.assertEqual(continued['online_generation'], first['online_generation'] + int(solana))
        committed = self.observe_checkpoint(observer, root, 'continued', owner, continued,
                                            expected_topic_id=topic_id, tail_tip=True)
        self.assertEqual(committed['report']['unit_kind'], 'ONLINE_BASELINE_COMMIT' if solana else 'BLOCK_COMMIT')
        self.assertEqual(committed['report']['holder_sha256'], recovered['report']['holder_sha256'])
        self.assertGreaterEqual(committed['report']['begin_offset'], recovered['report']['next_offset'])
        self.assertNotEqual(committed['report']['unit_sha256'], recovered['report']['unit_sha256'])
        return {'recovered': recovered, 'continued': committed}

    def assert_takeover(self, fixture, variable, default, artifact_name, *, sample_count, standby_timeout):
        binary = Path(os.environ.get(variable, str(ROOT / default))).resolve()
        self.assertTrue(binary.is_file() and os.access(binary, os.X_OK), f'normal Parser unavailable: {binary}')
        observer_path = os.environ.get('XONE_WRITER_CHECKPOINT_BIN')
        observer = Path(observer_path).resolve() if observer_path else None
        continuity = os.environ.get('XONE_WRITER_CONTINUITY_TEST') == '1'
        post_return_samples = 24 if continuity else 0
        if continuity:
            self.assertIsNotNone(observer, 'writer continuity test requires XONE_WRITER_CHECKPOINT_BIN')
        if observer is not None:
            self.assertTrue(observer.is_file() and os.access(observer, os.X_OK), 'writer checkpoint observer unavailable')
            # Leave time for both checkpoint observations before the collector checks the returned old owner.
            sample_count += 32 + post_return_samples
        cli = [sys.executable, '-B', str(TOOLS / 'parser_field_takeover.py')]
        with tempfile.TemporaryDirectory(prefix='xone-field-takeover-') as temporary:
            root = Path(temporary)
            output = root / 'takeover'
            collector_log = root / 'collector.log'
            fault_receipt = root / 'fault-receipt.json'
            restoration_receipt = root / 'restoration-receipt.json'
            checkpoints = {}
            journal_interval = None
            returned_marker = output / 'returned-qualified.json' if continuity else None
            with fixture(binary, root) as (advance, witness, owners):
                command_args, tokens, event_id = write_policies(root, owners, witness, sample_count,
                                                                 post_return_samples=post_return_samples)
                old, new = owners['old'], owners['new']
                old_ref = old['status_before']['snapshot_ref']
                with collector_log.open('w', encoding='utf-8') as log:
                    collector = subprocess.Popen(
                        [*cli, 'collect', *command_args, '--old-parser-url', old['url'],
                         '--new-parser-url', new['url'], '--old-token-file', str(tokens['old']),
                         '--new-token-file', str(tokens['new']), '--witness-url', witness, '--output', str(output),
                         *parser_tls_arguments(owners)],
                        cwd=ROOT, stdout=log, stderr=subprocess.STDOUT,
                    )
                    try:
                        armed_path = output / 'armed.json'

                        def armed():
                            if collector.poll() is not None:
                                self.fail(f'collector exited before arming: {collector_log.read_text()[-3200:]}')
                            return json.loads(armed_path.read_bytes()) if armed_path.is_file() else None

                        arm = await_condition(armed, 'takeover collector did not arm', timeout=15)
                        self.assertEqual(set(arm), {'version', 'event_id', 'nonce'})
                        self.assertEqual(arm['version'], 1)
                        self.assertEqual(arm['event_id'], event_id)
                        old_process = old['process']
                        self.assertIsNone(old_process.poll())
                        if observer is not None:
                            checkpoints['old'] = self.observe_checkpoint(observer, root, 'old', old, old_ref)
                        restored = None
                        try:
                            receipt = signal_receipt(old_process, signal.SIGSTOP)
                            expected = advance()
                            receipt.update(version=1, event_id=event_id, nonce=arm['nonce'],
                                           controlled_head=expected['number_or_slot'])
                            fault_digest = write_evidence(fault_receipt, receipt)
                            atomic_json(output / 'fault-ack.json', dict(
                                version=1, event_id=event_id, nonce=arm['nonce'], fault_evidence_sha256=fault_digest,
                            ))
                            first = await_http(
                                new['process'], lambda: owner_read(new, new['status_path']),
                                lambda value: value.get('http_status') == 200
                                and value.get('body', {}).get('ready') is True,
                                time.monotonic() + standby_timeout, 'standby takeover',
                            )['snapshot_ref']
                            self.assertGreater(first['writer_epoch'], old_ref['writer_epoch'])
                            self.assertGreater(first['journal_seq'], old_ref['journal_seq'])
                            self.assertEqual(first['block'], expected)
                            if observer is not None:
                                topic_id = checkpoints['old']['report']['topic_id']
                                checkpoints['new'] = self.observe_checkpoint(observer, root, 'new', new, first,
                                                                             expected_topic_id=topic_id)
                                self.assert_checkpoint_transition(checkpoints['old'], checkpoints['new'], fault=receipt)
                        finally:
                            # Resume even if a capture assertion fails so normal cleanup can terminate the process.
                            if old_process.poll() is None:
                                restored = signal_receipt(old_process, signal.SIGCONT)
                                restored.update(version=1, event_id=event_id, nonce=arm['nonce'])
                                write_evidence(restoration_receipt, restored)
                        if checkpoints:
                            self.assertIsNotNone(restored)
                            self.assertLessEqual(checkpoints['new']['finished_ns'], restored['started_monotonic_ns'])
                        if continuity:
                            checkpoints.update(self.observe_writer_continuity(
                                observer, root, new, advance, first, collector=collector, marker=returned_marker,
                                arm=arm, initial=checkpoints['new'],
                            ))
                        result = collector.wait(timeout=35)
                        self.assertEqual(result, 0, collector_log.read_text()[-3200:])
                    finally:
                        stop(collector)

                if observer is not None:
                    self.assertIsNone(old_process.poll(), 'old owner must still be running after fencing')
                    self.assertTrue(json.loads((output / 'report.json').read_bytes())['old_read_rejection_verified'])
                    old_return = json.loads((output / 'capture.json').read_bytes())['old_return']
                    journal_interval = self.observe_journal_interval(observer, root, checkpoints,
                                                                     restored=restored, old_return=old_return)

            capture = output / 'capture.json'
            report = json.loads((output / 'report.json').read_bytes())
            self.assertEqual(report['scope'], 'LOCAL_CONTROLLED')
            self.assertEqual(report['chain_key'], old_ref['block']['chain_key'])
            self.assertEqual(report['verdict'], 'PASS')
            self.assertGreater(report['old_unreachable_samples'], 0)
            self.assertTrue(report['old_read_rejection_verified'])
            raw_capture = json.loads(capture.read_bytes())
            raw_return = raw_capture['old_return']
            self.assertEqual(raw_return['live']['status'], 200)
            self.assertEqual(raw_return['baseline']['status'], 503)
            self.assertEqual(raw_return['bootstrap']['status'], 503)
            self.assertGreater(report['new_fence']['writer_epoch'], old_ref['writer_epoch'])
            self.assertGreater(report['first_qualified_upper_ms'], 0)
            self.assertGreaterEqual(report['serving_handoff_upper_ms'], report['first_qualified_upper_ms'])
            self.assertLessEqual(report['serving_handoff_upper_ms'], 60_000)
            new_samples = report['observations']['new']['samples']
            first_qualified = next(index for index, row in enumerate(new_samples)
                                   if row['started_ms'] >= report['fault_acknowledged_ms']
                                   and row['result'] == 'QUALIFIED')
            qualified_marker = output / 'new-qualified.json'
            self.assertEqual(json.loads(qualified_marker.read_bytes()),
                             dict(version=1, event_id=event_id, nonce=arm['nonce'], sample_index=first_qualified))
            if continuity:
                post_return = json.loads(returned_marker.read_bytes())['sample_index']
                first_returned = next(index for index in range(sample_count - post_return_samples, sample_count)
                                      if new_samples[index]['result'] == 'QUALIFIED')
                self.assertEqual(post_return, first_returned)
                recovered, continued = (checkpoints[role]['report'] for role in ('recovered', 'continued'))
                self.assertLessEqual(max(wire['unix_ms'] for wire in raw_return.values()),
                                     recovered['observation_unix_ms'][0])
                self.assertLessEqual(continued['observation_unix_ms'][1],
                                     raw_capture['new']['closing']['config']['started_unix_ms'])
                samples = zip(new_samples[post_return:], raw_capture['new']['samples'][post_return:], strict=True)
                qualified_refs = [json.loads(base64.b64decode(raw['status']['body_base64'], validate=True))['snapshot_ref']
                                  for row, raw in samples if row['result'] == 'QUALIFIED']
                self.assertEqual(qualified_refs[0], recovered['reference'])
                self.assertIn(continued['reference'], qualified_refs[1:])

            # Only the retained policy and capture are accessible to offline replay.
            replay = subprocess.run(
                [*cli, 'replay', *command_args, '--capture', str(capture),
                 '--capture-sha256', sha256(capture.read_bytes())],
                cwd=ROOT, capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(replay.returncode, 0, (replay.stderr or replay.stdout)[-3200:])
            self.assertEqual(json.loads(replay.stdout), report)
            artifact_root = os.environ.get('XONE_FIELD_ARTIFACTS')
            if artifact_root:
                destination = Path(artifact_root) / artifact_name
                destination.mkdir(mode=0o700, parents=True)
                for source in (root / 'policy.json', root / 'old-policy.json', root / 'new-policy.json',
                               fault_receipt, restoration_receipt, capture, output / 'report.json', qualified_marker,
                               *(checkpoint['path'] for checkpoint in checkpoints.values()), journal_interval, returned_marker):
                    if source is None:
                        continue
                    shutil.copyfile(source, destination / source.name)


if __name__ == '__main__':
    unittest.main()
