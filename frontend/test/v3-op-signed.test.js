import test from 'node:test';
import assert from 'node:assert/strict';
import {attributes,digest} from './v3-op-attributes.js';
import {isOpV3Chain,v3SignedFeesMatch,v3SignedWireDigest} from '../src/model.js';

const wire='0x020080ff',hash=digest(wire);
const rollupAttributesCalldata=attributes({baseFee:3750000,operator:5000,constant:0});
const rollupAttributesSha256=digest(rollupAttributesCalldata);
const build={
  rollupAttributesCalldata,
  transaction:{from:'0x'+'1'.repeat(40)},
  executionEnvironment:{base_fee:'9',coinbase:'0x'+'2'.repeat(40),fork:'op-isthmus',timestamp:1750000002},
  transactionContext:{chain_id:10,gas_limit:40000,gas_price:'13',max_priority_fee_per_gas:'1'},
  approvalForMaximumInput:{requiredInput:'105'},
  preSignatureFeeReserve:{rollupAttributesSha256,maximumExecutionFeeNative:'520000',
    maximumL1DataFeeNative:'7000',maximumOperatorFeeNative:'200'}
};
const fees={
  chainFeeCompleteness:'SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION',rollupAttributesSha256,
  signedEnvelopeSha256:hash,observedAllowance:'105',evmGasUsed:30000,gasPriceWei:'10',
  evmFeeWei:'300000',l1DataFeeWei:'6000',operatorFeeWei:'150',totalChargedWei:'306150',
  payerNetDebitWei:'306150',maximumFundingNative:'526200'
};

test('OP V3 requires envelope-specific charges and full input coverage',async()=>{
  assert(isOpV3Chain('evm:10') && isOpV3Chain('evm:8453') && !isOpV3Chain('evm:42161'));
  assert.equal(await v3SignedWireDigest(wire),hash);
  assert(await v3SignedFeesMatch(build,fees,wire));
  assert(!await v3SignedFeesMatch(build,fees,wire+'00'));
  const changed=attributes({baseFee:3750000,operator:5000,constant:0,time:1235});
  assert(!await v3SignedFeesMatch({...build,rollupAttributesCalldata:changed},fees,wire));
  for(const key of Object.keys(fees)){
    const partial={...fees};
    delete partial[key];
    assert(!await v3SignedFeesMatch(build,partial,wire),key);
  }
  for(const changed of [
    {extra:1},{evmGasUsed:30001},{gasPriceWei:'9'},{observedAllowance:'104'},
    {rollupAttributesSha256:'b'.repeat(64)},{maximumFundingNative:'526150'},
    {chainFeeCompleteness:'LOCAL_EVM_ONLY'},{payerNetDebitWei:'300000'},
    {l1DataFeeWei:'5999',totalChargedWei:'306149',payerNetDebitWei:'306149',maximumFundingNative:'526199'},
    {operatorFeeWei:'149',totalChargedWei:'306149',payerNetDebitWei:'306149'},
    {l1DataFeeWei:'7001',totalChargedWei:'307151',payerNetDebitWei:'307151',maximumFundingNative:'527201'},
    {operatorFeeWei:'201',totalChargedWei:'306201',payerNetDebitWei:'306201'}
  ]) assert(!await v3SignedFeesMatch(build,{...fees,...changed},wire));
});

test('OP V3 accounts for fee-role credits and legacy gas prices',async()=>{
  for(const [from,net] of [
    [build.executionEnvironment.coinbase,'276150'],
    ['0x4200000000000000000000000000000000000019','36150'],
    ['0x420000000000000000000000000000000000001a','300150'],
    ['0x420000000000000000000000000000000000001b','306000']
  ]){
    const alias={...build,transaction:{from}};
    assert(await v3SignedFeesMatch(alias,{...fees,payerNetDebitWei:net},wire));
    assert(!await v3SignedFeesMatch(alias,fees,wire));
  }
  const legacy=structuredClone(build);
  delete legacy.transactionContext.max_priority_fee_per_gas;
  const legacyWire='0xc10080ff';
  const legacyFees={...fees,gasPriceWei:'13',evmFeeWei:'390000',totalChargedWei:'396150',payerNetDebitWei:'396150'};
  assert(!await v3SignedFeesMatch(legacy,legacyFees,wire));
  assert(await v3SignedFeesMatch(legacy,{...legacyFees,signedEnvelopeSha256:digest(legacyWire)},legacyWire));
});
