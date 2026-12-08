"""Observe controlled takeovers between normal Go or Rust Parser processes."""
from contextlib import contextmanager, ExitStack
import hashlib
import json
import os
from pathlib import Path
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
from parser_field_sampler import atomic_json
from parser_tls_process import origin, parser_config, tls_context, verified_http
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
                 context=tls_context(client_tls) if client_tls else None, log=directory / 'process.log')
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
    with Infrastructure(topics=(TOPIC,)) as infra, ExitStack() as stack:
        chain = Chain()
        source = stack.enter_context(rpc_endpoint(chain.provider(False)))
        witness = stack.enter_context(rpc_endpoint(chain.provider(True)))
        configs = {role: go_owner_config(root / role, infra, source, f'field-{role}') for role in ('old', 'new')}

        def advance():
            chain.head = 102
            return go_reference(chain)

        yield advance, witness, start_owners(stack, binary, root, configs)


def rust_owner_config(directory, infra, source, instance, bank, identity):
    parser = make_configs(bank, directory, source, port(), port(), secrets.token_urlsafe(32))['parser']
    parser_config(parser, infra, 'rust')
    parser['api']['tls'] = identity
    parser['control'].update(instance_id=instance, lease_ttl_ms=12_000, renewal_ms=1000, min_commit_remaining_ms=7000)
    parser['journal']['poll_interval_ms'] = 200
    parser['journal']['kafka'].update(replica_id=instance, transaction_timeout_ms=4000)
    return parser


@contextmanager
def rust_takeover_fixture(binary, root):
    with TLSAuthorityFixture(owner_http_tls=True) as infra, archived_live_bank_inputs() as inputs, ExitStack() as stack:
        bank = FinalizedBankRPC('cpmm', **inputs)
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


def write_policies(root, owners, witness, sample_count):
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
            max_state_age_ms=60_000, max_head_age_ms=60_000, max_block_lag=0,
            max_future_skew_ms=1000, clock_uncertainty_ms=5, min_qualified_samples=1,
        ))
        token = root / f'{role}-token'
        fd = os.open(token, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'w', encoding='utf-8') as stream:
            stream.write(owner['token'] + '\n')
        tokens[role] = token
    policy = root / 'policy.json'
    event_id = 'controlled-owner-stop-and-resume'
    digest = write_evidence(policy, dict(
        version=1, scope='LOCAL_CONTROLLED', event_id=event_id,
        old_policy_sha256=digests['old'], new_policy_sha256=digests['new'], max_takeover_ms=60_000,
    ))
    args = ['--policy', str(policy), '--policy-sha256', digest,
            '--old-policy', str(side_policies['old']), '--new-policy', str(side_policies['new'])]
    return args, tokens, event_id


def parser_tls_arguments(owners):
    return [arg for role, owner in owners.items() if owner['client_tls'] is not None
            for field in ('ca_file', 'cert_file', 'key_file')
            for arg in (f'--{role}-parser-tls-{field.replace("_", "-")}', owner['client_tls'][field])]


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

    def assert_takeover(self, fixture, variable, default, artifact_name, *, sample_count, standby_timeout):
        binary = Path(os.environ.get(variable, str(ROOT / default))).resolve()
        self.assertTrue(binary.is_file() and os.access(binary, os.X_OK), f'normal Parser unavailable: {binary}')
        cli = [sys.executable, '-B', str(TOOLS / 'parser_field_takeover.py')]
        with tempfile.TemporaryDirectory(prefix='xone-field-takeover-') as temporary:
            root = Path(temporary)
            output = root / 'takeover'
            collector_log = root / 'collector.log'
            fault_receipt = root / 'fault-receipt.json'
            restoration_receipt = root / 'restoration-receipt.json'
            with fixture(binary, root) as (advance, witness, owners):
                command_args, tokens, event_id = write_policies(root, owners, witness, sample_count)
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
                        finally:
                            # Resume even if a capture assertion fails so normal cleanup can terminate the process.
                            if old_process.poll() is None:
                                restored = signal_receipt(old_process, signal.SIGCONT)
                                restored.update(version=1, event_id=event_id, nonce=arm['nonce'])
                                write_evidence(restoration_receipt, restored)
                        result = collector.wait(timeout=35)
                        self.assertEqual(result, 0, collector_log.read_text()[-3200:])
                    finally:
                        stop(collector)

            capture = output / 'capture.json'
            report = json.loads((output / 'report.json').read_bytes())
            self.assertEqual(report['scope'], 'LOCAL_CONTROLLED')
            self.assertEqual(report['chain_key'], old_ref['block']['chain_key'])
            self.assertEqual(report['verdict'], 'PASS')
            self.assertGreater(report['old_unreachable_samples'], 0)
            self.assertTrue(report['old_read_rejection_verified'])
            raw_return = json.loads(capture.read_bytes())['old_return']
            self.assertEqual(raw_return['live']['status'], 200)
            self.assertEqual(raw_return['baseline']['status'], 503)
            self.assertEqual(raw_return['bootstrap']['status'], 503)
            self.assertGreater(report['new_fence']['writer_epoch'], old_ref['writer_epoch'])
            self.assertGreater(report['first_qualified_upper_ms'], 0)
            self.assertGreaterEqual(report['serving_handoff_upper_ms'], report['first_qualified_upper_ms'])
            self.assertLessEqual(report['serving_handoff_upper_ms'], 60_000)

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
                               fault_receipt, restoration_receipt, capture, output / 'report.json'):
                    shutil.copyfile(source, destination / source.name)


if __name__ == '__main__':
    unittest.main()
