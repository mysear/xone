"""R01 additive history, metadata and exact executable boundary regressions."""
import importlib.util
import copy
import subprocess
import tarfile
import tempfile
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

TOOLS=Path(__file__).resolve().parents[1]
sys.path.insert(0,str(TOOLS))
import r01_public_catalog as catalog


def fixed_archive(name):
    from r01_fixed_evm_replay import ARCHIVES, BASE

    path = BASE / 'evidence' / name
    catalog.require(catalog.sha256(path.read_bytes()) == ARCHIVES[name], 'FIXED_ARCHIVE_DIGEST')
    return tarfile.open(path, 'r:gz')


class MetadataTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        global metadata
        import r01_public_catalog_metadata as metadata

    def test_cbor_content_address_comes_from_exact_runtime_trailer(self):
        trailer=bytes.fromhex('a2646970667358221220'+'12'*32+'64736f6c6343000813')
        runtime=b'\x60\x00'+trailer+len(trailer).to_bytes(2,'big')
        result=metadata.runtime_metadata(runtime)
        self.assertEqual(result['compiler_version'],'0.8.19')
        self.assertEqual(result['ipfs_cid'],catalog.b58encode(bytes.fromhex('1220'+'12'*32)))
        self.assertEqual(result['metadata_offset'],2)
        for bad in [runtime[:-1], b'\x60\x00\xff\xff',b'\x60\x00\xa0\x00\x01']:
            with self.assertRaises(catalog.CatalogError):metadata.runtime_metadata(bad)

    def test_unknown_cbor_values_and_trailing_objects_are_not_stripped(self):
        raw=bytes.fromhex('a1646970667358221220'+'12'*32)+b'\x00'
        with self.assertRaises(catalog.CatalogError):metadata.runtime_metadata(b'\x60'+raw+len(raw).to_bytes(2,'big'))

class AnchorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        global history
        import r01_public_catalog_history as history

    def test_same_runtime_can_have_multiple_distinct_immutable_anchors(self):
        first={'chain':'ethereum','protocol':'uniswap-v2','version':'runtime-sha256:'+'ab'*32,'anchor':{'height':1,'hash':'0x'+'11'*32}}
        second=json.loads(json.dumps(first));second['anchor']={'height':2,'hash':'0x'+'22'*32}
        self.assertNotEqual(history.anchor_key(first),history.anchor_key(second))
        self.assertEqual(history.history_scope_errors([first,second],[first,second]),[])
        self.assertIn('DUPLICATE_HISTORY_ANCHOR',str(history.history_scope_errors([first,first],[first])))
        self.assertIn('HISTORY_ANCHOR_MISSING',str(history.history_scope_errors([first],[first,second])))

    def test_reusing_height_with_changed_hash_does_not_replace_prior_anchor(self):
        row={'chain':'ethereum','protocol':'uniswap-v2','version':'runtime-sha256:'+'ab'*32,'anchor':{'height':1,'hash':'0x'+'11'*32}}
        changed=json.loads(json.dumps(row));changed['anchor']['hash']='0x'+'22'*32
        self.assertIn('HISTORY_ANCHOR_MISSING',str(history.history_scope_errors([changed],[row])))


class ForkBoundaryTests(unittest.TestCase):
    def test_public_fork_archive_rejects_every_write_method(self):
        import r01_public_catalog_history as h
        for method in ['eth_sendRawTransaction','eth_sendTransaction','evm_setAccountBalance','personal_unlockAccount']:
            with self.subTest(method=method),self.assertRaisesRegex(catalog.CatalogError,'READ_ONLY_FORK_METHOD'):
                h.pin_request(method,[],100,'0x'+'11'*32)
        self.assertEqual(h.pin_request('eth_getBalance',['0x'+'12'*20,'latest'],100,'0x'+'11'*32)[1],'0x64')
        with self.assertRaises(catalog.CatalogError):h.pin_request('eth_getBalance',['0x'+'12'*20,'0x65'],100,'0x'+'11'*32)
        with self.assertRaises(catalog.CatalogError):h.pin_request('eth_getBlockByNumber',['0x65',False],100,'0x'+'11'*32)


class EthereumFixedBlockTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        from r01_fixed_evm_replay import ETHEREUM_ARCHIVE, ETHEREUM_BLOCK, HISTORY

        member = (HISTORY / ETHEREUM_BLOCK / 'prestate-evidence.json').relative_to(catalog.ROOT)
        with fixed_archive(ETHEREUM_ARCHIVE) as bundle, bundle.extractfile(member.as_posix()) as fixture:
            cls.evidence = fixture.read().decode('utf-8')

    def run_node(self, module, script):
        result = subprocess.run(
            ['node', '-e', script, str(TOOLS / module)], input=self.evidence,
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rpc_transaction_rlp_matches_signed_hashes_and_fixed_transaction_root(self):
        self.run_node('r01_public_catalog_evm_commitments.cjs', """
            const assert = require('node:assert/strict');
            const {verifyBody} = require(process.argv[1]);
            const {block, expected_block_hash} = JSON.parse(require('node:fs').readFileSync(0));
            (async () => {
                assert.equal(block.hash, expected_block_hash);
                const result = await verifyBody('ethereum', block);
                assert.equal(result.transactions, 226);
                const tampered = structuredClone(block);
                tampered.transactions[0].input += '00';
                await assert.rejects(verifyBody('ethereum', tampered), /RPC_TRANSACTION_SIGNED_HASH/);
            })().catch(error => { console.error(error); process.exitCode = 1; });
        """)

    def test_real_retained_proof_and_balance_code_storage_tamper(self):
        self.run_node('r01_public_catalog_proof.cjs', """
            const assert = require('node:assert/strict');
            const {verifyPrestate} = require(process.argv[1]);
            const evidence = JSON.parse(require('node:fs').readFileSync(0));
            const options = {allowAbsentRPCZeroHashes: true};
            const deploymentIndex = evidence.deployments.findIndex(
                deployment => deployment.code !== '0x' && deployment.proof.storageProof.length > 0
            );
            const mutations = {
                balance: copy => { copy.deployments[deploymentIndex].proof.balance = '0xffff'; },
                code: copy => { copy.deployments[deploymentIndex].code = '0x6000'; },
                storage: copy => {
                    const slot = copy.deployments[deploymentIndex].proof.storageProof[0];
                    slot.value = slot.value === '0x0' ? '0x1' : '0x0';
                },
                root: copy => { copy.block.stateRoot = '0x' + '00'.repeat(32); },
            };
            (async () => {
                await verifyPrestate(evidence, [], options);
                for (const [field, mutate] of Object.entries(mutations)) {
                    const tampered = structuredClone(evidence);
                    mutate(tampered);
                    await assert.rejects(verifyPrestate(tampered, [], options), undefined, field);
                }
            })().catch(error => { console.error(error); process.exitCode = 1; });
        """)

class SBFBoundaryTests(unittest.TestCase):
    def test_executable_length_requires_an_actual_build_file_not_guessing_tail(self):
        import r01_public_catalog_solana as s
        import struct
        blob=bytearray(192);blob[:16]=b'\x7fELF\x02\x01\x01'+bytes(9)
        struct.pack_into('<HHIQQQIHHHHHH',blob,16,3,247,1,0,64,0,0,64,56,1,64,0,0)
        struct.pack_into('<IIQQQQQQ',blob,64,1,5,120,0,0,32,32,8);blob[120:152]=bytes(range(32))
        artifact=bytes(blob);payload=artifact+bytes(4096)
        bounds=s.elf_bounds(payload);self.assertEqual(bounds['declared_file_extent'],152)
        result=s.compare_programdata_build(payload,artifact)
        self.assertEqual(result['allocation_padding_bytes'],4096)
        self.assertEqual(result['executable_file_bytes'],192)
        with self.assertRaises(catalog.CatalogError):s.compare_programdata_build(payload[:-1]+b'\x01',artifact)
        with self.assertRaises(catalog.CatalogError):s.compare_programdata_build(payload,b'\x7fELF')
        changed=bytearray(artifact);changed[121]^=1
        with self.assertRaises(catalog.CatalogError):s.compare_programdata_build(payload,bytes(changed))

class V3TemplateInstanceTests(unittest.TestCase):
    def test_real_pools_have_different_runtime_hashes_but_one_template(self):
        from r01_native_catalog_fixtures import ETH_SOURCE, ETH_SOURCE_DIGEST, open_archive, project_v3, read_member

        source_path = (
            'integration/test/source/deployment-catalog/ethereum-source-26511767.QtMdQkte/'
            'ethereum-uniswap-v3-pool-source.json'
        )
        with open_archive(ETH_SOURCE, ETH_SOURCE_DIGEST) as archive:
            source = read_member(archive, source_path)['stdJsonInput']
        script = """
            const assert = require('node:assert/strict');
            const {compilePoolTemplate} = require(process.argv[1]);
            const {bindV3} = require(process.argv[2]);
            const {source, pools} = JSON.parse(require('node:fs').readFileSync(0));
            const {template} = compilePoolTemplate(source);
            assert.equal(template.runtime_template_sha256, '3ef71385c2a22b945bead7904f24b25db877de9db51d1401f2f9daea07ea5c0c');
            assert.deepEqual(pools.map(pool => pool.chain_key), ['evm:1', 'evm:10']);
            const identities = pools.map(pool => {
                const {observed_runtime: runtime, address, immutable_fields: fields} = pool;
                const identity = bindV3(template, runtime, address, fields);
                assert.equal(identity.actual_runtime_sha256, pool.actual_runtime_sha256);
                assert.equal(identity.runtime_template_sha256, template.runtime_template_sha256);
                const changed = Buffer.from(runtime.slice(2), 'hex');
                changed[0] ^= 1;
                assert.throws(() => bindV3(template, '0x' + changed.toString('hex'), address), /SOURCE_RUNTIME_MISMATCH/);
                assert.throws(() => bindV3(template, runtime, '0x' + '11'.repeat(20)), /IMMUTABLE_SELF_ADDRESS/);
                return identity;
            });
            assert.notEqual(identities[0].actual_runtime_sha256, identities[1].actual_runtime_sha256);
        """
        run = subprocess.run(
            ['node', '-e', script, str(TOOLS/'r01_public_catalog_v3_template.cjs'),
             str(TOOLS/'r01_public_catalog_history_bind.cjs')],
            input=json.dumps({'source': source, 'pools': project_v3()['pools']}),
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(run.returncode, 0, run.stderr)

class ForkArchiveAccountingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import r01_public_catalog_history as h
        from r01_fixed_evm_replay import ETHEREUM_ARCHIVE, ETHEREUM_BLOCK, ETHEREUM_NORMAL, HISTORY, NORMAL
        from r01_native_catalog_fixtures import read_member

        cls.h = h
        block = (HISTORY / ETHEREUM_BLOCK).relative_to(catalog.ROOT)
        pool = (NORMAL / ETHEREUM_NORMAL / 'ethereum-uniswap-v3').relative_to(catalog.ROOT)
        code_path = block / 'deployment-capture-l3pkfvwu/1/samples/ethereum-uniswap-v3/03-eth_getCode.json'
        with fixed_archive(ETHEREUM_ARCHIVE) as archive:
            cls.anchor = read_member(archive, (block / 'anchor.json').as_posix())['anchor']
            with archive.extractfile(code_path.as_posix()) as record:
                code_bytes = record.read()
        code = json.loads(code_bytes)
        cls.sources = {code_path.as_posix(): code_bytes}
        code_ref = {'path': code_path.as_posix(), 'sha256': catalog.sha256(code_bytes)}
        address, height = code['params']
        if height != hex(cls.anchor['height']) or code['method'] != 'eth_getCode':
            raise AssertionError('fixed code response is outside the accounting fixture')
        proof = None
        storage = {}
        with fixed_archive('ethereum-uniswap-normal-26511767.tar.gz') as archive:
            supplements = read_member(archive, (pool / 'input-01.json').as_posix())['supplements']
            for ref in supplements[:8]:
                with archive.extractfile(ref['path']) as record:
                    raw = record.read()
                if catalog.sha256(raw) != ref['sha256']:
                    raise AssertionError('fixed proof response digest changed')
                cls.sources[ref['path']] = raw
                wire = json.loads(raw)
                account, slots = h._proof_shape(wire['response']['result'])
                if wire['params'][0] != address or wire['params'][2] != height:
                    raise AssertionError('fixed proof response is outside the accounting fixture')
                if proof is None:
                    proof = account
                if proof != account or set(storage) & set(slots):
                    raise AssertionError('fixed proof chunks disagree or overlap')
                storage.update(slots)
        if len(storage) != 512:
            raise AssertionError('fixed proof chunks must contain 512 distinct keys')
        combined = {**proof, 'storageProof': list(storage.values())}
        proof_params = [address, list(storage), height]
        union_path = 'sources/fixed-pool-proof-union.json'
        union = json.dumps({
            'method': 'eth_getProof', 'params': proof_params, 'response': {'result': combined},
            'source_kind': 'derived-union-of-same-H-public-proof-chunks', 'sources': supplements[:8],
        }).encode()
        cls.sources[union_path] = union
        union_ref = {'path': union_path, 'sha256': catalog.sha256(union)}

        def derived(method, params, result, **references):
            return {
                'method': method, 'params': params,
                'response': {'jsonrpc': '2.0', 'id': 1, 'result': result},
                'source_kind': h.DERIVED_PRESTATE, 'proof_source': union_ref, **references,
            }

        cls.derived = [
            derived('eth_getProof', proof_params, combined),
            derived('eth_getBalance', [address, height], proof['balance']),
            derived('eth_getTransactionCount', [address, height], proof['nonce']),
            derived('eth_getCode', [address, height], code['response']['result'], code_bytes_source=code_ref),
        ]
        cls.derived.extend(
            derived('eth_getStorageAt', [address, key, height], slot['value'])
            for key, slot in storage.items()
        )

    def setUp(self):
        temp=tempfile.TemporaryDirectory();self.addCleanup(temp.cleanup)
        self.root=Path(temp.name).resolve();self.directory=self.root/'archive'
        (self.directory/'rpc').mkdir(parents=True)
        self.refs=[];self.sequence=0
        for relative, data in self.sources.items():
            target = self.root / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
        self.addCleanup(patch.stopall)
        patch.object(self.h,'ROOT',self.root).start()
        patch.object(self.h,'reference',side_effect=self.reference).start()
        self.fetch=patch.object(self.h,'fetch_rpc',side_effect=self.fetch_success).start()

    def reference(self,path):
        return {'path':str(Path(path).resolve().relative_to(self.root)),
                'sha256':catalog.sha256(Path(path).read_bytes())}

    def derived_row(self,index=0):
        return copy.deepcopy(self.derived[index])

    def add(self,row,sequence=None,indexed=True):
        self.sequence=self.sequence+1 if sequence is None else sequence
        path=self.directory/'rpc'/f'{self.sequence:04}-{row["method"]}.json'
        path.write_text(json.dumps(row))
        ref=self.reference(path)
        if indexed:self.refs.append(ref)
        return ref

    def index(self,version=1):
        (self.directory/'rpc-index.json').write_text(json.dumps(
            {'schema_version':version,'anchor':self.anchor,'records':self.refs}))

    def archive(self,replay=False):
        return self.h.ForkArchive(self.anchor,self.directory,
                                 ['https://eth.drpc.org'],replay=replay)

    def actual(self,failed=False,**fields):
        row={'endpoint':'https://eth.drpc.org','method':'eth_getBalance',
             'params':['0x'+'12'*20,hex(self.anchor['height'])],
             'response':{'jsonrpc':'2.0','id':1,'result':'0x1'}}
        if failed:
            row.pop('response');row['error']='retained HTTP failure';row['http_status']=503
        return row|fields

    def fetch_success(self,endpoint,method,params,path,budget):
        row={'endpoint':endpoint,'method':method,'params':params,
             'response':{'jsonrpc':'2.0','id':1,'result':{
                 'eth_chainId':'0x1','net_version':'1',
                 'web3_clientVersion':'bounded-test'}[method]}}
        self.h.write_new(path,(json.dumps(row)+'\n').encode())
        return self.reference(path),row['response']['result']

    def seed(self,count=455):
        for i in range(count):self.add(self.derived_row(i))

    def test_more_than_450_real_derived_rows_allow_next_actual_attempt(self):
        self.seed();self.index();before={r['path']:r['sha256'] for r in self.refs}
        archive=self.archive()
        self.assertEqual((archive.count,archive.public_attempts),(455,0))
        self.assertEqual(archive.request('eth_chainId',[])['result'],'0x1')
        self.assertEqual((archive.count,archive.public_attempts),(456,1))
        self.fetch.assert_called_once()
        self.assertEqual(Path(self.fetch.call_args.args[3]).name,'0456-eth_chainId.json')
        for path,digest in before.items():
            self.assertEqual(catalog.sha256((self.root/path).read_bytes()),digest)

    def test_schema2_seed_index_uses_same_anchor_record_and_budget_gates(self):
        self.seed();self.index(version=2)
        archive=self.archive()
        self.assertEqual((archive.count,archive.public_attempts),(455,0))
        self.assertEqual(self.archive(replay=True).public_attempts,0)
        archive.request('eth_chainId',[])
        self.assertEqual((archive.count,archive.public_attempts),(456,1))
        self.fetch.assert_called_once()
        with patch.object(self.h,'FORK_ARCHIVE_RECORDS',454):
            with self.assertRaisesRegex(catalog.CatalogError,'FORK_ARCHIVE_RECORD_BUDGET'):
                self.archive()
        manifest=catalog.load_json(self.directory/'rpc-index.json')
        manifest['anchor']['height']+=1
        (self.directory/'rpc-index.json').write_text(json.dumps(manifest))
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_ARCHIVE_ANCHOR'):self.archive()

    def test_schema2_still_checks_record_digests_and_rejects_unknown_versions(self):
        self.add(self.actual());self.index(version=2)
        manifest=catalog.load_json(self.directory/'rpc-index.json')
        manifest['records'][0]['sha256']='0'*64
        (self.directory/'rpc-index.json').write_text(json.dumps(manifest))
        with self.assertRaisesRegex(catalog.CatalogError,'BLOB_HASH'):self.archive()
        for version in (0,3,True,'2',None):
            self.index(version=version)
            with self.subTest(version=version),self.assertRaisesRegex(catalog.CatalogError,'FORK_ARCHIVE_SCHEMA'):
                self.archive()
        self.fetch.assert_not_called()

    def test_450_prior_actual_attempts_including_errors_block_before_sending(self):
        for i in range(450):self.add(self.actual(failed=i%2==0))
        self.index();archive=self.archive()
        self.assertEqual(archive.public_attempts,450)
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_PUBLIC_REQUEST_BUDGET'):
            archive.request('eth_chainId',[])
        self.assertEqual(archive.count,450)
        self.assertEqual(archive.public_attempts,450);self.fetch.assert_not_called()
        self.assertEqual(archive.request('eth_getBalance',self.actual()['params'])['result'],'0x1')

    def test_mixed_restart_replay_and_frozen_height_preserve_both_counters(self):
        self.seed()
        self.add(self.actual(failed=True));self.add(self.actual())
        self.index();archive=self.archive()
        self.assertEqual((archive.count,archive.public_attempts),(457,2))
        archive.request('eth_chainId',[])
        archive.request('eth_blockNumber',[])
        self.assertEqual((archive.count,archive.public_attempts),(459,3))
        archive.save();self.assertTrue((self.directory/'rpc-index-before-459.json').exists())
        restarted=self.archive();self.assertEqual((restarted.count,restarted.public_attempts),(459,3))
        restarted.request('eth_chainId',[]);self.assertEqual(self.fetch.call_count,1)
        snapshots={str(p):catalog.sha256(p.read_bytes()) for p in self.directory.rglob('*') if p.is_file()}
        replay=self.archive(replay=True)
        replay.request('eth_chainId',[]);replay.request('eth_blockNumber',[])
        with self.assertRaisesRegex(catalog.CatalogError,'OFFLINE_FORK_READ_NOT_RECORDED'):
            replay.request('net_version',[])
        replay.save();self.assertEqual(self.fetch.call_count,1)
        self.assertEqual(snapshots,{str(p):catalog.sha256(p.read_bytes()) for p in self.directory.rglob('*') if p.is_file()})

    def test_failed_fallback_attempts_are_retained_charged_and_restartable(self):
        def failure(endpoint,method,params,path,budget):
            row={'endpoint':endpoint,'method':method,'params':params,
                 'response':{'jsonrpc':'2.0','id':1,'error':{'code':-1,'message':'failed'}}}
            self.h.write_new(path,json.dumps(row).encode());return self.reference(path),None
        self.fetch.side_effect=failure
        archive=self.h.ForkArchive(self.anchor,self.directory,['a','b'])
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_PUBLIC_READ_FAILED'):
            archive.request('eth_chainId',[])
        self.assertEqual((archive.count,archive.public_attempts,len(archive.records)),(2,2,2))
        archive.save();self.assertEqual(self.archive().public_attempts,2)

    def test_failed_last_attempt_blocks_fallback_and_stays_charged_on_restart(self):
        for _ in range(449):self.add(self.actual(failed=True))
        self.index()
        def failure(endpoint,method,params,path,budget):
            self.h.write_new(path,json.dumps({'endpoint':endpoint,'method':method,
                'params':params,'error':'last allowed transport attempt failed'}).encode())
            return self.reference(path),None
        self.fetch.side_effect=failure
        archive=self.h.ForkArchive(self.anchor,self.directory,['a','b'])
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_PUBLIC_REQUEST_BUDGET'):
            archive.request('eth_chainId',[])
        self.fetch.assert_called_once()
        self.assertEqual((archive.count,archive.public_attempts),(450,450))
        self.assertEqual(self.archive().public_attempts,450)

    def test_raised_transport_error_is_persisted_and_charged_without_save(self):
        self.fetch.side_effect=OSError('interrupted transport')
        archive=self.archive()
        with self.assertRaisesRegex(OSError,'interrupted transport'):
            archive.request('eth_chainId',[])
        self.assertEqual((archive.public_attempts,len(archive.records)),(1,1))
        row=catalog.load_json(self.root/archive.records[0]['path'])
        self.assertIn('interrupted transport',row['error'])
        self.assertEqual(self.archive().public_attempts,1)

    def test_unindexed_actual_files_are_recovered_and_charged(self):
        for i in range(450):self.add(self.actual(failed=True),indexed=False)
        archive=self.archive()
        self.assertEqual((archive.count,archive.public_attempts,len(archive.records)),(450,450,450))
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_PUBLIC_REQUEST_BUDGET'):
            archive.request('eth_chainId',[])
        self.fetch.assert_not_called()

    def test_unknown_derived_tags_and_success_flags_do_not_free_attempts(self):
        for _ in range(450):
            row=self.actual();row.pop('endpoint')
            row.update(source_kind='unknown-derived-proof',passed=True)
            self.add(row)
        self.index();archive=self.archive()
        self.assertEqual(archive.public_attempts,450)
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_PUBLIC_REQUEST_BUDGET'):
            archive.request('eth_chainId',[])
        self.fetch.assert_not_called()

    def test_relabeling_an_actual_envelope_cannot_bypass_cap(self):
        for _ in range(449):self.add(self.actual(failed=True))
        row=self.derived_row(1);row['endpoint']='https://eth.drpc.org'
        self.add(row);self.index();archive=self.archive()
        self.assertEqual(archive.public_attempts,450)
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_PUBLIC_REQUEST_BUDGET'):
            archive.request('eth_chainId',[])
        self.fetch.assert_not_called()

    def test_fake_known_derived_record_without_provenance_fails_closed(self):
        self.add({'method':'eth_getBalance','params':['0x'+'12'*20,hex(self.anchor['height'])],
                  'response':{'jsonrpc':'2.0','id':1,'result':'0x1'},
                  'source_kind':self.h.DERIVED_PRESTATE})
        self.index()
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_DERIVED_SOURCE_REF'):
            self.archive()
        self.fetch.assert_not_called()

    def test_derived_value_anchor_and_reference_digest_must_match(self):
        row=self.derived_row(1)
        for change,error in [('value','FORK_DERIVED_ACCOUNT_VALUE'),('anchor','FORK_DERIVED_ANCHOR'),
                             ('hash','BLOB_HASH'),('outside','BLOB_PATH')]:
            bad=copy.deepcopy(row)
            if change=='value':bad['response']['result']='0xffffffffffff'
            elif change=='anchor':bad['params'][-1]='0x1'
            elif change=='hash':bad['proof_source']['sha256']='0'*64
            else:bad['proof_source']['path']='../outside'
            self.refs=[]
            for p in (self.directory/'rpc').glob('*.json'):p.unlink()
            self.add(bad);self.index()
            with self.subTest(change=change),self.assertRaisesRegex(catalog.CatalogError,error):
                self.archive()
        self.fetch.assert_not_called()

    def test_union_provenance_and_code_bytes_are_authenticated(self):
        row=self.derived_row(0)
        path=self.root/row['proof_source']['path'];source=catalog.load_json(path)
        self.assertGreater(len(source['sources']),1)
        source['sources']=[];path.write_text(json.dumps(source))
        row['proof_source']=self.reference(path)
        self.add(row);self.index()
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_DERIVED_UNION_SOURCES'):
            self.archive()
        self.fetch.assert_not_called()

    def test_code_bytes_reference_digest_is_checked(self):
        row=self.derived_row(3)
        self.assertEqual(row['method'],'eth_getCode')
        row['code_bytes_source']['sha256']='0'*64
        self.add(row);self.index()
        with self.assertRaisesRegex(catalog.CatalogError,'BLOB_HASH'):self.archive()
        self.fetch.assert_not_called()

    def test_sparse_sequence_and_archive_anchor_mismatch_are_not_counter_resets(self):
        self.add(self.actual(failed=True),sequence=9000);self.index()
        archive=self.archive();self.assertEqual((archive.count,archive.public_attempts),(9000,1))
        archive.request('eth_chainId',[])
        self.assertEqual((archive.count,archive.public_attempts),(9001,2))
        manifest=catalog.load_json(self.directory/'rpc-index.json');manifest['anchor']['height']+=1
        (self.directory/'rpc-index.json').write_text(json.dumps(manifest))
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_ARCHIVE_ANCHOR'):self.archive()

    def test_record_and_provenance_memory_budgets_fail_closed(self):
        self.add(self.derived_row(1));self.index()
        for name,error in [('FORK_ARCHIVE_RECORDS','FORK_ARCHIVE_RECORD_BUDGET'),
                           ('FORK_ARCHIVE_BYTES','FORK_ARCHIVE_BYTE_BUDGET'),
                           ('FORK_SOURCE_FILES','FORK_DERIVED_SOURCE_BUDGET'),
                           ('FORK_SOURCE_BYTES','FORK_DERIVED_SOURCE_BUDGET')]:
            with self.subTest(name=name),patch.object(self.h,name,0):
                with self.assertRaisesRegex(catalog.CatalogError,error):self.archive()
        self.fetch.assert_not_called()

class CorethArchiveBindingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import r01_public_catalog_history as h
        cls.h=h
        cls.relative=Path('coreth-archive')
        cls.files={}

        def store(path, data):
            path = (cls.relative / path).as_posix()
            raw = data if isinstance(data, bytes) else json.dumps(data).encode()
            cls.files[path] = raw
            return {'path': path, 'sha256': catalog.sha256(raw)}

        with fixed_archive('avalanche-uniswap-v3-101597996.tar.gz') as bundle:
            history = 'integration/test/source/deployment-catalog/evm-continuation-v2/avalanche-getter-anchor.43nmhr50/'
            normal = 'integration/test/source/deployment-catalog/evm-normal-v4/avalanche-getter-proof.7jbwf7xl/'
            with bundle.extractfile(history + 'anchor.json') as member:
                cls.anchor = json.load(member)['anchor']
            with bundle.extractfile(normal + 'proof-0000-0.json') as member:
                raw = member.read()
            wire = json.loads(raw)
            proof_ref = store('rpc/0001-eth_getProof.json', raw)
            with bundle.extractfile(history + 'prestate-evidence.json') as member:
                source = json.load(member)
            headers = [source['block']]
            for seq in range(7, 12):
                with bundle.extractfile(history + f'{seq:03}-sae-successor.json') as member:
                    headers.append(json.load(member)['response']['result'])

        cls.address = wire['params'][0]
        proof = wire['response']['result']
        slots = proof['storageProof']
        catalog.require(len(slots) == 64 and slots[0]['key'].startswith('0x00'), 'CORETH_FIXED_PROOF_KEYS')
        cls.physical = slots[0]['key']
        logical = '0x01' + cls.physical[4:]
        code = next(entry['code'] for entry in source['deployments'] if entry['address'] == cls.address)
        source.update(storage_key_encoding=h.CORETH_STORAGE_ENCODING, native_headers=headers,
                      deployments=[dict(address=cls.address, code=code, proof=proof)], missing_proofs=[])
        evidence_ref = store('prestate-evidence.json', source)
        # The test pins a constructed logical alias while retaining the original physical RPC proof.
        mapping = [dict(logical_slot=logical if slot['key'] == cls.physical else slot['key'],
                        physical_slot=slot['key']) for slot in slots]
        binding_ref = store('storage-key-bindings/' + cls.address + '.json',
                            dict(schema_version=1, rule=h.CORETH_STORAGE_ENCODING, address=cls.address,
                                 height=cls.anchor['height'], proof_source=proof_ref, mappings=mapping))
        cls.inventory = store('test-inventory.json', dict(schema_version=1, files=[evidence_ref, binding_ref]))
        cls.storage_row = dict(method='eth_getStorageAt', params=[cls.address, logical, hex(cls.anchor['height'])],
                              response=dict(jsonrpc='2.0', id=1, result=h._word(slots[0]['value'])),
                              source_kind=h.DERIVED_PRESTATE, proof_source=proof_ref)
        cls.proof_row = dict(method='eth_getProof',
                             params=[cls.address, [slot['logical_slot'] for slot in mapping], hex(cls.anchor['height'])],
                             response=wire['response'], source_kind=h.DERIVED_PRESTATE, proof_source=proof_ref)
        projection_ref = store('rpc/0002-eth_getProof.json', cls.proof_row)
        cls.storage_ref = store('rpc/0003-eth_getStorageAt.json', cls.storage_row)
        store('rpc-index.json', dict(schema_version=1, anchor=cls.anchor,
                                    records=[proof_ref, projection_ref, cls.storage_ref]))

    def setUp(self):
        temp=tempfile.TemporaryDirectory();self.addCleanup(temp.cleanup)
        self.root=Path(temp.name).resolve()
        for path,data in self.files.items():
            target=self.root/path;target.parent.mkdir(parents=True,exist_ok=True);target.write_bytes(data)
        self.directory=self.root/self.relative
        self.addCleanup(patch.stopall)
        patch.object(self.h,'ROOT',self.root).start()
        patch.object(self.h,'CORETH_BINDING_INVENTORY',self.inventory).start()
        self.fetch=patch.object(self.h,'fetch_rpc',side_effect=AssertionError('network forbidden')).start()
        self.write=patch.object(self.h,'write_new',side_effect=AssertionError('archive writes forbidden')).start()

    def archive(self,anchor=None):
        from r01_public_catalog_evm_history import EvmArchive
        return EvmArchive(self.anchor if anchor is None else anchor,self.directory,[],replay=True)

    def binding_path(self):return self.directory/'storage-key-bindings'/(self.address+'.json')

    def record(self):
        return self.storage_ref, copy.deepcopy(self.storage_row)

    def replace_row(self,ref,row):
        path=self.root/ref['path'];path.write_text(json.dumps(row))
        manifest=catalog.load_json(self.directory/'rpc-index.json')
        for target in manifest['records']:
            if target['path']==ref['path']:target['sha256']=catalog.sha256(path.read_bytes())
        (self.directory/'rpc-index.json').write_text(json.dumps(manifest))

    def test_typed_pinned_logical_mapping_preserves_physical_proof_keys(self):
        archive=self.archive();ref,row=self.record()
        logical=row['params'][1];physical=self.physical
        self.assertEqual(archive._storage_maps[self.address][logical],physical)
        self.assertEqual(archive.public_attempts,1)
        source_path=self.root/row['proof_source']['path'];before=source_path.read_bytes()
        proof=json.loads(before)['response']['result']
        self.assertIn(physical,{slot['key'] for slot in proof['storageProof']})
        self.assertNotIn(logical,{slot['key'] for slot in proof['storageProof']})
        self.assertEqual(archive.request(row['method'],row['params']),row['response'])
        self.assertEqual(archive.request('eth_getProof', self.proof_row['params']), self.proof_row['response'])
        self.assertEqual(source_path.read_bytes(),before)
        self.fetch.assert_not_called();self.write.assert_not_called()

    def test_explicit_encoding_cannot_apply_to_wrong_chain(self):
        anchor=copy.deepcopy(self.anchor);anchor.update(chain_key='evm:42161',chain_id=42161)
        manifest=catalog.load_json(self.directory/'rpc-index.json');manifest['anchor']=anchor
        (self.directory/'rpc-index.json').write_text(json.dumps(manifest))
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_STORAGE_KEY_CHAIN'):self.archive(anchor)
        self.fetch.assert_not_called()

    def test_unknown_encoding_and_missing_typed_selector_are_not_inferred(self):
        path=self.directory/'prestate-evidence.json';evidence=json.loads(path.read_bytes())
        evidence['storage_key_encoding']='coreth-partitioned-storage/v999';path.write_text(json.dumps(evidence))
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_STORAGE_KEY_ENCODING'):self.archive()
        evidence.pop('storage_key_encoding');path.write_text(json.dumps(evidence))
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_DERIVED_PROOF_VALUE'):self.archive()
        self.fetch.assert_not_called()

    def test_binding_and_evidence_bytes_require_independent_digest_pins(self):
        path=self.binding_path();original=path.read_bytes();path.write_bytes(original+b' ')
        with self.assertRaisesRegex(catalog.CatalogError,'BLOB_HASH'):self.archive()
        path.write_bytes(original)
        evidence=self.directory/'prestate-evidence.json';evidence.write_bytes(evidence.read_bytes()+b' ')
        with self.assertRaisesRegex(catalog.CatalogError,'BLOB_HASH'):self.archive()
        self.fetch.assert_not_called()

    def test_unlisted_logical_key_is_not_auto_transformed(self):
        ref,row=self.record();physical=self.physical
        binding=json.loads(self.binding_path().read_bytes())
        self.assertNotIn(physical,{r['logical_slot'] for r in binding['mappings']})
        row['params'][1]=physical;self.replace_row(ref,row)
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_STORAGE_MAPPING_UNKNOWN'):self.archive()
        self.fetch.assert_not_called()

    def test_binding_proof_source_must_match_exact_record_reference(self):
        ref,row=self.record();original=self.root/row['proof_source']['path']
        alias=self.directory/'same-proof-different-source.json';alias.write_bytes(original.read_bytes())
        row['proof_source']={'path':str(alias.relative_to(self.root)),'sha256':catalog.sha256(alias.read_bytes())}
        self.replace_row(ref,row)
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_STORAGE_BINDING_SCOPE'):self.archive()
        self.fetch.assert_not_called()

    def test_binding_rule_address_height_and_exact_bit_transform(self):
        archive=self.archive();_,row=self.record()
        account,storage=archive._proof(row['proof_source'])
        path=str(self.binding_path().relative_to(self.root));ref=archive._storage_refs[path]
        original=archive._source(ref);read_source=archive._source
        cases=[('rule','unknown','FORK_STORAGE_BINDING_SCOPE'),
               ('address','0x'+'12'*20,'FORK_STORAGE_BINDING_SCOPE'),
               ('height',self.anchor['height']+1,'FORK_STORAGE_BINDING_SCOPE'),
               ('physical',None,'FORK_STORAGE_MAPPING_TRANSFORM'),
               ('coverage',None,'FORK_STORAGE_MAPPING_KEYS')]
        for field,value,error in cases:
            changed=copy.deepcopy(original)
            if field=='physical':changed['mappings'][0]['physical_slot']=changed['mappings'][0]['logical_slot']
            elif field=='coverage':changed['mappings'].pop()
            else:changed[field]=value
            archive._storage_maps.pop(self.address,None)
            def source(selected):return changed if selected==ref else read_source(selected)
            with self.subTest(field=field),patch.object(archive,'_source',side_effect=source):
                with self.assertRaisesRegex(catalog.CatalogError,error):
                    archive._storage_mapping(row,account,storage)
        self.fetch.assert_not_called();self.write.assert_not_called()

    def test_saved_archive_reopens_without_fetch_save_or_rewrite(self):
        from r01_public_catalog_evm_history import EvmArchive
        with patch.object(self.h.ForkArchive, 'save', side_effect=AssertionError('save forbidden')) as save:
            archive = EvmArchive(self.anchor, self.directory, ['https://api.avax.network/ext/bc/C/rpc'])
            self.assertEqual(len(archive.records), 3)
            self.assertEqual(len(archive._storage_maps), 1)
            self.assertEqual(archive.public_attempts, 1)
            save.assert_not_called()
        self.fetch.assert_not_called()
        self.write.assert_not_called()
        for path, data in self.files.items():
            self.assertEqual((self.root / path).read_bytes(), data)

    def test_native_mpt_rejects_a_relabelled_physical_key(self):
        script = """const fs = require('node:fs'), assert = require('node:assert/strict');
        const {verifyEvidence} = require(process.argv[1]);
        (async () => {
          const evidence = JSON.parse(fs.readFileSync(process.argv[2]));
          const verified = await verifyEvidence(evidence, []);
          assert.equal(verified.storage_slots, 64);
          const slot = evidence.deployments[0].proof.storageProof[0];
          slot.key = '0x01' + slot.key.slice(4);
          await assert.rejects(verifyEvidence(evidence, []), /Invalid proof provided/);
        })().catch(error => { console.error(error.stack); process.exitCode = 1; });"""
        result = subprocess.run(['node', '-e', script, str(TOOLS / 'r01_public_catalog_evm_commitments.cjs'),
                                 str(self.directory / 'prestate-evidence.json')],
                                cwd=catalog.ROOT, capture_output=True, text=True, timeout=40)
        self.assertEqual(result.returncode, 0, result.stderr)


class BatchProjectionArchiveTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import r01_public_catalog_history as h
        cls.h=h
        cls.relative = Path('integration/test/source/deployment-catalog/evm-continuation-v2/bsc-lm-proof.CnFonFFC')
        cls.files = {}
        with fixed_archive('bsc-pancake-v3-136166651.tar.gz') as bundle:
            def keep(path, digest=None, include_sources=False):
                if path in cls.files:
                    return json.loads(cls.files[path])
                with bundle.extractfile(path) as member:
                    data = member.read()
                if digest is not None:
                    catalog.require(catalog.sha256(data) == digest, 'BLOB_HASH')
                cls.files[path] = data
                value = json.loads(data)
                if include_sources:
                    for ref in value.get('sources', []):
                        keep(ref['path'], ref['sha256'], True)
                    batch = value.get('batch_source')
                    if batch is not None:
                        keep(batch['path'], batch['sha256'], True)
                return value

            saved = keep((cls.relative / 'anchor.json').as_posix())
            cls.anchor, cls.header_ref = saved['anchor'], saved['header']
            keep(cls.header_ref['path'], cls.header_ref['sha256'], True)
            keep((cls.relative / 'prestate-evidence.json').as_posix())
            index_path = (cls.relative / 'rpc-index.json').as_posix()
            cls.index_data = keep(index_path)
            cls.rows = []
            for ref in cls.index_data['records']:
                row = keep(ref['path'], ref['sha256'])
                cls.rows.append(row)
                for field in ('proof_source', 'code_bytes_source'):
                    if row.get(field):
                        source = row[field]
                        keep(source['path'], source['sha256'], True)
            cls.proof_ref = next(row['proof_source'] for row in cls.rows if row.get('proof_source'))
            # The schema-2 compatibility check changes only the copied index version.
            cls.index_data['schema_version'] = 2
            cls.files[index_path] = json.dumps(cls.index_data).encode('utf-8')

    def setUp(self):
        temp=tempfile.TemporaryDirectory();self.addCleanup(temp.cleanup)
        self.root=Path(temp.name).resolve();self.directory=self.root/self.relative
        for path,data in self.files.items():
            target=self.root/path;target.parent.mkdir(parents=True,exist_ok=True);target.write_bytes(data)
        self.addCleanup(patch.stopall)
        patch.object(self.h,'ROOT',self.root).start()
        self.fetch=patch.object(self.h,'fetch_rpc',side_effect=AssertionError('network forbidden')).start()
        self.write=patch.object(self.h,'write_new',side_effect=AssertionError('writes forbidden')).start()

    def archive(self):
        from r01_public_catalog_evm_history import EvmArchive
        return EvmArchive(self.anchor,self.directory,[],replay=True)

    def context(self):
        archive=self.archive();wire=copy.deepcopy(archive._source(self.proof_ref))
        batch=copy.deepcopy(archive._source(wire['batch_source']))
        frozen=copy.deepcopy(archive._source(self.header_ref))
        return archive,wire,batch,frozen

    def test_retained_schema2_batch_latest_constructor_binds_frozen_header(self):
        archive,wire,batch,frozen=self.context()
        self.assertEqual(self.index_data['schema_version'],2)
        self.assertEqual((len(archive.records),archive.public_attempts),(116,7))
        self.assertEqual(len(archive._batches),1)
        self.assertEqual(wire['params'][-1],'latest')
        self.assertEqual(frozen['response']['result']['hash'],self.anchor['hash'])
        self.assertEqual(frozen['response'],next(r for r in batch['response'] if r['id']==1))
        self.fetch.assert_not_called();self.write.assert_not_called()

    def test_batch_and_projection_bytes_both_require_digest_authentication(self):
        wire=json.loads(self.files[self.proof_ref['path']]);path=self.root/wire['batch_source']['path']
        original=path.read_bytes();path.write_bytes(original+b' ')
        with self.assertRaisesRegex(catalog.CatalogError,'BLOB_HASH'):self.archive()
        path.write_bytes(original)
        projection=self.root/self.proof_ref['path'];projection.write_bytes(projection.read_bytes()+b' ')
        with self.assertRaisesRegex(catalog.CatalogError,'BLOB_HASH'):self.archive()
        self.fetch.assert_not_called()

    def test_latest_or_projection_tag_without_exact_batch_is_not_bound(self):
        archive,wire,_,_=self.context();read_source=archive._source
        for case,error in [('untagged','FORK_DERIVED_PROOF_ANCHOR'),
                           ('missing-batch','FORK_DERIVED_SOURCE_REF'),
                           ('unknown-tag','FORK_DERIVED_PROOF_ANCHOR')]:
            changed=copy.deepcopy(wire)
            if case=='untagged':changed.pop('source_kind')
            elif case=='missing-batch':changed['batch_source']=None
            else:changed['source_kind']='untrusted-projection';changed['passed']=True
            archive._proofs.clear();archive._batches.clear()
            def source(ref):return changed if ref==self.proof_ref else read_source(ref)
            with self.subTest(case=case),patch.object(archive,'_source',side_effect=source):
                with self.assertRaisesRegex(catalog.CatalogError,error):archive._proof(self.proof_ref)
        self.fetch.assert_not_called()

    def test_projection_request_response_id_endpoint_and_value_are_exact(self):
        archive,wire,_,_=self.context()
        for case,error in [('params','FORK_BATCH_PROJECTION'),('id','FORK_BATCH_PROJECTION'),
                           ('value','FORK_BATCH_PROJECTION'),('endpoint','FORK_BATCH_ENDPOINT')]:
            changed=copy.deepcopy(wire)
            if case=='params':changed['params'][-1]='pending'
            elif case=='id':changed['response']['id']=999
            elif case=='value':changed['response']['result']['balance']='0xffffffffffff'
            else:changed['endpoint']='https://arb1.arbitrum.io/rpc'
            with self.subTest(case=case),self.assertRaisesRegex(catalog.CatalogError,error):
                archive._batch_projection(changed)
        self.fetch.assert_not_called()

    def test_ambiguous_ids_and_unknown_batch_format_fail_closed(self):
        archive,wire,batch,_=self.context();read_source=archive._source
        for case,error in [('request-id','FORK_BATCH_REQUEST_ID'),
                           ('response-id','FORK_BATCH_RESPONSE_ID'),
                           ('missing-response','FORK_BATCH_RESPONSE_IDS'),
                           ('source-kind','FORK_BATCH_SOURCE_KIND'),
                           ('budget','FORK_BATCH_REQUEST_BUDGET')]:
            changed=copy.deepcopy(batch)
            if case=='request-id':changed['requests'][1]['id']=changed['requests'][0]['id']
            elif case=='response-id':changed['response'][1]['id']=changed['response'][0]['id']
            elif case=='missing-response':changed['response'].pop()
            elif case=='source-kind':changed['source_kind']='claimed-success';changed['passed']=True
            else:changed['max_methods']=257
            archive._batches.clear()
            def source(ref):return changed if ref==wire['batch_source'] else read_source(ref)
            with self.subTest(case=case),patch.object(archive,'_source',side_effect=source):
                with self.assertRaisesRegex(catalog.CatalogError,error):archive._batch_projection(wire)
        self.fetch.assert_not_called()

    def test_joint_batch_header_must_match_actual_frozen_anchor_identity(self):
        archive,wire,batch,frozen=self.context();read_source=archive._source
        for field,value in [('number',hex(self.anchor['height']+1)),('hash','0x'+'ab'*32),
                            ('stateRoot','0x'+'ab'*32),('timestamp',hex(self.anchor['timestamp']+1))]:
            changed=copy.deepcopy(batch);header=next(r for r in changed['response'] if r['id']==1)
            header['result'][field]=value
            changed_frozen=copy.deepcopy(frozen);changed_frozen['response']=copy.deepcopy(header)
            archive._batches.clear()
            def source(ref):
                if ref==wire['batch_source']:return changed
                if ref==self.header_ref:return changed_frozen
                return read_source(ref)
            with self.subTest(field=field),patch.object(archive,'_source',side_effect=source):
                with self.assertRaisesRegex(catalog.CatalogError,'FORK_BATCH_FROZEN_ANCHOR'):
                    archive._batch_projection(wire)
        self.fetch.assert_not_called()

    def test_frozen_header_projection_must_reference_this_exact_batch(self):
        archive,wire,_,frozen=self.context();read_source=archive._source
        changed=copy.deepcopy(frozen);changed['batch_source']['sha256']='0'*64
        archive._batches.clear()
        def source(ref):return changed if ref==self.header_ref else read_source(ref)
        with patch.object(archive,'_source',side_effect=source):
            with self.assertRaisesRegex(catalog.CatalogError,'FORK_BATCH_FROZEN_PROJECTION'):
                archive._batch_projection(wire)
        self.fetch.assert_not_called()

    def test_response_order_and_retained_proof_superset(self):
        archive,wire,batch,_=self.context();read_source=archive._source
        reordered=copy.deepcopy(batch);reordered['response'].reverse();archive._batches.clear()
        def source(ref):return reordered if ref==wire['batch_source'] else read_source(ref)
        with patch.object(archive,'_source',side_effect=source):archive._batch_projection(wire)
        retained=next(row for row in self.rows if row['method']=='eth_getProof' and row['params'][1])
        subset=copy.deepcopy(retained);subset['params'][1]=[]
        self.assertTrue(archive._derived(subset))
        changed=copy.deepcopy(subset);changed['params'][1]=['0x'+'fe'*32]
        with self.assertRaisesRegex(catalog.CatalogError,'FORK_DERIVED_PROOF_VALUE'):
            archive._derived(changed)
        self.fetch.assert_not_called();self.write.assert_not_called()


if __name__=='__main__':unittest.main()
