import assert from 'node:assert/strict';
import test from 'node:test';
import {connectEvmWallet,signEvmTransaction} from '../src/evm-wallet.js';
import {keccak256} from '../src/keccak.js';
import {evmRegistrationPreview} from '../src/model.js';
import {registrationFixture} from './evm-registration-fixture.js';

// Fixed reference digests from js-sha3, independent of the browser implementation.
const hashes={
  'evm:8453':'0xe0a44197683ed9adb3c07fd6e575094a778ee1a1f0977bff7809fa4f3cd6df50',
  'evm:43114':'0x789614480183e32138802c821ba56aaba6176f696da3b2a08e4fefe6f53980a6'
};
test('Ethereum Keccak-256 vectors and padding at the 136-byte rate',()=>{
  assert.equal(keccak256('0x'),'0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470');
  assert.equal(keccak256('0x616263'),'0x4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45');
  for(const [n,digest] of [
    [135,'aba4a58b3b2fcbcdc90624cc76fb6acc522abffc59c25642a5aaaafd00469e8b'],
    [136,'3b3e38f46f9e12a80496894e32e624903a092a42d2096603b4d8151235a56795'],
    [137,'0f018f4a7d578f411e6f2a380295e8abff3ba307c4a497253af577d0fb3d7592']
  ]) assert.equal(keccak256('0x'+'aa'.repeat(n)),'0x'+digest);
  for(const bad of ['0xabc','0xgg','0x'+'ff'.repeat(1025)]) assert.throws(()=>keccak256(bad));
});

function fixture(chainKey='evm:8453'){
  const {result,quoteId,fees,quote,signedTransaction}=registrationFixture(chainKey);
  const preview=evmRegistrationPreview(result,chainKey,quoteId,fees,quote);
  const build={result,quote,terms:{chainKey,quoteId,fees},preview,expiresAtMs:quote.validity.expiresAtMs};
  const account=result.transaction.from,chainId=chainKey==='evm:8453'?'0x2105':'0xa86a';
  const methods=[],answers={eth_requestAccounts:[account],eth_accounts:[account],eth_chainId:chainId,
    eth_signTransaction:signedTransaction};
  const provider={request({method,params}){
    methods.push(method);
    const answer=answers[method];
    return typeof answer==='function'?answer(params):answer;
  }};
  return {build,chainId,signedTransaction,methods,answers,provider,account,
    sign:(current=()=>true)=>signEvmTransaction(provider,build,current)};
}

for(const [chainKey,transactionHash] of Object.entries(hashes)){
  test(chainKey+' uses only the reviewed type-2 fields and returns the local wire hash',async()=>{
    const {provider,account,chainId,answers,sign,build,methods,signedTransaction}=fixture(chainKey);
    assert.deepEqual(await connectEvmWallet(provider),{account,chainKey});
    let submitted;
    answers.eth_signTransaction=params=>{
      submitted=params;
      return chainKey==='evm:8453'?signedTransaction:{raw:signedTransaction,tx:{hash:transactionHash}};
    };
    const signed=await sign();
    assert.equal(signed.transactionHash,transactionHash);
    assert(signed.signedTransaction===signedTransaction);
    const {from,to,data}=build.result.transaction;
    assert.deepEqual(submitted,[{type:'0x2',from,to,data,chainId,value:'0x0',nonce:'0x9',gas:'0x927c0',
      maxFeePerGas:'0x7',maxPriorityFeePerGas:'0x5',accessList:[]}]);
    assert.deepEqual(methods,['eth_requestAccounts','eth_chainId','eth_accounts','eth_chainId',
      'eth_signTransaction','eth_accounts','eth_chainId']);
  });
}

test('wrong account, chain or edited preview blocks the wallet prompt',async()=>{
  for(const edit of [
    f=>f.answers.eth_accounts=[], f=>f.answers.eth_accounts=['0x'+'7'.repeat(40)],
    f=>f.answers.eth_chainId='0xa86a', f=>f.answers.eth_chainId='0x1',
    f=>f.build.preview.unsignedTransaction='0x02',f=>f.build.expiresAtMs=Date.now(),
    f=>f.build.quote=null,f=>f.build.quote.executionBinding.recipient='0x'+'8'.repeat(40)
  ]){
    const f=fixture();
    edit(f);
    await assert.rejects(f.sign());
    assert(!f.methods.includes('eth_signTransaction'));
  }
});

test('account or network changes during wallet prompt discard the result',async()=>{
  for(const edit of [f=>f.answers.eth_accounts=['0x'+'7'.repeat(40)],f=>f.answers.eth_chainId='0xa86a']){
    const f=fixture();
    f.answers.eth_signTransaction=()=>{edit(f);return f.signedTransaction;};
    await assert.rejects(f.sign(),/账户或网络/);
  }
});

test('invalidation at each async wallet boundary stops completion',async()=>{
  for(const count of [1,2,3,4,5]){
    const f=fixture();
    await assert.rejects(f.sign(()=>f.methods.length<count),/变化或过期/);
    if(count<3) assert(!f.methods.includes('eth_signTransaction'));
  }
});

test('hash-only replies, conflicting hashes, noncanonical signatures and edited calls fail closed',async()=>{
  const {signedTransaction:raw}=fixture();
  for(const reply of [hashes['evm:8453'],{raw,hash:hashes['evm:43114']},
    {raw,transactionHash:hashes['evm:8453'],tx:{hash:hashes['evm:43114']}},
    raw.replace('82210509','8221050a'),raw.replace('16b28920','16b28921'),raw+'00']){
    const f=fixture();
    f.answers.eth_signTransaction=reply;
    await assert.rejects(f.sign());
  }
});

test('provider refusal and unsupported method do not expose diagnostics or trigger fallback',async()=>{
  for(const code of [4001,4200,-32601]){
    const f=fixture();
    f.answers.eth_signTransaction=()=>{throw {code,message:f.signedTransaction};};
    await assert.rejects(f.sign(),error=>error.message.includes('仅签名') && !error.message.includes(f.signedTransaction));
    assert.deepEqual(f.methods,['eth_accounts','eth_chainId','eth_signTransaction']);
  }
});
