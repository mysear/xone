"""Check input identity when a compiler cache is cleaned or Node moves."""
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import weighted_evidence as evidence


class RuntimeInputs(unittest.TestCase):
    def setUp(self):
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.root = Path(workspace.name).resolve()
        self.enterContext(patch.object(evidence, 'ROOT', self.root))
        for name in ('integration/Makefile', 'integration/postgres/schema.sql',
                     'integration/tools/progress_document.py',
                     'integration/tools/reference/stable-models/package.json',
                     'integration/tools/reference/stable-models/package-lock.json'):
            self.write(name, {})
        self.source = self.write('compiler/pkg.py', {})
        self.cache = self.source.parent / '__pycache__/pkg.cpython-311.opt-2.pyc'
        self.cache.parent.mkdir()
        self.inventory = {str(self.source): evidence.sha(self.source), str(self.cache): 'a' * 64}

    def write(self, name, data):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data))
        return path

    def ramp(self):
        self.write('integration/tools/reference/curve-crypto-ramp/runtime-metadata.json',
                   {'input_inventory': self.inventory})
        return evidence.snapshot_inputs()

    def test_clean_cache_requires_unchanged_source_and_preserves_existing_bytecode(self):
        inputs = self.ramp()
        self.assertEqual(inputs['compiler/pkg.py'], evidence.sha(self.source))
        self.assertNotIn(str(self.cache.relative_to(self.root)), inputs)
        self.cache.write_bytes(b'cache')
        self.assertEqual(self.ramp()[str(self.cache.relative_to(self.root))], evidence.sha(self.cache))
        self.cache.unlink()
        self.source.write_bytes(b'drift')
        with self.assertRaisesRegex(ValueError, 'hash mismatch'):
            self.ramp()

    def test_source_must_be_pinned_present_and_regular(self):
        digest = self.inventory.pop(str(self.source))
        with self.assertRaisesRegex(ValueError, 'compiler source'):
            self.ramp()
        self.inventory[str(self.source)] = digest
        self.source.unlink()
        with self.assertRaisesRegex(ValueError, 'compiler source'):
            self.ramp()
        self.source.symlink_to(self.write('other.py', {}))
        with self.assertRaisesRegex(ValueError, 'compiler source'):
            self.ramp()

    def test_missing_noncache_inputs_and_broken_links_still_fail(self):
        for name in ('pkg.cpython-311.pyc', '__pycache__/pkg.other.pyc', 'original.json'):
            with self.subTest(name=name):
                key = str(self.source.parent / name)
                self.inventory[key] = 'a' * 64
                with self.assertRaises(FileNotFoundError):
                    self.ramp()
                del self.inventory[key]
        self.cache.symlink_to(self.root / 'missing')
        with self.assertRaises(FileNotFoundError):
            self.ramp()

    def test_relocated_node_is_bound_at_real_path_and_checked_against_every_pin(self):
        node = self.write('bin/node', {})
        pin = {'path': '/usr/local/bin/node', 'sha256': evidence.sha(node)}
        self.write('integration/tools/reference/infinity-bin-service/source-metadata.json',
                   {'binary_dependencies': [pin]})
        self.write('integration/test/contracts/v2-complete.json', {
            'reference': {'scripts': [], 'loaded_dependencies': [], 'transactions': [],
                          'node': {'executable': pin['path'], 'sha256': pin['sha256']}},
            'source_pins': {'packages': []},
        })
        for service in ('chain-parser-go', 'dex-router'):
            self.write(service + '/test/contracts/v2-complete.json', {})
        with patch.object(evidence.os.path, 'lexists', return_value=False), \
                patch.object(evidence.shutil, 'which', return_value=str(node)) as which:
            inputs = evidence.snapshot_inputs()
            self.assertNotIn(pin['path'], inputs)
            self.assertEqual(inputs['bin/node'], pin['sha256'])
            node.write_bytes(b'drift')
            with self.assertRaisesRegex(ValueError, 'hash mismatch'):
                evidence.snapshot_inputs()
            which.return_value = None
            with self.assertRaisesRegex(ValueError, 'missing pinned Node'):
                evidence.snapshot_inputs()
            which.return_value = str(node)
            pin['sha256'] = evidence.sha(node)
            self.write('integration/tools/reference/infinity-bin-service/source-metadata.json',
                       {'binary_dependencies': [pin]})
            with self.assertRaisesRegex(ValueError, 'conflicting Node'):
                evidence.snapshot_inputs()

    def test_existing_node_cannot_be_substituted_on_hash_mismatch(self):
        node = self.write('bin/node', {})
        with patch.object(evidence.shutil, 'which') as which:
            pins = {}
            path = evidence._node_input(node, 'b' * 64, pins)
            with self.assertRaisesRegex(ValueError, 'hash mismatch'):
                evidence._snapshot_hashes({path}, pins)
            which.assert_not_called()
