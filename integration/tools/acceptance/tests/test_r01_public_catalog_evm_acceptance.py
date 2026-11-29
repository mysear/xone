"""Finite EVM reference scope and saved-output tampering must fail before replay."""
import copy
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
TOOLS=Path(__file__).resolve().parents[1]
sys.path.insert(0,str(TOOLS))
from r01_fixed_evm_replay import ARCHIVES, BASE, BASE_BLOCK, ROOT, unpack
from r01_public_catalog import CatalogError, load_json, sha256
import r01_public_catalog_evm_acceptance as acceptance

class ReferenceScopeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workspace = TemporaryDirectory(prefix='xone-evm-reference-')
        cls.addClassCleanup(workspace.cleanup)
        cls.root = Path(workspace.name).resolve()
        name = 'fixed-evm-2026-11-28.tar.gz'
        unpack(BASE / 'evidence' / name, ARCHIVES[name], workspace=cls.root)
        cls.base = cls.root / BASE.relative_to(ROOT) / 'evm-continuation-v2'
        cls.bundle = cls.base / BASE_BLOCK
        cls.execution = load_json(cls.bundle / 'fork-execution.json')
        cls.enterClassContext(patch.multiple(acceptance, ROOT=cls.root, BASE=cls.base))

    def fixture(self):
        def ref(name):
            path = self.bundle / name
            return {'path': path.relative_to(self.root).as_posix(), 'sha256': sha256(path.read_bytes())}

        anchor = load_json(self.bundle / 'anchor.json')
        case = next(case for case in self.execution['cases'] if case['catalog_deployment_id'] == 'base-uniswap-v3')
        row = {key: case[key] for key in ('protocol', 'pool', 'factory', 'pool_runtime_sha256', 'factory_runtime_sha256')}
        row.update(id=case['catalog_deployment_id'], chain='base', chain_id=8453, chain_key='evm:8453',
                   anchor=self.execution['anchor'], genesis_hash=anchor['genesis_hash'],
                   genesis_observation=anchor['genesis'], implementation_runtime_sha256=None,
                   directory=self.bundle.relative_to(self.root).as_posix())
        environment = self.bundle / 'test-environment.json'
        environment.write_text(json.dumps(acceptance.environment_differences(self.bundle)) + '\n')
        row['inputs'] = {key: ref(name) for key, name in (
            ('anchor', 'anchor.json'), ('execution', 'fork-execution.json'), ('plan', 'execution-plan.json'),
            ('rpc_index', 'rpc-index.json'), ('local_helper_compilation', 'local-helper-compiler.json'),
            ('environment', environment.name),
        )}
        return {'schema_version': 2, 'entries': [row]}, {'schema_version': 2, 'required': [copy.deepcopy(row)]}

    def test_reference_scope_refuses_missing_duplicate_or_replaced_H_version(self):
        row={'id':'base-uniswap-v3','chain':'base','protocol':'uniswap-v3','factory':'0x'+'11'*20,'pool':'0x'+'22'*20,'anchor':{'height':1,'hash':'0x'+'33'*32},'factory_runtime_sha256':'44'*32,'pool_runtime_sha256':'55'*32,'implementation_runtime_sha256':None}
        self.assertEqual(acceptance.scope_errors([row],[row]),[])
        self.assertTrue(acceptance.scope_errors([row,row],[row]));self.assertTrue(acceptance.scope_errors([],[row]));self.assertTrue(acceptance.scope_errors([row],[]))
        for field in ['height','hash','pool_runtime_sha256','implementation_runtime_sha256']:
            bad=copy.deepcopy(row)
            if field in ['height','hash']:bad['anchor'][field]=2 if field=='height' else '0x'+'66'*32
            else:bad[field]='66'*32
            self.assertTrue(acceptance.scope_errors([bad],[row]))

    def test_saved_success_reports_never_qualify_without_actual_replay(self):
        catalog, scope = self.fixture()
        for row in catalog['entries']:row['qualification']='QUALIFIED';row['passed']=True
        report=acceptance.verify_catalog(catalog,scope,False)
        self.assertTrue(report['structurally_valid'],report['errors'])
        self.assertFalse(report['qualified_declared_reference_scope'])
        self.assertTrue(all(r['status']=='NOT_QUALIFIED' for r in report['entries']))

    def test_another_directory_cannot_supply_the_actual_execution_binding(self):
        catalog, scope = self.fixture()
        catalog['entries'][0]['directory'] = (self.base / 'unrelated-bundle').relative_to(self.root).as_posix()
        report=acceptance.verify_catalog(catalog,scope,False)
        self.assertFalse(report['structurally_valid'])
        self.assertIn('BUNDLE_INPUT_PATH_BINDING',str(report['errors']))

    def test_real_execution_requires_exact_actor_nonce_receipt_and_net_recipient(self):
        data = self.execution
        catalog, _ = self.fixture()
        [row] = catalog['entries']
        acceptance.validate_execution(row,data)
        for kind in ['receipt','net','H','override','nonce','actor']:
            bad=copy.deepcopy(data)
            if kind=='receipt':bad['cases'][0]['transactions'][-1]['receipt']['status']='0x0'
            elif kind=='net':bad['cases'][0]['actual_net_recipient']='1'
            elif kind=='H':bad['anchor']['height']+=1
            elif kind=='override':bad['balance_overrides']=[{'address':data['sender'],'value':'0x1'}]
            elif kind=='nonce':bad['cases'][0]['transactions'][1]['transaction']['nonce']='0xffff'
            else:bad['cases'][0]['transactions'][-1]['transaction']['from']='0x'+'11'*20
            with self.subTest(kind=kind),self.assertRaises(CatalogError):acceptance.validate_execution(row,bad)

if __name__=='__main__':unittest.main()
