import assert from 'node:assert/strict';
import test from 'node:test';
import {readFile} from 'node:fs/promises';
import {evmHeaderHash,evmReceiptWire,evmTrieRoot} from '../src/evm-block-roots.js';
import {validateApprovalPackage,reviewApprovalReceipt,reviewApprovalWitness} from '../src/evm-approval-receipt.js';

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
const witness=(a,b,pkg,previous=null,finalized=true,replacementPoint=null)=>
  reviewApprovalWitness(a,b,pkg,a.hash,()=>true,previous,finalized,replacementPoint);
const position=block=>({blockNumber:String(BigInt(block.number)),blockHash:block.hash});

test('a dropped approval needs a verified pending nonce and a proved same-signer replacement',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  for(const network of [1,56,31337,8453,10]){
    const pkg=approval(network),a=ledger(pkg,'replacement'),b=ledger(pkg,'replacement');
    const pending=await review(a,pkg);
    assert.equal(pending.status,'PENDING');
    assert.equal(pending.pendingNonce,'3');
    a.mode=b.mode='absent';
    const unknown=await review(a,pkg);
    assert.equal(unknown.status,'UNSEEN');
    assert.equal(unknown.pendingNonce,undefined);
    assert.equal(unknown.replacement,undefined);
    assert(!a.reads.includes('eth_getBlockByHash'));
    const expected={transactionHash:a.block.transactions.at(-1),blockHash:a.block.hash,
      blockNumber:String(BigInt(a.block.number))};
    assert.notEqual(expected.transactionHash,a.hash);
    const single=await review(a,pkg,pending);
    const dual=await witness(a,b,pkg,single);
    for(const result of [single,dual]){
      assert.equal(result.status,'UNSEEN');
      assert.equal(result.pendingNonce,'3');
      assert.equal(result.accountNonce,'4');
      assert.equal(result.nonceConsumed,true);
      assert.deepEqual(result.replacement,expected);
      assert.equal(result.replacementMatches,false);
      assert.equal(result.replacementReceipt,undefined);
      assert.equal(result.currentAllowance,undefined);
    }
    assert.equal(dual.coverage,null);
    assert.equal(dual.checkpoint,null);
  }
});

test('a repriced approval binds the replacement receipt, fees and allowance to its own hash',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  for(const network of [1,56,31337,8453,10]){
    const pkg=approval(network),a=ledger(pkg,'speedup'),b=ledger(pkg,'speedup');
    const pending=await witness(a,b,pkg);
    assert.equal(pending.transactionHash,ledger(pkg).hash);
    assert.notEqual(a.tx.hash,pending.transactionHash);
    assert.equal(a.tx.input,pkg.transaction.data);
    a.mode=b.mode='absent';
    const single=await review(a,pkg,pending);
    const direct=await reviewApprovalReceipt(a,pkg,a.tx.hash,()=>true);
    const dual=await witness(a,b,pkg,single);
    for(const result of [single,dual]){
      assert.equal(result.status,'UNSEEN');
      assert.equal(result.transactionHash,pending.transactionHash);
      assert.equal(result.currentAllowance,undefined);
      assert.equal(result.replacementMatches,true);
      assert.equal(result.replacement.transactionHash,a.tx.hash);
      assert.deepEqual(result.replacementReceipt,direct);
    }
    assert.equal(direct.status,'SUCCESS');
    assert.equal(direct.transactionHash,a.tx.hash);
    assert.equal(direct.blockHash,a.block.hash);
    assert.equal(direct.executionFeeWei,'276000');
    assert.equal(direct.feeWei,String(276000n+BigInt(a.row.l1Fee??0)+BigInt(a.row.operatorFee??0)));
    assert.equal(direct.blockAllowance,pkg.amount);
    assert.equal(direct.currentAllowance,pkg.amount);
    assert.equal(dual.coverage,'COVERED');
    assert.equal(dual.checkpoint.hash,a.block.hash);
  }
});

test('a verified replacement survives the search window and can first be found by block',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  for(const network of [1,56,31337,8453,10]){
    const pkg=approval(network),a=ledger(pkg,'speedupChanged'),b=ledger(pkg,'speedupChanged');
    const pending=await witness(a,b,pkg);
    a.mode=b.mode='absent';
    const known=await review(a,pkg,pending);
    const point=position(a.block);
    a.extend(16);
    b.extend(16);
    // The pending observation alone contains no replacement hint, even
    // when an independent check of this same hash has already found one.
    const missed=await witness(a,b,pkg,pending);
    assert.equal(missed.nonceConsumed,true);
    assert.equal(missed.replacement,undefined);
    const manual=await witness(a,b,pkg,missed,true,point);
    // Mutating a public result cannot redirect the private lookup.
    known.replacement.blockHash=a.sibling.hash;
    known.replacement.transactionHash=a.hash;
    const fromSingle=await witness(a,b,pkg,known);
    assert.deepEqual(fromSingle,manual);
    assert.equal(manual.status,'UNSEEN');
    assert.equal(manual.replacementMatches,true);
    assert.equal(manual.replacement.transactionHash,a.tx.hash);
    assert.equal(manual.coverage,'COVERED');
    assert.equal(manual.checkpoint.hash,a.block.hash);
    const restored=await review(a,pkg,manual);
    assert.deepEqual(restored.replacementReceipt,manual.replacementReceipt);
    assert.equal(restored.replacementReceipt.status,'SUCCESS');
    assert.equal(restored.replacementReceipt.blockAllowance,pkg.amount);
    assert.equal(restored.replacementReceipt.currentAllowance,'17');
    assert.equal(restored.replacementReceipt.headHash,a.tip.hash);
    assert.equal(restored.replacementReceipt.feeWei,known.replacementReceipt.feeWei);
    assert.notEqual(restored.replacementReceipt.headHash,known.replacementReceipt.headHash);
  }
});

test('historical hints do not authorize a nonce, a different call or an unproved crossing',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const pkg=approval(1),a=ledger(pkg,'speedup'),b=ledger(pkg,'speedup');
  const point=position(a.block),pending=await review(a,pkg);
  await assert.rejects(witness(a,b,pkg,pending,true,point));
  a.mode=b.mode='absent';
  a.extend(16);
  b.extend(16);
  for(const previous of [null,{...pending},{pendingNonce:'3'}])
    await assert.rejects(witness(a,b,pkg,previous,true,point));
  for(const invalid of [position(a.head),position(a.tip),{...point,blockHash:a.sibling.hash},
    {...point,blockNumber:pkg.blockNumber},{...point,blockNumber:'0'+point.blockNumber},
    {...point,blockNumber:String(BigInt(a.tip.number)+1n)}])
    await assert.rejects(witness(a,b,pkg,pending,true,invalid));
  const x=ledger(pkg,'replacement'),y=ledger(pkg,'replacement');
  x.mode=y.mode='absent';
  await assert.rejects(witness(x,y,pkg,pending,true,position(x.block)));
  for(const header of [b.block,b.sibling]){
    const read=b.request;
    let altered=false;
    b.request=async req=>{
      const value=await read(req);
      if(req.method!=='eth_getProof' || req.params[0]!==pkg.owner || req.params[2].blockHash!==header.hash)
        return value;
      altered=true;
      return {...value,nonce:'0x8'};
    };
    await assert.rejects(witness(a,b,pkg,pending,true,point));
    assert(altered);
    b.request=read;
  }
});

test('a saved replacement cannot survive a fork and finalized coverage remains bounded',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const pkg=approval(1),a=ledger(pkg,'speedup'),b=ledger(pkg,'speedup');
  const pending=await review(a,pkg);
  a.mode=b.mode='absent';
  const known=await witness(a,b,pkg,pending);
  const x=ledger(pkg,'speedupRevert'),y=ledger(pkg,'speedupRevert');
  x.mode=y.mode='absent';
  assert.equal(x.tx.hash,a.tx.hash);
  assert.notEqual(x.block.hash,a.block.hash);
  await assert.rejects(witness(x,y,pkg,known,true,position(a.block)));
  await assert.rejects(witness(a,y,pkg,known));
  const fork=await witness(x,y,pkg,known);
  assert.equal(fork.replacementOrphaned,true);
  assert.equal(fork.replacementReceipt.status,'REVERTED');
  assert.equal(fork.replacementReceipt.blockHash,x.block.hash);
  assert.equal(fork.replacementReceipt.currentAllowance,pkg.observedAllowance);
  x.finalized=x.extend(31);
  y.finalized=y.extend(31);
  const limit=await witness(x,y,pkg,pending,true,position(x.block));
  assert.equal(limit.coverage,'COVERED');
  assert.equal(limit.checkpoint.hash,x.tip.hash);
  assert.equal(limit.replacementReceipt.status,'REVERTED');
  y.finalized=y.extend();
  await assert.rejects(witness(x,y,pkg,limit));
  const unchecked=await witness(x,y,pkg,limit,false);
  assert.equal(unchecked.coverage,null);
  assert.equal(unchecked.replacementReceipt.status,'REVERTED');
});

test('a repriced approval can revert or have its allowance changed after inclusion',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  for(const fault of ['speedupRevert','speedupChanged']){
    const pkg=approval(1),a=ledger(pkg,fault),b=ledger(pkg,fault);
    const pending=await review(a,pkg);
    a.mode=b.mode='absent';
    b.finalized=b.sibling;
    const single=await review(a,pkg,pending);
    const dual=await witness(a,b,pkg,pending);
    assert.equal(dual.coverage,'NOT_COVERED');
    assert.equal(dual.checkpoint.hash,b.sibling.hash);
    const r=dual.replacementReceipt,reverted=fault==='speedupRevert';
    assert.deepEqual(r,single.replacementReceipt);
    assert.equal(r.status,reverted?'REVERTED':'SUCCESS');
    assert.equal(r.feeWei,'276000');
    assert.equal(r.blockAllowance,reverted?pkg.observedAllowance:pkg.amount);
    assert.equal(r.currentAllowance,reverted?pkg.observedAllowance:'17');
    assert.equal(r.allowanceChanged,true);
  }
});

test('replacement approval fails on inconsistent receipt, event, allowance proof or peer',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const pkg=approval(1),a=ledger(pkg,'speedup'),b=ledger(pkg,'speedupRevert');
  const pending=await witness(a,b,pkg);
  a.mode=b.mode='absent';
  await assert.rejects(witness(a,b,pkg,pending));
  const mismatch=ledger(pkg,'speedupBadEvent');
  mismatch.mode='absent';
  await assert.rejects(review(mismatch,pkg,pending));
  for(const fault of ['missing','drift','proof']){
    const node=ledger(pkg,'speedup'),read=node.request;
    node.mode='absent';
    let tampered=false,reads=0;
    node.request=async req=>{
      const value=await read(req);
      if(fault==='proof' && req.method==='eth_getProof' && req.params[0]===pkg.token &&
          req.params[1].length && req.params[2].blockHash===node.head.hash){
        tampered=true;
        value.storageProof[0].value='0x0';
      }
      if(req.method==='eth_getTransactionReceipt' && req.params[0]===node.tx.hash &&
          (fault==='missing'||fault==='drift' && ++reads===2)){
        tampered=true;
        return null;
      }
      return value;
    };
    await assert.rejects(review(node,pkg,pending));
    assert(tampered,fault);
  }
});

test('dropped approval distinguishes an available nonce from a crossing outside the search window',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const pkg=approval(1);
  const a=ledger(pkg,'unspent'),b=ledger(pkg,'unspent');
  const pending=await witness(a,b,pkg);
  a.mode=b.mode='absent';
  const free=await witness(a,b,pkg,pending);
  assert.equal(free.status,'UNSEEN');
  assert.equal(free.accountNonce,'3');
  assert.equal(free.nonceConsumed,false);
  assert.equal(free.replacement,undefined);
  assert(!a.reads.includes('eth_getBlockByHash'));
  const node=ledger(pkg,'replacement');
  node.mode='absent';
  node.extend(14); // The crossing is the sixteenth candidate.
  const last=await review(node,pkg,free);
  assert.equal(last.replacement.transactionHash,node.block.transactions[0]);
  node.extend();
  node.reads.length=0;
  const stale=await review(node,pkg,last);
  assert.equal(stale.nonceConsumed,true);
  assert.equal(stale.replacement,undefined);
  assert(!node.reads.includes('eth_getBlockByHash'));
});

test('a dropped approval rejects invented history, conflicting nodes and corrupted replacement evidence',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const pkg=approval(1),node=ledger(pkg,'replacement');
  const pending=await review(node,pkg);
  node.mode='absent';
  await assert.rejects(review(node,pkg,{...pending}));
  await assert.rejects(review(node,{...pkg,quoteId:'aa'.repeat(32)},pending));
  await assert.rejects(review(ledger(pkg,'legacy'),pkg,pending));
  const forged=ledger(pkg,'forgedReplacement');
  forged.mode='absent';
  await assert.rejects(review(forged,pkg,pending));
  assert(forged.reads.includes('eth_getBlockByHash'));
  const fork=ledger(pkg,'replacement');
  fork.mode='absent';
  fork.forkHead();
  await assert.rejects(witness(node,fork,pkg,pending));
  for(const method of ['eth_getProof','eth_getTransactionCount','eth_getBlockByHash','eth_getBlockReceipts']){
    const bad=ledger(pkg,'replacement'),read=bad.request;
    bad.mode='absent';
    let changed=false;
    bad.request=async req=>{
      const result=structuredClone(await read(req));
      if(req.method!==method)return result;
      changed=true;
      if(method==='eth_getProof')result.accountProof[0]='0x80';
      if(method==='eth_getTransactionCount')return '0x5';
      if(method==='eth_getBlockByHash')result.transactions[0].input='0x';
      if(method==='eth_getBlockReceipts')result[0].status='0x0';
      return result;
    };
    await assert.rejects(witness(node,bad,pkg,pending),undefined,method);
    assert(changed,method);
  }
});

test('standard V3 external approvals bind Ethereum reset and grant calls',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const executionAdapterVersion='uniswap-v3-swap-router/2';
  const grant={...approval(1),executionAdapterVersion};
  const reset={...grant,action:'RESET',amount:'0',observedAllowance:'88',
    transaction:{...grant.transaction,data:grant.transaction.data.slice(0,-64)+'0'.repeat(64)}};
  for(const pkg of [reset,grant]){
    const result=await witness(ledger(pkg),ledger(pkg),pkg);
    assert.equal(result.status,'SUCCESS');
    assert.equal(result.blockAllowance,pkg.amount);
    assert.equal(result.currentAllowance,pkg.amount);
    const reverted=await review(ledger(pkg,'revert'),pkg);
    assert.equal(reverted.status,'REVERTED');
    assert.equal(reverted.currentAllowance,pkg.observedAllowance);
    await assert.rejects(review(ledger(pkg,'spender'),pkg));
  }
  for(const network of [31337,56,10,8453])
    assert.throws(()=>validateApprovalPackage({...approval(network),executionAdapterVersion}));
});
test('all 24 browser approvals bind signed calls and require a known token deployment',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const {baseTokens}=await import('./direct-v2-codes.js');
  const packages=JSON.parse(await readFile(file,'utf8'));
  assert.equal(packages.length,24);
  const opTokens=new Map([
    ['0x55d398326f99059ff775485246999027b3197955',approval(10).token],
    ['0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c',baseTokens.weth]
  ]);
  let unsupported=0;
  for(const exported of packages){
    assert.deepEqual(validateApprovalPackage(exported),exported);
    let pkg=exported;
    if(exported.chainKey==='evm:10'){
      // The OP preparation mock uses BSC addresses and synthetic token code.
      // Its signed call can be included but has no known OP allowance layout.
      const token=opTokens.get(exported.token);
      assert(token);
      const unknown=ledger(exported);
      await assert.rejects(review(unknown,exported));
      assert(unknown.reads.includes('eth_getProof'));
      assert.deepEqual(unknown.unexpected,[]);
      await assert.rejects(witness(unknown,ledger(exported),exported));
      unsupported++;
      // Exercise each reset/grant and its OP fees separately on a controlled
      // ledger with the OP USDC or WETH deployment and the same calldata.
      pkg={...exported,token,transaction:{...exported.transaction,to:token}};
      assert.deepEqual(validateApprovalPackage(pkg),pkg);
      const reverted=await review(ledger(pkg,'revert'),pkg);
      assert.equal(reverted.status,'REVERTED');
      assert.equal(reverted.currentAllowance,pkg.observedAllowance);
    }
    const node=ledger(pkg),result=await review(node,pkg);
    assert.equal(result.status,'SUCCESS');
    assert.equal(result.transactionHash,node.hash);
    assert.equal(result.blockHash,node.block.hash);
    assert.equal(result.blockAllowance,pkg.amount);
    assert.equal(result.currentAllowance,pkg.amount);
    assert.equal(result.executionFeeWei,'230000');
    const l1=BigInt(node.row.l1Fee??0),operator=BigInt(node.row.operatorFee??0);
    assert.equal(result.feeWei,String(230000n+l1+operator));
    const peer=ledger(pkg);
    peer.extend();
    peer.finalized=peer.head;
    const both=await witness(node,peer,pkg);
    assert.equal(both.status,'SUCCESS');
    assert.equal(both.witness,true);
    assert.equal(both.headHash,node.head.hash);
    assert.equal(both.currentAllowance,pkg.amount);
    assert.equal(both.coverage,'COVERED');
    assert.equal(both.checkpoint.hash,node.block.hash);
    assert.equal(both.checkpoint.number,result.blockNumber);
    assert.equal(both.feeWei,result.feeWei);
    if(pkg.chainKey!=='evm:56'){
      assert.equal(result.l1FeeWei,String(l1));
      assert.equal(result.operatorFeeWei,'307');
      node.row.l1Fee='0x1';
      await assert.rejects(review(node,pkg));
      await assert.rejects(witness(peer,node,pkg));
    }
    assert.deepEqual(node.unexpected,[]);
  }
  assert.equal(unsupported,8);
});

test('approval allowance binds both observed heights to the token and its allowance slot',{skip:!file},async()=>{
  const {approval,ledger,ethereumUsdc}=await import('./evm-approval-receipt-fixture.mjs');
  const {baseTokens}=await import('./direct-v2-codes.js');
  const fake='0x'+'fe'.repeat(32);
  const eth=approval(1),usdc={...eth,token:ethereumUsdc,transaction:{...eth.transaction,to:ethereumUsdc}};
  for(const pkg of [eth,usdc,{...usdc,executionAdapterVersion:'uniswap-v3-swap-router/2'},
    approval(31337),approval(56),approval(56,true),approval(10),approval(8453)]){
    const honest=ledger(pkg,'changed');
    const result=await witness(honest,ledger(pkg,'changed'),pkg);
    assert.equal(result.blockAllowance,pkg.amount);
    assert.equal(result.currentAllowance,'17');
    assert.equal(result.allowanceChanged,true);
    const unpinned=ledger(pkg),serve=unpinned.request;
    let ignored=false;
    unpinned.request=async req=>{
      if(req.method==='eth_getProof' && ![unpinned.block.hash,unpinned.head.hash].includes(req.params[2].blockHash)){
        ignored=true;
        return serve({...req,params:[req.params[0],req.params[1],{blockHash:unpinned.block.hash,requireCanonical:true}]});
      }
      return serve(req);
    };
    await assert.rejects(review(unpinned,pkg));
    assert(ignored);
    const proxy=pkg.token===ethereumUsdc||pkg.chainKey==='evm:10'||pkg.chainKey==='evm:8453';
    for(const [target,fault] of [['block','code'],['block','key'],['block','path'],['head','value'],
      ['head','crossHeight'],['head','call'],['tip','path'],...(proxy?[['head','logic'],['block','pointer']]:[])]){
      const bad=ledger(pkg,'changed'),read=bad.request;
      if(target==='tip')bad.extend();
      const hash=bad[target].hash;
      let changed=false;
      bad.request=async req=>{
        const value=await read(req);
        if(req.params.at(-1)?.blockHash!==hash)return value;
        if(fault==='call' && req.method==='eth_call'){
          changed=true;
          return fake;
        }
        if(req.method!=='eth_getProof')return value;
        if(fault==='logic' && req.params[0]!==pkg.token){
          changed=true;
          return {...value,codeHash:fake};
        }
        if(req.params[0]!==pkg.token || !req.params[1].length)return value;
        const clone=structuredClone(value),slot=clone.storageProof[0];
        if((slot.key===baseTokens.pointer)!==(fault==='pointer'))return value;
        if(fault==='code')clone.codeHash=fake;
        else if(fault==='key')slot.key=fake;
        else if(fault==='pointer')slot.value='0x1';
        else if(fault==='value')slot.value='0x10';
        else if(fault==='path')slot.proof=[];
        else if(fault==='crossHeight'){
          changed=true;
          return read({...req,params:[pkg.token,req.params[1],{blockHash:bad.block.hash,requireCanonical:true}]});
        }else return value;
        changed=true;
        return clone;
      };
      const reason=[pkg.chainKey,target,fault].join(' ');
      if(target!=='tip'){
        await assert.rejects(review(bad,pkg),undefined,reason);
        assert(changed,reason);
        changed=false;
      }
      await assert.rejects(witness(honest,bad,pkg),undefined,reason);
      assert(changed,reason);
      assert.deepEqual(bad.unexpected,[]);
    }
  }
});

test('dual approval reviews require matching transaction, history and common canonical state',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const pkg=approval(),a=ledger(pkg),b=ledger(pkg);
  await assert.rejects(witness(a,a,pkg));
  for(const field of ['genesis','anchor']){
    const bad=ledger(pkg);
    bad[field].hash='0x'+'be'.repeat(32);
    await assert.rejects(witness(a,bad,pkg));
  }
  for(const [mode,status] of [['absent','UNSEEN'],['pending','PENDING']]){
    a.mode=mode;
    await assert.rejects(witness(a,b,pkg));
    b.mode=mode;
    const result=await witness(a,b,pkg);
    assert.equal(result.status,status);
    assert.equal(result.checkpoint,null);
    assert.equal(result.coverage,null);
  }
  a.mode=b.mode='mined';
  const original=await witness(a,b,pkg,null,false);
  assert.equal(original.status,'SUCCESS');
  assert.equal(original.coverage,null);
  assert.equal(original.checkpoint,null);
  for(const fault of ['fee','input','signer','changed','revert','pin','reincluded']){
    await assert.rejects(witness(a,ledger(pkg,fault),pkg),undefined,fault);
  }
  const reverted=await witness(ledger(pkg,'revert'),ledger(pkg,'revert'),pkg);
  assert.equal(reverted.status,'REVERTED');
  assert.equal(reverted.coverage,'COVERED');
  a.mode=b.mode='absent';
  assert.equal((await witness(a,b,pkg,original)).status,'UNSEEN');
  const left=ledger(pkg,'reincluded'),right=ledger(pkg,'reincluded');
  left.mode=right.mode='absent';
  await assert.rejects(witness(a,right,pkg,original));
  assert.equal((await witness(left,right,pkg,original)).status,'REORGED');
  left.mode=right.mode='mined';
  left.finalized=left.sibling;
  const moved=await witness(left,right,pkg,original);
  assert.equal(moved.status,'SUCCESS');
  assert.equal(moved.reorg,true);
  assert.equal(moved.coverage,'NOT_COVERED');
  assert.equal(moved.checkpoint.hash,left.sibling.hash);
  left.finalized=left.block;
  assert.equal((await witness(left,right,pkg,moved)).coverage,'COVERED');
});

test('a moving finalized tag cannot upgrade coverage mid-review or retreat',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const pkg=approval();
  for(const advance of [true,false]){
    const primary=ledger(pkg,'reincluded'),peer=ledger(pkg,'reincluded'),read=peer.request;
    peer.finalized=advance?peer.sibling:peer.head;
    let tags=0;
    peer.request=async req=>{
      if(req.method==='eth_getBlockByNumber' && req.params[0]==='finalized' && ++tags===2)
        peer.finalized=advance?peer.head:peer.sibling;
      return read(req);
    };
    if(advance){
      const result=await witness(primary,peer,pkg);
      assert.deepEqual(result.checkpoint,{number:String(BigInt(peer.sibling.number)),hash:peer.sibling.hash});
      assert.equal(result.coverage,'NOT_COVERED');
    }else await assert.rejects(witness(primary,peer,pkg));
    assert.equal(tags,2);
  }
});

test('dual approval bounds and independently sealed fork conflicts',{skip:!file},async()=>{
  const {approval,ledger}=await import('./evm-approval-receipt-fixture.mjs');
  const pkg=approval(1),a=ledger(pkg),b=ledger(pkg);
  b.extend(16);
  assert.equal((await witness(a,b,pkg)).headHash,a.head.hash);
  b.extend();
  await assert.rejects(witness(a,b,pkg));
  a.extend(31);
  b.extend(14);
  a.finalized=a.tip;
  b.finalized=b.tip;
  assert.equal((await witness(a,b,pkg)).coverage,'COVERED');
  a.finalized=a.extend();
  b.finalized=b.extend();
  await assert.rejects(witness(a,b,pkg));
  const unchanged=ledger(pkg);
  const conflict=ledger(pkg);
  conflict.forkHead();
  await assert.rejects(witness(unchanged,conflict,pkg));
  const bad=ledger(pkg);
  bad.finalized=null;
  await assert.rejects(witness(unchanged,bad,pkg));
  assert.equal((await witness(unchanged,bad,pkg,null,false)).status,'SUCCESS');
  // During the read the witness advances one height. Both the newer
  // canonical block and the observed allowance must remain compatible.
  for(const changed of [false,true]){
    const node=ledger(pkg),read=node.request;
    let heads=0;
    node.request=async req=>{
      if(req.method==='eth_getBlockByNumber' && req.params[0]==='latest' && ++heads===2)node.extend();
      if(changed && req.method==='eth_call' && req.params[1].blockHash===node.tip.hash && heads>1)
        return '0x'+'0'.repeat(64);
      return read(req);
    };
    if(changed)await assert.rejects(witness(unchanged,node,pkg));
    else assert.equal((await witness(unchanged,node,pkg)).headHash,unchanged.head.hash);
    assert.equal(heads,2);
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
