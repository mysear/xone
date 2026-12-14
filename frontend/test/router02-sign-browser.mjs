import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {isDeepStrictEqual} from 'node:util';
import {downloadReview,reviewSettlement} from './router02-review-browser.mjs';
import {foreignRouter02Wire} from './router02-receipt.mjs';

const require=createRequire(import.meta.url);
const {ethers}=require('../../integration/.runtime/stable-reference/node_modules/ethers');
const ganache=require('../../integration/.runtime/stable-reference/node_modules/ganache');

// Run against the same approved executor module as the isolated send.
// No preparation digest or execution check can mask a policy regression.
async function checkBroadcastLayouts(page,pack){
 const results=await page.evaluate(async raw=>{
  const {parseQuoteResponse}=await import('/src/model.js');
  const {router02BroadcastAllowed}=await import('/src/router02-policy.js');
  const {preparation,quote,chain}=parseQuoteResponse(raw);
  const allowed=view=>router02BroadcastAllowed(preparation,quote,view);
  const checks=[allowed(chain)];
  // Ethereum DAI at block 26439090 is a recognized runtime, but cannot
  // describe either of these local chain 31337 endpoints.
  const dai='5ce810033426a017721777f241665c27bdd4663ca8a1c27558b4b372a1731f4e';
  for(const token of [quote.executionBinding.sellToken,quote.executionBinding.buyToken]){
   for(const digest of ['f'.repeat(64),dai,null]){
    const copy=structuredClone(chain);
    const pool=copy.pools.find(p=>p.token0===token || p.token1===token);
    const codes=pool.execution.evmRouter.tokenCodeSha256;
    if(digest===null)delete codes[token];
    else codes[token]=digest;
    checks.push(allowed(copy));
   }
  }
  return checks;
 },pack.file.buffer.toString());
 assert.deepEqual(results,[true,false,false,false,false,false,false]);
}

// The two original corpora use different public test accounts. Keep signing
// inside a disposable local provider and never give the page a private key.
export async function checkRouter02Signing(page,q,p,pathCase,localSettlement=false){
 const tx=p.transaction,api=new URL(page.url()).searchParams.get('api');
 assert.match(api,/^http:\/\/127\.0\.0\.1:\d+$/);
 assert.equal(BigInt(tx.chainId),31337n);
 const endpoint=api+'/v1/quotes/'+encodeURIComponent(q.quoteId)+'/preparations/'+p.preparationHash+'/verify-evm';
 const vm=ganache.provider({logging:{quiet:true},chain:{chainId:31337,hardfork:'shanghai'},
  wallet:pathCase?{deterministic:true}:{accounts:[{secretKey:ethers.utils.hexZeroPad('0x01',32),balance:'0x0'}]}});
 const trust='#router02SignTrust',sign='#router02Sign',download='#router02SignedDownload';
 const receipt='#router02ReceiptDownload';
 const binding='testRouter02Sign'+q.kind;
 const enabled=pathCase && localSettlement;
 const consent='#router02BroadcastConsent',send='#router02Broadcast';
 let captured=null,sends=0,isolatedSend;
 let mode,wire,digest,active=false,verified=0,requests=0,downloads=0,fault=false;
 const onDownload=()=>{downloads++;};
 const verify=async route=>{
  if(route.request().method()==='OPTIONS')return route.continue();
  requests++;
  try{
   assert(active && wire && route.request().method()==='POST' && route.request().url()===endpoint);
   assert(isDeepStrictEqual(route.request().postDataJSON(),{transactionHash:digest,signedTransaction:wire}));
   const response=await route.fetch({maxRedirects:0});
   const reply=await response.json();
   assert(response.status()===200 && isDeepStrictEqual(reply,{transactionHash:digest,signer:tx.from,
    quoteId:q.quoteId,preparationHash:p.preparationHash,submitted:false,productionReady:false,
    templateMatched:true,signatureVerified:true}));
   verified++;
   if(mode==='wrongHash')reply.transactionHash='0x'+'ab'.repeat(32);
   return route.fulfill({response,json:reply});
  }catch{
   fault=true;
   return route.abort();
  }
 };
 try{
  assert.equal((await vm.request({method:'eth_accounts',params:[]}))[0],tx.from);
  if(enabled){
   // Only the isolated multi-hop run replaces the empty deployment list.
   const source=await readFile(new URL('../src/router02-policy.js',import.meta.url),'utf8');
   const approved=[{chainKey:q.chainKey,target:tx.to,codeSha256:p.binding.executor.code_sha256}];
   assert(source.includes('const approved=[];'));
   await page.route('**/src/router02-policy.js*',route=>route.fulfill({
    contentType:'application/javascript',
    body:source.replace('const approved=[];','const approved='+JSON.stringify(approved)+';')
   }));
   await page.exposeFunction(binding+'Send',(params,saved)=>{
    sends++;
    try{
     assert(mode==='broadcast' && !active && wire && sends===1);
     assert(isDeepStrictEqual(params,[wire]) && ethers.utils.keccak256(wire)===digest);
     assert(!saved.includes(wire.slice(2)));
     const record=JSON.parse(saved);
     assert(record.status==='UNKNOWN' && record.transactionHash===digest);
     captured=params[0];
     return digest;
    }catch{
     fault=true;
     throw Error('Isolated wallet send mismatch');
    }
   });
  }
  await page.exposeFunction(binding,async payload=>{
   try{
    assert(active && !wire && isDeepStrictEqual(payload,[tx]));
    if(mode==='foreignSigner'){
     wire=await foreignRouter02Wire(p);
     digest=ethers.utils.keccak256(wire);
     return wire;
    }
    wire=await vm.request({method:'eth_signTransaction',params:payload});
    const parsed=ethers.utils.parseTransaction(wire);
    assert(parsed.from.toLowerCase()===tx.from && parsed.chainId===31337 && parsed.type===2);
    digest=ethers.utils.keccak256(wire);
    return mode==='tamper'?wire+'00':wire;
   }catch{
    fault=true;
    throw Error('Isolated wallet failed');
   }
  });
  await page.route('**/verify-evm',verify);
  page.on('download',onDownload);
  await page.click('#preparedVerify summary');
  assert(await page.isVisible('#router02SignPanel') && await page.isHidden('#preparedRegisterOption'));
  const terms=await page.textContent('#router02SignTerms');
  for(const value of [q.kind,tx.to,q.executionBinding.recipient,p.inputLimit,q.minBuyAmount,p.maxNetworkFee])
   assert(terms.includes(value));
  const rejected=['emptyAccounts','wrongAccount','allowance','allowanceProof','postSignProof',
   'tamper','foreignSigner','cancel','changed','staleNonce','wrongHash'];
  for(const scenario of [...rejected,'invalidate','download']){
   mode=scenario;
   wire=digest=null;
   const before=requests;
   await page.evaluate(({mode,binding,caller,key,drop})=>{
    window.routerWalletRun(mode);
    window.rejectBroadcastProof=false;
    window.rejectedProofs=0;
    const rpc=window.ethereum.request;
    const {on,removeListener}=window.ethereum;
    const listeners=new Map();
    window.ethereum.on=(event,fn)=>{listeners.set(event,fn);on(event,fn);};
    window.ethereum.removeListener=(event,fn)=>{
     if(listeners.get(event)===fn)listeners.delete(event);
     removeListener(event,fn);
    };
    window.routerSigningListeners=()=>listeners.size;
    const calls=window.routerSigningLog=[];
    window.ethereum.request=async payload=>{
     const {method,params}=payload;
     calls.push(method);
     if(method==='eth_requestAccounts'){
      const accounts=mode==='emptyAccounts'?[]:mode==='wrongAccount'?['0x'+'ab'.repeat(20)]:[caller];
      listeners.get('accountsChanged')(accounts);
      return [caller];
     }
     if(method==='eth_accounts')return [caller];
     if(method==='eth_sendRawTransaction'){
      const hash=await window[binding+'Send'](params,localStorage.getItem(key));
      if(drop)throw new Error('Simulated missing acknowledgement');
      return hash;
     }
     if(method==='eth_signTransaction'){
      const value=await window[binding](params);
      if(mode==='cancel')document.querySelector('#router02SignCancel').click();
      if(mode==='changed')window.routerWalletChange();
      return value;
     }
     if(mode==='staleNonce' && method==='eth_getTransactionCount' &&
        params[1]==='pending' && calls.includes('eth_signTransaction'))return '0x0';
     if(method==='eth_getProof' && params[1].length===2 &&
        (window.rejectBroadcastProof || (mode==='postSignProof' && calls.includes('eth_signTransaction')))){
      const proof=structuredClone(await rpc(payload));
      proof.storageProof[1].value='0x0';
      window.rejectedProofs++;
      return proof;
     }
     return rpc(payload);
    };
   },{mode,binding,caller:tx.from,drop:q.kind==='EXACT_OUT',
    key:'xone:direct-v2:broadcast:v1:'+q.chainKey+':'+tx.from+':'+BigInt(tx.nonce)});
   assert(await page.isDisabled(sign) && await page.isDisabled(download) && await page.isDisabled(receipt));
   await page.check(trust);
   assert.deepEqual(await page.evaluate(()=>window.routerSigningLog),[]);
   active=true;
   await page.click(sign);
   const success=!rejected.includes(mode);
   await page.waitForFunction(selector=>!document.querySelector(selector).disabled,success?download:trust);
   active=false;
   const calls=await page.evaluate(()=>window.routerSigningLog);
   assert.equal(calls.filter(m=>m==='eth_requestAccounts').length,1,mode);
   assert.equal(calls.filter(m=>m==='eth_signTransaction').length,
    ['emptyAccounts','wrongAccount','allowance','allowanceProof'].includes(mode)?0:1,mode);
   if(mode==='allowanceProof')assert(await page.evaluate(()=>window.routerWalletLog.changes.includes('allowanceProof')));
   if(mode==='postSignProof')assert.equal(await page.evaluate(()=>window.rejectedProofs),1);
   assert.deepEqual(await page.evaluate(()=>window.routerWalletLog.unexpected),[]);
   assert.equal(requests-before,success||mode==='wrongHash'?1:0,mode);
   assert(!fault && verified===requests && downloads===0,mode);
   assert(!await page.isChecked(trust) && await page.isDisabled(sign));
   assert((await page.inputValue('#preparedWire'))==='');
   if(!success){
    assert(await page.isHidden('#router02BroadcastPanel'));
    assert(await page.isDisabled(download),mode);
    assert(await page.isDisabled(receipt),mode);
    assert.equal(await page.evaluate(()=>window.routerSigningListeners()),0,mode);
    continue;
   }
   assert.match(await page.textContent('#preparedStatus'),/签名和交易模板一致/);
   assert.equal(await page.isVisible('#router02BroadcastPanel'),enabled);
   assert(await page.isDisabled(send) && !await page.isChecked(consent));
   assert.equal((await page.evaluate(()=>window.routerWalletLog.reads)).filter(v=>v==='returnAmount').length,2);
   assert.equal((await page.evaluate(()=>window.routerWalletLog.reads)).filter(v=>v==='allowanceProof').length,2);
   if(mode==='invalidate'){
    await page.evaluate(()=>window.routerWalletChange());
    assert(await page.isDisabled(download));
    assert(await page.isDisabled(receipt));
    assert.equal(await page.evaluate(()=>window.routerSigningListeners()),0);
   }
  }
  const pack=await downloadReview(page,p,q,digest,wire);
  assert.equal(downloads,1);
  const [file]=await Promise.all([page.waitForEvent('download'),page.click(download)]);
  let downloaded;
  try{
   assert.equal(file.suggestedFilename(),'xone-router02-'+digest+'.txt');
   downloaded=await readFile(await file.path(),'utf8');
   assert(downloaded===wire && ethers.utils.keccak256(downloaded)===digest);
  }finally{await file.delete();}
  assert(downloads===2 && await page.isDisabled(download) && await page.isDisabled('#walletSubmit'));
  assert.equal(await page.evaluate(()=>window.routerSigningListeners()),0);
  assert.equal(sends,0);
  if(enabled){
   await checkBroadcastLayouts(page,pack);
   // A valid earlier signature must not bypass a bad funding proof at
   // broadcast. Require a fresh explicit approval after that rejection.
   mode='broadcast';
   const prepareSend=async()=>{
    wire=null;
    const before=verified;
    await page.check(trust);
    active=true;
    await page.click(sign);
    await page.waitForFunction(sel=>!document.querySelector(sel).disabled,consent);
    active=false;
    assert(verified===before+1 && wire===downloaded && !fault);
    assert(await page.isDisabled(send) && !await page.isChecked(consent));
    await page.check(consent);
    assert.equal(sends,0);
   };
   await prepareSend();
   await page.evaluate(()=>{window.rejectBroadcastProof=true;});
   await page.click(send);
   await page.waitForFunction(()=>document.querySelector('#router02BroadcastPanel').hidden);
   assert.match(await page.textContent('#preparedStatus'),/广播未确认/);
   assert.equal(await page.evaluate(()=>window.rejectedProofs),1);
   assert(!fault && sends===0 && !captured);
   rejected.push('broadcastProof');
   await page.evaluate(()=>{window.rejectBroadcastProof=false;});
   await prepareSend();
   await page.locator(send+':enabled').evaluate(button=>{button.click();button.click();});
   isolatedSend=q.kind==='EXACT_IN'?'SUBMITTED':'UNKNOWN';
   await page.waitForFunction(()=>document.querySelector('#router02BroadcastPanel').hidden);
   const status=await page.textContent('#preparedStatus');
   assert(!fault && sends===1 && captured===downloaded);
   assert(status.includes(isolatedSend) && status.includes(digest));
   assert.equal(await page.textContent('#router02ReceiptDigest'),pack.digest);
   assert.equal(await page.evaluate(()=>window.routerSigningLog.filter(m=>m==='eth_signTransaction').length),3);
   assert(await page.isDisabled(download) && downloads===2);
   assert(!(await page.evaluate(()=>JSON.stringify([localStorage,sessionStorage]))).includes(wire.slice(2)));
  }
  await page.click('#preparedVerify summary');
  let settlement;
  if(localSettlement===true){
   wire=null;
   try{
    const {settleRouter02}=await import('./router02-settle-vm.mjs');
    // Sign a separate zero-value self-transfer inside the disposable test
    // provider. It never reaches the page or the reviewed swap's ledger.
    const alternate=await vm.request({method:'eth_signTransaction',params:[{...tx,to:tx.from,data:'0x',value:'0x0'}]});
    settlement=await settleRouter02(q,p,enabled?captured:downloaded,digest,alternate,
      state=>reviewSettlement(page,pack,p,q,digest,state,isolatedSend));
   }catch(error){
    // Provider errors may embed the complete signed transaction.
    const locations=String(error?.stack).match(/(?:router02-[a-z-]+\.m?js|evm-block-(?:roots|transactions)\.js):\d+:\d+/g)??[];
    throw Error('Isolated Router02 settlement failed '+locations.slice(0,6).join(' '));
   }finally{downloaded=null;}
  }
  return {rejected,settlement,result:{transactionHash:digest,preparationHash:p.preparationHash,
   verified,downloads,packageSha256:pack.digest,initialAccountEventAccepted:true,accountChangeInvalidated:true,submitted:false,isolatedSend}};
 }finally{
  active=false;
  wire=null;
  captured=null;
  page.off('download',onDownload);
  await page.unroute('**/verify-evm',verify);
  await vm.disconnect();
 }
}
