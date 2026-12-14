import assert from 'node:assert/strict';
import test from 'node:test';
import {broadcastEvmWallet,connectEvmWallet,signEvmTransaction,verifyEvmWalletState} from '../src/evm-wallet.js';
import {keccak256} from '../src/keccak.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {baseTokens} from './direct-v2-codes.js';
import {evmRegistrationPreview,evmRegistrationRecord,validateEvmRegistrationRecord} from '../src/model.js';
import {hashes,registrationFixture} from './evm-registration-fixture.js';
import {walletReads,walletRead} from './evm-wallet-rpc.js';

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
  const reads=walletReads(result);
  const methods=[],answers={eth_requestAccounts:[account],eth_accounts:[account],eth_chainId:chainId,
    eth_signTransaction:signedTransaction};
  const provider={request({method,params}){
    methods.push(method);
    if(!Object.hasOwn(answers,method))return walletRead(reads,method,params);
    const answer=answers[method];
    return typeof answer==='function'?answer(params):answer;
  }};
  return {build,chainId,signedTransaction,methods,answers,provider,account,reads,
    sign:(current=()=>true)=>signEvmTransaction(provider,build,current)};
}

test('Base requires the signed maximum even if the unsigned estimate is funded',async()=>{
  const {build,reads,provider}=fixture();
  const [,head,,,,balance,call]=reads;
  const maximum=BigInt(registrationFixture().verified.signedEnvelope.fees.cost.maximum_funding);
  const check=required=>verifyEvmWalletState(provider,build.result,call.params[0],head.result,()=>{},required);
  balance.result='0x'+(maximum-1n).toString(16);
  await check();
  await assert.rejects(check(maximum),{code:'INSUFFICIENT_NATIVE_BALANCE'});
  balance.result='0x'+maximum.toString(16);
  await check(maximum);
});

for(const [chainKey,transactionHash] of Object.entries(hashes)){
  test(chainKey+' refuses unregistered or unapproved sends without contacting the wallet',async()=>{
    const {provider,methods,build,signedTransaction}=fixture(chainKey);
    const {verified}=registrationFixture(chainKey);
    const send=(consent,current=true)=>broadcastEvmWallet(provider,build,()=>current,consent,
      transactionHash,signedTransaction,verified);
    await assert.rejects(send(1),/钱包节点复查/);
    await assert.rejects(send(true,false),/钱包节点复查/);
    await assert.rejects(send(true),/钱包节点复查/);
    delete verified.signedEnvelope.bindingPersisted;
    await assert.rejects(send(true),/核签结果不一致/);
    assert.deepEqual(methods,[]);
  });
  test(chainKey+' requires a public registration with consistent amounts and no extra data',()=>{
    const row=evmRegistrationRecord(fixture(chainKey).build,transactionHash);
    validateEvmRegistrationRecord(row);
    assert.throws(()=>validateEvmRegistrationRecord({...row,status:'PENDING'}));
    assert.throws(()=>validateEvmRegistrationRecord({...row,signedTransaction:'unexpected'}));
    assert.throws(()=>validateEvmRegistrationRecord({...row,review:{...row.review,maxInput:'1'}}));
    assert.throws(()=>validateEvmRegistrationRecord({...row,review:{...row.review,wire:'unexpected'}}));
  });
  test(chainKey+' rejects a different signer even when wallet account, template and hash agree',async()=>{
    const {answers,sign,methods}=fixture(chainKey);
    const {foreign}=registrationFixture(chainKey);
    answers.eth_signTransaction={raw:foreign,hash:keccak256(foreign)};
    await assert.rejects(sign(),/签名人/);
    assert.equal(methods.at(-1),'eth_signTransaction');
    assert(!methods.some(m=>m.startsWith('eth_send')));
  });
  test(chainKey+' verifies pinned execution without prompting and distinguishes insufficient funds from a failed call',async()=>{
    const {build,reads,provider,methods,answers,signedTransaction}=fixture(chainKey);
    const [,head,,,,balance,call]=reads;
    const verify=()=>verifyEvmWalletState(provider,build.result,call.params[0],head.result,()=>{});
    assert.deepEqual(await verify(),{blockHash:head.result.hash,blockNumber:'1235'});
    assert.equal(methods.length,9);
    const funded=balance.result;
    balance.result='0x0';
    await assert.rejects(verify(),{code:'INSUFFICIENT_NATIVE_BALANCE'});
    balance.result=funded;
    answers.eth_call=params=>{
      if(params[1].blockHash===head.result.hash) throw new Error(signedTransaction);
      return walletRead(reads,'eth_call',params);
    };
    await assert.rejects(verify(),error=>error.code===undefined && !error.message.includes(signedTransaction));
    assert(methods.every(m=>['eth_getCode','eth_getBalance','eth_getTransactionCount','eth_call'].includes(m)));
  });

  test(chainKey+' uses only the reviewed type-2 fields and returns the local wire hash',async()=>{
    const {provider,account,chainId,answers,sign,build,methods,signedTransaction,reads}=fixture(chainKey);
    assert.deepEqual(await connectEvmWallet(provider),{account,chainKey});
    let submitted;
    answers.eth_signTransaction=params=>{
      submitted=params;
      return chainKey==='evm:8453'?signedTransaction:{raw:signedTransaction,tx:{hash:transactionHash}};
    };
    const signed=await sign();
    assert.equal(signed.transactionHash,transactionHash);
    assert(signed.signedTransaction===signedTransaction);
    assert.equal(signed.blockHash,reads[1].result.hash);
    assert.equal(signed.blockNumber,'1235');
    const {from,to,data}=build.result.transaction;
    assert.deepEqual(submitted,[{type:'0x2',from,to,data,chainId,value:'0x0',nonce:'0x9',gas:'0x927c0',
      maxFeePerGas:'0x7',maxPriorityFeePerGas:'0x5',accessList:[]}]);
    assert.deepEqual(methods.slice(0,4),['eth_requestAccounts','eth_chainId','eth_accounts','eth_chainId']);
    const prompt=methods.indexOf('eth_signTransaction');
    assert.equal(methods.lastIndexOf('eth_signTransaction'),prompt);
    for(const phase of [methods.slice(2,prompt),methods.slice(prompt+1)]){
      assert.deepEqual(phase.slice(0,2),['eth_accounts','eth_chainId']);
      assert.deepEqual(phase.slice(-2),['eth_accounts','eth_chainId']);
      assert.deepEqual(phase.slice(2,-2).sort(),reads.map(r=>r.method).sort());
    }
  });

  test(chainKey+' discards the signature when state or expiry changes during the prompt',async()=>{
    for(const edit of [
      r=>r[0].result.hash='0x'+'ab'.repeat(32),
      r=>r[2].result='0x',
      r=>r[3].result='0xa',
      r=>r[4].result='0xa',
      r=>r[5].result='0x0',
      r=>r[6].result='0x',
      ...[7,8].map(i=>r=>{r[i].result='0x'+(BigInt(r[i].result)-1n).toString(16).padStart(64,'0');}),
      r=>r[9].result.hash='0x'+'cd'.repeat(32),
      (_,build)=>{Date.now=()=>build.expiresAtMs;}
    ]){
      const f=fixture(chainKey),now=Date.now;
      f.answers.eth_signTransaction=()=>{edit(f.reads,f.build);return f.signedTransaction;};
      try{
        await assert.rejects(f.sign(),e=>!e.message.includes(f.signedTransaction));
      }finally{Date.now=now;}
      assert.equal(f.methods.filter(m=>m==='eth_signTransaction').length,1);
      assert(!f.methods.some(m=>m.startsWith('eth_send')));
    }
  });

  test(chainKey+' honors the last millisecond of a fractional-second registration deadline',async t=>{
    const f=fixture(chainKey),expires=f.build.expiresAtMs-357;
    f.build.expiresAtMs=expires;
    f.build.quote.validity.expiresAtMs=expires;
    f.build.quote.executionBinding.expiresAtMs=expires;
    // Freeze both clocks so cryptographic verification cannot race a real 1 ms watchdog.
    t.mock.timers.enable({apis:['Date','setTimeout'],now:expires-1});
    assert.equal((await f.sign()).transactionHash,transactionHash);
    t.mock.timers.tick(1);
    await assert.rejects(f.sign(),/过期/);
    assert.equal(f.methods.filter(m=>m==='eth_signTransaction').length,1);
  });

  test(chainKey+' returns the newer block only when the pre-prompt block is still canonical',async()=>{
    for(const outcome of ['advance','fork','wrongParent','missingParent','expired']){
      const f=fixture(chainKey);
      f.build.quote.validity.maxBlock=outcome==='expired'?1235:1236;
      const previous=f.reads[9];
      let hash='0x'+'b6'.repeat(32);
      f.answers.eth_signTransaction=()=>{
        const head={...previous.result,number:'0x4d4',hash,parentHash:previous.result.hash};
        if(outcome==='wrongParent') head.parentHash='0x'+'ef'.repeat(32);
        if(chainKey==='evm:8453'){
          head.timestamp='0x'+(BigInt(head.timestamp)+2n).toString(16);
          hash=head.hash=evmHeaderHash(f.chainId,head);
        }
        if(outcome==='missingParent') delete head.parentHash;
        f.reads[1].result=head;
        const old=previous.result.hash,unknown=h=>'0x'+(BigInt(h)^1n).toString(16).padStart(64,'0');
        const oldControl=unknown(old),nextControl=unknown(hash);
        for(const r of f.reads){
          const pin=r.params.at(-1);
          if(pin?.blockHash===old)pin.blockHash=hash;
          if(pin?.blockHash===oldControl)pin.blockHash=nextControl;
        }
        f.reads.push({method:'eth_getBlockByNumber',params:[head.number,false],result:head});
        if(outcome==='fork')previous.result.hash='0x'+'dc'.repeat(32);
        return f.signedTransaction;
      };
      if(outcome!=='advance') await assert.rejects(f.sign());
      else{
        const signed=await f.sign();
        assert.equal(signed.blockHash,hash);
        assert.equal(signed.blockNumber,'1236');
      }
      assert.equal(f.methods.filter(m=>m==='eth_signTransaction').length,1);
    }
  });

  test(chainKey+' rejects changed heads, fee limits, code, nonce and simulation before signing',async()=>{
    const minimum=chainKey==='evm:8453'?4200012n:4200000n;
    for(const change of [
      r=>r.quote.result.hash='0x'+'ef'.repeat(32),
      r=>r.quote.result.number='0x4d1',
      r=>r.head.result.number='0x4d1',
      r=>r.head.result.number='0x4d2', // same height as quote, different hash
      r=>r.head.result.hash='0x1',
      r=>r.head.result.timestamp='0x'+(4102444800).toString(16),
      r=>r.head.result.timestamp='0x1',
      r=>r.head.result.baseFeePerGas='0x8',
      r=>r.head.result.gasLimit='0x927bf',
      r=>r.code.result='0x60006000f4',
      r=>r.code.result='0x',
      r=>r.fixed.result='0x8',
      r=>r.pending.result='0xa',
      r=>r.pending.result='0x09',
      r=>r.balance.result='0x'+(minimum-1n).toString(16),
      r=>r.call.result=r.call.result.slice(0,-1)+'8',
      r=>r.call.result=r.call.result.slice(0,65)+'1'+r.call.result.slice(66),
      r=>r.call.result+='00'.repeat(32),
      r=>r.call.result='0x'
    ]){
      const f=fixture(chainKey);
      const [quote,head,code,fixed,pending,balance,call]=f.reads;
      change({quote,head,code,fixed,pending,balance,call});
      await assert.rejects(f.sign(),change.toString());
      assert(!f.methods.includes('eth_signTransaction'));
    }
    const ok=fixture(chainKey);
    if(chainKey==='evm:8453'){
      // Rebuild the proof and header together at the exact funding boundary.
      ok.reads.splice(0,ok.reads.length,...walletReads(ok.build.result,undefined,undefined,undefined,minimum));
    }else ok.reads[5].result='0x'+minimum.toString(16);
    assert((await ok.sign()).transactionHash===transactionHash);
  });

  test(chainKey+' cancels before the prompt when a wallet changes or refuses pinned calls',async()=>{
    for(const change of [
      f=>{f.answers.eth_accounts=[];}, f=>{f.answers.eth_chainId='0x1';},
      f=>{f.build.expiresAtMs=Date.now();}, f=>{throw new Error(f.signedTransaction);}
    ]){
      const f=fixture(chainKey);
      f.answers.eth_call=params=>{
        if(params[1].blockHash===f.reads[1].result.hash) change(f);
        return walletRead(f.reads,'eth_call',params);
      };
      await assert.rejects(f.sign(),error=>!error.message.includes(f.signedTransaction));
      assert(!f.methods.includes('eth_signTransaction'));
      assert.equal(f.methods.filter(name=>name==='eth_call').length,6);
    }
  });

  test(chainKey+' requires each pinned method to reject the unknown block, without fallback',async()=>{
    const methods=['eth_getCode','eth_getTransactionCount','eth_getBalance','eth_call',
      chainKey==='evm:43114'?'eth_getStorageAt':'eth_getProof'];
    for(const method of methods){
      for(const error of [null,{code:-32601,message:'unknown block'},{code:-32000,message:'unknown block error'},
          {code:'-32000',message:'block not found'},{code:-32001,message:'timeout'}]){
        const f=fixture(chainKey);
        const control=f.reads.find(r=>r.method===method && r.error);
        control.error=error;
        // A node silently serving latest may return exactly the expected bytes.
        control.result=f.reads.find(r=>r.method===method && r.params.at(-1).blockHash===f.reads[1].result.hash).result;
        await assert.rejects(f.sign());
        assert(!f.methods.includes('eth_signTransaction'));
      }
    }
    for(const message of ['Header Not Found',' block not found ']){
      const f=fixture(chainKey);
      for(const control of f.reads.filter(r=>r.error))control.error={code:-32001,message};
      assert((await f.sign()).transactionHash===transactionHash);
    }
  });
}

test('LFJ rechecks the intermediate Router head at its exact height and rejects a different fork',async()=>{
  for(const fork of [false,true]){
    const f=fixture('evm:43114');
    const simulation=f.build.result.lfjSimulation;
    simulation.blockHash='0x'+'dc'.repeat(32);
    simulation.latest={number:1235,hash:simulation.blockHash,isSnapshot:false};
    f.reads.splice(0,f.reads.length,...walletReads(f.build.result));
    const observed=f.reads.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]==='0x4d3');
    if(fork){
      observed.result.hash='0x'+'ef'.repeat(32);
      await assert.rejects(f.sign());
      assert(!f.methods.includes('eth_signTransaction'));
    }else{
      assert.equal((await f.sign()).blockNumber,'1236');
    }
    assert.equal(f.methods.filter(name=>name==='eth_getBlockByNumber').length,fork?4:18);
  }
});

test('LFJ requires wallet block milliseconds from Granite activation onward',async()=>{
  const granite=1_763_568_000;
  for(const seconds of [granite-1,granite,granite+1]){
    const f=fixture('evm:43114');
    for(const index of [1,9]){
      const block=f.reads[index].result;
      block.timestamp='0x'+seconds.toString(16);
      delete block.timestampMilliseconds;
    }
    if(seconds<granite)assert.equal((await f.sign()).transactionHash,hashes['evm:43114']);
    else{
      await assert.rejects(f.sign());
      assert(!f.methods.includes('eth_signTransaction'));
    }
  }
});

test('LFJ uses the wallet block millisecond at the exact quote deadline',async()=>{
  for(const offset of [-1,0]){
    const f=fixture('evm:43114'),expires=f.build.expiresAtMs-357;
    f.build.expiresAtMs=expires;
    f.build.quote.validity.expiresAtMs=expires;
    f.build.quote.executionBinding.expiresAtMs=expires;
    for(const index of [1,9]){
      const block=f.reads[index].result;
      block.timestamp='0x'+Math.floor(expires/1000).toString(16);
      block.timestampMilliseconds='0x'+(expires+offset).toString(16);
    }
    if(offset<0)assert.equal((await f.sign()).transactionHash,hashes['evm:43114']);
    else{
      await assert.rejects(f.sign());
      assert(!f.methods.includes('eth_signTransaction'));
    }
  }
});

for(const chainKey of Object.keys(hashes)){
  test(chainKey+' rejects changed genesis, block and pending nonce during a single review',async()=>{
    for(const tag of ['0x0',chainKey==='evm:8453'?'0x4d2':'latest','pending']){
      const method=tag==='pending'?'eth_getTransactionCount':'eth_getBlockByNumber';
      const f=fixture(chainKey);
      let reads=0;
      f.answers[method]=params=>{
        const value=walletRead(f.reads,method,params);
        if(!params.includes(tag) || ++reads===1)return value;
        return tag==='pending'?'0xa':{...value,hash:'0x'+'ca'.repeat(32)};
      };
      await assert.rejects(f.sign());
      assert.equal(reads,2);
      assert(!f.methods.includes('eth_signTransaction'));
    }
  });
}

test('Base binds wallet funding, allowance and contract identities to the latest state root before and after signing',async()=>{
  for(const phase of ['before','after']){
    for(const change of [
      r=>r.genesis.hash='0x'+'12'.repeat(32),
      r=>r.anchor.parentHash='0x'+'23'.repeat(32),
      r=>r.head.parentHash='0x'+'34'.repeat(32),
      r=>r.head.stateRoot='0x'+'45'.repeat(32),
      r=>r.canonical.stateRoot='0x'+'56'.repeat(32),
      r=>r.payer.balance='0x10000000',
      r=>r.payer.nonce='0x8',
      r=>r.payer.codeHash=r.executor.codeHash,
      r=>r.executor.accountProof=[],
      r=>r.sell.storageProof[0].value='0x0',
      r=>r.sell.storageProof[1].value='0x0',
      r=>r.sell.storageProof[1].proof=[],
      r=>r.buy.accountProof=[],
      r=>r.proxy.storageProof[0].value='0x1',
      r=>r.implementation.accountProof=[],
      r=>r.sellCode.result='0x6000',
      r=>r.buyCode.result='0x6000',
      r=>r.implementationCode.result='0x6000'
    ]){
      const f=fixture(),{weth,usdc,implementation}=baseTokens;
      const [anchor,head,,,,,,,,canonical]=f.reads;
      const genesis=walletRead(f.reads,'eth_getBlockByNumber',['0x0',false]);
      const pinned=(method,address,count)=>f.reads.find(r=>r.method===method &&
        r.params[0]===address && r.params.at(-1).blockHash===head.result.hash &&
        (count===undefined || r.params[1].length===count));
      const code=address=>pinned('eth_getCode',address);
      const proof=(address,count=0)=>pinned('eth_getProof',address,count).result;
      const rows={genesis,anchor:anchor.result,head:head.result,canonical:canonical.result,
        payer:proof(f.account),executor:proof(f.build.result.transaction.to),sell:proof(weth,2),
        buy:proof(usdc),proxy:proof(usdc,1),implementation:proof(implementation),
        sellCode:code(weth),buyCode:code(usdc),implementationCode:code(implementation)};
      assert(Object.values(rows).every(Boolean));
      let changed=false;
      const drift=()=>{change(rows);changed=true;};
      if(phase==='before')drift();
      else f.answers.eth_signTransaction=()=>{drift();return f.signedTransaction;};
      await assert.rejects(f.sign(),phase+' '+change.toString());
      assert(changed);
      assert.equal(f.methods.filter(m=>m==='eth_signTransaction').length,phase==='before'?0:1);
      assert(!f.methods.some(m=>m.startsWith('eth_send')));
    }
  }
});

test('LFJ rejects chain or token drift before prompting and discards signatures after drift',async()=>{
  for(const phase of ['before','after']){
    for(const change of [
      r=>r.genesis.result.hash='0x'+'12'.repeat(32),
      r=>r.anchor.result.parentHash='0x'+'23'.repeat(32),
      r=>r.head.result.parentHash='0x'+'34'.repeat(32),
      r=>r.head.result.timestampMilliseconds='0x'+(BigInt(r.head.result.timestamp)*1000n+1000n).toString(16),
      r=>r.canonical.result.stateRoot='0x'+'45'.repeat(32),
      r=>r.caller.result='0x6000',
      r=>r.sell.result='0x6000',
      r=>r.buy.result='0x6000',
      r=>r.pointer.result='0x'+'56'.repeat(32),
      r=>r.implementation.result='0x6000',
      r=>r.routerCaller.result='0x6000',
      r=>r.routerSell.result='0x6000',
      r=>r.routerImplementation.result='0x6000'
    ]){
      const f=fixture('evm:43114');
      const {sellToken,buyToken}=f.build.quote.executionBinding;
      const [anchor,head,,,,,,,,canonical]=f.reads;
      const genesis=f.reads.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]==='0x0');
      const pinned=(method,address,block=head.result.hash)=>f.reads.find(r=>r.method===method &&
        r.params[0]===address && r.params.at(-1).blockHash===block);
      const code=(address,block)=>pinned('eth_getCode',address,block);
      const pointer=pinned('eth_getStorageAt',buyToken);
      const implementation='0x'+pointer.result.slice(-40);
      const rows={genesis,anchor,head,canonical,caller:code(f.account),sell:code(sellToken),buy:code(buyToken),
        pointer,implementation:code(implementation),routerCaller:code(f.account,anchor.result.hash),
        routerSell:code(sellToken,anchor.result.hash),routerImplementation:code(implementation,anchor.result.hash)};
      assert(Object.values(rows).every(Boolean));
      if(phase==='before')change(rows);
      else f.answers.eth_signTransaction=()=>{change(rows);return f.signedTransaction;};
      await assert.rejects(f.sign(),phase+' '+change.toString());
      assert.equal(f.methods.filter(m=>m==='eth_signTransaction').length,phase==='before'?0:1);
      assert(!f.methods.some(m=>m.startsWith('eth_send')));
    }
  }
});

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
  const baseline=fixture();
  await baseline.sign();
  for(let count=1;count<=baseline.methods.length;count++){
    const f=fixture();
    await assert.rejects(f.sign(()=>f.methods.length<count));
    if(count<=baseline.methods.indexOf('eth_signTransaction')) assert(!f.methods.includes('eth_signTransaction'));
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
    assert.equal(f.methods.filter(m=>m==='eth_signTransaction').length,1);
    assert.equal(f.methods.at(-1),'eth_signTransaction');
    assert(!f.methods.some(m=>m.startsWith('eth_send')));
  }
});
