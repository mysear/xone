"""Exact recovered source binding, including metadata and strict history identity."""
import base64
import copy
import json
import os
from pathlib import Path
import runpy
from shutil import copyfile
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

TOOLS=Path(__file__).resolve().parents[1]
sys.path.insert(0,str(TOOLS))
import r01_public_catalog as catalog
from r01_public_catalog_evm_acceptance import validate_execution
import r01_public_catalog_exact_replay as exact
import r01_public_catalog_history as history
from r01_fixed_evm_replay import ARCHIVES, ETHEREUM_ARCHIVE, ETHEREUM_BLOCK, unpack
from r01_native_catalog_fixtures import ETH_SOURCE, ETH_SOURCE_DIGEST, open_archive, read_member
ROOT=TOOLS.parents[2]
BASE=ROOT/'integration/test/source/deployment-catalog'

class ExactSourceBindingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.root = Path(directory.name)
        exact.stage_fixtures(cls.root)

    def test_exact_source_manifest_is_bound_to_catalog_runtime_and_full_input(self):
        row = exact.load_deployment(self.root, 'base-aerodrome-v2')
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
        report = exact.verify_recapture(self.root)
        records = {record['id']: record for record in report['entries']}
        self.assertEqual(set(records), set(targets))
        for deployment_id, expectation in targets.items():
            with self.subTest(deployment=deployment_id):
                recorded = records[deployment_id]
                self.assertTrue(recorded['metadata_exact'])
                if expectation is None:
                    self.assertEqual(recorded['implementation_targets'], [])
                else:
                    [target] = recorded['implementation_targets']
                    self.assertEqual((target['getter'], target['address']), expectation)
                    self.assertTrue(target['immutable_target'])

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
        manifest = self.root / exact.fixture_path('base-aerodrome-v2') / 'manifest.json'
        p=subprocess.run(['node','-e',script,str(TOOLS/'r01_public_catalog_exact_sources.cjs'),str(manifest),str(self.root)],capture_output=True,text=True,timeout=120)
        self.assertEqual(p.returncode,0,p.stderr)

class SBFRecordedBuildTests(unittest.TestCase):
    def deployment_payload(self, root, protocol):
        unpack(BASE / 'evidence/eight-chain-deployments-2026-11-28.tar.gz',
               'd7dfea4ce9388f7be14c7555501b72577486f31a525a17e45ea03eec1e419b23',
               workspace=root)
        source_catalog = catalog.load_json(root / BASE.relative_to(ROOT) / exact.STAGE / 'catalog.json')
        row = next(entry for entry in source_catalog['deployments'] if entry['protocol'] == protocol)
        observation = catalog.json_blob(root, row['runtime']['observation'])
        programdata = observation['response']['result']['value'][1]['data'][0]
        return row, base64.b64decode(programdata, validate=True)[45:]

    def comparison_ref(self, root, candidate):
        path = BASE.relative_to(ROOT) / 'sbf-recapture' / candidate / 'comparison.json'
        return {'path': path.as_posix(), 'sha256': catalog.sha256((root / path).read_bytes())}

    def test_actual_builds_are_compared_in_full_and_mismatch_never_qualifies(self):
        with TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            row, payload = self.deployment_payload(root, 'raydium-cpmm')
            unpack(BASE / 'evidence/raydium-cpmm-linux-sbf.tar.gz',
                   '54087c85069ae825230578871f45d3bf3995c903304ce3b80678ced311188d6f',
                   workspace=root)
            row['sbf_build_attempts'] = [self.comparison_ref(root, f'cpmm-linux-{candidate}')
                                        for candidate in ('unmapped', 'baseline', 'remap')]
            results = catalog.validate_sbf_build_attempts(root, row, payload)
            unmapped, baseline, remapped = results
            for result, offset in ((unmapped, 40), (baseline, 24)):
                self.assertFalse(result['executable_match'])
                self.assertEqual(result['first_byte_difference'], offset)
                self.assertEqual(result['reason'], 'SBF_BUILD_PREFIX_MISMATCH')
            self.assertTrue(remapped['executable_match'])
            self.assertEqual(remapped['comparison']['executable_file_bytes'], 749848)
            self.assertEqual(remapped['comparison']['allocation_padding_bytes'], 43976)
            self.assertTrue(remapped['compiler_reexecution_required_for_source_qualification'])

            # The CLI has its own CatalogError class. Expected mismatches must survive either import path.
            cli = runpy.run_path(str(TOOLS / 'r01_public_catalog.py'), run_name='r01_cli_probe')
            self.assertEqual(cli['validate_sbf_build_attempts'](root, row, payload), results)
            altered = bytearray(payload)
            altered[-1] ^= 1
            with self.assertRaisesRegex(catalog.CatalogError, 'SBF_BUILD_DEPLOYMENT_BINDING'):
                catalog.validate_sbf_build_attempts(root, row, bytes(altered))

            exact_ref = row['sbf_build_attempts'][-1]
            report = catalog.json_blob(root, exact_ref)
            report['full_programdata_payload_sha256'] = catalog.sha256(altered)
            (root / exact_ref['path']).write_text(json.dumps(report))
            row['sbf_build_attempts'] = [self.comparison_ref(root, 'cpmm-linux-remap')]
            with self.assertRaisesRegex(catalog.CatalogError, 'SBF_BUILD_RECORDED_MATCH'):
                catalog.validate_sbf_build_attempts(root, row, bytes(altered))

    def test_clmm_build_comparison_rechecks_exact_match_and_actual_mismatch(self):
        with TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            row, payload = self.deployment_payload(root, 'raydium-clmm')
            unpack(BASE / 'evidence/raydium-clmm-linux-sbf.tar.gz',
                   '69698e538df6449eac5cc363d0bb5fd0a2402120f53b7c1ca693bd7704e015a1',
                   workspace=root)
            row['sbf_build_attempts'] = [self.comparison_ref(root, f'clmm-linux-{candidate}')
                                        for candidate in ('remap', 'unmapped')]
            remapped, unmapped = catalog.validate_sbf_build_attempts(root, row, payload)
            self.assertTrue(remapped['executable_match'])
            self.assertEqual(remapped['comparison']['executable_file_bytes'], 1498416)
            self.assertEqual(remapped['comparison']['allocation_padding_bytes'], 201744)
            self.assertFalse(unmapped['executable_match'])
            self.assertEqual(unmapped['first_byte_difference'], 40)
            self.assertEqual(unmapped['reason'], 'SBF_BUILD_PREFIX_MISMATCH')

    def check_orca_build(self, version, filename, artifact_variable):
        default_artifact = ROOT / 'integration/artifacts/local/r01-orca-linux' / filename
        artifact = Path(os.environ.get(artifact_variable, default_artifact))
        self.assertTrue(artifact.is_file(), f'Missing pinned Linux {version} Whirlpool build: {artifact}')
        with TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            row, payload = self.deployment_payload(root, 'orca-whirlpools')
            report = catalog.load_json(BASE / f'sbf-builds/orca-whirlpools-linux-{version}.json')
            report_path = root / 'comparison.json'
            report_path.write_text(json.dumps(report))
            self.assertEqual(report['artifact']['path'], filename)
            copyfile(artifact, root / filename)
            row['sbf_build_attempts'] = [{
                'path': report_path.name, 'sha256': catalog.sha256(report_path.read_bytes()),
            }]
            result, = catalog.validate_sbf_build_attempts(root, row, payload)
            return result

    def test_orca_actual_build_remains_explicit_negative_evidence(self):
        result = self.check_orca_build('v152', 'whirlpool_modern.so', 'XONE_R01_ORCA_V152_ARTIFACT')
        self.assertFalse(result['executable_match'])
        self.assertEqual(result['first_byte_difference'], 24)
        self.assertEqual(result['reason'], 'SBF_BUILD_PREFIX_MISMATCH')

    def test_orca_linux_v144_build_rechecks_the_complete_deployed_executable(self):
        result = self.check_orca_build('v144', 'whirlpool_v144.so', 'XONE_R01_ORCA_V144_ARTIFACT')
        self.assertTrue(result['executable_match'])
        self.assertIsNone(result['first_byte_difference'])
        self.assertIsNone(result['reason'])
        self.assertEqual(result['comparison']['executable_file_bytes'], 1495896)
        self.assertEqual(result['comparison']['allocation_padding_bytes'], 8989819)
        self.assertTrue(result['compiler_reexecution_required_for_source_qualification'])

class HistoryIdentityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = TemporaryDirectory(prefix='xone-fixed-history-')
        cls.addClassCleanup(directory.cleanup)
        root = Path(directory.name).resolve()
        cls.enterClassContext(patch.object(history, 'ROOT', root))
        compiler_cases = {'0.5.16': 'bsc-pancake-v2', '0.7.6': 'base-aerodrome-slipstream'}
        for name, digest in (
            (ETHEREUM_ARCHIVE, ARCHIVES[ETHEREUM_ARCHIVE]), (ETH_SOURCE, ETH_SOURCE_DIGEST),
            *(exact.EXACT_CASES[case] for case in compiler_cases.values()),
        ):
            unpack(BASE / 'evidence' / name, digest, workspace=root)

        tools = root / TOOLS.relative_to(ROOT)
        tools.mkdir(parents=True)
        for name in ('evm_sources', 'evm_readonly', 'evm_commitments', 'proof', 'evm_trie', 'fork', 'sources'):
            file = f'r01_public_catalog_{name}.cjs'
            copyfile(TOOLS / file, tools / file)
        for name in ('stable-reference', 'receipt-root-reference'):
            modules = Path('integration/.runtime') / name / 'node_modules'
            (root / modules).parent.mkdir(parents=True)
            (root / modules).symlink_to(ROOT / modules, target_is_directory=True)

        base = root / BASE.relative_to(ROOT)
        capture = base / 'evm-continuation-v2' / ETHEREUM_BLOCK
        sources = base / 'ethereum-source-26511767.QtMdQkte' / 'bundle.json'
        bundle = catalog.load_json(sources)
        for compiler in bundle['compilers']:
            case = compiler_cases[compiler['version'].split('+')[0]]
            target = root / compiler['blob']['path']
            target.parent.mkdir(parents=True, exist_ok=True)
            copyfile(root / exact.fixture_path(case) / target.name, target)
        release_pin = Path(bundle['release_pins']['path'])
        (root / release_pin).parent.mkdir(parents=True)
        copyfile(ROOT / release_pin, root / release_pin)

        source_report = root / 'source-report.json'
        result = subprocess.run([
            'node', str(tools / 'r01_public_catalog_evm_sources.cjs'), str(capture), str(source_report),
            '--bundle', str(sources),
        ], capture_output=True, text=True, timeout=120)
        catalog.require(result.returncode == 0, result.stderr[-2500:])
        compiled = catalog.load_json(source_report)
        execution = catalog.load_json(capture / 'fork-execution.json')
        header_file = capture / 'prestate-evidence.json'
        prestate = catalog.load_json(header_file)
        anchor = compiled['anchor']
        capture_ref = capture.relative_to(root).as_posix()
        proof = {'all_accounts': {
            'path': header_file.relative_to(root).as_posix(), 'sha256': catalog.sha256(header_file.read_bytes()),
        }}
        binding = {'anchor': anchor, 'cases': [], 'related_v3_pools': []}
        rows = []

        for index, entry in enumerate(compiled['entries']):
            runtime = entry['pool_rebuild']['runtime_sha256']
            validated = validate_execution({
                **entry, 'chain': 'ethereum', 'chain_id': 1, 'anchor': anchor, 'pool_runtime_sha256': runtime,
            }, execution)
            identity = {'address': validated['pool'], 'actual_runtime_sha256': runtime}
            binding['cases'].append({**validated, 'identity': identity})
            version = f'runtime-sha256:{runtime}'
            if entry['protocol'] == 'uniswap-v3':
                factory_runtime = entry['factory_rebuild']['runtime_sha256']
                binding['factory'] = {'address': entry['factory'], 'runtime_sha256': factory_runtime}
                rows.append({
                    'id': f"{entry['id']}-factory", 'chain': 'ethereum', 'protocol': entry['protocol'],
                    'role': 'factory', 'address': entry['factory'], 'anchor': anchor,
                    'runtime_sha256': factory_runtime, 'version': f'runtime-sha256:{factory_runtime}',
                    'proof': proof, 'execution_case': {'kind': 'source-verified-factory-associated-pool',
                                                      'directory': capture_ref, 'pool': entry['pool']},
                })
                code = next(account['code'] for account in prestate['deployments'] if account['address'] == entry['pool'])
                template = bytearray.fromhex(code[2:])
                for immutable in entry['pool_rebuild']['immutable_bindings'].values():
                    for reference in immutable['references']:
                        start, length = reference['start'], reference['length']
                        template[start:start + length] = bytes(length)
                template_hash = catalog.sha256(template)
                binding['related_v3_pools'].append({**identity, 'runtime_template_sha256': template_hash})
                version = f'pool-template-sha256:{template_hash}'
            rows.append({
                'id': f"{entry['id']}-pool", 'chain': 'ethereum', 'protocol': entry['protocol'],
                'role': 'pool', 'address': entry['pool'], 'anchor': anchor, 'proof': proof,
                'runtime_sha256': runtime, 'version': version,
                'execution_case': {'kind': 'actual-original-runtime-net-recipient', 'directory': capture_ref,
                                   'case_index': index},
            })
        cls.catalog = {'entries': rows, 'capture_directory': capture_ref}
        cls.scope = {'required': copy.deepcopy(rows)}
        cls.replayed = {'source_compiler_binding': binding}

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
            elif mutation=='execution':bad['entries'][0]['execution_case']['case_index']=1
            else:bad['entries'][0]['proof']['all_accounts']['sha256']='00'*32
            with self.subTest(mutation=mutation):self.assertFalse(history.validate_history_catalog(bad,scope,self.replayed)['qualified'])


class HistoryEnvironmentTests(unittest.TestCase):
    def test_unreported_balance_storage_code_override_is_rejected(self):
        member = BASE.relative_to(ROOT) / 'evm-continuation-v2' / ETHEREUM_BLOCK / 'prestate-evidence.json'
        with open_archive(ETHEREUM_ARCHIVE, ARCHIVES[ETHEREUM_ARCHIVE]) as archive:
            original = read_member(archive, member.as_posix())['block']

        local = {**original, 'timestamp': hex(int(original['timestamp'], 16) + 1)}
        override_kinds = ('balance_overrides', 'storage_overrides', 'code_overrides')
        execution = {
            'cases': [{'protocol': 'uniswap-v2', 'deposit': {'before_header': local}}],
            'overrides': {kind: [] for kind in override_kinds},
        }
        execution['overrides']['original_chain_hardfork_equivalence_claimed'] = False
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'prestate-evidence.json').write_text(json.dumps({'block': original}))
            execution_file = root / 'fork-execution.json'
            execution_file.write_text(json.dumps(execution))
            report = history.environment_differences(root, {'TIMESTAMP': 4})
            self.assertEqual(report['cases'][0]['original_H'], 26511767)
            self.assertEqual(report['cases'][0]['header_differences'], {
                'timestamp': {'original': original['timestamp'], 'local': local['timestamp']},
            })
            with self.assertRaisesRegex(catalog.CatalogError, 'ORIGINAL_BLOCKHASH_SEMANTICS_NOT_BOUND'):
                history.environment_differences(root, {'BLOCKHASH': 1})

            for kind in override_kinds:
                altered = copy.deepcopy(execution)
                altered['overrides'][kind] = [{'address': '0x' + '11' * 20, 'value': '0x1'}]
                execution_file.write_text(json.dumps(altered))
                with self.subTest(kind=kind), self.assertRaisesRegex(
                    catalog.CatalogError, f'HISTORY_UNSUPPORTED_STATE_OVERRIDE:{kind}',
                ):
                    history.environment_differences(root, {'TIMESTAMP': 4})

if __name__=='__main__':unittest.main()
