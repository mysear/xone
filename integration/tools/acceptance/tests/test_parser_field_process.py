"""Exercise the field sampler with real local Parser processes and controlled RPCs."""
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
from configuration import ROOT, config_for
from parser_tls_process import origin, parser_config, tls_context, verified_http
from r01_public_catalog_solana_process import archived_live_bank_inputs, free_port, make_configs, read_http
from r04_solana_head_first_recovery import RecoveryBankRPC, await_http, running
from reorg_smoke import Chain, GENESIS as EVM_GENESIS, POOL, TOKEN0, TOKEN1
from tls_authority_fixture import TLSAuthorityFixture


@contextmanager
def fixture_endpoint(server):
    try:
        yield f'http://127.0.0.1:{server.server_port}'
    finally:
        try:
            server.shutdown()
        finally:
            server.server_close()


class FinalizedBankRPC(RecoveryBankRPC):
    def advance(self, slots):
        # The controlled ledger publishes one Bank when it moves to a new slot.
        # Its reported block height advances once even across skipped slots.
        previous_height = self.block.get('blockHeight', self.slot // 2)
        super().advance(slots)
        self.block['blockHeight'] = previous_height + 1

    def dispatch(self, method, params):
        if method == 'getSlot':
            if params != [{'commitment': 'finalized'}]:
                raise ValueError('fixture requires finalized getSlot')
            return self.slot
        return super().dispatch(method, params)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


@unittest.skipUnless(os.environ.get('XONE_PARSER_FIELD_PROCESS_TEST') == '1',
                     'set XONE_PARSER_FIELD_PROCESS_TEST=1 to run the local normal Parsers')
class ParserFieldProcessTests(unittest.TestCase):
    def binary(self, variable, default):
        path = Path(os.environ.get(variable, str(ROOT / default))).resolve()
        self.assertTrue(path.is_file() and os.access(path, os.X_OK), f'normal Parser binary unavailable: {path}')
        return path

    def cli(self, mode, policy, policy_digest, *arguments):
        process = subprocess.run(
            [sys.executable, '-B', str(TOOLS / 'parser_field_sampler.py'), mode,
             '--policy', str(policy), '--policy-sha256', policy_digest, *arguments],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=25,
        )
        self.assertEqual(process.returncode, 0, (process.stderr or process.stdout)[-3200:])
        return process.stdout

    def collect(self, root, binary, config, witness_url, expected_block, *, parser_tls=None):
        chain, = config['chains']
        config['history']['enabled'] = False
        config['startup']['max_baseline_age_ms'] = 60_000
        parser_url = origin(config)
        token = config['api']['auth_token']
        tls = tls_context(parser_tls) if parser_tls else None

        def owner_read(path):
            url = parser_url + path
            return verified_http(url, token, tls) if tls else read_http(url, token, timeout=1)

        token_file = root / 'parser-token'
        fd = os.open(token_file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'w', encoding='utf-8') as output:
            output.write(token + '\n')
        policy_file = root / 'policy.json'
        capture_dir = root / 'samples'
        with running(str(binary), root / 'parser', config) as process:
            status = await_http(
                process,
                lambda: owner_read(f"/internal/chains/{chain['key']}/status"),
                lambda response: response.get('http_status') == 200 and response.get('body', {}).get('ready') is True,
                time.monotonic() + 20,
                chain['key'],
            )
            reference = status['snapshot_ref']
            self.assertEqual(status['readiness_scope'], 'PARSER_STATE_SCOPE')
            self.assertEqual(reference['block'], expected_block)
            self.assertEqual(reference['owner_service'], chain['owner_service'])
            self.assertEqual(reference['owner_assignment_version'], chain['assignment_version'])
            live_config = owner_read('/internal/config')
            self.assertEqual(live_config['http_status'], 200)
            identity = live_config['body']
            policy = dict(
                version=1,
                scope='LOCAL_CONTROLLED',
                chain_key=chain['key'],
                genesis_hash=chain['genesis_hash'],
                confirmation_tag=chain['confirmation_tag'],
                parser_url_sha256=sha256(parser_url.encode('utf-8')),
                witness_url_sha256=sha256(witness_url.encode('utf-8')),
                config_public_hash=identity['public_hash'],
                config_release=identity['release'],
                assignment_version=chain['assignment_version'],
                scope_hash=reference['scope_hash'],
                adapter_set_hash=reference['adapter_set_hash'],
                sample_count=2,
                interval_ms=100,
                max_sample_ms=4000,
                max_state_age_ms=60_000,
                max_head_age_ms=60_000,
                max_block_lag=0,
                max_future_skew_ms=1000,
                clock_uncertainty_ms=5,
                min_qualified_samples=2,
            )
            policy_file.write_text(json.dumps(policy) + '\n', encoding='utf-8')
            policy_digest = sha256(policy_file.read_bytes())
            tls_arguments = [value for key, path in (parser_tls or {}).items()
                             for value in ('--parser-tls-' + key.replace('_', '-'), path)]
            self.cli('collect', policy_file, policy_digest, '--parser-url', parser_url,
                     '--parser-token-file', str(token_file), '--witness-url', witness_url,
                     '--output', str(capture_dir), *tls_arguments)
        report = json.loads((capture_dir / 'report.json').read_text(encoding='utf-8'))
        self.assertEqual(report['scope'], 'LOCAL_CONTROLLED')
        self.assertEqual(report['verdict'], 'PASS')
        self.assertEqual(report['counts']['QUALIFIED'], policy['sample_count'])
        self.assertEqual(len(report['samples']), policy['sample_count'])
        return policy_file, policy_digest, capture_dir / 'capture.json', report

    def assert_offline_report(self, policy, policy_digest, capture, expected, *, family):
        # Both RPC listeners and the Parser have stopped before offline replay.
        output = self.cli('replay', policy, policy_digest, '--capture', str(capture),
                          '--capture-sha256', sha256(capture.read_bytes()))
        self.assertEqual(json.loads(output), expected)
        artifact_root = os.environ.get('XONE_FIELD_ARTIFACTS')
        if artifact_root:
            root = Path(artifact_root)
            root.mkdir(mode=0o700, parents=True, exist_ok=True)
            destination = root / family
            destination.mkdir(mode=0o700)
            for name, source in (('policy.json', policy), ('capture.json', capture),
                                 ('report.json', capture.with_name('report.json'))):
                shutil.copyfile(source, destination / name)

    def test_go_parser_finalized_head_collects_and_replays(self):
        self.collect_go_head()

    def test_go_parser_mtls_finalized_head_collects_and_replays(self):
        with TLSAuthorityFixture(owner_http_tls=True) as infra:
            self.collect_go_head(infra)

    def collect_go_head(self, infra=None):
        binary = self.binary('XONE_FIELD_GO_PARSER', 'chain-parser-go/bin/chain-parser-go')
        with tempfile.TemporaryDirectory(prefix='xone-field-go-') as temporary:
            root = Path(temporary)
            chain = Chain()
            with fixture_endpoint(chain.provider(False)) as parser_rpc, fixture_endpoint(chain.provider(True)) as witness:
                config = config_for('chain-parser-go', root / 'parser', secrets.token_urlsafe(32), free_port())
                config['chains'][0].update(
                    genesis_hash=EVM_GENESIS, confirmation_tag='finalized', rpc_urls=[parser_rpc],
                    pools=[dict(id=POOL, protocol='uniswap-v2', token0=TOKEN0, token1=TOKEN1,
                                fee_numerator=3, fee_denominator=1000, program_id='', accounts=[])],
                )
                client = None
                if infra is not None:
                    parser_config(config, infra, 'go')
                    config['api']['tls'] = infra.http_tls_fields('go')
                    client = infra.http_tls_fields('router')
                header = chain.block(chain.head)
                expected = dict(chain_key='evm:31337', number_or_slot=chain.head, hash=header['hash'],
                                parent_hash=header['parentHash'], timestamp_ms=int(header['timestamp'], 16) * 1000)
                captured = self.collect(root, binary, config, witness, expected, parser_tls=client)
            self.assert_offline_report(*captured, family='evm-mtls' if infra is not None else 'evm')

    def test_rust_parser_finalized_bank_collects_and_replays(self):
        binary = self.binary('XONE_FIELD_RUST_PARSER', 'chain-parser-rust/target/debug/chain-parser-rust')
        with tempfile.TemporaryDirectory(prefix='xone-field-rust-') as temporary, archived_live_bank_inputs() as inputs:
            root = Path(temporary)
            bank = FinalizedBankRPC('cpmm', **inputs)
            bank.advance(1)
            with fixture_endpoint(bank.serve()) as parser_rpc, fixture_endpoint(bank.serve()) as witness:
                configs = make_configs(bank, root, parser_rpc, free_port(), free_port(), secrets.token_urlsafe(32))
                config = configs['parser']
                expected = dict(chain_key=config['chains'][0]['key'], number_or_slot=bank.slot,
                                hash=bank.block['blockhash'], parent_hash=bank.block['previousBlockhash'],
                                timestamp_ms=bank.block['blockTime'] * 1000)
                captured = self.collect(root, binary, config, witness, expected)
                self.assertTrue(any(row['request'].get('method') == 'getSlot'
                                    and row['request'].get('params') == [{'commitment': 'finalized'}]
                                    for row in bank.trace))
            self.assert_offline_report(*captured, family='solana')


if __name__ == '__main__':
    unittest.main()
