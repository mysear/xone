import assert from 'node:assert/strict';
import test from 'node:test';
import {readFile} from 'node:fs/promises';
import {evmHeaderHash,evmReceiptWire,evmTrieRoot} from '../src/evm-block-roots.js';
import {validateApprovalPackage,reviewApprovalReceipt} from '../src/evm-approval-receipt.js';

test('Ethereum 17000000 independently binds the pre-Shanghai header and 102 receipts',async()=>{
  const url=new URL('../../integration/test/source/chain-receipt-vectors/ethereum/vector.json',import.meta.url);
  const {block,receipts}=JSON.parse(await readFile(url,'utf8'));
  assert.equal(Number(block.number),17000000);
  assert.equal(receipts.length,102);
  assert.equal(evmHeaderHash('0x1',block),block.hash);
  assert.equal(evmTrieRoot(receipts.map(row=>evmReceiptWire('0x1',row))),block.receiptsRoot);
  assert.throws(()=>evmHeaderHash('0x38',block));
  assert.throws(()=>evmHeaderHash('0x2105',block));
});

// The optional grid uses the integration project's local ethers installation.
const file=process.env.XONE_APPROVAL_RECEIPT_INPUT;
const review=(node,pkg,previous)=>reviewApprovalReceipt(node,pkg,node.hash,()=>true,previous);
test('all 24 browser approvals retain the exact payer, amount and call after expiry',{skip:!file},async()=>{
  const {ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const packages=JSON.parse(await readFile(file,'utf8'));
  assert.equal(packages.length,24);
  for(const pkg of packages){
    assert.deepEqual(validateApprovalPackage(pkg),pkg);
    const node=ledger(pkg),result=await review(node,pkg);
    assert.equal(result.status,'SUCCESS');
    assert.equal(result.transactionHash,node.hash);
    assert.equal(result.blockHash,node.block.hash);
    assert.equal(result.blockAllowance,pkg.amount);
    assert.equal(result.currentAllowance,pkg.amount);
    assert.equal(result.executionFeeWei,'230000');
    const l1=BigInt(node.row.l1Fee??0),operator=BigInt(node.row.operatorFee??0);
    assert.equal(result.feeWei,String(230000n+l1+operator));
    if(pkg.chainKey!=='evm:56'){
      assert.equal(result.l1FeeWei,String(l1));
      assert.equal(result.operatorFeeWei,'307');
      node.row.l1Fee='0x1';
      await assert.rejects(review(node,pkg));
    }
    assert.deepEqual(node.unexpected,[]);
  }
});

test('authorization observation, rollback, reorg, changed allowance and invalid evidence',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  for(const pkg of [approval(1),approval(31337),approval(56),approval(56,true)]){
    const node=ledger(pkg);
    assert(pkg.expiresAtMs<Date.now());
    node.mode='absent';
    assert.equal((await review(node,pkg)).status,'UNSEEN');
    node.mode='pending';
    assert.equal((await review(node,pkg)).status,'PENDING');
    node.mode='mined';
    const mined=await review(node,pkg);
    assert.equal(mined.status,'SUCCESS');
    for(const type of ['legacy','type1']){
      const result=await review(ledger(pkg,type),pkg);
      assert.equal(result.status,'SUCCESS');
      assert.equal(result.executionFeeWei,'230000');
    }
    await assert.rejects(review(ledger(pkg,'unprotected'),pkg));
    await assert.rejects(review(node,{...pkg,blockNumber:mined.blockNumber}));
    await assert.rejects(review(node,{...pkg,blockHash:pkg.quoteBlockHash}));
    node.mode='absent';
    assert.equal((await review(node,pkg,mined)).status,'UNSEEN');
    node.mode='pending';
    assert.equal((await review(node,pkg,mined)).status,'PENDING');
    node.mode='absent';
    for(const fault of ['missing','drift']){
      node.canonical=fault;
      await assert.rejects(review(node,pkg,mined));
    }
    node.canonical='replaced';
    assert.equal((await review(node,pkg,mined)).status,'REORGED');
    const moved=await review(ledger(pkg,'reincluded'),pkg,mined);
    assert.equal(moved.status,'SUCCESS');
    assert.equal(moved.reorg,true);
    assert.equal(BigInt(moved.blockNumber),BigInt(mined.blockNumber)+1n);
    const reverted=await review(ledger(pkg,'revert'),pkg);
    assert.equal(reverted.status,'REVERTED');
    assert.equal(reverted.executionFeeWei,'230000');
    const changed=await review(ledger(pkg,'changed'),pkg);
    assert.equal(changed.currentAllowance,'17');
    assert.equal(changed.allowanceChanged,true);
    for(const fault of ['signer','input','fee','spender','amount','missing','pin']){
      await assert.rejects(review(ledger(pkg,fault),pkg),undefined,fault);
    }
    for(const field of ['transactionsRoot','receiptsRoot','stateRoot']){
      const invalid=ledger(pkg);
      invalid.block[field]='0x'+'ae'.repeat(32);
      await assert.rejects(review(invalid,pkg),undefined,field);
    }
    for(const change of [{amount:'0'},{action:'RESET'},{signed:true},{owner:pkg.token},
      {quoteId:'xo-'},{quoteId:'xo-xo-'+pkg.quoteId},{quoteId:'xo-'+pkg.quoteId.slice(1)},
      {requiredInput:String((1n<<256n)-1n)},{transaction:{...pkg.transaction,value:'0x1'}}]){
      assert.throws(()=>validateApprovalPackage({...pkg,...change}));
    }
    await assert.rejects(reviewApprovalReceipt(node,pkg,node.hash,()=>false));
    assert.deepEqual(node.unexpected,[]);
  }
});
