"""Bounded normal-process input rejects unproven getter results and wrong references."""
import copy
import importlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
TOOLS=Path(__file__).resolve().parents[1]
sys.path.insert(0,str(TOOLS))
from r01_fixed_evm_replay import ARCHIVES, BASE, ROOT, unpack
from r01_native_catalog_fixtures import ETH_SOURCE, ETH_SOURCE_DIGEST
from r01_public_catalog import load_json, sha256
from r01_public_catalog_exact_replay import fixture_path, stage_fixtures

class NormalBoundTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = TemporaryDirectory(prefix='xone-normal-getters-')
        cls.addClassCleanup(directory.cleanup)
        cls.root = Path(directory.name).resolve()
        for name in ('fixed-evm-2026-11-28.tar.gz', 'base-v3-aerodrome-v2-63180533.tar.gz'):
            unpack(BASE / 'evidence' / name, ARCHIVES[name], workspace=cls.root)
        unpack(BASE / 'evidence' / ETH_SOURCE, ETH_SOURCE_DIGEST, workspace=cls.root)
        stage_fixtures(cls.root)
        relative = BASE.relative_to(ROOT)
        data = cls.root / relative
        cls.aero = data / 'evm-normal-v4/base-aerodrome-v2-fixed-h.80092axw'
        v3_dir = data / 'evm-normal-v4/base-uniswap-v3-fixed-h.ustwe78e'
        cls.partial_input = cls.root / 'partial-v3-input.json'
        cls.partial_probe = cls.root / 'partial-v3-probe.json'
        probe_input = load_json(v3_dir / 'input-01.json')
        probe_input['supplements'] = []
        cls.partial_input.write_text(json.dumps(probe_input) + '\n')
        cls.tool_dir = cls.root / TOOLS.relative_to(ROOT)
        cls.tool_dir.mkdir(parents=True)
        for name in ('r01_public_catalog_evm_readonly.cjs', 'r01_public_catalog_evm_trie.cjs',
                     'r01_public_catalog_fork.cjs', 'r01_public_catalog_evm_commitments.cjs',
                     'r01_public_catalog_proof.cjs', 'r01_public_catalog_evm_sources.cjs',
                     'r01_public_catalog_sources.cjs'):
            shutil.copyfile(TOOLS / name, cls.tool_dir / name)
        (cls.root / 'integration/.runtime').symlink_to(ROOT / 'integration/.runtime', target_is_directory=True)
        subprocess.run(['node', str(cls.tool_dir / 'r01_public_catalog_evm_readonly.cjs'),
                        str(cls.partial_input), str(cls.partial_probe)],
                       cwd=cls.root, capture_output=True, text=True, check=True, timeout=60)

    def module(self):
        self.assertTrue((TOOLS/'r01_public_catalog_evm_normal.py').exists(),'bound normal consumer missing')
        return importlib.import_module('r01_public_catalog_evm_normal')

    def test_process_timeout_is_explicit_bounded_and_checked_before_file_reads(self):
        m=self.module()
        for value in [0,-1,181,True,35.0,'90',None]:
            with self.subTest(value=value), self.assertRaisesRegex(ValueError,'NORMAL_PROCESS_TIMEOUT_BUDGET'):
                m.execute(Path('/missing-case'),Path('/missing-probe'),Path('/missing-output'),timeout_seconds=value)

    def test_raw_success_label_cannot_replace_mpt_getter_execution(self):
        m=self.module()
        with self.assertRaises(ValueError):m.validate_probe({'passed':True,'calls':[],'missing':[]})
        with self.assertRaises(ValueError):m.validate_probe({'passed':True,'calls':[{'error':None,'all_code_and_storage_MPT_bound':False,'steps':1}],'missing':[]})
        with self.assertRaises(ValueError):m.validate_probe({'passed':True,'calls':[{'error':None,'all_code_and_storage_MPT_bound':True,'steps':0}],'missing':[]})

    def test_normal_cache_and_config_must_match_actual_getter_bytes(self):
        m = self.module()
        probe = load_json(self.aero / 'probe-02.json')
        capture = load_json(self.aero / 'capture.json')
        with patch.object(m, 'ROOT', self.root), patch('r01_public_catalog_evm_process.ROOT', self.root):
            m.validate_cache(capture, probe)
            bad = copy.deepcopy(capture)
            bad['pool_config']['fee_numerator'] += 1
            with self.assertRaisesRegex(ValueError, 'NORMAL_CACHE_CONFIG_NOT_FROM_GETTERS'):
                m.validate_cache(bad, probe)
            values = {m.call_key(call['to'], call['data']): call['value'] for call in probe['calls']}
            values[next(iter(values))] = '0x' + '00' * 32
            with self.assertRaisesRegex(ValueError, 'NORMAL_CACHE_ABI_NOT_FROM_GETTERS'):
                m.validate_cache(capture, probe, values)

    def test_recorded_getter_rejection_cannot_be_promoted_to_positive(self):
        m=self.module();probe=load_json(self.partial_probe)
        m.validate_rejection(probe)
        with self.assertRaises(ValueError):m.validate_probe(probe)
        with self.assertRaises(ValueError):m.validate_rejection(load_json(self.aero / 'probe-02.json'))

    def test_compiler_tick_plan_covers_actual_failed_slot_and_all_members(self):
        import r01_public_catalog_evm_supplement as supplement
        source = BASE.relative_to(ROOT) / 'ethereum-source-26511767.QtMdQkte/ethereum-uniswap-v3-pool-source.json'
        compiler_dir = self.root / fixture_path('base-aerodrome-slipstream')
        [entry] = load_json(compiler_dir / 'manifest.json')['entries']
        paths = load_json(self.partial_input)
        row = paths['row']
        prestate = self.root / row['directory'] / 'prestate-evidence-v2.json'
        script = """
const assert = require('node:assert/strict');
const {compileExact} = require(process.argv[1]);
const [sourcePath, prestatePath, pool, compilerJSON] = process.argv.slice(2);
const source = require(sourcePath);
const observed = require(prestatePath).deployments.find(deployment => deployment.address === pool).code;
const compiler = JSON.parse(compilerJSON);
const build = compileExact(source.stdJsonInput, compiler.version, source.compilation.fullyQualifiedName, observed, [compiler]);
assert.equal(build.source_rebuild_verified, true, JSON.stringify(build.failed_candidates));
console.log(JSON.stringify(build));
"""
        result = subprocess.run(['node', '-e', script, str(self.tool_dir / 'r01_public_catalog_evm_sources.cjs'),
                                 str(self.root / source), str(prestate), row['pool'], json.dumps(entry['compiler'])],
                                cwd=self.root, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        build = json.loads(result.stdout)
        self.assertEqual(build['runtime_sha256'], row['pool_runtime_sha256'])
        report = self.root / 'v3-compiled-layout.json'
        report.write_text(json.dumps({'entries': [{'id': row['id'], 'pool_rebuild': build}]}) + '\n')
        row['inputs']['source_runtime'] = {'path': report.name, 'sha256': sha256(report.read_bytes())}
        layout_input = self.root / 'v3-layout-input.json'
        layout_input.write_text(json.dumps(paths) + '\n')
        with patch.object(supplement, 'ROOT', self.root), patch('r01_public_catalog_capture.ROOT', self.root):
            plan = supplement.storage_plan(layout_input, self.partial_probe)
        self.assertEqual(plan['tick_layout']['member_slots'], [0, 1, 2, 3])
        self.assertEqual(plan['tick_layout']['initialized_tick_count'], 255)
        self.assertEqual(len(plan['accounts'][row['pool']]), 1020)
        [missing] = load_json(self.partial_probe)['missing']
        self.assertIn(missing['key'], plan['accounts'][row['pool']])

    def test_existing_aero_sample_getters_supply_config_only_not_typed_pool(self):
        m=self.module();p=load_json(self.aero/'probe-02.json');row=load_json(self.aero/'input-02.json')['row']
        cfg=m.pool_config(row,p)
        self.assertEqual(cfg['protocol'],'aerodrome-v2-volatile')
        self.assertEqual(cfg['id'],row['pool'])
        self.assertNotIn('reserve0',cfg);self.assertNotIn('stable_state',cfg)

if __name__=='__main__':unittest.main()
