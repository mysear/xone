import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import test from 'node:test';
import {directV2Cases,directV2Codes} from './direct-v2-codes.js';
import {parseQuoteResponse,encodeTransactionTemplate} from '../src/model.js';
import {directV2ReviewPackage,reviewDirectV2WalletReceipt,reviewDirectV2Witness} from '../src/evm-wallet.js';
import {ledger,receiptFees} from './direct-v2-ledger.js';

const dir=process.env.XONE_DIRECT_V2_FIXTURE_DIR;
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>'0x'+BigInt(n).toString(16).padStart(64,'0');
const data=values=>'0x'+values.map(x=>word(x).slice(2)).join('');
const other='0x0000000000000000000000000000000000000041';

// Derive a signed RPC transaction locally. No raw wire goes into the archive.
async function transaction(ethers,p){
  const wallet=new ethers.Wallet(ethers.utils.id('xone-direct-v2-local-fixture-only'));
  assert(wallet.address.toLowerCase()===p.caller,'Re-export with XONE_DIRECT_V2_TEST_CALLER set to the fixture wallet');
  const u=ethers.utils.parseTransaction(p.unsignedTransaction);
  const raw=await wallet.signTransaction({type:2,chainId:u.chainId,nonce:u.nonce,gasLimit:u.gasLimit,
    maxFeePerGas:u.maxFeePerGas,maxPriorityFeePerGas:u.maxPriorityFeePerGas,to:u.to,value:u.value,
    data:u.data,accessList:u.accessList});
  const {hash,v,r,s}=ethers.utils.parseTransaction(raw);
  return {signed:{...p.transaction,hash,v:quantity(v),r,s,input:u.data},charges:p.opFees?receiptFees(raw):null};
}

for(const name of directV2Cases){
  test('DirectV2 historical receipt '+name,{skip:!dir},async t=>{
    const fixture=parseQuoteResponse(await readFile(join(dir,name+'.json'),'utf8'));
    const {ready:p,q,fees,fields,options,now}=fixture;
    if(p.caller==='0x0000000000000000000000000000000000000033')
      return t.skip('Set XONE_DIRECT_V2_TEST_CALLER to the local fixture wallet when exporting');
    const {ethers}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
    const chain=options.chains[0],code={...directV2Codes(chain),[p.caller]:'0x'};
    const {signed,charges}=await transaction(ethers,p);
    const clock=t.mock.method(Date,'now',()=>now);
    const archive=parseQuoteResponse(encodeTransactionTemplate(
      await directV2ReviewPackage(p,q,fields,chain,fees,signed.hash)));
    assert.equal(archive.transactionHash,signed.hash);
    assert(!encodeTransactionTemplate(archive).includes(signed.r.slice(2)));
    clock.mock.mockImplementation(()=>Number(p.deadlineMs)+60000);
    const make=opts=>ledger(ethers.utils.id,fixture,signed,code,charges,opts);
    const read=(state,pkg=archive,hash=signed.hash)=>reviewDirectV2WalletReceipt(state.provider,pkg,hash,()=>true);
    const witness=(primary,peer,previous=null)=>reviewDirectV2Witness(
      primary.provider,peer.provider,archive,signed.hash,()=>true,previous);
    const left=make({side:true}),right=make({side:true});
    const position={blockNumber:String(BigInt(left.block.number)),blockHash:left.block.hash};
    const prior={...position,blockHash:word(102)};
    await assert.rejects(witness(left,left));
    const covered=await witness(left,right,position);
    assert.equal(covered.status,'SUCCESS');
    assert.equal(covered.coverage,'COVERED');
    assert.equal(covered.prior,'UNCHANGED');
    assert.deepEqual(covered.checkpoint,{number:position.blockNumber,hash:position.blockHash});
    for(const s of [left,right]){
      assert(s.methods.includes('eth_getBlockReceipts'));
      assert(s.methods.filter(m=>m==='eth_getTransactionReceipt').length>=2);
    }
    const lag=await witness(make({revert:true}),make({lag:true,revert:true}),prior);
    assert.equal(lag.status,'REVERTED');
    assert.equal(lag.prior,'ORPHANED');
    assert.equal(lag.coverage,'NOT_COVERED');
    assert.deepEqual(lag.checkpoint,{number:String(BigInt(left.anchor.number)),hash:left.anchor.hash});
    // Equally shifted balances still reconcile locally. The two readings must agree absolutely.
    const shifted=make();
    shifted.before.buy++;
    shifted.after.buy++;
    assert.equal((await read(shifted)).status,'SUCCESS');
    await assert.rejects(witness(make(),shifted));
    const neighbor=make({side:true});
    neighbor.rows[1].from='0x0000000000000000000000000000000000000042';
    assert.equal((await read(neighbor)).status,'SUCCESS');
    await assert.rejects(witness(left,neighbor));
    const conflict=make();
    const request=conflict.provider.request;
    conflict.provider.request=async req=>req.method==='eth_getBlockByNumber' && req.params[0]==='finalized'
      ?{...conflict.block,hash:word(103)}:request(req);
    await assert.rejects(witness(make(),conflict));
    if(p.opFees){
      // One scalar unit rounds away. Matching net charges still require identical observations.
      const changed=make();
      changed.receipt.l1BlobBaseFeeScalar=quantity(1000001);
      assert.equal((await read(changed)).status,'SUCCESS');
      await assert.rejects(witness(make(),changed));
      for(const revert of [false,true]){
        // op-geth omits both zero parameters. A zero balance delta alone
        // cannot establish that waiver. Probe gasUsed, not the block or tx gas limit.
        const omitted=operatorOracle=>{
          const view=make({revert,side:true,operatorOracle});
          for(const k of ['operatorFee','operatorFeeScalar','operatorFeeConstant']) delete view.receipt[k];
          view.after.balance+=BigInt(charges.operatorFee);
          return view;
        };
        const waived=[omitted(word(0)),omitted(word(0))];
        const zero=await witness(...waived);
        assert.equal(zero.status,revert?'REVERTED':'SUCCESS');
        assert.equal(zero.operatorFeeWei,'0');
        assert.equal(zero.feeWei,String(waived[0].total-BigInt(charges.operatorFee)));
        for(const view of waived) assert(view.operatorReads.includes(view.block.hash));
        for(const bad of [undefined,word(1),'0x0']){
          const peer=omitted(bad);
          await assert.rejects(witness(omitted(word(0)),peer));
          assert(peer.operatorReads.includes(peer.block.hash));
        }
        await assert.rejects(witness(omitted(word(1)),omitted(word(1))));
        const contradictory=omitted(word(0));
        contradictory.receipt.operatorFee='0x1';
        await assert.rejects(read(contradictory));
        for(const mutate of [
          ...['l1Fee','l1GasPrice','l1BlobBaseFee','l1BaseFeeScalar','l1BlobBaseFeeScalar',
            'l1GasUsed','operatorFeeScalar','operatorFeeConstant'].map(k=>r=>{delete r[k];}),
          r=>{r.l1GasUsed=quantity(BigInt(r.l1GasUsed)+1n);},
          r=>{r.l1GasPrice=quantity(800000);},
          r=>{r.l1BlobBaseFee='0x2';},
          r=>{r.operatorFee=quantity(306);},
          r=>{r.l1Fee=quantity(BigInt(r.l1Fee)-1n);}
        ]){
          // Both witnesses agree, and the payer's balance is forged to match the claimed fee.
          const pair=[make({revert}),make({revert})];
          for(const view of pair){
            mutate(view.receipt);
            for(const key of ['l1Fee','operatorFee']){
              if(view.receipt[key]) view.after.balance+=BigInt(charges[key])-BigInt(view.receipt[key]);
            }
          }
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
        assert.equal(result.status,revert?'REVERTED':'SUCCESS');
        assert.equal(result.spent,revert?'0':p.requiredInput);
        assert.equal(result.received,revert?'0':p.grossBuyAmount);
        assert.equal(result.unusedInput,revert?p.inputBudget:p.unusedInputBudget);
        assert.equal(result.poolFee,p.opFees && !revert?String(BigInt(p.requiredInput)*30n/10000n):'0');
        assert.equal(result.feeWei,String(state.total));
        assert.equal(result.remainingAllowance,String(state.after.allowance));
        assert.equal(state.methods.includes('eth_getBlockReceipts'),side);
      }
    }
    for(const pending of ['UNKNOWN','SEEN_PENDING','NONCE_CONSUMED']){
      const result=await read(make({pending}));
      assert.equal(result.status,'PENDING');
      assert.equal(result.observation,pending);
      const observed=await witness(make({pending}),make({pending}),position);
      assert.equal(observed.status,'PENDING');
      assert.equal(observed.observation,pending);
      assert.equal(observed.prior,'ORPHANED');
      assert.equal(observed.coverage,null);
      assert.equal(observed.checkpoint,null);
    }
    await assert.rejects(witness(make({pending:'UNKNOWN'}),make({pending:'NONCE_CONSUMED'})));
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
      s=>{s.rows[1].logs[0].data=word(6);},
      s=>{s.rows[1].from=p.caller;},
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
