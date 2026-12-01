"""Multi-chain original-state evidence refuses scope, authority and replay shortcuts."""
import gzip
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import unittest

TOOLS=Path(__file__).resolve().parents[1]
sys.path.insert(0,str(TOOLS))

class MultiChainEvidenceTests(unittest.TestCase):
    def test_recover_account_proof_chunks_are_bound_to_the_original_header(self):
        from tempfile import TemporaryDirectory
        from r01_public_catalog_evm_history import recover_account_proof

        root = TOOLS.parents[2]
        catalog = root / 'integration/test/source/deployment-catalog'
        member = catalog.relative_to(root) / 'evm-continuation-v2/bsc-lm-proof.CnFonFFC/prestate-evidence.json'
        with tarfile.open(catalog / 'evidence/bsc-pancake-v3-136166651.tar.gz') as archive:
            with archive.extractfile(member.as_posix()) as stream:
                evidence = json.load(stream)
        deployment = next(row for row in evidence['deployments'] if len(row['proof']['storageProof']) > 2)
        address = deployment['address']
        height = evidence['block']['number']
        endpoint = 'https://fixture.invalid'
        proof = deployment['proof']
        account = {key: value for key, value in proof.items() if key != 'storageProof'}
        entries = {'0x' + row['key'][2:].lower().zfill(64): row for row in proof['storageProof']}
        slots = sorted(entries)[:3]

        with TemporaryDirectory(dir=root) as tmp:
            folder = Path(tmp)

            def call(provider, method, params, name):
                self.assertEqual((provider, method, params[0], params[2], name),
                                 (endpoint, 'eth_getProof', address, height, 'recovery-proof'))
                result = {**account, 'storageProof': [entries[key] for key in reversed(params[1])]}
                wire = {'endpoint': provider, 'method': method, 'params': params, 'http_status': 200,
                        'response': {'jsonrpc': '2.0', 'id': 1, 'result': result}}
                return write_record(wire, str(len(params[1]))), result

            def write_record(wire, name):
                data = json.dumps(wire).encode()
                path = folder / (name + '.json')
                path.write_bytes(data)
                return {'path': str(path.relative_to(root)), 'sha256': hashlib.sha256(data).hexdigest()}

            recovered, refs = recover_account_proof(call, endpoint, address, slots, height, 2)
            self.assertEqual(len(refs), 2)
            self.assertEqual(len(recovered['storageProof']), 3)
            self.assertIsNone(recover_account_proof(
                lambda provider, method, params, name: ({}, {**account, 'storageProof': []}),
                endpoint, address, slots, height, 2))
            first = json.loads((root / refs[0]['path']).read_bytes())
            wrong_height = write_record({**first, 'params': [address, slots[:2], '0x1']}, 'wrong-height')
            wrong_provider = write_record({**first, 'endpoint': 'https://other.invalid'}, 'wrong-provider')
            wrong_nonce = hex(int(account['nonce'], 16) + 1)
            wrong_account = write_record({
                **first, 'response': {**first['response'], 'result': {**first['response']['result'], 'nonce': wrong_nonce}},
            }, 'wrong-account')
            corrupt_result = first['response']['result']
            slot = corrupt_result['storageProof'][0]
            wrong_value = {**slot, 'value': hex(int(slot['value'], 16) ^ 1)}
            corrupt_result['storageProof'][0] = wrong_value
            corrupt_proof = write_record(first, 'corrupt-proof')
            evidence['deployments'] = [{**deployment, 'proof': recovered, 'proof_sources': refs}]
            script = """
const fs = require('node:fs');
const assert = require('node:assert/strict');
const {verifyEvidence} = require(process.argv[1]);
const {evidence, wrongHeight, wrongProvider, wrongAccount, corruptProof, wrongValue} =
    JSON.parse(fs.readFileSync(0, 'utf8'));
(async () => {
    const deployment = evidence.deployments[0];
    const [first, last] = deployment.proof_sources;
    const report = await verifyEvidence(evidence, []);
    assert.equal(report.storage_slots, 3);
    for (const [sources, error] of [
        [[wrongHeight, last], /RECOVERED_PROOF_REQUEST/],
        [[wrongProvider, last], /RECOVERED_PROOF_ENDPOINT/],
        [[wrongAccount, last], /RECOVERED_PROOF_ACCOUNT/],
        [[first, first, last], /RECOVERED_PROOF_DUPLICATE_KEY/],
        [[last, first], /RECOVERED_PROOF_RESULT/],
    ]) {
        deployment.proof_sources = sources;
        await assert.rejects(verifyEvidence(evidence, []), error);
    }
    deployment.proof_sources = [corruptProof, last];
    deployment.proof.storageProof[0] = wrongValue;
    await assert.rejects(verifyEvidence(evidence, []), /PRESTATE_STORAGE_VALUE/);
})().catch(error => { console.error(error); process.exitCode = 1; });
"""
            result = subprocess.run(
                ['node', '-e', script, str(TOOLS / 'r01_public_catalog_evm_commitments.cjs')],
                input=json.dumps({'evidence': evidence, 'wrongHeight': wrong_height,
                                  'wrongProvider': wrong_provider, 'wrongAccount': wrong_account,
                                  'corruptProof': corrupt_proof, 'wrongValue': wrong_value}),
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_anchor_uses_only_witnesses_with_the_expected_identity_and_state_root(self):
        import r01_public_catalog_evm_history as evm

        chain_id, endpoints = evm.CHAINS['bsc']
        primary, wrong_chain, witness = endpoints[:3]
        genesis = evm.load_json(evm.TARGETS)['targets']['bsc']['genesis_hash']
        block = {'number': '0x64', 'hash': '0x' + '11' * 32, 'stateRoot': '0x' + '22' * 32,
                 'timestamp': '0x50', 'transactions': []}
        responses = {}
        for endpoint in (primary, wrong_chain, witness):
            responses[endpoint, 'eth_chainId', ()] = hex(chain_id)
            responses[endpoint, 'eth_getBlockByNumber', ('0x0', False)] = {
                'number': '0x0', 'hash': block['hash'] if endpoint == wrong_chain else genesis,
            }
        responses[primary, 'eth_getBlockByNumber', ('finalized', True)] = block
        witness_key = witness, 'eth_getBlockByNumber', ('0x64', False)
        responses[witness_key] = block | {'stateRoot': '0x' + '33' * 32}
        calls = []

        def call(endpoint, method, params, name):
            key = endpoint, method, tuple(params)
            calls.append((endpoint, name))
            return {'ordinal': len(calls)}, responses.get(key)

        with self.assertRaisesRegex(ValueError, 'PUBLIC_FINALIZED_HEADER_WITH_WITNESS_UNAVAILABLE'):
            evm.discover_anchor('bsc', call)
        self.assertNotIn((wrong_chain, 'witness-header'), calls)
        self.assertNotIn((wrong_chain, 'finalized-header'), calls)

        responses[witness_key] = block | {'transactions': []}
        saved, header = evm.discover_anchor('bsc', call)
        self.assertEqual(header, block)
        self.assertEqual(saved['endpoints'], [primary, witness])
        self.assertEqual(saved['anchor']['height'], 100)
        self.assertEqual(list(saved['provider_identities']), [primary, witness])
        self.assertEqual(saved['genesis'], saved['provider_identities'][primary]['genesis'])

    def test_fixed_deployment_capture_never_reads_latest_when_height_is_missing(self):
        from tempfile import TemporaryDirectory
        from unittest.mock import patch
        import r01_public_catalog_capture as capture
        import r01_public_catalog_evm_history as evm

        target = evm.load_json(evm.TARGETS)['targets']['base']
        calls = []

        def record(endpoint, method, params, path, budget):
            calls.append((method, params))
            if method == 'eth_chainId':
                return {}, hex(target['chain_id'])
            if params[0] == '0x0':
                return {}, {'hash': target['genesis_hash']}
            return {}, None

        with TemporaryDirectory() as tmp, patch.object(capture, 'fetch_rpc', record):
            with self.assertRaisesRegex(ValueError, 'CHAIN_PUBLIC_RPC_UNAVAILABLE'):
                capture.capture_evm('base', target, [{'capture_height': 100}], Path(tmp))
        queries = [params[0] for method, params in calls if method == 'eth_getBlockByNumber']
        self.assertEqual(queries, ['0x0', '0x64', '0x0', '0x64'])

    def test_fixed_catalog_discards_unpublished_capture_files(self):
        from tempfile import TemporaryDirectory
        from unittest.mock import patch
        import r01_public_catalog_evm_history as evm

        primary, fallback = 'https://primary.invalid', 'https://fallback.invalid'
        header = {'number': '0x64', 'hash': 'block', 'stateRoot': 'root'}
        saved = {'anchor': {'chain_key': 'evm:56', 'height': 100, 'hash': 'block', 'state_root': 'root'},
                 'endpoints': [primary, fallback], 'header': primary, 'witness': fallback}
        seed = {'chain': 'bsc', 'protocol': 'pancake-v3', 'address': 'pool', 'id': 'factory', 'document': 'source'}

        def write_source(_url, path):
            path.write_text('source evidence')
            return {'path': str(path)}

        for outcome in ('fallback', 'all_failed', 'existing_manifest'):
            with self.subTest(outcome=outcome), TemporaryDirectory() as tmp:
                directory = Path(tmp)
                manifest = directory / 'deployments.json'
                inventory = directory / 'inventory.json'
                inventory.write_text(json.dumps({'deployments': [seed]}))
                (directory / 'anchor.json').write_text(json.dumps(saved))

                def capture(_chain, target, rows, endpoint_dir, *, fixed_hash):
                    endpoint_dir.mkdir()
                    evidence = endpoint_dir / 'runtime.json'
                    evidence.write_text('runtime evidence')
                    if target['rpc_urls'] == [primary] or outcome == 'all_failed':
                        raise evm.CatalogError('provider unavailable')
                    if outcome == 'existing_manifest':
                        manifest.write_text('published by another capture')
                    return [rows[0] | {'anchor': {'height': 100, 'hash': fixed_hash},
                                       'runtime': {'path': str(evidence), 'sha256': 'digest'},
                                       'sample_pools': ['pool']}]

                with patch.multiple(evm, DEPLOYMENTS=inventory, DOCUMENTS={'source': 'source'},
                                    rpc=lambda *_args: header, fetch_document=write_source,
                                    capture_evm=capture, fetch_rpc=lambda *_args: ({}, header),
                                    validate_sources=lambda *_args: None, validate_evm=lambda *_args: None,
                                    capture_samples=lambda *_args: None, chain_plan=lambda *_args, **_kwargs: None):
                    if outcome == 'all_failed':
                        with self.assertRaisesRegex(evm.CatalogError, 'FIXED_H_DEPLOYMENT_CAPTURE_FAILED'):
                            evm.capture_catalog('bsc', directory)
                        self.assertFalse(manifest.exists())
                    elif outcome == 'existing_manifest':
                        with self.assertRaises(FileExistsError):
                            evm.capture_catalog('bsc', directory)
                        self.assertEqual(manifest.read_text(), 'published by another capture')
                    else:
                        self.assertEqual(evm.capture_catalog('bsc', directory), {'factory': 1})

                attempts = list(directory.glob('deployment-capture-*'))
                if outcome == 'fallback':
                    [attempt] = attempts
                    self.assertEqual({path.name for path in attempt.iterdir()}, {'2', 'factory.txt'})
                    [row] = evm.load_json(manifest)['deployments']
                    self.assertEqual(Path(row['sources'][0]['path']).read_text(), 'source evidence')
                    self.assertEqual(Path(row['runtime']['path']).read_text(), 'runtime evidence')
                else:
                    self.assertEqual(attempts, [])

    def test_recorder_appends_after_interrupted_initial_reads(self):
        from tempfile import TemporaryDirectory
        from unittest.mock import patch
        import r01_public_catalog_evm_history as evm

        with TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / '006-genesis.json').touch()
            (directory / '009-finalized-header.json').touch()
            with patch.object(evm, 'fetch_rpc', return_value=({'ref': 'new'}, None)) as fetch:
                call, observations = evm.evidence_recorder(directory)
                call('source', 'eth_chainId', [], 'chain-id')
            fetch.assert_called_once_with('source', 'eth_chainId', [], directory / '010-chain-id.json')
            self.assertEqual(observations, [{'ref': 'new'}])

    def test_archive_resume_preserves_the_previous_index_and_can_save_twice(self):
        from tempfile import TemporaryDirectory
        import r01_public_catalog_evm_history as evm

        with TemporaryDirectory(dir=evm.ROOT) as tmp:
            directory = Path(tmp)
            anchor = {'height': 100, 'hash': '0x' + '11' * 32}
            archive = evm.EvmArchive(anchor, directory, [])
            archive.save()
            path = directory / 'rpc-index.json'
            original = path.read_bytes()

            resumed = evm.EvmArchive(anchor, directory, [])
            self.assertEqual(resumed.request('eth_blockNumber', [])['result'], '0x64')
            resumed.save()
            self.assertEqual((directory / 'rpc-index-before-1.json').read_bytes(), original)
            completed = path.read_bytes()
            resumed.save()
            self.assertEqual(path.read_bytes(), completed)

            replay = evm.EvmArchive(anchor, directory, [], replay=True)
            self.assertEqual(replay.request('eth_blockNumber', [])['result'], '0x64')

    def test_sae_capture_requires_contiguous_exact_target_settlement(self):
        import r01_public_catalog_evm_history as evm

        target = {'number': '0x64', 'hash': 'target'}
        saved = {'anchor': {'chain_id': 43114, 'hash': 'target'}, 'endpoints': ['primary', 'witness']}
        children = {
            '0x65': {'number': '0x65', 'hash': 'child', 'parentHash': 'target', 'settledHeight': '0x63'},
            '0x66': {'number': '0x66', 'hash': 'settler', 'parentHash': 'child', 'settledHeight': '0x64'},
        }

        def call(endpoint, method, params, name):
            self.assertEqual((method, name, params[1]), ('eth_getBlockByNumber', 'sae-successor', False))
            tag = params[0]
            return (endpoint, tag), children[tag] if endpoint == 'witness' else None

        self.assertEqual(evm.capture_sae_successors(saved, target, call),
                         [('witness', '0x65'), ('witness', '0x66')])
        children['0x66']['settledHeight'] = '0x65'
        with self.assertRaisesRegex(ValueError, 'SAE_EXACT_TARGET_STATE_ROOT_MISSING'):
            evm.capture_sae_successors(saved, target, call)
        children['0x66']['parentHash'] = 'wrong parent'
        with self.assertRaisesRegex(ValueError, 'SAE_SUCCESSOR_HEADER_REQUIRED'):
            evm.capture_sae_successors(saved, target, call)

    def test_unused_capture_header_queries_do_not_weaken_exact_replay_views(self):
        import r01_public_catalog_evm_history as evm
        expected={'a':{'transactions':{'original_count':3,'local_count':0}},'b':{'transactions':{'original_count':0,'local_count':0}}}
        self.assertEqual(evm.verify_simulation_views(expected,{'a':expected['a']}),['b'])
        with self.assertRaises(ValueError):evm.verify_simulation_views(expected,{'a':{'transactions':{'original_count':4,'local_count':0}}})
        with self.assertRaises(ValueError):evm.verify_simulation_views(expected,{'unexpected':{}})

    def test_slow_public_provider_adapter_never_accepts_a_public_write(self):
        script="const h=require(process.argv[1]),seen=[],remote={send:async(m,p)=>{seen.push(m);return '0x1'}};const source=h.forkSource(remote,'http://127.0.0.1:1','avalanche',123);(async()=>{await source.provider.request({method:'eth_getBalance',params:['0x'+'11'.repeat(20),'0x7b']});for(const method of ['eth_sendRawTransaction','eth_sendTransaction']){let bad=false;try{await source.provider.request({method,params:[]})}catch(e){bad=true}if(!bad)throw Error('PUBLIC_WRITE_ALLOWED')}if(seen.join(',')!=='eth_getBalance')throw Error('PUBLIC_FORWARD_SCOPE')})().catch(e=>{console.error(e.stack);process.exit(1)})"
        p=subprocess.run(['node','-e',script,str(TOOLS/'r01_public_catalog_evm_fork.cjs')],capture_output=True,text=True,timeout=30)
        self.assertEqual(p.returncode,0,p.stderr)

    def test_pinned_public_solidity_token_directory_is_not_a_private_rpc_credential(self):
        from r01_public_catalog import public_url
        url='https://raw.githubusercontent.com/OpenZeppelin/openzeppelin-contracts/7b3e7b7055d6e1226d4920ca7d7c446c0c0bfff5/contracts/token/ERC20/IERC20.sol'
        self.assertEqual(public_url(url),url)
        with self.assertRaises(ValueError):public_url('https://rpc.example/token/private-account')

    def test_chain_native_anchor_does_not_assume_avalanche_header_state_height(self):
        import r01_public_catalog_evm_history as evm
        ordinary={'number':'0x64','stateRoot':'0x'+'11'*32,'hash':'0x'+'22'*32,'timestamp':'0x50'}
        self.assertEqual(evm.state_root_semantics('base',ordinary)['state_height'],100)
        sae=ordinary|{'settledHeight':'0x5e'}
        root=evm.state_root_semantics('avalanche',sae)
        self.assertEqual(root['state_height'],94)
        self.assertFalse(root['proof_for_execution_H_established'])
        with self.assertRaises(ValueError):evm.state_root_semantics('avalanche',ordinary)

    def test_simulation_header_view_is_explicit_and_cannot_change_commitment(self):
        import r01_public_catalog_evm_history as evm
        original={'number':'0x64','hash':'0x'+'11'*32,'stateRoot':'0x'+'22'*32,'transactions':[{'type':'0x7e','hash':'0x'+'33'*32}]}
        local,changes=evm.simulation_header(original)
        self.assertEqual(local['transactions'],[])
        self.assertEqual(local['stateRoot'],original['stateRoot'])
        self.assertEqual(local['hash'],original['hash'])
        self.assertEqual(len(original['transactions']),1)
        self.assertIn('transactions',changes)
        self.assertFalse(changes['original_native_transactions_replayed'])

class RealMultiChainProofTests(unittest.TestCase):
    def test_explicit_empty_storage_trie_still_requires_an_authenticated_zero(self):

        script = """
const assert = require('node:assert/strict');
const {verifyPrestate} = require(process.argv[1]);
const {ethers} = require('./integration/.runtime/stable-reference/node_modules/ethers');
const {Trie} = require('./integration/.runtime/receipt-root-reference/node_modules/@ethereumjs/trie');
const {keccak256, RLP} = ethers.utils;
const bytes = hex => Buffer.from(hex.slice(2), 'hex');
const hex = value => '0x' + Buffer.from(value).toString('hex');
const address = '0x' + '11'.repeat(20);
const codeHash = keccak256('0x');
const emptyRoot = keccak256('0x80');

async function check(storageHash, proof, value) {
    const trie = new Trie();
    const accountKey = bytes(keccak256(address));
    await trie.put(accountKey, bytes(RLP.encode(['0x', '0x', storageHash, codeHash])));
    const accountProof = (await trie.createProof(accountKey)).map(hex);
    return verifyPrestate({chain_id: '1', block: {number: '0x1', stateRoot: hex(trie.root())},
        deployments: [{address, code: '0x', proof: {address, balance: '0x0', nonce: '0x0',
            codeHash, storageHash, accountProof, storageProof: [{key: '0x0', value, proof}]}}]});
}

(async () => {
    for (const proof of [[], ['0x80']]) {
        assert.equal((await check(emptyRoot, proof, '0x0')).storage_slots, 1);
        await assert.rejects(check(emptyRoot, proof, '0x1'), /PRESTATE_STORAGE_VALUE/);
    }
    await assert.rejects(check(emptyRoot, ['0x80', '0xc0'], '0x0'));
    await assert.rejects(check(keccak256('0xc0'), ['0x80'], '0x0'));
})().catch(error => { console.error(error); process.exitCode = 1; });
"""
        result = subprocess.run(['node', '-e', script, str(TOOLS/'r01_public_catalog_proof.cjs')],
                                cwd=TOOLS.parents[2], capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_coreth_fifth_account_field_is_authenticated_and_never_treated_as_ethereum(self):
        root = TOOLS.parents[2]
        settlement = root / 'integration/test/source/chain-receipt-vectors/avalanche-current/settlement-fresh.json'
        archive = root / 'chain-parser-go/test/fixtures/native-contract-storage/testdata/avalanche-99661976.json.gz'
        compressed = archive.read_bytes()
        self.assertEqual(hashlib.sha256(compressed).hexdigest(),
                         '03c8cb51499411eacee842496cfc95471183e703be1d6f8f10035907dec6ecac')
        capture = json.loads(gzip.decompress(compressed))
        address = '0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7'
        code_record = capture[address + '-eth_getCode']
        self.assertEqual(code_record['request']['params'][0], address)
        self.assertEqual(hashlib.sha256(code_record['response'].encode()).hexdigest(),
                         code_record['response_sha256'])
        code = json.loads(code_record['response'])['result']

        # The code bytes can be recovered independently of the older account
        # index. The original proof still binds those bytes by their code hash.
        script = """
const fs = require('node:fs');
const assert = require('node:assert/strict');
const {verifySAEStateAnchor} = require(process.argv[1]);
const {verifyPrestate} = require(process.argv[2]);
const {code, source} = JSON.parse(fs.readFileSync(0, 'utf8'));

(async () => {
    const anchor = verifySAEStateAnchor(source.headers, source.target_height);
    const header = source.headers.find(row => row.hash === anchor.block_hash);
    const proof = source.state_proof;
    const evidence = {
        chain_id: '1',
        block: {...header, stateRoot: anchor.state_root},
        expected_block_hash: header.hash,
        deployments: [{address: proof.address, code, proof}],
    };
    const result = await verifyPrestate(evidence, [], {accountEncoding: anchor.account_encoding});
    assert.equal(result.accounts, 1);
    assert.deepEqual(result.native_account_fields[proof.address], {held_x_chain_asset: false});
    await assert.rejects(verifyPrestate(evidence), /ACCOUNT_RLP_FIELDS/);
    evidence.deployments[0].code = '0x';
    await assert.rejects(
        verifyPrestate(evidence, [], {accountEncoding: anchor.account_encoding}),
        /PRESTATE_OBSERVED_CODE/,
    );
})().catch(error => { console.error(error); process.exitCode = 1; });
"""
        result = subprocess.run(
            ['node', '-e', script, str(TOOLS / 'r01_public_catalog_evm_commitments.cjs'),
             str(TOOLS / 'r01_public_catalog_proof.cjs')],
            input=json.dumps({'code': code, 'source': json.loads(settlement.read_bytes())}),
            capture_output=True, text=True, timeout=45,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_coreth_sae_uses_successor_state_root_and_native_parent_chain(self):
        root=TOOLS.parents[2]
        script="const h=require(process.argv[1]),x=require(process.argv[2]);const a=h.verifySAEStateAnchor(x.headers,x.target_height),own=x.headers.find(b=>parseInt(b.number,16)===x.target_height);if(a.state_root===own.stateRoot||a.height!==x.target_height)throw Error('STALE_ROOT_ACCEPTED');for(const kind of ['settled','gap']){let headers=structuredClone(x.headers);if(kind==='settled')headers.at(-1).settledHeight='0x1';else headers.splice(1,1);let bad=false;try{h.verifySAEStateAnchor(headers,x.target_height)}catch(e){bad=true}if(!bad)throw Error('SAE_TAMPER_ACCEPTED:'+kind)}"
        p=subprocess.run(['node','-e',script,str(TOOLS/'r01_public_catalog_evm_commitments.cjs'),str(root/'integration/test/source/chain-receipt-vectors/avalanche-current/settlement-fresh.json')],capture_output=True,text=True,timeout=30)
        self.assertEqual(p.returncode,0,p.stderr)

    def verify_recaptured_absence(self, chain, height, body):
        from r01_fixed_evm_replay import ACCOUNT_ABSENCE_ARCHIVE, BASE

        root = TOOLS.parents[2]
        filename, digest = ACCOUNT_ABSENCE_ARCHIVE
        source = BASE / 'evidence' / filename
        self.assertEqual(hashlib.sha256(source.read_bytes()).hexdigest(), digest)
        target = BASE.relative_to(root) / f'evidence/absence-anchors/{chain}-{height}'
        with tarfile.open(source, 'r:gz') as archive:
            def read(member, expected_digest=None):
                with archive.extractfile(member.as_posix()) as stream:
                    raw = stream.read()
                if expected_digest is not None:
                    self.assertEqual(hashlib.sha256(raw).hexdigest(), expected_digest)
                return json.loads(raw)

            def observation(ref):
                path = Path(ref['path'])
                self.assertEqual(path.parent, target)
                record = read(path, ref['sha256'])
                self.assertEqual(record['http_status'], 200)
                return record

            anchor = read(target / 'anchor.json')
            identities = anchor['provider_identities']
            self.assertEqual(len(identities), 2)
            for identity in identities.values():
                self.assertEqual(observation(identity['chain_id'])['response']['result'],
                                 hex(anchor['anchor']['chain_id']))
                self.assertEqual(observation(identity['genesis'])['response']['result']['hash'],
                                 anchor['genesis_hash'])
            evidence = read(target / 'prestate-evidence.json')
            header = observation(anchor['header'])['response']['result']
            self.assertEqual(evidence['block'], header)
            self.assertEqual(header['number'], hex(height))
            witness = observation(anchor['witness'])['response']['result']
            for key in ('number', 'hash', 'stateRoot'):
                self.assertEqual(header[key], witness[key])
            self.assertEqual(evidence['expected_block_hash'], witness['hash'])
            refs = read(target / 'absence-observations.json')
            proof, storage, code = (observation(refs[k]) for k in ('proof', 'storage', 'code'))
            deployment, = evidence['deployments']
            address = deployment['address']
            self.assertEqual((proof['method'], proof['params']), ('eth_getProof', [address, [], hex(height)]))
            self.assertEqual((code['method'], code['params']), ('eth_getCode', [address, hex(height)]))
            self.assertEqual(storage['method'], 'eth_getStorageAt')
            self.assertEqual([storage['params'][0], storage['params'][2]], [address, hex(height)])
            self.assertEqual(deployment['proof'], proof['response']['result'])
            self.assertEqual(deployment['code'], code['response']['result'])
            unproven = None
            if chain == 'bsc':
                unproven = read(target / '015-absence-proof.json')['response']['result']

        script = """
const fs = require('node:fs');
const assert = require('node:assert/strict');
const {verifyEvidence} = require(process.argv[1]);
const {evidence, storage, unproven} = JSON.parse(fs.readFileSync(0, 'utf8'));
(async () => {
    const report = await verifyEvidence(evidence, [storage]);
    assert.equal(report.absent_accounts, 1);
    assert.equal(report.storage_slots, 0);
    assert.equal(report.public_prestate_reads_bound, 1);
""" + body + """
})().catch(error => { console.error(error); process.exitCode = 1; });
"""
        result = subprocess.run(
            ['node', '-e', script, str(TOOLS / 'r01_public_catalog_evm_commitments.cjs')],
            input=json.dumps({'evidence': evidence, 'storage': storage, 'unproven': unproven}),
            capture_output=True, text=True, timeout=45,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_proven_absence_covers_any_zero_storage_read_without_fabricating_key_proofs(self):
        self.verify_recaptured_absence('bsc', 136451215, """
    storage.response.result = '0x1';
    await assert.rejects(verifyEvidence(evidence, [storage]), /PROVEN_EMPTY_STORAGE_NONZERO_READ/);
    assert.equal(unproven.accountProof, null);
    evidence.deployments[0].proof = unproven;
    await assert.rejects(verifyEvidence(evidence, []), /PRESTATE_ACCOUNT_PROOF_SHAPE/);
""")

    def test_absence_rpc_zero_hash_sentinel_requires_a_real_absence_proof(self):
        self.verify_recaptured_absence('polygon', 98175131, """
    const [deployment] = evidence.deployments;
    assert.equal(deployment.proof.codeHash, '0x' + '00'.repeat(32));
    assert.equal(deployment.proof.storageHash, '0x' + '00'.repeat(32));
    deployment.code = '0x6000';
    await assert.rejects(verifyEvidence(evidence, []), /ABSENT_ACCOUNT_CODE/);
    deployment.code = '0x';
    deployment.proof.accountProof = [];
    await assert.rejects(verifyEvidence(evidence, []), /Invalid proof provided/);
""")

    def test_failed_transport_records_do_not_poison_an_offline_success_cache(self):
        from tempfile import TemporaryDirectory
        from unittest.mock import patch

        import r01_public_catalog_evm_history as evm
        from r01_fixed_evm_replay import ARCHIVES, BASE, BASE_BLOCK
        from r01_public_catalog import ROOT, CatalogError
        from r01_public_catalog_history import reference

        filename = 'fixed-evm-2026-11-28.tar.gz'
        source = BASE / 'evidence' / filename
        self.assertEqual(hashlib.sha256(source.read_bytes()).hexdigest(), ARCHIVES[filename])
        prefix = (BASE.relative_to(ROOT) / 'evm-continuation-v2' / BASE_BLOCK).as_posix()
        with tarfile.open(source, 'r:gz') as bundle:
            with bundle.extractfile(prefix + '/anchor.json') as record:
                anchor = json.load(record)
            with bundle.extractfile(prefix + '/001-chain-id.json') as record:
                success = record.read()

        with TemporaryDirectory(dir=ROOT) as tmp:
            directory = Path(tmp)
            rpc = directory / 'rpc'
            rpc.mkdir()
            index = directory / 'rpc-index.json'
            ok = rpc / '0002-eth_chainId.json'
            ok.write_bytes(success)
            failed = {'method': 'eth_chainId', 'params': [], 'error': 'transport interrupted'}
            failure_paths = [rpc / '0001-eth_chainId.json', rpc / '0003-eth_chainId.json']
            for path in failure_paths:
                path.write_text(json.dumps(failed), encoding='utf-8')

            with patch('r01_public_catalog_history.fetch_rpc') as fetch:
                for paths in ([*failure_paths[:1], ok, *failure_paths[1:]], failure_paths):
                    index.write_text(json.dumps({
                        'schema_version': 1, 'anchor': anchor['anchor'],
                        'records': [reference(path) for path in paths],
                    }), encoding='utf-8')
                    if ok not in paths:
                        ok.unlink()
                    archive = evm.EvmArchive(anchor['anchor'], directory, anchor['endpoints'], replay=True)
                    if ok in paths:
                        self.assertEqual(archive.request('eth_chainId', [])['result'], '0x2105')
                    else:
                        with self.assertRaisesRegex(CatalogError, 'OFFLINE_FORK_READ_NOT_RECORDED'):
                            archive.request('eth_chainId', [])
                    self.assertEqual(archive.public_attempts, len(paths))
                fetch.assert_not_called()


class RecapturedBaseProofTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        base = Path('integration/test/source/deployment-catalog')
        relative = base / 'evm-continuation-v2/anchor-iteration-ee66n2qk/base'

        def archived_json(filename, digest, member):
            path = TOOLS.parents[2] / base / 'evidence' / filename
            if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
                raise ValueError(f'Unexpected Base archive digest for {filename}')
            with tarfile.open(path, 'r:gz') as archive, archive.extractfile((relative / member).as_posix()) as source:
                return json.load(source)

        cls.header = archived_json('fixed-evm-2026-11-28.tar.gz',
                                   '4f19190de2bd8da36e0c1b28cfc34544ded0f86f5170a485190b0638fbe61cf4',
                                   '005-finalized-header.json')['response']['result']
        cls.evidence = archived_json('base-v3-aerodrome-v2-63180533.tar.gz',
                                     'a4978ab541680182016564b6ed37dd6758acc49740169611ea7bad2512280493',
                                     'prestate-evidence.json')

    def verify_with_node(self, body):
        script = """
const fs = require('node:fs');
const assert = require('node:assert/strict');
const {verifyBody, verifyEvidence} = require(process.argv[1]);
const {verifyPrestate} = require(process.argv[2]);
const {header, evidence} = JSON.parse(fs.readFileSync(0, 'utf8'));
(async () => {
""" + body + """
})().catch(error => { console.error(error); process.exitCode = 1; });
"""
        result = subprocess.run(['node', '-e', script, str(TOOLS / 'r01_public_catalog_evm_commitments.cjs'),
                                 str(TOOLS / 'r01_public_catalog_proof.cjs')],
                                input=json.dumps({'header': self.header, 'evidence': self.evidence}),
                                capture_output=True, text=True, timeout=45)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_native_base_body_binds_deposit_encoding_order_hash_and_chain(self):
        self.verify_with_node("""
    const report = await verifyBody('base', header);
    assert.equal(report.height, 63180533);
    assert.equal(report.transactions, 22);
    assert(report.native_transactions > 0);
    const omitted = structuredClone(header);
    omitted.transactions.pop();
    await assert.rejects(verifyBody('base', omitted), /CHAIN_NATIVE_TRANSACTION_ROOT/);
    const wrongChain = structuredClone(header);
    wrongChain.transactions.find(tx => tx.type === '0x2').chainId = '0x1';
    await assert.rejects(verifyBody('base', wrongChain), /NATIVE_TRANSACTION_CHAIN/);
    const wrongPosition = structuredClone(header);
    wrongPosition.transactions[0].transactionIndex = '0x1';
    await assert.rejects(verifyBody('base', wrongPosition), /NATIVE_TRANSACTION_ORDER/);
    const wrongDeposit = structuredClone(header);
    wrongDeposit.transactions.find(tx => tx.type === '0x7e').mint = '0x1';
    await assert.rejects(verifyBody('base', wrongDeposit), /NATIVE_TRANSACTION_SIGNED_HASH/);
""")

    def test_real_base_prestate_with_proven_empty_storage_trie(self):
        self.verify_with_node("""
    assert.deepEqual(evidence.block, header);
    assert.equal(evidence.missing_proofs.length, 11);
    await assert.rejects(verifyEvidence(evidence, []), /PUBLIC_PRESTATE_PROOFS_INCOMPLETE/);
    const prestate = {...evidence, chain_id: '1'};
    const report = await verifyPrestate(prestate);
    assert.equal(report.accounts, 8);
    assert.equal(report.storage_slots, 28);
    const tampered = structuredClone(prestate);
    const empty = tampered.deployments.find(row => row.address === '0xf7b1bf27dd9d18794821561414d22e807b703990');
    assert.equal(empty.proof.storageHash, '0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421');
    assert.equal(empty.proof.storageProof[0].value, '0x0');
    empty.proof.storageProof[0].value = '0x1';
    await assert.rejects(verifyPrestate(tampered, []), /PRESTATE_STORAGE_VALUE/);
""")

    def test_required_proof_scalars_and_account_codec_cannot_be_omitted(self):
        self.verify_with_node("""
    const prestate = {...evidence, chain_id: '1'};
    for (const key of ['nonce', 'balance', 'codeHash', 'storageHash']) {
        const tampered = structuredClone(prestate);
        delete tampered.deployments[0].proof[key];
        await assert.rejects(verifyPrestate(tampered), /REQUIRED_ACCOUNT/);
    }
    await assert.rejects(verifyPrestate(prestate, [], {accountEncoding: 'unknown-native-account'}),
                         /ACCOUNT_ENCODING_UNSUPPORTED/);
""")

if __name__=='__main__':unittest.main()
