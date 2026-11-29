"""Original runtime getters require authenticated storage; no public write or zero-fill."""
import copy
import json
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

TOOLS=Path(__file__).resolve().parents[1]
TOOL=TOOLS/'r01_public_catalog_evm_readonly.cjs'
ROOT = TOOLS.parents[2]
sys.path.insert(0, str(TOOLS))

from r01_fixed_evm_replay import ACCOUNT_ABSENCE_ARCHIVE, ARCHIVES, BASE, BASE_BLOCK, unpack

class ProofRuntimeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workspace = TemporaryDirectory(prefix='xone-base-readonly-')
        cls.addClassCleanup(workspace.cleanup)
        cls.root = Path(workspace.name).resolve()
        catalog = cls.root / BASE.relative_to(ROOT)
        for filename in ('fixed-evm-2026-11-28.tar.gz', 'base-v3-aerodrome-v2-63180533.tar.gz'):
            unpack(BASE / 'evidence' / filename, ARCHIVES[filename], workspace=cls.root)
        unpack(BASE / 'evidence/base-complete-prestate-63180533.tar.gz',
               '7cebc5ad5be98ac816a1feede42825351ce84af2e84b4b95e6fa82fbb5a39798',
               workspace=cls.root)
        filename, digest = ACCOUNT_ABSENCE_ARCHIVE
        unpack(BASE / 'evidence' / filename, digest, workspace=cls.root)
        history = catalog / 'evm-continuation-v2'
        cls.bank = history / BASE_BLOCK
        shutil.copyfile(history / 'base-complete-proof-63180533.qaf1qfky/prestate-evidence.json',
                        cls.bank / 'prestate-evidence-v2.json')
        cls.getter_input = catalog / 'evm-normal-v4/base-aerodrome-v2-fixed-h.80092axw/input-02.json'
        cls.absence_bank = catalog / 'evidence/absence-anchors/polygon-98175131'
        tool_dir = cls.root / TOOLS.relative_to(ROOT)
        tool_dir.mkdir(parents=True)
        for filename in (TOOL.name, 'r01_public_catalog_evm_trie.cjs', 'r01_public_catalog_fork.cjs',
                         'r01_public_catalog_evm_commitments.cjs', 'r01_public_catalog_proof.cjs'):
            shutil.copyfile(TOOLS / filename, tool_dir / filename)
        cls.tool = tool_dir / TOOL.name
        (cls.root / 'integration/.runtime').symlink_to(ROOT / 'integration/.runtime', target_is_directory=True)

    def node(self, body):
        script = """
const m = require(process.argv[1]);
const assert = require('node:assert/strict');
const [bankPath, getterInput, absenceBank] = process.argv.slice(2);
(async () => {
""" + body + """
})().catch(error => { console.error(error); process.exitCode = 1; });
"""
        result = subprocess.run(
            ['node', '-e', script, str(self.tool), str(self.bank), str(self.getter_input), str(self.absence_bank)],
            cwd=self.root,
            capture_output=True, text=True, timeout=40,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_saved_original_account_and_storage_are_authenticated(self):
        self.node("""
        const bank=await m.loadBank(bankPath);
        assert.equal(bank.validation.height, 63180533);
        const a=bank.evidence.deployments.find(d=>d.address==='0xd0b53d9277642d899df5c87a3966a349a798f224');
        const slot=a.proof.storageProof[0];
        const result=await bank.storage(a.address,slot.key);
        assert.equal(BigInt(result.value),BigInt(slot.value));assert.equal(result.root,a.proof.storageHash);
        assert(result.authority.includes('MPT'));assert(result.proof_nodes.length>0);
        """)

    def test_public_fork_write_and_unknown_account_are_rejected(self):
        self.node("""
        const bank=await m.loadBank(bankPath);
        await assert.rejects(bank.request({method:'eth_sendRawTransaction',params:['0x12']}),/READ_ONLY/);
        await assert.rejects(bank.request({method:'evm_setAccountStorageAt',params:[]}),/READ_ONLY/);
        assert.equal(await bank.request({method:'eth_chainId',params:[]}), '0x2105');
        await assert.rejects(bank.request({method:'eth_getCode',params:['0x'+'11'.repeat(20), 'latest']}),
            /TRACE_MISSING_NODE/);
        """)

    def test_actual_clone_runtime_and_supplements_still_execute(self):
        self.node("""
        const r = await m.probe(getterInput, 'getter.json');
        assert.equal(r.passed, true);
        assert.equal(r.calls.length, 6);
        """)

    def test_declared_H_chain_runtime_and_proxy_cannot_be_relabelled(self):
        good = json.loads(self.getter_input.read_bytes())
        cases=[('hash','READONLY_ROW_HASH'),('chain','READONLY_ROW_CHAIN'),('pool','READONLY_ROW_RUNTIME'),('factory','READONLY_ROW_FACTORY_RUNTIME'),('proxy','READONLY_PROXY_TARGET')]
        with TemporaryDirectory(dir=self.root) as tmp:
            for field,error in cases:
                bad=copy.deepcopy(good)
                if field=='hash':bad['row']['anchor']['hash']='0x'+'11'*32
                elif field=='chain':bad['row']['chain_id']=137
                elif field=='pool':bad['row']['pool_runtime_sha256']='11'*32
                elif field=='factory':bad['row']['factory_runtime_sha256']='11'*32
                else:bad['row']['implementation_address']='0x'+'11'*20
                source=Path(tmp)/(field+'.json');source.write_text(json.dumps(bad))
                p=subprocess.run(['node',str(self.tool),str(source),str(Path(tmp)/(field+'-out.json'))],
                                 cwd=self.root,capture_output=True,text=True,timeout=30)
                self.assertNotEqual(p.returncode,0)
                self.assertIn(error,p.stderr)

    def test_proven_absent_account_rpc_sentinel_derives_zero_storage(self):
        self.node("""
        const bank = await m.loadBank(absenceBank);
        assert.equal(bank.validation.height, 98175131);
        assert.equal(bank.validation.absent_accounts, 1);
        const [account] = bank.evidence.deployments;
        assert.equal(account.proof.storageHash, '0x' + '00'.repeat(32));
        assert.deepEqual(account.proof.storageProof, []);
        const result = await bank.storage(account.address, '0x123456');
        assert.equal(BigInt(result.value), 0n);
        assert.equal(result.path, 'ABSENT_EMPTY_TRIE');
        assert.equal(result.root, '0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421');
        """)

    def test_missing_storage_proof_path_is_never_zero_filled(self):
        self.node("""
        const bank=await m.loadBank(bankPath);
        await assert.rejects(bank.storage('0xd0b53d9277642d899df5c87a3966a349a798f224','0x2e4e897866183ce3c57913da1b7dae1a336dd9dca508e649658deb013114924e'),/READONLY_MPT_STORAGE_MISSING/);
        """)

    def test_clone_getter_storage_uses_pool_and_code_uses_implementation(self):
        self.node("""
        const fs = require('node:fs');
        const {row} = JSON.parse(fs.readFileSync(getterInput));
        const report = await m.probe(getterInput, 'clone-getter.json');
        assert.equal(report.passed, true);
        const metadata = report.calls.find(call => call.data === '0x392f37e9');
        assert(metadata.sloads.length > 0);
        assert(metadata.sloads.every(slot =>
            slot.address === row.pool && slot.code_address === row.implementation_address));
        assert(metadata.code_addresses.includes(row.implementation_address));
        """)

    def test_proof_pool_does_not_turn_missing_path_into_zero(self):
        self.node("""
        const {Trie}=require('./integration/.runtime/receipt-root-reference/node_modules/@ethereumjs/trie');
        const {ethers}=require('./integration/.runtime/stable-reference/node_modules/ethers');
        const tr=new Trie();const a='0x'+'11'.repeat(32),b='0x'+'22'.repeat(32);
        await tr.put(Buffer.from(a.slice(2),'hex'),Buffer.alloc(40,1));await tr.put(Buffer.from(b.slice(2),'hex'),Buffer.alloc(40,2));
        const proof=(await tr.createProof(Buffer.from(a.slice(2),'hex'))).map(x=>'0x'+Buffer.from(x).toString('hex'));
        const root='0x'+Buffer.from(tr.root()).toString('hex');
        assert.throws(()=>m.resolvePath(root,b,proof),/MISSING_NODE/);

        const {traceProofFromPool} = require('./integration/tools/acceptance/r01_public_catalog_evm_trie.cjs');
        const pool = new Map(proof.map(node => [ethers.utils.keccak256(node), node]));
        for (let i = 0; i < 129; i++) {
            const node = ethers.utils.RLP.encode(['0x' + i.toString(16).padStart(2, '0'), '0x']);
            pool.set(ethers.utils.keccak256(node), node);
        }
        const absent = '0x' + '33'.repeat(32);
        assert.throws(() => m.resolvePath(root, absent, [...pool.values()]), /TRACE_PROOF_BUDGET/);
        assert.equal(traceProofFromPool(root, absent, pool).status, 'ABSENT_EMPTY_BRANCH');
        assert.throws(() => traceProofFromPool(root, b, pool), /TRACE_MISSING_NODE/);
        """)

if __name__=='__main__':unittest.main()
