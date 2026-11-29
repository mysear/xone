"""Exact recovered source binding, including metadata and strict history identity."""
import copy
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

TOOLS=Path(__file__).resolve().parents[1]
sys.path.insert(0,str(TOOLS))
import r01_public_catalog as catalog
import r01_public_catalog_history as history
from r01_native_catalog_fixtures import open_archive
ROOT=TOOLS.parents[2]
BASE=ROOT/'integration/test/source/deployment-catalog'
EXACT_CASES = (
    ('base-aerodrome-v2', 'base-aerodrome-v2-exact-source-63280446.tar.gz',
     'af6521be684b7705341ebde54ac1d12087d38512f3c14bfc753d30d00b3c38b8'),
    ('base-aerodrome-slipstream', 'base-slipstream-exact-source-63280446.tar.gz',
     'b5200de8cb062fb13e27b2e217aca61d723e186240e3144250683fca04f4007b'),
    ('optimism-velodrome-v2', 'optimism-velodrome-v2-exact-source-160123776.tar.gz',
     '40236c6eaa898f0444e19e214d2ad1fac9a09161d1de4fc523ee7bcc57a6d389'),
    ('bsc-pancake-v2', 'bsc-pancake-v2-exact-source-136183024.tar.gz',
     '4cbdc30a1e26065d6182d10a361421272fbf96f5d245d793da15c9a4a15418a4'),
)

class ExactSourceBindingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.root = Path(directory.name)
        cls.fixtures = {}
        for deployment_id, archive_name, digest in EXACT_CASES:
            prefix = BASE.relative_to(ROOT) / 'metadata-exact' / deployment_id
            (cls.root / prefix).mkdir(parents=True)
            with open_archive(archive_name, digest) as archive:
                for member in archive:
                    path = Path(member.name)
                    if path.parent != prefix or path.name == '..' or not member.isfile() or member.size > 32 << 20:
                        raise ValueError(f'Invalid exact source fixture member {path}')
                    with archive.extractfile(member) as source, (cls.root / path).open('xb') as target:
                        target.write(source.read())
            cls.fixtures[deployment_id] = cls.root / prefix
        (cls.root / 'integration/artifacts/local').mkdir(parents=True)

    def deployment(self, deployment_id):
        directory = self.fixtures[deployment_id]
        row = catalog.load_json(directory / 'deployment.json')

        def ref(path):
            return {'path': path.relative_to(self.root).as_posix(), 'sha256': catalog.sha256(path.read_bytes())}

        row['exact_source_compilation'] = {
            'entry_id': deployment_id,
            'input_manifest': ref(directory / 'manifest.json'),
            'report': ref(directory / 'report.json'),
        }
        return row

    def test_exact_source_manifest_is_bound_to_catalog_runtime_and_full_input(self):
        row = self.deployment('base-aerodrome-v2')
        _, result = catalog.preflight_exact_source(self.root, row)
        for field in ['runtime','anchor','address','id']:
            bad=copy.deepcopy(row)
            if field=='runtime':bad[field]['sha256']='00'*32
            elif field=='anchor':bad[field]['height']+=1
            elif field=='address':bad[field]='0x'+'11'*20
            else:bad[field]='different-deployment'
            with self.subTest(field=field),self.assertRaises(catalog.CatalogError):catalog.preflight_exact_source(self.root,bad)
        altered=copy.deepcopy(result);altered['metadata_exact']=False
        loaded=catalog.json_blob
        def changed(root,ref):
            value=loaded(root,ref)
            if ref==row['exact_source_compilation']['report']:
                value['entries']=[altered if e['id']==row['id'] else e for e in value['entries']]
            return value
        with patch.object(catalog,'json_blob',side_effect=changed),self.assertRaises(catalog.CatalogError):catalog.preflight_exact_source(self.root,row)

    def test_exact_rebuild_matches_runtime_metadata_and_factory_implementation(self):
        targets = {
            'base-aerodrome-v2': ('0x5c60da1b', '0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7'),
            'base-aerodrome-slipstream': ('0xcefa7799', '0xec8e5342b19977b4ef8892e02d8daecfa1315831'),
            'optimism-velodrome-v2': ('0x5c60da1b', '0x95885af5492195f0754be71ad1545fe81364e531'),
            'bsc-pancake-v2': None,
        }
        entries, records = [], {}
        for deployment_id, expectation in targets.items():
            with self.subTest(deployment=deployment_id):
                row = self.deployment(deployment_id)
                entry, recorded = catalog.preflight_exact_source(self.root, row)
                self.assertTrue(recorded['metadata_exact'])
                if expectation is None:
                    self.assertEqual(recorded['implementation_targets'], [])
                else:
                    [target] = recorded['implementation_targets']
                    self.assertEqual((target['getter'], target['address']), expectation)
                    self.assertTrue(target['immutable_target'])
                entries.append(entry)
                records[deployment_id] = recorded
        self.assertEqual(catalog.replay_exact_sources(self.root, entries), records)

    def test_exact_compiler_rebuild_rejects_rehashed_source_settings_and_getter_substitution(self):
        script=r"""
const fs=require('node:fs'),path=require('node:path'),crypto=require('node:crypto'),assert=require('node:assert/strict');
const h=require(process.argv[1]),m=require(process.argv[2]),root=process.argv[3];
const entry=m.entries.find(e=>e.id==='base-aerodrome-v2');
const tmp=fs.mkdtempSync(path.join(root,'integration/artifacts/local/r01-public-exact-test-'));
const sha=b=>crypto.createHash('sha256').update(b).digest('hex');
function changed(ref,mutate,name){let x=JSON.parse(fs.readFileSync(path.join(root,ref.path)));mutate(x);let b=Buffer.from(JSON.stringify(x));let p=path.join(tmp,name+'.json');fs.writeFileSync(p,b);return {path:path.relative(root,p),sha256:sha(b)}}
const errors={
 source:/EXACT_METADATA_BYTES/,
 settings:/EXACT_METADATA_BYTES/,
 compiler:/EXACT_OFFICIAL_COMPILER_PIN/,
 getter:/IMPLEMENTATION_GETTER_SELECTOR/,
 metadata:/EXACT_METADATA_BYTES/,
 'getter-address-word':/IMPLEMENTATION_GETTER_ADDRESS_WORD/,
 'code-hex':/IMPLEMENTATION_CODE_HEX/,
};
try {
 for(const [kind,error] of Object.entries(errors)){
  const bad=structuredClone(entry);
  const dependency=bad.implementation_dependencies[0];
  if(kind==='source')bad.input=changed(bad.input,x=>{Object.values(x.sources)[0].content+='\n// changed exact source bytes\n'},kind);
  if(kind==='settings')bad.input=changed(bad.input,x=>{x.settings.optimizer.runs+=1},kind);
  if(kind==='compiler')bad.compiler.version='0.8.20+commit.a1b79de6';
  if(kind==='getter')dependency.getter_selector='0x00000000';
  if(kind==='metadata')bad.artifact=changed(bad.artifact,x=>{x.metadata+=' '},kind);
  if(kind==='getter-address-word')dependency.getter_observation=changed(dependency.getter_observation,x=>{x.response.result='0x1'+x.response.result.slice(3)},kind);
  if(kind==='code-hex')dependency.observation=changed(dependency.observation,x=>{x.response.result+='a'},kind);
  assert.throws(()=>h.verifyEntry(bad,root),error,kind);
 }
}finally{fs.rmSync(tmp,{recursive:true,force:true})}
"""
        manifest = self.fixtures['base-aerodrome-v2'] / 'manifest.json'
        p=subprocess.run(['node','-e',script,str(TOOLS/'r01_public_catalog_exact_sources.cjs'),str(manifest),str(self.root)],capture_output=True,text=True,timeout=120)
        self.assertEqual(p.returncode,0,p.stderr)

class SBFRecordedBuildTests(unittest.TestCase):
    def test_actual_builds_are_compared_in_full_and_mismatch_never_qualifies(self):
        import base64
        row=next(r for r in catalog.load_json(BASE/'catalog.json')['deployments'] if r['id']=='solana-raydium-cpmm')
        observation=catalog.json_blob(ROOT,row['runtime']['observation'])
        payload=base64.b64decode(observation['response']['result']['value'][1]['data'][0])[45:]
        def ref(path):return {'path':str(path.relative_to(ROOT)),'sha256':catalog.sha256(path.read_bytes())}
        row['sbf_build_attempts']=[ref(BASE/'solana-verifiable'/name) for name in ['cpmm-actual-sbf-comparison.json','cpmm-modern-actual-sbf-comparison.json']]
        results=catalog.validate_sbf_build_attempts(ROOT,row,payload)
        self.assertEqual(len(results),2)
        self.assertTrue(all(not r['executable_match'] for r in results))
        # A CLI execution has its own CatalogError class; imports must not turn
        # an expected negative build comparison into malformed evidence.
        import runpy
        cli=runpy.run_path(str(TOOLS/'r01_public_catalog.py'),run_name='r01_cli_probe')
        self.assertEqual(len(cli['validate_sbf_build_attempts'](ROOT,row,payload)),2)
        altered=bytearray(payload);altered[30]^=1
        with self.assertRaises(catalog.CatalogError):catalog.validate_sbf_build_attempts(ROOT,row,bytes(altered))

    def test_clmm_and_orca_actual_builds_remain_explicit_negative_evidence(self):
        import base64
        for protocol in ['raydium-clmm','orca-whirlpools']:
            row=next(r for r in catalog.load_json(BASE/'catalog.json')['deployments'] if r['protocol']==protocol)
            observation=catalog.json_blob(ROOT,row['runtime']['observation'])
            payload=base64.b64decode(observation['response']['result']['value'][1]['data'][0])[45:]
            p=BASE/'solana-verifiable'/(protocol+'-actual-sbf-comparison.json')
            row['sbf_build_attempts']=[{'path':str(p.relative_to(ROOT)),'sha256':catalog.sha256(p.read_bytes())}]
            with self.subTest(protocol=protocol):
                result=catalog.validate_sbf_build_attempts(ROOT,row,payload)
                self.assertFalse(result[0]['executable_match'])

class HistoryIdentityTests(unittest.TestCase):
    def setUp(self):
        self.catalog=catalog.load_json(BASE/'history-catalog-qualified.json')
        self.scope=catalog.load_json(BASE/'history-scope-qualified.json')
        self.replayed={'source_compiler_binding':catalog.load_json(BASE/'history/ethereum-fresh-04/source-execution-binding-report.json')}

    def test_real_scoped_rows_and_omission_duplicate_and_version_tamper(self):
        good=history.validate_history_catalog(self.catalog,self.scope,self.replayed)
        self.assertTrue(good['qualified'],good)
        for mutation in ['missing','duplicate','version','runtime','chain','hash','height','execution','proof']:
            bad=copy.deepcopy(self.catalog);scope=copy.deepcopy(self.scope)
            if mutation=='missing':bad['entries'].pop()
            elif mutation=='duplicate':bad['entries'].append(copy.deepcopy(bad['entries'][0]))
            elif mutation=='version':
                bad['entries'][1]['version']='runtime-sha256:'+'00'*32
                scope['required'][1]['version']=bad['entries'][1]['version']
            elif mutation=='runtime':bad['entries'][0]['runtime_sha256']='00'*32
            elif mutation=='chain':bad['entries'][0]['chain']='base';scope['required'][0]['chain']='base'
            elif mutation in ['hash','height']:
                bad['entries'][1]['anchor'][mutation]='0x'+'11'*32 if mutation=='hash' else 1
                scope['required'][1]['anchor']=copy.deepcopy(bad['entries'][1]['anchor'])
            elif mutation=='execution':bad['entries'][1]['execution_case']['case_index']=1
            else:bad['entries'][0]['proof']['all_accounts']['sha256']='00'*32
            with self.subTest(mutation=mutation):self.assertFalse(history.validate_history_catalog(bad,scope,self.replayed)['qualified'])

    def test_unreported_balance_storage_code_override_is_rejected(self):
        directory=BASE/'history/ethereum-fresh-04'
        loaded=history.load_json
        for kind in ['balance_overrides','storage_overrides','code_overrides']:
            def altered(path):
                value=loaded(path)
                if Path(path).name=='fork-execution.json':value['overrides'][kind]=[{'address':'0x'+'11'*20,'value':'0x1'}]
                return value
            with self.subTest(kind=kind),patch.object(history,'load_json',side_effect=altered),self.assertRaises(catalog.CatalogError):history.environment_differences(directory,{'TIMESTAMP':4})
        with self.assertRaises(catalog.CatalogError):history.environment_differences(directory,{'BLOCKHASH':1})

if __name__=='__main__':unittest.main()
