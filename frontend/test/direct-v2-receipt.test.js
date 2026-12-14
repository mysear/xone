import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import test from 'node:test';
import {baseTokens,bscDeployments,directV2Cases,directV2Codes} from './direct-v2-codes.js';
import {parseQuoteResponse,encodeTransactionTemplate} from '../src/model.js';
import {directV2ReviewPackage,reviewDirectV2WalletReceipt,reviewDirectV2Witness} from '../src/evm-wallet.js';
import {ledger,receiptFees,repricedLedger} from './direct-v2-ledger.js';
import {sealBlock} from './direct-v2-block.js';
import {rehash,withAllowance} from './direct-v2-funding.js';

const dir=process.env.XONE_DIRECT_V2_FIXTURE_DIR;
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>'0x'+BigInt(n).toString(16).padStart(64,'0');
const data=values=>'0x'+values.map(x=>word(x).slice(2)).join('');
const other='0x0000000000000000000000000000000000000041';
const depositMethod='eth_getTransactionByBlockHashAndIndex';
const point=header=>({blockNumber:String(BigInt(header.number)),blockHash:header.hash});

async function checkAncestry(make,witness,utils){
  const tip=(finalizedDepth,descendants=finalizedDepth)=>make({descendants,finalizedDepth});
  const low=tip(2,5),high=tip(5);
  const covered=await witness(low,high);
  assert.equal(covered.coverage,'COVERED');
  assert.deepEqual(covered.ancestry,{source:'RPC',links:2});
  assert.deepEqual(covered.checkpoint,{number:point(low.children[1]).blockNumber,hash:low.children[1].hash});

  const trusted=point(low.children[0]);
  const pinned=await witness(low,high,null,trusted);
  assert.deepEqual(pinned.ancestry,{source:'TRUSTED',links:1});
  assert.equal(pinned.coverage,'COVERED');
  assert.deepEqual(pinned.checkpoint,{number:trusted.blockNumber,hash:trusted.blockHash});
  for(const invalid of [
    point(low.parent),point(high.children[2]),{...trusted,blockHash:word(71)},
    {...trusted,blockNumber:'0'+trusted.blockNumber},{blockNumber:trusted.blockNumber}
  ])await assert.rejects(witness(low,high,null,invalid));
  const unknown=()=>make({pending:'UNKNOWN'});
  await assert.rejects(witness(unknown(),unknown(),null,trusted));

  // The lower finalized tag must not conceal an invalid path on the other node.
  const damaged=tip(5);
  damaged.children[2].stateRoot=word(72);
  await assert.rejects(witness(tip(2),damaged));
  // Both providers advertise the same correctly hashed suffix, but it links
  // to an unrelated block. Neither agreement nor a trusted tip repairs this.
  function detached(){
    const chain=tip(5);
    for(const [i,child] of chain.children.entries()){
      if(i<2)continue;
      child.parentHash=i===2?word(73):chain.children[i-1].hash;
      sealBlock(utils,child,[],[],false);
    }
    return chain;
  }
  const fork=detached();
  await assert.rejects(witness(fork,detached()));
  await assert.rejects(witness(fork,detached(),null,point(fork.children.at(-1))));

  // A reorg between tag and canonical reads must invalidate the result.
  const moved=tip(5),read=moved.provider.request;
  let observed=false;
  moved.provider.request=async request=>{
    const header=await read(request);
    if(request.method==='eth_getBlockByNumber' && request.params[0]==='finalized'){
      if(observed)return moved.children[3];
      observed=true;
    }
    return header;
  };
  await assert.rejects(witness(high,moved));
  assert(observed);

  const limit=tip(128),beyond=tip(129);
  const edge=await witness(limit,tip(128));
  assert.deepEqual(edge.ancestry,{source:'RPC',links:128});
  const distant=await witness(limit,beyond);
  assert.equal(distant.coverage,'HEIGHT_ONLY');
  assert.equal(distant.ancestry,undefined);
  await assert.rejects(witness(beyond,tip(129),null,point(beyond.children.at(-1))));
  const nearby=await witness(limit,beyond,null,trusted);
  assert.deepEqual(nearby.ancestry,{source:'TRUSTED',links:1});
}

async function checkReplacementAncestry(swapped,witness,utils){
  // The pending transaction can only be attributed to a nonce crossing
  // within the last sixteen blocks, even when both tips are finalized.
  const tip=(finalizedDepth,descendants=finalizedDepth)=>swapped({descendants,finalizedDepth});
  const last=tip(15),near=tip(2,15);
  const {replacementReceipt:r}=await witness(last,near);
  assert.deepEqual(r.ancestry,{source:'RPC',links:2});
  assert.deepEqual(r.checkpoint,{number:point(near.children[1]).blockNumber,hash:near.children[1].hash});
  const edge=await witness(last,tip(15));
  assert.deepEqual(edge.replacementReceipt.ancestry,{source:'RPC',links:15});
  const outside=await witness(tip(16),tip(16));
  assert.equal(outside.observation,'NONCE_CONSUMED');
  assert.equal(outside.replacementReceipt,undefined);
  assert.equal(outside.coverage,null);
  assert.equal(outside.checkpoint,null);
  const location=point(last.block);
  const historical=(a,b,block=location)=>witness(a,b,null,null,block);
  const recovered=await historical(tip(16),tip(16));
  assert.equal(recovered.status,'PENDING');
  assert.equal(recovered.coverage,null);
  assert.equal(recovered.checkpoint,null);
  assert.equal(recovered.replacementReceipt.hash,r.hash);
  assert.deepEqual(recovered.replacementReceipt.ancestry,{source:'RPC',links:16});
  const limit=tip(128),far=tip(129);
  const covered=await historical(limit,tip(128));
  assert.deepEqual(covered.replacementReceipt.ancestry,{source:'RPC',links:128});
  const distant=await historical(limit,far);
  assert.equal(distant.replacementReceipt.coverage,'HEIGHT_ONLY');
  assert.equal(distant.replacementReceipt.ancestry,undefined);
  assert.deepEqual(distant.replacementReceipt.checkpoint,covered.replacementReceipt.checkpoint);
  for(const invalid of [{...location,blockHash:word(91)},point(last.children[0]),point(last.parent),
    {...location,blockNumber:'0'+location.blockNumber}]){
    await assert.rejects(historical(tip(16),tip(16),invalid));
  }
  await assert.rejects(witness(limit,far,null,point(limit.children[0]),location));
  // A trusted checkpoint and previous position are for the original hash.
  await assert.rejects(witness(last,near,null,point(last.children[0])));
  await assert.rejects(witness(last,near,point(last.block)));

  const moved=tip(3),read=moved.provider.request;
  let tags=0;
  moved.provider.request=async request=>{
    if(request.method==='eth_getBlockByNumber' && request.params[0]==='finalized' && ++tags===2)
      return moved.children[1];
    return read(request);
  };
  await assert.rejects(witness(tip(3),moved));
  assert.equal(tags,2);
  const conflict=tip(2),query=conflict.provider.request;
  conflict.provider.request=async request=>request.method==='eth_getBlockByNumber' && request.params[0]==='finalized'
    ?{...conflict.children[1],hash:word(88)}:query(request);
  await assert.rejects(witness(tip(2),conflict));

  // Both nodes agree on the fork, but its predecessor is unrelated.
  function detached(){
    const view=tip(2);
    view.children[1].parentHash=word(89);
    sealBlock(utils,view.children[1],[],[],false);
    return view;
  }
  await assert.rejects(witness(detached(),detached()));
}

// Derive a signed RPC transaction locally. No raw wire goes into the archive.
async function transaction(ethers,p){
  const wallet=new ethers.Wallet(ethers.utils.id('xone-direct-v2-local-fixture-only'));
  assert(wallet.address.toLowerCase()===p.caller,'Re-export with XONE_DIRECT_V2_TEST_CALLER set to the fixture wallet');
  const u=ethers.utils.parseTransaction(p.unsignedTransaction);
  const raw=await wallet.signTransaction({type:2,chainId:u.chainId,nonce:u.nonce,gasLimit:u.gasLimit,
    maxFeePerGas:u.maxFeePerGas,maxPriorityFeePerGas:u.maxPriorityFeePerGas,to:u.to,value:u.value,
    data:u.data,accessList:u.accessList});
  const {hash,v,r,s}=ethers.utils.parseTransaction(raw);
  return {signed:{...p.transaction,hash,v:quantity(v),r,s,input:u.data},charges:p.opFees?receiptFees(raw):null,
    repriced:p.opFees?receiptFees(raw,200000):null,wallet};
}

for(const name of directV2Cases){
  test('DirectV2 historical receipt '+name,{skip:!dir},async t=>{
    const fixture=parseQuoteResponse(await readFile(join(dir,name+'.json'),'utf8'));
    const {ready:p,q,fees,fields,options,now}=fixture;
    if(p.caller==='0x0000000000000000000000000000000000000033')
      return t.skip('Set XONE_DIRECT_V2_TEST_CALLER to the local fixture wallet when exporting');
    const {ethers}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
    const chain=options.chains[0],code={...directV2Codes(chain),[p.caller]:'0x'};
    const base=chain.chainKey==='evm:8453';
    const proofContracts=[fields.sellToken,fields.buyToken,...(base?[baseTokens.implementation]:[])];
    const {signed,charges,repriced,wallet}=await transaction(ethers,p);
    const clock=t.mock.method(Date,'now',()=>now);
    const archive=parseQuoteResponse(encodeTransactionTemplate(
      await directV2ReviewPackage(p,q,fields,chain,fees,signed.hash)));
    assert.equal(archive.transactionHash,signed.hash);
    assert(!encodeTransactionTemplate(archive).includes(signed.r.slice(2)));
    clock.mock.mockImplementation(()=>Number(p.deadlineMs)+60000);
    const make=opts=>ledger(ethers.utils,fixture,signed,code,charges,opts);
    const read=(state,pkg=archive,hash=signed.hash)=>reviewDirectV2WalletReceipt(state.provider,pkg,hash,()=>true);
    const witness=(primary,peer,previous=null,trusted=null,replacementPoint=null)=>reviewDirectV2Witness(
      primary.provider,peer.provider,archive,signed.hash,()=>true,previous,trusted,replacementPoint);
    // Seal all logs into the receipt root, including a correctly populated
    // Approval. Both Base runtimes spend silently, unlike optional emitters.
    const extra=make({emitApproval:true});
    assert.equal(extra.receipt.logs[0].topics[0],ethers.utils.id('Approval(address,address,uint256)'));
    if(base){
      await assert.rejects(read(extra));
      await assert.rejects(witness(extra,make({emitApproval:true})));
      const openingAllowance=(1n<<256n)-1n;
      for(const preserve of [true,false]){
        const mode=preserve?'PRESERVE_MAX':'DECREMENT';
        const [preparation,catalog]=withAllowance(archive.preparation,archive.chain,mode);
        const pkg={...archive,preparation,chain:catalog};
        // The quote saw finite funding, but the parent has unlimited approval.
        // The post-state proofs agree with the proposed mode even when wrong.
        for(const revert of [false,true]){
          const state=make({openingAllowance,preserve,revert});
          if(preserve===(fields.sellToken===baseTokens.weth)){
            const result=await read(state,pkg);
            assert.equal(result.remainingAllowance,String(state.after.allowance));
          }else await assert.rejects(read(state,pkg));
        }
      }
    }else assert.equal((await read(extra)).status,'SUCCESS');
    if(chain.chainKey==='evm:56'){
      // Keep the same trade, but replace the model token runtimes, layouts and
      // commitments together. Each ordering is sealed into a fresh receipt root.
      const pkg=structuredClone(archive);
      const pool=pkg.chain.pools[0],meta=pool.execution.directV2Router;
      const deployments=bscDeployments();
      const runtime={...code};
      for(const [token,balanceSlot] of [[pool.token0,1],[pool.token1,3]]){
        runtime[token]=deployments.find(a=>a.address===token).code;
        const codeSha256=ethers.utils.sha256(runtime[token]).slice(2);
        meta.tokenCodeSha256[token]=codeSha256;
        meta.tokenStorageLayouts[token]={codeSha256,balanceSlot,allowanceSlot:balanceSlot+1};
      }
      const prep=pkg.preparation;
      prep.allowancePolicy.code_sha256=prep.component.allowance_policy.code_sha256=meta.tokenCodeSha256[fields.sellToken];
      rehash(prep);
      for(const emitApproval of [false,true,'after']){
        const state=ledger(ethers.utils,fixture,signed,runtime,charges,{bscRuntime:true,emitApproval});
        if(emitApproval===(fields.sellToken===pool.token0?'after':false))
          assert.equal((await read(state,pkg)).status,'SUCCESS');
        else await assert.rejects(read(state,pkg));
      }
    }
    const legacy=structuredClone(archive);
    delete legacy.chain.pools[0].execution.directV2Router.tokenStorageLayouts;
    assert.equal((await read(make({pending:'SEEN_PENDING'}),legacy)).status,'PENDING');
    await assert.rejects(read(make(),legacy));
    await assert.rejects(read(make({revert:true}),legacy));
    for(const mutate of [
      m=>{delete m[fields.buyToken];},
      m=>{m[fields.sellToken].codeSha256='1'.repeat(64);},
      m=>{m[fields.sellToken].allowanceSlot=m[fields.sellToken].balanceSlot;},
      m=>{m[fields.buyToken].balanceSlot=0x100000000;}
    ]){
      const changed=structuredClone(archive);
      mutate(changed.chain.pools[0].execution.directV2Router.tokenStorageLayouts);
      await assert.rejects(read(make(),changed));
    }
    const left=make({side:true}),right=make({side:true});
    const position={blockNumber:String(BigInt(left.block.number)),blockHash:left.block.hash};
    const prior={...position,blockHash:word(102)};
    await assert.rejects(witness(left,left));
    const covered=await witness(left,right,position);
    assert.equal(covered.status,'SUCCESS');
    assert.equal(covered.transactionsRoot,left.block.transactionsRoot);
    assert.equal(covered.receiptsRoot,left.block.receiptsRoot);
    assert.equal(covered.parentStateRoot,left.parent.stateRoot);
    assert.equal(covered.stateRoot,left.block.stateRoot);
    assert.equal(covered.coverage,'COVERED');
    assert.deepEqual(covered.ancestry,{source:'RPC',links:0});
    assert.equal(covered.prior,'UNCHANGED');
    assert.deepEqual(covered.checkpoint,{number:position.blockNumber,hash:position.blockHash});
    for(const s of [left,right]){
      assert.deepEqual([...s.proofReads].sort(),[s.parent.hash,s.block.hash].sort());
      assert.equal(s.methods.filter(m=>m==='eth_getProof').length,base?16:12);
      assert.deepEqual(s.tokenReads.slice().sort(),proofContracts.flatMap(token=>
        [[token,s.parent.hash],[token,s.block.hash]]).sort());
      assert(s.methods.includes('eth_getBlockReceipts'));
      assert(s.methods.includes('eth_getBlockByHash'));
      assert(s.methods.filter(m=>m==='eth_getTransactionReceipt').length>=2);
      assert.equal(s.methods.includes(depositMethod),Boolean(p.opFees));
    }
    const lag=await witness(make({revert:true}),make({lag:true,revert:true}),prior);
    assert.equal(lag.status,'REVERTED');
    assert.equal(lag.prior,'ORPHANED');
    assert.equal(lag.coverage,'NOT_COVERED');
    assert.equal(lag.ancestry,undefined);
    assert.deepEqual(lag.checkpoint,{number:String(BigInt(left.anchor.number)),hash:left.anchor.hash});
    if(name===directV2Cases[0])await checkAncestry(make,witness,ethers.utils);
    if(p.opFees && name.endsWith('forward-EXACT_IN')){
      const tip=()=>make({descendants:1,finalizedDepth:1});
      assert.deepEqual((await witness(tip(),tip())).ancestry,{source:'RPC',links:1});
      const retimed=delta=>{
        const view=tip(),child=view.children[0];
        child.timestamp=quantity(BigInt(view.block.timestamp)+delta);
        sealBlock(ethers.utils,child,[],[],true);
        return view;
      };
      const sameSecond=[retimed(0n),retimed(0n)];
      if(base){
        // Only one provider exposes subsecond detail.
        const child=sameSecond[0].children[0];
        child.timestampMs=quantity(BigInt(child.timestamp)*1000n+200n);
        assert.deepEqual((await witness(...sameSecond)).ancestry,{source:'RPC',links:1});
      }else await assert.rejects(witness(...sameSecond));
      await assert.rejects(witness(retimed(-1n),retimed(-1n)));
    }
    // Even both RPCs reporting the same fee-preserving shift cannot replace
    // an authenticated balance. Exercise each side of the block separately.
    for(const revert of [false,true]){
      // Seal both headers over a different H. Only the H+1 link to the
      // quoted anchor is false, even with a single provider at H+2.
      const detached=make({revert,parentOfParent:word(998)});
      assert.equal(BigInt(detached.block.number),BigInt(detached.anchor.number)+2n);
      assert.equal(detached.block.parentHash,detached.parent.hash);
      assert.notEqual(detached.parent.parentHash,detached.anchor.hash);
      await assert.rejects(read(detached));
      for(const mutate of [
        s=>{s.before.balance++;s.after.balance++;},
        s=>{s.before.sell++;s.after.sell++;},
        s=>{s.before.allowance++;s.after.allowance++;},
        s=>{s.before.poolOut++;s.after.poolOut++;},
        s=>{s.tokens.before.buy.storageProof[0].key=word(77);},
        s=>{s.tokens.after.sell.storageProof[3].value=quantity(s.after.allowance+1n);},
        s=>{s.tokens.after.sell.storageProof[1].proof=[];},
        s=>{s.tokens.after.buy.codeHash=word(37);},
        s=>{s.tokens.before.sell.accountProof=s.tokens.after.sell.accountProof;},
        ...(p.opFees?[s=>{s.before.fee++;s.after.fee++;}]:[]),
        s=>{s.proofs.before.accountProof=[];},
        s=>{s.proofs.after.accountProof=s.proofs.before.accountProof;},
        s=>{s.proofs.after.nonce=s.proofs.before.nonce;},
        s=>{s.parent.requestsHash=word(35);}
      ]){
        const pair=[make({revert}),make({revert})];
        pair.forEach(mutate);
        await assert.rejects(read(pair[0]),String(mutate));
        await assert.rejects(witness(...pair),String(mutate));
      }
      const unsupported=make({revert}),rpc=unsupported.provider.request;
      unsupported.provider.request=async req=>{
        if(req.method==='eth_getProof')throw Object.assign(new Error('unsupported'),{code:-32601});
        return rpc(req);
      };
      await assert.rejects(witness(make({revert}),unsupported));
      const unpinned=make({revert}),request=unpinned.provider.request;
      unpinned.provider.request=async req=>req.method==='eth_getProof' && req.params[0]===p.caller
        ?(req.params[2].blockHash===unpinned.parent.hash?unpinned.proofs.before:unpinned.proofs.after):request(req);
      await assert.rejects(read(unpinned));
      const token=make({revert}),query=token.provider.request;
      token.provider.request=async req=>req.method==='eth_getProof' && req.params[0]===fields.sellToken
        ?(req.params[2].blockHash===token.parent.hash?token.tokens.before.sell:token.tokens.after.sell):query(req);
      await assert.rejects(read(token));
      if(base){
        const {implementation,pointer,usdc}=baseTokens;
        // A restored pointer at block end cannot clear the authenticated
        // upgrade events in a neighbouring transaction.
        const upgraded=upgradeEmitter=>make({revert,side:true,upgradeEmitter});
        const restored=upgraded(usdc),unrelated=upgraded(other);
        assert.equal(restored.block.stateRoot,unrelated.block.stateRoot);
        assert.notEqual(restored.block.receiptsRoot,unrelated.block.receiptsRoot);
        assert.equal((await read(unrelated)).status,revert?'REVERTED':'SUCCESS');
        await assert.rejects(read(restored));
        await assert.rejects(witness(restored,upgraded(usdc)));
        const flagged=make({revert,flagged:true});
        const proxy=fields.sellToken===usdc?'sell':'buy';
        for(const state of [flagged.tokens.before,flagged.tokens.after]){
          const slots=state[proxy].storageProof;
          assert.equal(slots.at(-1).key,pointer);
          assert.equal(slots.at(-1).value,implementation);
          assert.equal(BigInt(slots[1].value),1n<<255n);
          assert.equal(state.logic.codeHash,ethers.utils.keccak256(code[implementation]));
        }
        assert.equal((await read(flagged)).status,revert?'REVERTED':'SUCCESS');
        // Rebuild both state roots and block hashes. Even two agreeing proofs
        // cannot substitute a different implementation or mask an allowance.
        for(const change of [{pointerValue:BigInt(implementation)+1n},
          {pointerValue:BigInt(implementation)|(1n<<255n)},{logicCode:'0x6001'},
          ...(proxy==='sell'?[{allowanceBit:true}]:[])]){
          const pair=[make({revert,...change}),make({revert,...change})];
          await assert.rejects(read(pair[0]));
          await assert.rejects(witness(...pair));
        }
        const misplaced=make({revert});
        misplaced.tokens.after.logic=misplaced.tokens.before.logic;
        await assert.rejects(read(misplaced));
        const ignored=make({revert}),real=ignored.provider.request;
        ignored.provider.request=async req=>req.method==='eth_getProof' && req.params[0]===implementation
          ?(req.params[2].blockHash===ignored.parent.hash?ignored.tokens.before.logic:ignored.tokens.after.logic)
          :real(req);
        await assert.rejects(read(ignored));
      }
    }
    const drift=make(),original=drift.provider.request;
    let parentReads=0;
    drift.provider.request=async req=>{
      const header=await original(req);
      return req.method==='eth_getBlockByNumber' && req.params[0]===drift.parent.number && ++parentReads>1
        ?{...header,requestsHash:word(36)}:header;
    };
    await assert.rejects(read(drift));
    assert(parentReads>=2);
    // Preserving the delta cannot replace a proof. An independent valid pair
    // of roots with shifted balances still disagrees with the first provider.
    const shifted=make();
    shifted.before.buy++;
    shifted.after.buy++;
    await assert.rejects(read(shifted));
    await assert.rejects(witness(make(),shifted));
    const alternate=make({buyOffset:1n});
    assert.equal((await read(alternate)).status,'SUCCESS');
    await assert.rejects(witness(make(),alternate));
    const neighbor=make({side:true});
    neighbor.rows.at(-1).from='0x0000000000000000000000000000000000000042';
    await assert.rejects(read(neighbor));
    await assert.rejects(witness(left,neighbor));
    // The two providers can agree on altered data. Keep the inclusion hash
    // and the target transaction unchanged while changing the surrounding block.
    for(const mutate of [
      s=>{s.block.transactionsRoot=s.full.transactionsRoot=word(31);},
      s=>{s.block.receiptsRoot=s.full.receiptsRoot=word(32);},
      s=>{s.block.requestsHash=s.full.requestsHash=word(33);},
      s=>{s.full.transactions.at(-1).nonce='0x2';},
      s=>{s.full.transactions.at(-1).transactionIndex='0x0';},
      s=>{s.full.transactions.pop();},
      s=>{s.full.parentHash=word(34);},
      s=>{s.rows.at(-1).logsBloom='0x'+'00'.repeat(256);},
      s=>{
        // The transfer still agrees with the forged end-of-block balance.
        s.rows.at(-1).logs[0].data=word(8);
        s.after.sell++;
      },
      ...(p.opFees?[s=>{s.rows[0].depositNonce='0x11';},
        s=>{s.full.transactions[0].input=s.deposit.input.slice(0,-4)+'ffff';}]:[])
    ]){
      const pair=[make({side:true}),make({side:true})];
      pair.forEach(mutate);
      await assert.rejects(read(pair[0]),String(mutate));
      await assert.rejects(witness(...pair),String(mutate));
    }
    for(const change of [{hash:word(103)},{requestsHash:word(104)}]){
      const conflict=make();
      const request=conflict.provider.request;
      conflict.provider.request=async req=>req.method==='eth_getBlockByNumber' && req.params[0]==='finalized'
        ?{...conflict.block,...change}:request(req);
      await assert.rejects(witness(make(),conflict));
    }
    if(p.opFees){
      const {hash,sourceHash,from,to,input}=left.deposit;
      const rlp=ethers.utils.RLP.encode([sourceHash,from,to,'0x','0x','0x0f4240','0x',input]);
      assert.equal(hash,ethers.utils.keccak256('0x7e'+rlp.slice(2)));
      assert.equal(covered.attributesTransactionHash,hash);
      assert.equal(covered.attributesSourceHash,sourceHash);
      // Rounding away a single unit is still a conflict with the deposit.
      const changed=make();
      changed.receipt.l1BlobBaseFeeScalar=quantity(1000001);
      await assert.rejects(read(changed));
      await assert.rejects(witness(make(),changed));
      // With a matching deposit this scalar is valid on its own, but not as
      // the peer of a different block body reporting the same block hash.
      const consistent=make({depositRates:changed.receipt});
      consistent.receipt.l1BlobBaseFeeScalar=changed.receipt.l1BlobBaseFeeScalar;
      assert.equal((await read(consistent)).status,'SUCCESS');
      await assert.rejects(witness(make(),consistent));
      for(const mutate of [
        s=>{s.deposit.hash=word(32);},
        s=>{s.deposit.transactionIndex='0x1';},
        s=>{s.deposit.blockHash=s.anchor.hash;},
        s=>{s.deposit.blockNumber=s.anchor.number;},
        s=>{s.deposit.input=s.deposit.input.slice(0,-4)+'1234';},
        s=>{s.rows[0].status='0x0';},
        s=>{s.rows[0].from=other;},
        s=>{s.rows[0].to=other;},
        s=>{s.rows[0].type='0x2';},
        s=>{s.rows[0].contractAddress=other;}
      ]){
        const invalid=make();
        mutate(invalid);
        await assert.rejects(read(invalid),String(mutate));
      }
      for(const missing of [null,new Error('No deposit RPC')]){
        const view=make(),rpc=view.provider.request;
        view.provider.request=async req=>{
          if(req.method!==depositMethod)return rpc(req);
          if(missing)throw missing;
          return null;
        };
        await assert.rejects(witness(make(),view));
      }
      const fallback=make(),rpc=fallback.provider.request;
      fallback.provider.request=async req=>{
        if(req.method==='eth_getBlockReceipts')throw Object.assign(new Error('unsupported'),{code:-32601});
        return rpc(req);
      };
      assert.equal((await read(fallback)).attributesTransactionHash,hash);
      for(const revert of [false,true]){
        // Recompute the complete fee and payer balance using the same false
        // receipt prices at both RPCs, leaving the real deposit unchanged.
        const forged=[make({revert,payerCharges:repriced}),make({revert,payerCharges:repriced})];
        assert.notEqual(repriced.l1Fee,charges.l1Fee);
        for(const view of forged)Object.assign(view.receipt,repriced);
        await assert.rejects(read(forged[0]));
        await assert.rejects(witness(...forged));
        // op-geth omits both zero parameters. A zero balance delta alone
        // cannot establish that waiver. Probe gasUsed, not the block or tx gas limit.
        const omitted=(operatorOracle,depositRates={...charges,operatorFeeConstant:'0x0'})=>{
          const view=make({revert,side:true,operatorOracle,depositRates,payerCharges:{...charges,operatorFee:'0x0'}});
          for(const k of ['operatorFee','operatorFeeScalar','operatorFeeConstant']) delete view.receipt[k];
          return view;
        };
        const waived=[omitted(word(0)),omitted(word(0))];
        const zero=await witness(...waived);
        assert.equal(zero.status,revert?'REVERTED':'SUCCESS');
        assert.equal(zero.operatorFeeWei,'0');
        assert.equal(zero.feeWei,String(make({revert}).total-BigInt(charges.operatorFee)));
        for(const view of waived) assert(view.operatorReads.includes(view.block.hash));
        for(const bad of [undefined,word(1),'0x0']){
          const peer=omitted(bad);
          await assert.rejects(witness(omitted(word(0)),peer));
          assert(peer.operatorReads.includes(peer.block.hash));
        }
        await assert.rejects(witness(omitted(word(1)),omitted(word(1))));
        await assert.rejects(read(omitted(word(0),charges)));
        const contradictory=omitted(word(0));
        contradictory.receipt.operatorFee='0x1';
        await assert.rejects(read(contradictory));
        for(const mutate of [
          ...['l1Fee','l1GasPrice','l1BlobBaseFee','l1BaseFeeScalar','l1BlobBaseFeeScalar',
            'l1GasUsed','operatorFeeScalar','operatorFeeConstant'].map(k=>r=>{delete r[k];}),
          r=>{r.l1GasUsed=quantity(BigInt(r.l1GasUsed)+1n);},
          r=>{r.l1GasPrice=quantity(800000);},
          r=>{r.l1BlobBaseFee='0x2';},
          r=>{r.daFootprintGasScalar='0x191';},
          r=>{r.operatorFee=quantity(306);},
          r=>{r.l1Fee=quantity(BigInt(r.l1Fee)-1n);}
        ]){
          // Both witnesses agree, and the payer's balance is forged to match the claimed fee.
          const claim={...charges};
          mutate(claim);
          const payerCharges={...charges,...claim};
          const pair=[make({revert,payerCharges}),make({revert,payerCharges})];
          for(const view of pair)mutate(view.receipt);
          await assert.rejects(witness(...pair));
        }
      }
      const drifting=make(),readRpc=drifting.provider.request;
      let count=0;
      drifting.provider.request=async req=>{
        const response=await readRpc(req);
        return req.method==='eth_getTransactionReceipt' && ++count>1
          ?{...response,l1Fee:quantity(BigInt(charges.l1Fee)+1n)}:response;
      };
      await assert.rejects(witness(make(),drifting));
      assert(count>=2);
    }
    for(const revert of [false,true]){
      for(const side of [false,true]){
        const state=make({revert,side});
        if(p.opFees && !side){
          state.receipt.operatorFeeConstant=state.receipt.operatorFee;
          state.receipt.operatorFeeScalar='0x0';
          delete state.receipt.operatorFee;
        }
        const result=await read(state);
        assert.equal(result.parentStateRoot,state.parent.stateRoot);
        assert.equal(result.stateRoot,state.block.stateRoot);
        assert.deepEqual([...state.proofReads].sort(),[state.parent.hash,state.block.hash].sort());
        assert.equal(result.status,revert?'REVERTED':'SUCCESS');
        assert.equal(result.spent,revert?'0':p.requiredInput);
        assert.equal(result.received,revert?'0':p.grossBuyAmount);
        assert.equal(result.unusedInput,revert?p.inputBudget:p.unusedInputBudget);
        assert.equal(result.poolFee,p.opFees && !revert?String(BigInt(p.requiredInput)*30n/10000n):'0');
        assert.equal(result.feeWei,String(state.total));
        assert.equal(result.remainingAllowance,String(state.after.allowance));
        assert.equal(state.methods.includes('eth_getBlockReceipts'),side || Boolean(p.opFees));
        assert.equal(state.methods.includes(depositMethod),Boolean(p.opFees));
        assert.equal(result.transactionIndex,p.opFees?'1':'0');
        assert.equal(result.transactionCount,state.rows.length);
      }
    }
    for(const pending of ['UNKNOWN','SEEN_PENDING','NONCE_CONSUMED']){
      const view=make({pending});
      const result=await read(view);
      assert(view.proofReads.includes(view.block.hash));
      assert(!view.methods.includes(depositMethod));
      const consumed=pending==='NONCE_CONSUMED';
      assert.equal(view.methods.includes('eth_getBlockByHash'),consumed);
      const replacement=consumed?{transactionHash:view.tx.hash,blockNumber:String(BigInt(view.block.number)),
        blockHash:view.block.hash}:undefined;
      assert.deepEqual(result.replacement,replacement);
      assert.equal(result.replacementReceipt,undefined);
      assert.equal(result.status,'PENDING');
      assert.equal(result.observation,pending);
      const observed=await witness(make({pending}),make({pending}),position);
      assert.equal(observed.status,'PENDING');
      assert.equal(observed.observation,pending);
      assert.deepEqual(observed.replacement,replacement);
      assert.equal(observed.replacementReceipt,undefined);
      assert.equal(observed.prior,'ORPHANED');
      assert.equal(observed.coverage,null);
      assert.equal(observed.checkpoint,null);
    }
    await assert.rejects(witness(make({pending:'UNKNOWN'}),make({pending:'NONCE_CONSUMED'})));
    const consumed=opts=>make({pending:'NONCE_CONSUMED',...opts});
    const swapped=await repricedLedger(ethers.utils,wallet,fixture,signed,code);
    if(name===directV2Cases[0])await checkReplacementAncestry(swapped,witness,ethers.utils);
    for(const revert of [false,true]){
      const view=swapped({revert});
      const pending=await read(view);
      assert.equal(pending.hash,signed.hash);
      assert.equal(pending.status,'PENDING');
      assert.equal(pending.observation,'NONCE_CONSUMED');
      assert.deepEqual(pending.replacement,{transactionHash:view.tx.hash,...point(view.block)});
      const r=pending.replacementReceipt;
      assert.equal(r.hash,view.tx.hash);
      assert.equal(r.status,revert?'REVERTED':'SUCCESS');
      assert.equal(r.inputLimit,p.inputLimit);
      assert.equal(r.spent,revert?'0':p.requiredInput);
      assert.equal(r.received,revert?'0':p.grossBuyAmount);
      assert.equal(r.unusedInput,revert?p.inputBudget:p.unusedInputBudget);
      assert.equal(r.remainingAllowance,String(view.after.allowance));
      assert.equal(r.poolFee,String(view.after.fee));
      assert.equal(r.maxFeePerGas,String(BigInt(view.tx.maxFeePerGas)));
      assert.equal(r.maxPriorityFeePerGas,String(BigInt(view.tx.maxPriorityFeePerGas)));
      assert.equal(r.originalMaxNetworkFee,p.maxNetworkFee);
      assert(view.total>BigInt(p.maxNetworkFee));
      assert.equal(r.feeWei,String(view.total));
      assert.equal(r.executionFeeWei,String(BigInt(view.tx.gasPrice)*BigInt(view.receipt.gasUsed)));
      assert.equal(r.l1FeeWei,String(BigInt(view.receipt.l1Fee??0)));
      assert.equal(r.operatorFeeWei,String(BigInt(view.receipt.operatorFee??0)));
      assert.equal(r.coverage,undefined);
      assert.equal(r.checkpoint,undefined);
      assert.equal(r.ancestry,undefined);
      const pair=await witness(view,swapped({revert,lag:revert}),position);
      assert.equal(pair.status,'PENDING');
      assert.equal(pair.coverage,null);
      assert.equal(pair.checkpoint,null);
      assert.equal(pair.ancestry,undefined);
      assert.equal(pair.prior,'ORPHANED');
      const checkpoint=revert?view.anchor:view.block;
      assert.deepEqual(pair.replacementReceipt,{...r,coverage:revert?'NOT_COVERED':'COVERED',
        checkpoint:{number:point(checkpoint).blockNumber,hash:checkpoint.hash},
        ...(revert?{}:{ancestry:{source:'RPC',links:0}})});
    }
    // Substituting the competing hash into a package cannot bypass the
    // original signing terms, even with a consistent block and payer proof.
    const adjusted=swapped();
    const different=consumed();
    await assert.rejects(witness(different,consumed(),null,null,point(different.block)));
    await assert.rejects(witness(left,right,null,null,position));
    await assert.rejects(read(adjusted,{...archive,transactionHash:adjusted.tx.hash},adjusted.tx.hash));
    await assert.rejects(witness(swapped(),consumed()));
    for(const field of charges?['effectiveGasPrice','l1Fee']:['effectiveGasPrice']){
      const changed=swapped(),rpc=changed.provider.request;
      let reads=0;
      changed.provider.request=async req=>{
        const value=await rpc(req);
        if(req.method==='eth_getTransactionReceipt' && req.params[0]===changed.tx.hash && ++reads===2)
          return {...value,[field]:quantity(BigInt(value[field])+1n)};
        return value;
      };
      await assert.rejects(witness(swapped(),changed));
      assert(reads>=2);
    }
    if(charges){
      // Both peers charge the original wire's Fjord fee. Account proofs,
      // rates and receipts agree with one another but not the mined bytes.
      assert.notEqual(adjusted.receipt.l1Fee,charges.l1Fee);
      await assert.rejects(read(swapped({fees:charges})));
      await assert.rejects(witness(swapped({fees:charges}),swapped({fees:charges})));
    }
    const older=consumed({descendants:2});
    const priorMatch=await read(older);
    assert.equal(priorMatch.replacement.transactionHash,older.tx.hash);
    assert.equal(priorMatch.replacement.blockHash,older.block.hash);
    assert(older.children.every(h=>older.proofReads.includes(h.hash)));
    if(name===directV2Cases[0]){
      const last=consumed({descendants:15}),outside=consumed({descendants:16});
      assert.equal((await read(last)).replacement.transactionHash,last.tx.hash);
      const unresolved=await read(outside);
      assert.equal(unresolved.observation,'NONCE_CONSUMED');
      assert.equal(unresolved.replacement,undefined);
      assert(!outside.methods.includes('eth_getBlockByHash'));
    }
    const unrelated=await read(consumed({replacement:'other'}));
    assert.equal(unrelated.observation,'NONCE_CONSUMED');
    assert.equal(unrelated.replacement,undefined);
    await assert.rejects(read(consumed({replacement:'forged'})));
    await assert.rejects(witness(consumed(),consumed({replacement:'other'})));
    for(const mutate of [
      s=>{s.block.stateRoot=word(8);},
      s=>{s.proofs.after.nonce=p.transaction.nonce;},
      s=>{s.proofs.before.accountProof=s.proofs.after.accountProof;},
      s=>{s.rows.at(-1).status='0x0';},
      s=>{s.full.transactions.at(-1).r=word(1);},
      s=>{s.parent.timestamp=quantity(BigInt(s.parent.timestamp)+1n);}
    ]){
      const changed=consumed();
      mutate(changed);
      await assert.rejects(read(changed));
    }
    const state=make();
    await assert.rejects(read(state,archive,word(9)));
    await assert.rejects(read(state,{...archive,preparation:{...p,requiredInput:'1'}}));
    assert.equal(state.methods.length,0);
    for(const mutate of [
      s=>{s.tx.r=word(1);},
      s=>{s.receipt.logs[0].data=word(1);},
      s=>{s.receipt.logs.at(-1).topics[2]=word(other);},
      s=>{s.receipt.logs.at(-2).data=data([1,2]);},
      s=>{s.after.allowance++;},
      s=>{s.after.heldIn++;},
      s=>{s.after.poolOut++;},
      s=>{s.after.balance++;},
      s=>{s.rows.at(-1).logs[0].data=word(6);},
      s=>{s.rows.at(-1).from=p.caller;},
      s=>{s.block.parentHash=word(9);},
      s=>{s.receipt.logsBloom='0x'+'00'.repeat(256);},
      ...(p.opFees?[s=>{s.after.fee++;},s=>{delete s.receipt.l1Fee;},
        s=>{s.receipt.l1Fee=quantity(2004);s.after.balance-=2004n-BigInt(charges.l1Fee);},
        s=>{s.receipt.operatorFeeScalar='0x1';s.receipt.operatorFeeConstant='0x0';},
        s=>{s.receipt.operatorFee=quantity(308);s.after.balance--;}]:[])
    ]){
      const invalid=make({side:true});
      mutate(invalid);
      await assert.rejects(read(invalid),String(mutate));
    }
  });
}
