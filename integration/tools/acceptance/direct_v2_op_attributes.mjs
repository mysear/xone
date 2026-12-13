// Offline fee evidence only. These public transactions do not exercise the
// DirectV2 executor or replace its pinned gas oracle and balance checks.
import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {createRequire} from 'node:module';
import {gunzipSync} from 'node:zlib';
import {verifyDirectOpAttributes} from '../../../frontend/src/direct-v2-op-fees.js';
import {fastLzLen,fjordCost} from '../../../frontend/src/op-data-fees.js';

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
  verifyDirectOpAttributes(chainId,block,deposit,r);

  // The archived transactions include other contracts and larger payloads.
  // Reuse the fee primitives without enlarging the DirectV2 wire limit.
  const price=16n*BigInt(r.l1GasPrice)*BigInt(r.l1BaseFeeScalar)+
    BigInt(r.l1BlobBaseFee)*BigInt(r.l1BlobBaseFeeScalar);
  const {l1,l1GasUsed}=fjordCost(fastLzLen(utils.arrayify(wire)),price);
  check(quantity(l1)===r.l1Fee && quantity(l1GasUsed)===r.l1GasUsed);
  const gas=BigInt(r.gasUsed),cap=BigInt(tx.maxFeePerGas);
  const suggested=BigInt(block.baseFeePerGas)+BigInt(tx.maxPriorityFeePerGas);
  const effective=cap<suggested?cap:suggested;
  check(gas<=BigInt(tx.gas) && quantity(effective)===r.effectiveGasPrice && tx.gasPrice===r.effectiveGasPrice);
  // Both pinned blocks encode zero operator parameters. Neither RPC needs
  // to expose omitted parameters as an explicit zero on every receipt.
  check(BigInt('0x'+deposit.input.slice(330,354))===0n &&
    (r.operatorFee===undefined || r.operatorFee==='0x0'));
  return [tx.hash,r.status,r.gasUsed,r.effectiveGasPrice,r.l1Fee,r.l1GasUsed,String(gas*effective+l1)];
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
  for(const [i,tx] of full.transactions.entries()){
    const r=rows[i];
    check(tx.hash===block.transactions[i] && r.transactionHash===tx.hash &&
      r.type===tx.type && ['0x0','0x1'].includes(r.status));
    for(const item of [r,tx]){
      check(item.transactionIndex===quantity(i) && item.blockHash===block.hash && item.blockNumber===block.number);
    }
    if(tx.type==='0x2')fees.push(type2Fees(sample.chainId,block,deposit,tx,r));
  }
  check(fees.length===sample.type2 && fees.filter(row=>row[1]==='0x0').length===sample.reverted);
  return sha256(JSON.stringify([block.hash,deposit.hash,deposit.sourceHash,fees]));
}

function replay(sample){
  const path=new URL(sample.network+'-v2-swaps-'+sample.height+'.json.gz',fixtures);
  const bytes=readFileSync(path);
  check(sha256(bytes)===sample.sha256);
  const archive=JSON.parse(gunzipSync(bytes));
  const digest=observation(sample,archive,'');
  check(digest===observation(sample,archive,'peer_'));
  return {...sample,feeEvidenceSha256:digest};
}

try{
  const blocks=cases.map(replay);
  const transactions=blocks.reduce((sum,b)=>sum+b.type2,0);
  console.log(JSON.stringify({passed:true,transactions,observations:transactions*2,blocks}));
}catch{
  // Ethers errors may include signed transaction bytes.
  console.error('Archived OP fee evidence verification failed.');
  process.exitCode=1;
}
