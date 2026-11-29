"""Bounded getter planning and admission against retained original VM evidence."""
import copy
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
import r01_getter_proofs as m
from r01_fixed_evm_replay import ARCHIVES, BASE_BLOCK, unpack

CATALOG = m.ROOT / 'integration/test/source/deployment-catalog'
PARENT_ARCHIVE = (
    'fresh-getter-parents-2026-11-30.tar.gz',
    '0ef4c048493d9ff8d6a835fc5a2665f8523c5f071bb0ea3553489417d0a748d0',
)


class GetterPlanTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        m.OUTPUT_ROOT.mkdir(parents=True, exist_ok=True)
        workspace = tempfile.TemporaryDirectory(prefix='xone-base-getter-plan-', dir=m.OUTPUT_ROOT)
        cls.addClassCleanup(workspace.cleanup)
        cls.root = Path(workspace.name).resolve()
        for filename in ('fixed-evm-2026-11-28.tar.gz', 'base-v3-aerodrome-v2-63180533.tar.gz'):
            unpack(CATALOG / 'evidence' / filename, ARCHIVES[filename], workspace=cls.root)
        data = cls.root / CATALOG.relative_to(m.ROOT)
        cls.bank = data / 'evm-continuation-v2' / BASE_BLOCK
        deployment = data / 'evm-normal-v4/base-uniswap-v3-fixed-h.ustwe78e'
        cls.probe = deployment / 'probe-01.json'
        cls.probe_input = deployment / 'input-01.json'
        cls.original = m.load_json(cls.probe)
        cls.row = m.load_json(cls.probe_input)['row']
        cls.tool_dir = cls.root / TOOLS.relative_to(m.ROOT)
        cls.tool_dir.mkdir(parents=True)
        for filename in ('r01_public_catalog_evm_readonly.cjs', 'r01_public_catalog_evm_trie.cjs',
                         'r01_public_catalog_fork.cjs', 'r01_public_catalog_evm_commitments.cjs',
                         'r01_public_catalog_proof.cjs'):
            shutil.copyfile(TOOLS / filename, cls.tool_dir / filename)
        (cls.root / 'integration/.runtime').symlink_to(m.ROOT / 'integration/.runtime', target_is_directory=True)
        cls.values = {c['data']: c['value'] for c in cls.original['calls']}
        cls.slot0 = cls.values['0x3850c7bd']
        cls.spacing_word = cls.values['0xd0c93a7c']
        cls.tick = m.signed_word(cls.slot0[66:130])
        cls.spacing = m.signed_word(cls.spacing_word[2:])
        cls.bitmap_data = next(k for k in cls.values if k.startswith('0x5339c296'))
        cls.bitmap = cls.values[cls.bitmap_data]
        cls.plan = m.slot_plan(cls.tick, cls.spacing, cls.bitmap)

    def test_complete_retained_original_vm_sload_set(self):
        # This is a comparison with the VM ledger, not another implementation
        # of Solidity mapping arithmetic. Every observed key must be present.
        self.assertTrue(self.original['passed'])
        self.assertEqual(self.original['missing'], [])
        self.assertEqual(len(self.original['calls']), 263)
        sloads = [s for c in self.original['calls'] for s in c['sloads']]
        self.assertTrue(all({'address', 'key', 'code_address', 'value'} <= set(s)
                            for s in sloads))
        self.assertTrue(all(c['all_code_and_storage_MPT_bound'] for c in self.original['calls']))
        pool = self.row['pool']
        self.assertEqual({s['address'] for s in sloads}, {pool})
        self.assertEqual({s['code_address'] for s in sloads}, {pool})
        actual = {s['key'] for s in sloads}
        self.assertEqual(len(actual), 1023)
        self.assertEqual(set(self.plan['keys']), actual)
        self.assertEqual(len(self.plan['keys']), len(actual))
        tick_calls = [c for c in self.original['calls'] if c['data'].startswith('0xf30dba93')]
        self.assertEqual(len(tick_calls), 255)
        self.assertEqual(self.plan['ticks'], [m.signed_word(c['data'][10:]) for c in tick_calls])
        # Each four-word Tick.Info group is checked against its own VM call.
        for index, call in enumerate(tick_calls):
            self.assertEqual(set(self.plan['keys'][3 + index * 4:7 + index * 4]),
                             {s['key'] for s in call['sloads']})
        print('retained original VM: 263 calls / 1023 exact keys; source sha256=' +
              hashlib.sha256(self.probe.read_bytes()).hexdigest())

    def test_negative_tick_floor_and_word_edges(self):
        for tick, spacing, word in [(-1, 10, -1), (-10, 10, -1), (-2559, 10, -1),
                                    (-2560, 10, -1), (-2561, 10, -2),
                                    (0, 10, 0), (2559, 10, 0), (2560, 10, 1)]:
            with self.subTest(tick=tick):
                p = m.slot_plan(tick, spacing, '0x1')
                self.assertEqual(p['word'], word)
                self.assertEqual(p['ticks'], [word * 256 * spacing])
                self.assertEqual(len(p['keys']), 7)
        self.assertLess(self.tick, 0)
        self.assertNotEqual(self.tick % self.spacing, 0)
        self.assertEqual(self.plan['word'], self.tick // self.spacing // 256)

    def test_empty_bitmap_and_bounds(self):
        for tick in (-887272, 887272):
            self.assertEqual(len(m.slot_plan(tick, 1, '0x0')['keys']), 3)
        self.assertEqual(m.slot_plan(887272, 1, hex(1 << (887272 % 256)))['ticks'], [887272])
        self.assertEqual(m.slot_plan(-887272, 1, hex(1 << (-887272 % 256)))['ticks'], [-887272])
        self.assertEqual(len(m.slot_plan(0, 32767, '0x1')['keys']), 7)
        full_word = m.slot_plan(0, 1, '0x' + 'f' * 64)
        self.assertEqual(full_word['ticks'], list(range(256)))
        self.assertEqual(len(full_word['keys']), 1027)

    def test_malformed_and_out_of_bounds_plans(self):
        cases = [(True, 10, '0x0'), (1.5, 10, '0x0'), ('1', 10, '0x0'),
                 (-887273, 10, '0x0'), (887273, 10, '0x0'),
                 (0, False, '0x0'), (0, 0, '0x0'), (0, -1, '0x0'),
                 (0, 32768, '0x0'), (0, 1.5, '0x0'),
                 (0, 10, None), (0, 10, '0x'), (0, 10, '0x-1'),
                 (0, 10, '0x' + 'f' * 65), (0, 10, '0x1_0'),
                 (887272, 1, hex(1 << 255)), (-887272, 1, '0x1')]
        # One Node process exercises the exported planner's rejection surface.
        script = """const {slotsForWord}=require(process.argv[1]);
        const assert=require('node:assert/strict');
        for(const args of JSON.parse(process.argv[2]))assert.throws(()=>slotsForWord(...args));"""
        run = subprocess.run(['node', '-e', script, str(TOOLS / 'r01_getter_slots.cjs'),
                              json.dumps(cases)], capture_output=True, text=True, timeout=20)
        self.assertEqual(run.returncode, 0, run.stderr)

    def test_cli_input_budget(self):
        run = subprocess.run(['node', str(TOOLS / 'r01_getter_slots.cjs')],
                             input=' ' * 4097, text=True, capture_output=True, timeout=20)
        self.assertNotEqual(run.returncode, 0)
        self.assertIn('GETTER_PLAN_INPUT_BUDGET', run.stderr)

    def test_signed_words_are_strict_hex_and_signed(self):
        self.assertEqual(m.signed_word('f' * 64), -1)
        self.assertEqual(m.signed_word('0' * 64), 0)
        for word in (None, 1, '0' * 63, '0' * 65, '0' * 63 + '_',
                     ' ' + '0' * 63, '+' + '0' * 63, '0' * 63 + 'g'):
            with self.subTest(word=word), self.assertRaisesRegex(ValueError, 'GETTER_ABI_WORD'):
                m.signed_word(word)

    def test_closure_accepts_actual_vm_and_rejects_tampering(self):
        row = self.row
        m.verify_closure(self.original, row, self.plan, self.slot0, self.spacing_word, self.bitmap)
        changes = [({'anchor': {'height': 1, 'hash': '0x00'}}, 'GETTER_REPLAY_ANCHOR'),
                   ({'passed': False}, 'GETTER_PROOF_CLOSURE_INCOMPLETE'),
                   ({'normal_admission_rejection': 'rejected'}, 'GETTER_PROOF_CLOSURE_INCOMPLETE'),
                   ({'public_network_requests': 1}, 'GETTER_REPLAY_AUTHORITY')]
        for fields, error in changes:
            with self.subTest(fields=fields), self.assertRaisesRegex(ValueError, error):
                m.verify_closure(self.original | fields, row, self.plan,
                                 self.slot0, self.spacing_word, self.bitmap)
        short = copy.deepcopy(self.original)
        short['calls'].pop()
        with self.assertRaisesRegex(ValueError, 'GETTER_REPLAY_CALL_SET'):
            m.verify_closure(short, row, self.plan, self.slot0, self.spacing_word, self.bitmap)
        tampered = copy.deepcopy(self.original)
        tampered['calls'][-1]['sloads'][0]['key'] = '0x' + '0' * 64
        with self.assertRaisesRegex(ValueError, 'GETTER_VM_SLOT_SET_DIFFERENCE'):
            m.verify_closure(tampered, row, self.plan, self.slot0, self.spacing_word, self.bitmap)
        with self.assertRaisesRegex(ValueError, 'GETTER_ABI_VM_DIFFERENCE'):
            m.verify_closure(self.original, row, self.plan, self.slot0,
                             self.spacing_word, '0x0')

    def test_complete_replay_plan_matches_authenticated_read_set(self):
        row = self.row
        self.assertEqual(m.replay_slot_plan(self.original, row), self.plan)
        broken = copy.deepcopy(self.original)
        broken['calls'][-1]['sloads'].pop()
        # A success flag cannot replace the exact read-set closure.
        with self.assertRaisesRegex(ValueError, 'GETTER_VM_SLOT_SET_DIFFERENCE'):
            m.replay_slot_plan(broken, row)

    def test_complete_new_replay_never_reacquires_public_state(self):
        row = self.row
        with tempfile.TemporaryDirectory(prefix='r01-getter-fastpath-', dir=m.OUTPUT_ROOT) as tmp:
            folder = Path(tmp)
            log = folder / 'worker.log'
            log.write_text('mocked worker boundary; real VM execution has a separate test\n')
            def worker(input_path, output, stem, report):
                report[stem + '_probe'] = m.reference(self.probe)
                report[stem + '_replay_log'] = m.reference(log)
                return self.original
            with patch.object(m, 'OUTPUT_ROOT', folder), \
                    patch.object(m, 'FRESH_ROOT', self.bank.parent), \
                    patch.object(m, 'fresh_row', return_value=(row, {})), \
                    patch.object(m, 'replay', side_effect=worker) as run, \
                    patch.object(m, 'fetch_rpc', side_effect=AssertionError('unexpected public read')):
                result = m.capture(self.probe_input, self.bank, folder / 'r01-getter-complete')
            run.assert_called_once()
            self.assertTrue(result['passed'])
            self.assertFalse(result['full_R01_qualified'])
            self.assertEqual(result['rpc_attempts'], 0)
            self.assertEqual(result['proof_slots'], 1023)
            self.assertEqual(result['getter_probe_copy_of'], m.reference(self.probe))
            copied = m.ROOT / result['getter_probe']['path']
            self.assertEqual(copied.read_bytes(), self.probe.read_bytes())

    def test_rerun_original_vm_against_retained_mpt(self):
        # Reexecute a real ticks getter; retain no modified runtime/state fixtures.
        script = """const fs=require('node:fs'),path=require('node:path'),assert=require('node:assert/strict');
        const m=require(process.argv[1]),g=JSON.parse(fs.readFileSync(process.argv[2]));
        const input=JSON.parse(fs.readFileSync(g.input.path));
        (async()=>{const bank=await m.loadBank(input.row.directory,
          input.supplements.map(r=>r.path));const vm=await m.runtime(bank);
        try{const expected=g.calls.find(c=>c.data.startsWith('0xf30dba93'));
          const actual=await vm.view(expected.to,expected.data);
          assert.equal(actual.error,null);assert.equal(actual.value,expected.value);
          assert.equal(actual.all_code_and_storage_MPT_bound,true);
          assert.deepEqual(actual.sloads,expected.sloads);
          console.log('original VM/MPT ticks rerun: '+actual.sloads.length+' exact SLOAD entries');
        }finally{await vm.close();}})().catch(e=>{console.error(e.stack);process.exitCode=1;});"""
        run = subprocess.run(['node', '-e', script, str(self.tool_dir / 'r01_public_catalog_evm_readonly.cjs'),
                              str(self.probe)], cwd=self.root, capture_output=True, text=True, timeout=60)
        self.assertEqual(run.returncode, 0, run.stderr)
        print(run.stdout.strip())

    def test_schema5_rejects_a_different_prestate_file(self):
        archived = m.load_json(self.probe_input)
        archived['schema_version'] = 5
        relative = self.probe_input.relative_to(self.root).as_posix()
        archived['row']['inputs']['prestate'] = {
            'path': relative, 'sha256': hashlib.sha256(self.probe_input.read_bytes()).hexdigest()}
        source = self.root / 'wrong-selected-prestate.json'
        source.write_text(json.dumps(archived))
        out = self.root / 'wrong-selected-prestate-result.json'
        run = subprocess.run(['node', str(self.tool_dir / 'r01_public_catalog_evm_readonly.cjs'),
                              str(source), str(out)], cwd=self.root, capture_output=True, text=True, timeout=20)
        self.assertNotEqual(run.returncode, 0)
        self.assertIn('READONLY_PRESTATE_PATH', run.stderr)
        self.assertFalse(out.exists())


class FreshAdmissionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        m.OUTPUT_ROOT.mkdir(parents=True, exist_ok=True)
        workspace = tempfile.TemporaryDirectory(prefix='xone-fresh-getter-', dir=m.OUTPUT_ROOT)
        cls.addClassCleanup(workspace.cleanup)
        root = Path(workspace.name).resolve()
        for filename in ('fixed-evm-2026-11-28.tar.gz', 'op-arbitrum-fixed-2026-11-28.tar.gz'):
            unpack(CATALOG / 'evidence' / filename, ARCHIVES[filename], workspace=root)
        filename, digest = PARENT_ARCHIVE
        unpack(CATALOG / 'evidence' / filename, digest, workspace=root)
        data = root / CATALOG.relative_to(m.ROOT)
        cls.fresh_root = root / 'fresh'
        cls.previous_paths = {}
        for chain, block in (('polygon', 'polygon-getter-anchor.6x8jv5hh'),
                             ('arbitrum', 'anchor-iteration-ee66n2qk/arbitrum')):
            source = data / 'evm-continuation-v2' / block
            if chain == 'arbitrum':
                cls.recovered = source / 'prestate-evidence-v2.json'
            destination = cls.fresh_root / chain
            destination.mkdir(parents=True)
            for _, filename in m.INPUT_FILES:
                shutil.copyfile(source / filename, destination / filename)
            anchor = m.load_json(source / 'anchor.json')
            for field in ('header', 'genesis'):
                wire = root / anchor[field]['path']
                observed = m.reference(wire)
                m.require(observed['sha256'] == anchor[field]['sha256'], 'GETTER_FIXTURE_SOURCE_HASH')
                anchor[field] = observed
            (destination / 'anchor.json').write_text(json.dumps(anchor) + '\n')

            records = data / 'evidence/fresh-getter-parents' / chain
            block = m.load_json(source / 'prestate-evidence.json')['block']
            previous_number = int(block['number'], 16) - 1
            header = m.load_json(records / 'header.json')
            result = header['response']['result']
            m.require(header['method'] == 'eth_getBlockByNumber' and header['params'] == [hex(previous_number), False]
                      and result['number'] == hex(previous_number) and result['hash'] == block['parentHash'],
                      'GETTER_FIXTURE_PARENT_HEADER')
            case = m.load_json(source / 'execution-plan.json')['cases'][0]
            previous = {'id': case['catalog_deployment_id'], 'chain': chain, 'protocol': case['protocol'],
                        'chain_id': anchor['anchor']['chain_id'], 'chain_key': anchor['anchor']['chain_key'],
                        'genesis_hash': anchor['genesis_hash'],
                        'anchor': {'height': previous_number, 'hash': result['hash']}}
            for role in ('pool', 'factory'):
                code = m.load_json(records / f'{role}.json')
                address = case[role]
                runtime_hash = hashlib.sha256(bytes.fromhex(code['response']['result'][2:])).hexdigest()
                m.require(code['method'] == 'eth_getCode' and code['params'] == [address, hex(previous_number)]
                          and runtime_hash == case[f'{role}_runtime_sha256'], 'GETTER_FIXTURE_PARENT_RUNTIME')
                previous[role] = address
                previous[f'{role}_runtime_sha256'] = runtime_hash
            path = root / f'{chain}-previous.json'
            previous_input = {'schema_version': 4, 'row': previous}
            if chain == 'arbitrum':
                retained_parent = CATALOG / 'evidence/arbitrum-getter-parent-528150485.json'
                m.require(m.load_json(retained_parent) == previous_input, 'GETTER_FIXTURE_PARENT_INPUT')
            path.write_text(json.dumps(previous_input) + '\n')
            cls.previous_paths[chain] = path
        cls.polygon = cls.fresh_root / 'polygon'
        cls.arbitrum = cls.fresh_root / 'arbitrum'

    def setUp(self):
        self.previous = m.load_json(self.previous_paths['polygon'])
        self.files = {name: m.load_json(self.polygon / name) for _, name in m.INPUT_FILES}
        self.original_load = m.load_json

    def admit(self, mutate=None, previous=None):
        files = copy.deepcopy(self.files)
        if mutate:
            mutate(files)
        def load(path):
            path = Path(path)
            return files[path.name] if path.parent == self.polygon and path.name in files else self.original_load(path)
        with patch.object(m, 'load_json', side_effect=load):
            return m.fresh_row(self.previous if previous is None else previous, self.polygon)

    def test_actual_fresh_polygon_admission(self):
        row, anchor = self.admit()
        self.assertEqual(row['anchor']['height'], 98087772)
        self.assertEqual(row['anchor']['hash'], anchor['anchor']['hash'])
        self.assertEqual(row['inputs']['prestate'], m.reference(self.polygon / 'prestate-evidence.json'))
        self.assertNotIn('source_runtime', row['inputs'])

    def test_chain_and_version_mismatches(self):
        for mutation, error in [
            (lambda f: f['anchor.json'].__setitem__('schema_version', 3), 'GETTER_FRESH_VERSION'),
            (lambda f: f['prestate-evidence.json'].__setitem__('schema_version', 1), 'GETTER_FRESH_VERSION'),
            (lambda f: f['prestate-evidence.json'].__setitem__('chain', 'arbitrum'), 'GETTER_CHAIN_BINDING'),
            (lambda f: f['prestate-evidence.json'].__setitem__('chain_id', '42161'), 'GETTER_CHAIN_BINDING'),
            (lambda f: f['anchor.json']['anchor'].__setitem__('chain_id', 42161), 'GETTER_CHAIN_BINDING'),
            (lambda f: f['fork-execution.json'].__setitem__('chain_id', 42161), 'GETTER_CHAIN_BINDING'),
        ]:
            with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                self.admit(mutation)
        with self.assertRaisesRegex(ValueError, 'GETTER_PREVIOUS_VERSION'):
            self.admit(previous=self.previous | {'schema_version': 5})
        bad = copy.deepcopy(self.previous)
        bad['row']['chain_id'] = 42161
        with self.assertRaisesRegex(ValueError, 'GETTER_CHAIN_BINDING'):
            self.admit(previous=bad)

    def test_anchor_root_timestamp_genesis_runtime_and_state_mismatches(self):
        for mutation, error in [
            (lambda f: f['anchor.json']['anchor'].__setitem__('height', self.previous['row']['anchor']['height']), 'GETTER_NEW_ANCHOR_REQUIRED'),
            (lambda f: f['prestate-evidence.json'].__setitem__('expected_block_hash', '0x00'), 'GETTER_HEADER_BINDING'),
            (lambda f: f['anchor.json']['anchor'].__setitem__('hash', '0x00'), 'GETTER_HEADER_BINDING'),
            (lambda f: f['anchor.json']['anchor'].__setitem__('state_root', '0x00'), 'GETTER_HEADER_BINDING'),
            (lambda f: f['anchor.json']['anchor'].__setitem__('timestamp', 1), 'GETTER_HEADER_BINDING'),
            (lambda f: f['anchor.json']['anchor']['native_state_semantics'].__setitem__('state_height', 1), 'GETTER_STATE_ANCHOR_BINDING'),
            (lambda f: f['anchor.json'].__setitem__('genesis_hash', '0x00'), 'GETTER_GENESIS_BINDING'),
            (lambda f: next(d for d in f['prestate-evidence.json']['deployments'] if d['address'] == self.previous['row']['pool']).__setitem__('code', '0x00'), 'GETTER_RUNTIME_VERSION_CHANGED'),
            (lambda f: f['fork-execution.json']['anchor'].__setitem__('timestamp', 1), 'GETTER_EXECUTION_ANCHOR'),
            (lambda f: f['fork-execution.json'].__setitem__('storage_overrides', [{}]), 'GETTER_ORIGINAL_STATE_REQUIRED'),
        ]:
            with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                self.admit(mutation)

    def test_source_digest_and_deployment_identity_mismatch(self):
        for mutation, error in [
            (lambda f: f['anchor.json']['header'].__setitem__('sha256', '0' * 64), 'BLOB_HASH'),
            (lambda f: f['anchor.json']['genesis'].__setitem__('sha256', '0' * 64), 'BLOB_HASH'),
            (lambda f: f['execution-plan.json']['cases'][0].__setitem__('pool', '0x00'), 'GETTER_DEPLOYMENT_BINDING'),
            (lambda f: f['prestate-evidence.json']['deployments'].append(f['prestate-evidence.json']['deployments'][0]), 'GETTER_DUPLICATE_ACCOUNT'),
        ]:
            with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                self.admit(mutation)

    def test_actual_arbitrum_missing_accounts_stay_rejected(self):
        previous = m.load_json(self.previous_paths['arbitrum'])
        evidence = m.load_json(self.arbitrum / 'prestate-evidence.json')
        self.assertEqual({p['address'] for p in evidence['missing_proofs']}, {
            '0x000000000000000000000000000000000000cafe',
            '0x00000000000000000000000000000000000a4b05',
            '0x2bbbd8e26fecbef5ec9a31dd4159dbb0d3c55c2e',
            '0x82af49447d8a07e3bd95bd0d56f35241523fbab1',
            '0xaf88d065e77c8cc2239327c5edb3a432268e5831'})
        with self.assertRaisesRegex(ValueError, 'GETTER_BASE_PRESTATE_INCOMPLETE'):
            m.fresh_row(previous, self.arbitrum)

    def test_arbitrum_recovery_preserves_original_accounts_and_anchor(self):
        previous = m.load_json(self.previous_paths['arbitrum'])
        recovered = m.load_json(self.recovered)
        original = m.load_json(self.arbitrum / 'prestate-evidence.json')
        with tempfile.TemporaryDirectory(dir=self.fresh_root) as tmp:
            directory = Path(tmp)
            for _, filename in m.INPUT_FILES:
                shutil.copyfile(self.arbitrum / filename, directory / filename)
            selected = directory / self.recovered.name
            shutil.copyfile(self.recovered, selected)
            row, _ = m.fresh_row(previous, directory)
            self.assertEqual(row['anchor']['height'], 528150486)
            self.assertEqual(row['inputs']['prestate'], m.reference(selected))

            for field, error in (
                ('block', 'GETTER_RECOVERED_PRESTATE_CHANGED'),
                ('original', 'GETTER_RECOVERED_PRESTATE_CHANGED'),
                ('accounts', 'GETTER_RECOVERED_PRESTATE_ACCOUNTS'),
                ('source', 'GETTER_RECOVERED_PRESTATE_SOURCE'),
                ('slot', 'GETTER_PROOF_KEYS'),
            ):
                broken = copy.deepcopy(recovered)
                added = broken['deployments'][len(original['deployments']):]
                if field == 'block':
                    broken['block']['stateRoot'] = '0x' + '0' * 64
                elif field == 'original':
                    broken['deployments'][0]['code'] = '0x'
                elif field == 'accounts':
                    broken['deployments'].pop()
                elif field == 'source':
                    added[0].pop('proof_source')
                else:
                    next(row['proof']['storageProof'] for row in added if row['proof']['storageProof']).pop()
                selected.write_text(json.dumps(broken))
                with self.subTest(field=field), self.assertRaisesRegex(ValueError, error):
                    m.fresh_row(previous, directory)

    def test_proof_key_set_cannot_duplicate_omit_or_overflow(self):
        proof = {'address': '0xabc', 'accountProof': ['0xc0'],
                 'storageProof': [{'key': '0x0', 'proof': []}, {'key': '0x4', 'proof': []}]}
        keys = ['0x' + format(n, '064x') for n in (0, 4)]
        m.verify_proof_candidate(proof, '0xABC', keys)
        for storage in ([{'key': '0x0'}, {'key': '0x0'}], [{'key': '0x0'}],
                        [{'key': '0x' + 'f' * 65}], [{'key': '-1'}]):
            with self.subTest(storage=storage), self.assertRaisesRegex(ValueError, 'GETTER_PROOF_KEY'):
                m.verify_proof_candidate(proof | {'storageProof': storage}, '0xabc', keys)
        with self.assertRaisesRegex(ValueError, 'GETTER_PROOF_ADDRESS'):
            m.verify_proof_candidate(proof, '0xdef', keys)

    def test_output_scope_and_rejection_report_without_network(self):
        with tempfile.TemporaryDirectory(prefix='r01-getter-test-', dir=m.OUTPUT_ROOT) as tmp:
            with patch.multiple(m, OUTPUT_ROOT=Path(tmp), FRESH_ROOT=self.fresh_root), \
                    patch.object(m, 'fetch_rpc') as fetch:
                with self.assertRaisesRegex(ValueError, 'GETTER_NEW_OUTPUT'):
                    m.capture(self.previous_paths['polygon'], self.polygon, Path(tmp) / 'outside-prefix')
                previous = self.previous_paths['arbitrum']
                output = Path(tmp) / 'r01-getter-rejected'
                report = m.capture(previous, self.arbitrum, output)
                self.assertFalse(report['passed'])
                self.assertFalse(report['full_R01_qualified'])
                self.assertEqual(report['error'], 'GETTER_BASE_PRESTATE_INCOMPLETE')
                self.assertEqual(m.load_json(output / 'report.json'), report)
                fetch.assert_not_called()
                with self.assertRaisesRegex(ValueError, 'GETTER_NEW_OUTPUT'):
                    m.capture(previous, self.arbitrum, output)
                with self.assertRaisesRegex(ValueError, 'GETTER_FRESH_DIRECTORY'):
                    m.capture(self.previous_paths['polygon'], CATALOG / 'evm-continuation-v2/polygon-01',
                              Path(tmp) / 'r01-getter-old')


if __name__ == '__main__':
    unittest.main()
