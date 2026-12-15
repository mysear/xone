"""Check the native recovery fixture's local-only inputs and two-boot ledger binding."""
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import native_cold_validator as native


class NativeColdValidatorTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.plugin = self.root / 'fixture-plugin'
        self.plugin.touch()
        self.template = self.root / 'template'
        (self.template / 'accounts').mkdir(parents=True)
        self.account = self.template / 'accounts' / 'fixture.json'
        self.account.write_bytes(b'{}')
        chain = dict(key=native.CHAIN, genesis_hash='', rpc_urls=[], pools=[])
        source = dict(source_id='test')
        fixture = dict(chain=chain, source=source, accounts={'fixture': native.digest(b'{}')})
        self.enterContext(patch.object(native, 'TEMPLATE_SHA256', native.canonical_json_digest(fixture)))
        chain.update(genesis_hash='stale', rpc_urls=['http://old.invalid'])
        source.update(endpoint='old', catalog_file='/old', manifest_directory='/old')
        config = dict(chains=[chain], yellowstone={native.CHAIN: source})
        (self.template / 'parser-config.json').write_text(json.dumps(config))
        self.start = self.enterContext(patch.object(native.subprocess, 'Popen'))
        self.process = self.start.return_value.__enter__.return_value
        self.process.poll.return_value = None
        self.process.pid = 100
        self.genesis = self.enterContext(patch.object(native, '_genesis', return_value='local-genesis'))

    def run_validator(self):
        return native.validator(self.root, self.template, Path('test-validator'), self.plugin)

    def test_bootstrap_is_isolated_and_second_process_survives_until_exit(self):
        with self.run_validator() as config:
            chain, = config['chains']
            source = config['yellowstone'][native.CHAIN]
            self.assertEqual(chain['genesis_hash'], 'local-genesis')
            self.assertTrue(chain['rpc_urls'][0].startswith('http://127.0.0.1:'))
            self.assertTrue(source['endpoint'].startswith('http://127.0.0.1:'))
            bootstrap, active = self.start.call_args_list
            self.assertNotIn('XONE_BANK_SOURCE_CONFIG', bootstrap.kwargs['env'])
            path = Path(active.kwargs['env']['XONE_BANK_SOURCE_CONFIG'])
            self.assertEqual(path.parent, (self.root / 'validator').resolve())
            self.assertEqual(json.loads(path.read_bytes())['catalog_file'], source['catalog_file'])
            self.assertEqual(self.process.kill.call_count, 1)
        self.assertEqual(self.process.kill.call_count, 2)
        with self.assertRaises(FileExistsError), self.run_validator():
            self.fail('must not reuse a prior ledger')

    def test_rejects_modified_accounts_before_start(self):
        self.account.write_bytes(b'changed')
        with self.assertRaisesRegex(native.VerificationError, 'template changed'), self.run_validator():
            self.fail('modified fixture was accepted')
        self.start.assert_not_called()

    def test_genesis_mismatch_closes_both_processes(self):
        self.genesis.side_effect = ['first', 'changed']
        with self.assertRaisesRegex(native.VerificationError, 'genesis changed'), self.run_validator():
            self.fail('replaced ledger was accepted')
        self.assertEqual(self.process.kill.call_count, 2)
