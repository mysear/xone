import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash,generateKeyPairSync,sign} from 'node:crypto';
import {createWalletRegistry,walletChain,connectWallet,walletConnectionMatches,signPreparedTransaction,
  encodeBase64,validateSignedMessage} from '../src/wallet.js';

const digest=bytes=>createHash('sha256').update(bytes).digest('hex');
function base58(bytes){
  const alphabet='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
  const digits=[];
  for(const byte of bytes){
    let carry=byte;
    for(let i=0;i<digits.length;i++){
      carry+=256*digits[i];
      digits[i]=carry%58;
      carry=Math.floor(carry/58);
    }
    while(carry){digits.push(carry%58);carry=Math.floor(carry/58);}
  }
  return '1'.repeat(bytes.findIndex(b=>b!==0))+digits.reverse().map(i=>alphabet[i]).join('');
}

function fixture(){
  const {publicKey,privateKey}=generateKeyPairSync('ed25519');
  const key=new Uint8Array(publicKey.export({type:'spki',format:'der'}).subarray(-32));
  const caller=base58(key);
  const message=Uint8Array.of(1,0,1,2,...key,...new Uint8Array(32),...new Uint8Array(32).fill(9),1,1,1,0,1,4);
  const unsigned=Uint8Array.of(1,...new Uint8Array(64),...message);
  const signature=sign(null,message,privateKey);
  const signed=unsigned.slice();
  signed.set(signature,1);
  const context={chainKey:'solana:localnet',caller,quoteId:'id',planHash:'plan',quoteViewId:'view',expiresAtMs:Date.now()+60000};
  const binding={quoteId:'id',preparationHash:'p',planHash:'plan',quoteViewId:'view'};
  const prep={...binding,ready:true,requiredSigners:[caller],messageBase64:encodeBase64(message),
    unsignedTransaction:encodeBase64(unsigned),observedSlot:42};
  const evidence={...binding,success:true,evidenceHash:'proof',transactionSha256:digest(unsigned),signed:false,submitted:false};
  const account={address:caller,publicKey:key,chains:['solana:localnet'],features:['solana:signTransaction']};
  const requests=[];
  const feature={version:'1.0.0',supportedTransactionVersions:['legacy'],async signTransaction(input){
    requests.push(input);
    return [{signedTransaction:signed}];
  }};
  const wallet={version:'1.0.0',chains:['solana:localnet'],accounts:[account],features:{
    'standard:connect':{connect:async()=>({accounts:[account]})},'solana:signTransaction':feature
  }};
  const connection={account,wallet,chain:'solana:localnet'};
  return {wallet,account,connection,prep,context,evidence,feature,requests,unsigned,signed,message,signature,
    run:current=>signPreparedTransaction(connection,context,prep,evidence,current)};
}

test('wallet-standard discovery supports eager and late registration/unregistration',()=>{
  const target=new EventTarget(),w=fixture().wallet;
  target.addEventListener('wallet-standard:app-ready',e=>e.detail.register(w));
  const changes=[],registry=createWalletRegistry(target,v=>changes.push(v));
  assert.deepEqual(registry.get(),[w]);
  const second=fixture().wallet;
  let remove;
  target.dispatchEvent(new CustomEvent('wallet-standard:register-wallet',{detail:api=>{remove=api.register(second);}}));
  assert.deepEqual(registry.get(),[w,second]);
  remove();
  assert.deepEqual(registry.get(),[w]);
  registry.destroy();
  assert(changes.length>=3);
});

test('wallet chain, current public key and connected account capabilities must match',async()=>{
  const {wallet,context}=fixture();
  assert.equal(walletChain('solana:mainnet-beta'),'solana:mainnet');
  assert.throws(()=>walletChain('evm:1'));
  await assert.rejects(connectWallet(wallet,'solana:devnet'));
  const c=await connectWallet(wallet,context.chainKey);
  assert.equal(walletConnectionMatches(c,context.chainKey,context.caller),true);
  assert.equal(walletConnectionMatches(null,context.chainKey,context.caller),false);
  c.account.publicKey[0]^=1;
  assert.equal(walletConnectionMatches(c,context.chainKey,context.caller),false);
});

test('local Ed25519 verification returns the Router wire, message and signature identities',async()=>{
  const f=fixture();
  const result=await f.run();
  assert.equal(f.requests.length,1);
  const [request]=f.requests;
  assert.equal(request.options.minContextSlot,42);
  assert.deepEqual(request.transaction,f.unsigned);
  assert.equal(result.preparationHash,'p');
  assert(result.signature===base58(f.signature));
  assert(result.signedTransaction===encodeBase64(f.signed));
  assert.equal(result.transactionSha256,digest(f.signed));
  assert.equal(result.messageSha256,digest(f.message));
});

test('invalid evidence, identity or legacy envelope never reaches the signing prompt',async()=>{
  for(const alter of [
    f=>f.evidence.success=false,f=>f.evidence.preparationHash='other',f=>f.evidence.quoteId='other',
    f=>f.context.quoteId='other',f=>delete f.context.quoteId,
    f=>f.evidence.signed=true,f=>f.evidence.submitted=true,f=>f.evidence.transactionSha256=digest(f.signed),
    f=>f.context.caller='other',f=>f.context.expiresAtMs=0,f=>f.context.expiresAtMs=NaN,
    f=>f.prep.observedSlot=-1,f=>f.wallet.accounts=[],f=>f.account.features=[],f=>f.account.chains=[],
    f=>f.feature.supportedTransactionVersions=[],f=>f.account.publicKey.fill(0),
    f=>f.unsigned[1]=1,f=>f.unsigned[65]=0x81,f=>f.unsigned[65]=2,f=>f.unsigned[66]=1,
    f=>f.unsigned[68]=0x82,f=>f.unsigned[69]^=1,f=>f.unsigned.copyWithin(101,69,101)
  ]){
    const f=fixture();
    alter(f);
    f.prep.unsignedTransaction=encodeBase64(f.unsigned);
    f.prep.messageBase64=encodeBase64(f.unsigned.slice(65));
    await assert.rejects(f.run());
    assert.equal(f.requests.length,0);
  }
});

test('reject mutations, unrelated or corrupt signatures, duplicate outputs and provider error disclosures',async()=>{
  const f=fixture();
  assert.throws(()=>validateSignedMessage(f.unsigned,f.unsigned));
  const wrong=f.signed.slice();
  wrong.set(sign(null,f.message,generateKeyPairSync('ed25519').privateKey),1);
  const corrupt=f.signed.slice();
  corrupt[2]^=1;
  const modified=f.signed.slice();
  modified[80]^=1;
  for(const [bytes,reason] of [[modified,/修改/],[wrong,/Ed25519/],[corrupt,/Ed25519/],[f.unsigned,/格式/]]){
    f.feature.signTransaction=async()=>[{signedTransaction:bytes}];
    await assert.rejects(f.run(),reason);
  }
  f.feature.signTransaction=async()=>[{},{}];
  await assert.rejects(f.run(),/格式/);
  f.feature.signTransaction=async()=>{throw new Error(encodeBase64(f.signed));};
  await assert.rejects(f.run(),e=>e.message.includes('用户拒绝签名') && !e.message.includes(encodeBase64(f.signed)));
});

test('a valid signature is withheld when the quote, preparation, evidence or wallet changes',async()=>{
  for(const alter of [
    f=>f.context.expiresAtMs=0,f=>f.context.planHash='other',f=>f.prep.observedSlot++,
    f=>f.context.quoteId='other',
    f=>f.prep.unsignedTransaction='',f=>f.evidence.evidenceHash='other',f=>f.evidence.success=false,
    f=>f.evidence.transactionSha256=digest(f.signed),f=>f.evidence.signed=true,f=>f.evidence.submitted=true,
    f=>f.wallet.accounts=[],f=>f.account.publicKey[0]^=1,f=>f.account.chains=[],f=>f.active=false
  ]){
    const f=fixture();
    f.active=true;
    f.feature.signTransaction=async()=>{alter(f);return [{signedTransaction:f.signed}];};
    await assert.rejects(f.run(()=>f.active));
  }
});

test('a hanging wallet times out without exposing a late signature',async()=>{
  const f=fixture();
  const {promise,resolve}=Promise.withResolvers();
  f.feature.signTransaction=()=>promise;
  f.context.expiresAtMs=Date.now()+100;
  await assert.rejects(f.run(),/超时|过期/);
  resolve([{signedTransaction:f.signed}]);
});
