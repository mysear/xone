// Offline fee and pool-leg evidence. These public transactions do not exercise the
// DirectV2 executor or replace its pinned gas oracle and balance checks.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {createRequire} from 'node:module';
import {gunzipSync} from 'node:zlib';
import {historicalOpCharges} from '../../../frontend/src/direct-v2-op-fees.js';
import {verifyDirectBlock} from '../../../frontend/src/evm-block-transactions.js';
import {verifyHistoricalSwap,verifyHistoricalSwapNegatives} from './direct_v2_historical_swap.mjs';

const runtime=createRequire(new URL('../../.runtime/stable-reference/package.json',import.meta.url));
const {utils}=runtime('ethers');
const fixtures=new URL('../../../chain-parser-go/test/fixtures/native-catalog-replay/',import.meta.url);
const cases=[
  {network:'base',chainId:'0x2105',height:65027083,type2:8,reverted:0,
    hash:'0x1134c931e1b1dc4d96836757625d7d72cd8b11a13315311c561e38484b721d09',
    sha256:'a8203a8338e964bfa0acb90ac2f05badc03bb46a4917a4954d0cb0dbeab1dc3a'},
  {network:'optimism',chainId:'0xa',height:160298309,type2:85,reverted:21,
    hash:'0xe17e16977c2683215f673b158c368206962732ace1b5acca76a6f3e69ccd011f',
    sha256:'141989de2c17ded11ad9cc8ca26371c3c63448bdcb57416f00e1836075ea21e4'}
];
const sha256=data=>createHash('sha256').update(data).digest('hex');
const quantity=n=>'0x'+BigInt(n).toString(16);
function check(ok){
  if(!ok)throw new Error('Observation mismatch');
}

function type2Fees(chainId,block,deposit,tx,r){
  check(tx.chainId===chainId && tx.v===tx.yParity && tx.from===r.from && tx.to===r.to);
  const wire=utils.serializeTransaction({
    chainId:Number(chainId),type:2,nonce:tx.nonce,to:tx.to,data:tx.input,value:tx.value,
    gasLimit:tx.gas,maxPriorityFeePerGas:tx.maxPriorityFeePerGas,maxFeePerGas:tx.maxFeePerGas,
    accessList:tx.accessList
  },{v:Number(tx.v),r:utils.hexZeroPad(tx.r,32),s:utils.hexZeroPad(tx.s,32)});
  check(utils.keccak256(wire)===tx.hash && utils.parseTransaction(wire).from.toLowerCase()===tx.from);
  const {l1,operator,attributesTransactionHash}=historicalOpCharges(chainId,block,deposit,wire,r);
  check(quantity(l1)===r.l1Fee && attributesTransactionHash===deposit.hash);
  const gas=BigInt(r.gasUsed),cap=BigInt(tx.maxFeePerGas);
  check(cap>=BigInt(block.baseFeePerGas) && cap>=BigInt(tx.maxPriorityFeePerGas));
  const suggested=BigInt(block.baseFeePerGas)+BigInt(tx.maxPriorityFeePerGas);
  const effective=cap<suggested?cap:suggested;
  check(gas<=BigInt(tx.gas) && quantity(effective)===r.effectiveGasPrice && tx.gasPrice===r.effectiveGasPrice);
  // Both pinned blocks encode zero operator parameters. Neither RPC needs
  // to expose omitted parameters as an explicit zero on every receipt.
  check(BigInt('0x'+deposit.input.slice(330,354))===0n && operator===0n &&
    (r.operatorFee===undefined || r.operatorFee==='0x0'));
  const execution=gas*effective,total=execution+l1+operator;
  return {wire,summary:[tx.hash,r.status,r.gasUsed,r.effectiveGasPrice,r.l1Fee,r.l1GasUsed,String(total)],
    costs:{gasUsed:String(gas),effectiveGasPriceWei:String(effective),executionWei:String(execution),
      l1DataWei:String(l1),operatorWei:String(operator),totalWei:String(total)}};
}

function checkNegatives(input){
  const {chainId,block,fullBlock,rows,index}=input;
  const tx=fullBlock.transactions[index],r=rows[index];
  const sibling=rows.findIndex((row,i)=>i!==index && row.type==='0x2');
  check(sibling>0);
  const increment=value=>quantity(BigInt(value)+1n);
  const negatives=[
    ()=>verifyDirectBlock({...input,signedHex:input.signedHex+'00'}),
    // A non-target receipt also contributes to the root.
    ()=>verifyDirectBlock({...input,rows:rows.map((row,i)=>i===sibling?
      {...row,status:row.status==='0x1'?'0x0':'0x1'}:row)}),
    ...['l1Fee','l1GasUsed','effectiveGasPrice'].map(key=>()=>
      type2Fees(chainId,block,fullBlock.transactions[0],tx,{...r,[key]:increment(r[key])}))
  ];
  for(const test of negatives)assert.throws(test);
  return negatives.length;
}

function observation(sample,archive,prefix){
  const block=archive[prefix+'block'],full=archive[prefix+'full_block'],rows=archive[prefix+'receipts'];
  for(const header of [block,full]){
    check(header.hash===sample.hash && header.number===quantity(sample.height) &&
      header.transactions.length===rows.length);
  }
  check(block.timestamp===full.timestamp && block.baseFeePerGas===full.baseFeePerGas);
  const deposit=full.transactions[0],first=rows[0];
  check(first.type==='0x7e' && first.status==='0x1' && first.contractAddress===null &&
    first.from===deposit.from && first.to===deposit.to);
  const fees=[];
  const swap=verifyHistoricalSwap(sample.network,archive,prefix);
  let transactionFees,negativeChecks;
  for(const [i,tx] of full.transactions.entries()){
    const r=rows[i];
    check(tx.hash===block.transactions[i] && r.transactionHash===tx.hash &&
      r.type===tx.type && ['0x0','0x1'].includes(r.status));
    for(const item of [r,tx]){
      check(item.transactionIndex===quantity(i) && item.blockHash===block.hash && item.blockNumber===block.number);
    }
    if(tx.type!=='0x2')continue;
    const {wire,summary,costs}=type2Fees(sample.chainId,block,deposit,tx,r);
    fees.push(summary);
    if(i===swap.txIndex){
      check(r.status==='0x1' && swap.transactionHash===tx.hash);
      const input={chainId:sample.chainId,block,fullBlock:full,rows,index:i,signedHex:wire};
      check(verifyDirectBlock(input)===true);
      transactionFees=costs;
      negativeChecks=checkNegatives(input)+verifyHistoricalSwapNegatives(sample.network,archive,prefix);
    }
  }
  check(transactionFees && Number.isSafeInteger(negativeChecks) && negativeChecks>5);
  check(fees.length===sample.type2 && fees.filter(row=>row[1]==='0x0').length===sample.reverted);
  return {feeEvidenceSha256:sha256(JSON.stringify([block.hash,deposit.hash,deposit.sourceHash,fees])),
    transactionsRoot:block.transactionsRoot,receiptsRoot:block.receiptsRoot,swap,transactionFees,negativeChecks};
}

function replay(sample){
  const path=new URL(sample.network+'-v2-swaps-'+sample.height+'.json.gz',fixtures);
  const bytes=readFileSync(path);
  check(sha256(bytes)===sample.sha256);
  const archive=JSON.parse(gunzipSync(bytes));
  const primary=observation(sample,archive,'');
  assert.deepEqual(primary,observation(sample,archive,'peer_'));
  return {...sample,...primary};
}

try{
  const blocks=cases.map(replay);
  const transactions=blocks.reduce((sum,b)=>sum+b.type2,0);
  console.log(JSON.stringify({passed:true,scope:'HISTORICAL_POOL_LEG_AND_FULL_TRANSACTION_FEES',
    directV2Execution:false,payerBalanceProof:false,transactions,observations:transactions*2,
    rejected:blocks.reduce((sum,b)=>sum+2*b.negativeChecks,0),blocks}));
}catch{
  // Ethers errors may include signed transaction bytes.
  console.error('Archived OP fee evidence verification failed.');
  process.exitCode=1;
}
