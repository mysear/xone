import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {verifyDirectBlock} from '../src/evm-block-transactions.js';
import {smallRoot} from './direct-v2-block.js';

const {utils}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const integer=n=>BigInt(n)===0n?'0x':utils.hexlify(BigInt(n));

export function shanghaiHash(b){
  return utils.keccak256(utils.RLP.encode([
    b.parentHash,b.sha3Uncles,b.miner,b.stateRoot,b.transactionsRoot,b.receiptsRoot,b.logsBloom,
    integer(b.difficulty),integer(b.number),integer(b.gasLimit),integer(b.gasUsed),integer(b.timestamp),
    b.extraData,b.mixHash,b.nonce,integer(b.baseFeePerGas),b.withdrawalsRoot
  ]));
}

function receiptRoot(rows,ganache){
  return smallRoot(utils,rows.map(row=>{
    const status=ganache && row.status==='0x0'?'0x00':integer(row.status);
    const logs=row.logs.map(log=>[log.address,log.topics,log.data]);
    const wire=utils.RLP.encode([status,integer(row.cumulativeGasUsed),row.logsBloom,logs]);
    return integer(row.type)+wire.slice(2);
  }));
}

// Ganache emits a literal zero byte for a reverted receipt instead of
// RLP(empty). Never accept that root in production. Preserve the raw VM
// observation and build a separate, canonical test continuation only after
// proving that this specific encoding accounts for the entire discrepancy.
export function canonicalGanacheBlock(payload){
  const {block,fullBlock,rows,index}=payload;
  assert.equal(shanghaiHash(block),block.hash);
  assert.equal(shanghaiHash(fullBlock),block.hash);
  assert.equal(receiptRoot(rows,true),block.receiptsRoot);
  if(rows[index].status==='0x1'){
    assert.equal(verifyDirectBlock(payload),true);
    return {block,fullBlock,rows};
  }
  assert.equal(rows[index].status,'0x0');
  assert.throws(()=>verifyDirectBlock(payload));
  const copy=structuredClone({block,fullBlock,rows});
  const receiptsRoot=receiptRoot(rows,false);
  assert.notEqual(receiptsRoot,block.receiptsRoot);
  const hash=shanghaiHash({...block,receiptsRoot});
  for(const b of [copy.block,copy.fullBlock])Object.assign(b,{receiptsRoot,hash});
  for(const item of [...copy.fullBlock.transactions,...copy.rows,...copy.rows.flatMap(r=>r.logs)])item.blockHash=hash;
  assert.equal(verifyDirectBlock({...payload,...copy}),true);
  return copy;
}
