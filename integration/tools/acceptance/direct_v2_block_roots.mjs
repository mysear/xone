// Exercise the same header, transaction and receipt checks as DirectV2.
// The selected raw envelope comes from the archive, not an independent
// wallet signature. These blocks attest neither executor use nor consensus.
import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {gunzipSync} from 'node:zlib';
import {encodeBlockTransactions,verifyDirectBlock} from '../../../frontend/src/evm-block-transactions.js';

const folder=new URL('../../../chain-parser-go/test/fixtures/native-catalog-replay/',import.meta.url);
const samples=[
  ['0x38','bsc',136279663,68,1,'0x993435a331d8afee5f981128ff17bf71a40464b72be340dd2a073bec06b19d25',
    '68dd223f732cfc2bde6da418e357fcdc63019b31212a03e258c4df51c820baf8'],
  ['0x38','bsc-pancake-v3',136939292,128,1,'0xfcdaaccf0237495a5957bb415be2728229f5272b33f4bf8b071ae50a06ba34e5',
    '519aa7afec2d96af5cd6568b2cf0cfc4aa24d685e39395c0d3a984ed0c006e2d'],
  ['0x2105','base',63467852,36,1,'0xd6111bc3dbf54851e3e65bc9e7b963d537ebc13f98d22897ed09eb4c501c13e6',
    'af0f38d8f1a52c584e0b5196f17dba2ecf4c623a98ab12b970b80b3d36faa42b'],
  ['0x2105','base-v2-swaps',65027083,10,2,'0x1134c931e1b1dc4d96836757625d7d72cd8b11a13315311c561e38484b721d09',
    'a8203a8338e964bfa0acb90ac2f05badc03bb46a4917a4954d0cb0dbeab1dc3a'],
  ['0xa','optimism',160079821,30,1,'0x70165ec646831da19ba1d978e623614a87513f8eb4fb9fc218db8bc9c7e1adf3',
    '163854a9c1e485d129ec5f3754710350c0ddf4ee9068d0463ad305b45fe65212'],
  ['0xa','optimism-v2-swaps',160298309,96,2,'0xe17e16977c2683215f673b158c368206962732ace1b5acca76a6f3e69ccd011f',
    '141989de2c17ded11ad9cc8ca26371c3c63448bdcb57416f00e1836075ea21e4']
];
const digest=bytes=>createHash('sha256').update(bytes).digest('hex');
let stage,negative=0;
function check(ok){
  if(!ok)throw Error('Block verification mismatch');
}
function reject(input){
  try{verifyDirectBlock(input);}
  catch{negative++;return;}
  throw Error('Unexpected acceptance');
}
const flip=hex=>hex.slice(0,-1)+(hex.endsWith('0')?'1':'0');

function replay([chainId,name,height,count,sources,hash,sha]){
  stage=height+' archive';
  const bytes=readFileSync(new URL(name+'-'+height+'.json.gz',folder));
  check(digest(bytes)===sha);
  const saved=JSON.parse(gunzipSync(bytes));
  for(const prefix of ['','peer_'].slice(0,sources)){
    stage=height+' '+prefix+'transactions';
    const block=saved[prefix+'block'],fullBlock=saved[prefix+'full_block'],rows=saved[prefix+'receipts'];
    check(block.number==='0x'+height.toString(16) && block.hash===hash && block.transactions.length===count);
    const index=rows.findIndex(r=>r.type==='0x2');
    check(index>=0);
    const signedHex=encodeBlockTransactions(chainId,block,fullBlock)[index];
    const input={chainId,block,fullBlock,rows,index,signedHex};
    stage=height+' '+prefix+'roots';
    check(verifyDirectBlock(input));
    stage=height+' '+prefix+'mutations';
    reject({...input,signedHex:flip(signedHex)});
    for(const key of ['transactionsRoot','receiptsRoot','stateRoot']){
      const field={[key]:flip(block[key])};
      reject({...input,block:{...block,...field},fullBlock:{...fullBlock,...field}});
    }
    // Changing log data preserves its bloom, order and every gas observation.
    const receipt=rows.findIndex(row=>row.logs.some(log=>log.data.length>2));
    check(receipt>=0);
    const changed=rows.slice();
    changed[receipt]=structuredClone(rows[receipt]);
    const log=changed[receipt].logs.find(log=>log.data.length>2);
    log.data=flip(log.data);
    reject({...input,rows:changed});
    const transactions=fullBlock.transactions.slice(),other=index===0?1:0;
    transactions[other]={...transactions[other],value:transactions[other].value==='0x0'?'0x1':'0x0'};
    reject({...input,fullBlock:{...fullBlock,transactions}});
  }
  const {transactionsRoot,receiptsRoot}=saved.block;
  return {chainId,height,count,sources,hash,transactionsRoot,receiptsRoot};
}

try{
  const blocks=samples.map(replay);
  const transactions=blocks.reduce((n,b)=>n+b.count,0);
  const observations=blocks.reduce((n,b)=>n+b.count*b.sources,0);
  console.log(JSON.stringify({passed:true,transactions,observations,negative,blocks}));
}catch{
  console.error('Archived block root verification failed at '+stage);
  process.exitCode=1;
}
