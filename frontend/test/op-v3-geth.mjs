// Pipe the local report from integration/tools/acceptance/op_chain_cost_vectors.py
// into stdin. Never include a signed envelope or input diagnostics in the output.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {checkedV3Wire} from '../src/evm-wallet.js';
import {v3OpPayerDebit,v3ReceiptWire,v3SignedFeesMatch} from '../src/model.js';
import {verifyOpAttributes,v3OpFeeAmounts,v3OpFeeReserve} from '../src/v3-op-fees.js';

const sha=hex=>createHash('sha256').update(Buffer.from(hex,'hex')).digest('hex');
const counts={legacy:0,dynamic:0,unsupportedAccess:0,payerBeneficiary:0,settlements:0};
const forks=['regolith','ecotone','fjord','isthmus','jovian'];
const extras=['zero','exact-base','unclipped','wide'];
const expected=new Set();
for(const fork of forks){
  for(const kind of ['legacy','access','dynamic']){
    for(const outcome of ['success','refund','revert','halt']){
      for(const beneficiary of ['separate','payer','base','l1','operator']){
        expected.add([fork,kind,outcome,beneficiary].join('-'));
      }
    }
  }
  for(const extra of extras) expected.add(fork+'-'+extra);
}

async function compare(row){
  const s=row.input, a=row.actual, wire='0x'+row.signed_wire;
  assert(expected.delete(s.id));
  if(extras.some(extra=>s.id===s.rule+'-'+extra)){
    assert(s.kind==='dynamic' && s.outcome==='refund' && s.beneficiary==='payer');
  }else assert(s.id===[s.rule,s.kind,s.outcome,s.beneficiary].join('-'));
  const reserve={rollupAttributesSha256:sha(s.attributes)};
  const build={
    transaction:{from:row.payer.toLowerCase(),to:'0x1000000000000000000000000000000000000001',value:'0',data:'0x0001020003'},
    transactionContext:{chain_id:10,nonce:0,gas_price:s.maximum,gas_limit:s.gas_limit,
      ...(s.kind==='dynamic'?{max_priority_fee_per_gas:s.priority}:{})},
    executionEnvironment:{timestamp:s.timestamp,base_fee:s.base_fee,coinbase:row.beneficiary.toLowerCase(),fork:'op-'+s.rule},
    rollupAttributesCalldata:'0x'+s.attributes,preSignatureFeeReserve:reserve,approvalForMaximumInput:{requiredInput:'0'}
  };
  await verifyOpAttributes(build);
  if(s.kind==='access'){
    assert(wire.startsWith('0x01'));
    assert.throws(()=>v3OpFeeAmounts(build,wire,a.gas_used));
    counts.unsupportedAccess++;
    return;
  }

  const maxWire=v3ReceiptWire(build,s.kind==='legacy'?56n:1n,(1n<<256n)-1n,(1n<<255n)-1n);
  const length=(maxWire.length-2)/2, cap=v3OpFeeReserve(build,length);
  const maxExecution=BigInt(s.gas_limit)*BigInt(s.maximum);
  Object.assign(reserve,{sourceBalanceCoversUpperBound:true,maximumSignedEnvelopeBytes:length,
    maximumExecutionFeeNative:String(maxExecution),maximumL1DataFeeNative:String(cap.l1),
    maximumOperatorFeeNative:String(cap.operator)});
  assert(checkedV3Wire(build,wire)===row.transaction_hash);
  const {l1,operator}=v3OpFeeAmounts(build,wire,a.gas_used);
  assert(l1===BigInt(row.l1_fee) && l1<=cap.l1);
  assert(operator===BigInt(a.operator_fee) && operator<=cap.operator && cap.operator===BigInt(row.operator_maximum));
  const maximum=maxExecution+l1+cap.operator;
  assert(maximum===BigInt(row.maximum_funding));
  assert(maximum===BigInt(row.exact_funding.before[row.payer]));
  const below=row.below_funding;
  if(maximum===0n) assert(below===null);
  else assert(below.accepted===false && below.insufficient_funds===true && below.nonce_after===0);
  const gas=BigInt(a.gas_used),execution=gas*BigInt(row.effective_gas_price);
  const net=v3OpPayerDebit(build,execution,gas,l1,operator);
  assert((row.payer===row.beneficiary)===(s.beneficiary==='payer'));
  for(const result of [a,row.exact_funding]){
    assert(result.accepted===true && result.nonce_after===1 && result.gas_used===a.gas_used);
    assert(result.failed===['revert','halt'].includes(s.outcome) && result.operator_fee===a.operator_fee);
    assert(net===BigInt(result.before[row.payer])-BigInt(result.after[row.payer]));
    counts.settlements++;
  }
  assert(await v3SignedFeesMatch(build,{
    evmGasUsed:a.gas_used,gasPriceWei:row.effective_gas_price,evmFeeWei:String(execution),
    l1DataFeeWei:row.l1_fee,operatorFeeWei:a.operator_fee,totalChargedWei:String(execution+l1+operator),
    payerNetDebitWei:String(net),chainFeeCompleteness:'SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION',
    maximumFundingNative:row.maximum_funding,rollupAttributesSha256:reserve.rollupAttributesSha256,
    signedEnvelopeSha256:sha(row.signed_wire),observedAllowance:'0'
  },wire));
  counts[s.kind]++;
  if(s.beneficiary==='payer') counts.payerBeneficiary++;
}

try{
  const report=JSON.parse(readFileSync(0,'utf8'));
  if(!Array.isArray(report)){
    assert(report.passed===true && report.scenario_count===320);
    assert(report.upstream_commit==='79e9d244748a1201fe686ca8a882b5fe7e173348');
  }
  const cases=Array.isArray(report)?report:report.cases;
  assert(cases.length===320);
  for(const row of cases) await compare(row);
  assert(expected.size===0);
  assert.deepEqual(counts,{legacy:100,dynamic:120,unsupportedAccess:100,payerBeneficiary:60,settlements:440});
}catch{
  counts.failures=1;
  process.exitCode=1;
}
console.log(JSON.stringify(counts));
