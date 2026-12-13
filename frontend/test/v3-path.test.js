import assert from 'node:assert/strict';
import test from 'node:test';
import { v3Binding } from '../src/model.js';

const [mid,sell,buy,factory,recipient,target,caller]='1234567'.split('').map(x=>'0x'+x.repeat(40));
const hash=x=>x.repeat(64);
// CREATE2 addresses and ABI vectors generated independently with ethers v5.
const first='0x850a868f80972f2ff1da7ce2449fcf1f509ee104';
const second='0xc474679f603052bbccca921f632c759e859239b8';
const amount='9007199254740993';
const maximum='9007199254741001';

function fixture(kind) {
  const protocol='uniswap-v3';
  const executor={factory,target,code_sha256:hash('a'),factory_code_sha256:hash('b'),
    token_code_sha256:{[mid]:hash('1'),[sell]:hash('2'),[buy]:hash('3')}};
  const pool=(poolId,token1,feeTier,code,state)=>({
    available:true,protocol,quoteModes:[kind],transactionBuildEndpoint:'/v1/quotes/{id}/build',
    poolId,token0:mid,token1,execution:{v3LocalBuild:{
      factory,target,feeTier,codeSha256:hash('a'),factoryCodeSha256:hash('b'),
      token0CodeSha256:hash('1'),token1CodeSha256:executor.token_code_sha256[token1],
      poolCodeSha256:hash(code),stateHash:hash(state)
    }}
  });
  const chain={chainKey:'evm:1',pools:[pool(first,sell,500,'c','e'),pool(second,buy,3000,'d','f')]};
  const edges=[
    {protocol,pool_id:first,zero_for_one:false,to:mid},
    {protocol,pool_id:second,zero_for_one:true,to:buy}
  ];
  const q={kind,chainKey:chain.chainKey,consumedIn:amount,grossBuyAmount:'127',refund:'0',
    executionBinding:{caller,recipient,sellToken:sell,buyToken:buy,expiresAtMs:1700000000999},
    ...(kind==='EXACT_IN'
      ? {sellAmount:amount,minBuyAmount:'124',routes:[{amount_in:amount,amount_out:'127',path:{edges}}]}
      : {buyAmount:'127',minBuyAmount:'127',maxSellAmount:maximum,routes:[{amount_in:amount,amount_out:'127',edges}]})
  };
  return {q,chain,executor};
}

const tupleHeader=[
  '0000000000000000000000000000000000000000000000000000000000000020',
  '00000000000000000000000000000000000000000000000000000000000000a0',
  '0000000000000000000000005555555555555555555555555555555555555555',
  '000000000000000000000000000000000000000000000000000000006553f100'
];
const vectors=[
  {kind:'EXACT_IN',input_limit:amount,min_output:'124',data:[
    '0xc04b8d59',...tupleHeader,
    '0000000000000000000000000000000000000000000000000020000000000001',
    '000000000000000000000000000000000000000000000000000000000000007c',
    '0000000000000000000000000000000000000000000000000000000000000042',
    '22222222222222222222222222222222222222220001f4111111111111111111',
    '1111111111111111111111000bb8333333333333333333333333333333333333',
    '3333000000000000000000000000000000000000000000000000000000000000'
  ]},
  {kind:'EXACT_OUT',input_limit:maximum,min_output:'127',data:[
    '0xf28c0498',...tupleHeader,
    '000000000000000000000000000000000000000000000000000000000000007f',
    '0000000000000000000000000000000000000000000000000020000000000009',
    '0000000000000000000000000000000000000000000000000000000000000042',
    '3333333333333333333333333333333333333333000bb8111111111111111111',
    '11111111111111111111110001f4222222222222222222222222222222222222',
    '2222000000000000000000000000000000000000000000000000000000000000'
  ]}
];

for (const {kind,input_limit,min_output,data} of vectors) {
  test('SwapRouter two-hop '+kind+' binds forward hops, ABI path and limits',async()=>{
    const {q,chain,executor}=fixture(kind);
    const binding=await v3Binding(q,chain,executor);
    assert.ok(binding);
    assert.equal(binding.transaction.data,data.join(''));
    assert.equal(binding.input_limit,input_limit);
    assert.equal(binding.min_output,min_output);
    assert.deepEqual(binding.legs,[{quoted_input:amount,quoted_output:'127',input_limit,min_output,hops:[
      {pool_id:first,zero_for_one:false,state_hash:hash('e')},
      {pool_id:second,zero_for_one:true,state_hash:hash('f')}
    ]}]);
    assert.deepEqual(binding.code_dependencies,{...executor.token_code_sha256,[first]:hash('c'),[second]:hash('d')});
  });

  test('SwapRouter '+kind+' rejects limits tighter than the quote',async()=>{
    const {q,chain,executor}=fixture(kind);
    if (kind==='EXACT_IN') q.minBuyAmount='128';
    else q.maxSellAmount='9007199254740992';
    assert.equal(await v3Binding(q,chain,executor),null);
  });
}

test('SwapRouter rejects inconsistent intermediate token, fee tier or direction',async()=>{
  for (const mutate of [
    ({chain})=>{chain.pools[1].execution.v3LocalBuild.token0CodeSha256=hash('4');},
    ({chain})=>{chain.pools[1].execution.v3LocalBuild.feeTier=500;},
    ({q})=>{q.routes[0].edges[1].zero_for_one=false;}
  ]) {
    const fixtureData=fixture('EXACT_OUT');
    mutate(fixtureData);
    assert.equal(await v3Binding(fixtureData.q,fixtureData.chain,fixtureData.executor),null);
  }
});
