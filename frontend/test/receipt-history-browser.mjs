/** Real playground, controlled Router responses. All browser traffic stays intercepted. */
import assert from 'node:assert/strict';
import {mkdir,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {hash} from './build-fixture.js';
import {expiryFixture} from './expiry-fixture.js';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const frontend=fileURLToPath(new URL('../',import.meta.url));
const output=process.env.XONE_BROWSER_OUTPUT||path.join(frontend,'../integration/artifacts/local/receipt-history-browser');
await mkdir(output,{recursive:true});
const origin='http://127.0.0.1:18471';
const chainKey='solana:mainnet-beta';
const tracked='/v1/transactions/solana/tracked';
const token='fixture-history-admin';
const signature=i=>'1'.repeat(63)+String(i);
function receipt(i,state='SUBMITTED') {
  const finalized=state==='FINALIZED';
  return {
    chainKey,signature:signature(i),quoteId:'xo-'+String(i).repeat(64),
    caller:'1'.repeat(32),recipient:'1'.repeat(31)+'2',
    sellToken:'So11111111111111111111111111111111111111112',
    buyToken:'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v',
    transactionSha256:'a'.repeat(64),preparationHash:'b'.repeat(64),evidenceHash:'c'.repeat(64),
    state,createdAtMs:1770000000000+i,updatedAtMs:1770000001000+i,
    confirmationStatus:finalized?'finalized':null,slot:finalized?123:null,
    settlement:finalized?{verified:true,actualInput:'1000',actualOutput:'971',feeLamports:'5000',transactionSha256:'a'.repeat(64)}:null,
    signed:true,sendAttempted:true,productionReady:false,error:null
  };
}
function paired(i) {
  const r=receipt(i,'FINALIZED');
  r.settlement.actualPersistentRentLamports='2039280';
  r.settlement.intermediateAccounts=[{address:'1'.repeat(31)+'3',mint:'1'.repeat(31)+'4',
    creditedTokenAmount:'7',rentDepositNative:'2039280'}];
  return {...r,witness:{slot:123,primaryFingerprint:'d'.repeat(64),
    witnessFingerprint:'e'.repeat(64),observationHash:'f'.repeat(64),
    ...(i===8?{block:{blockhash:'1'.repeat(31)+'2',previousBlockhash:'1'.repeat(31)+'3',
      parentSlot:121,signatureIndex:1,signatureCount:3,signaturesHash:'a'.repeat(64)}}:{})}};
}
function snapshot(body) {
  const items=body.after?[{receipt:receipt(7,'UNKNOWN')},{receipt:receipt(8)}]
    :[2,3,4,5,6].map(i=>({receipt:receipt(i)}));
  if(!body.activeOnly)items[0]={receipt:receipt(2,'FINALIZED')};
  if(!body.after)items[4].receipt=expiryFixture(receipt(6));
  if(body.refresh){
    items[0].error='RECEIPT_STALE_RPC';
    items[1].receipt=paired(8);
  }
  return {chainKey,items,nextAfter:body.after?null:signature(6),productionReady:false};
}
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
const history=[],reads=[],verifications=[],unexpected=[],errors=[];
let expiryReads=0;
try {
  const page=await browser.newPage({viewport:{width:1360,height:1080},locale:'zh-CN'});
  page.on('pageerror',e=>errors.push(e.message));
  await page.route('**/*',async route=>{
    const req=route.request();
    const url=new URL(req.url()),name=url.pathname;
    if(url.origin===origin){
      if(name==='/favicon.ico')return route.fulfill({status:204});
      if(['/', '/src/app.js','/src/model.js','/src/wallet.js','/src/styles.css'].includes(name)){
        return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
      }
      if(name==='/v1/quote-options'||name==='/alt/v1/quote-options'){
        return route.fulfill({json:{chains:[{chainKey:'evm:8453',ready:false,pools:[],tokens:[]}],limits:{maxHops:4}}});
      }
      if(name===tracked&&req.method()==='POST'){
        const body=req.postDataJSON();
        history.push({body,admin:req.headers().authorization==='Bearer '+token});
        return route.fulfill({json:snapshot(body)});
      }
      if(name==='/v1/transactions/'+signature(6)&&req.method()==='GET'){
        expiryReads++;
        const expired=expiryFixture(receipt(6));
        delete expired.error.expiryReview;
        return route.fulfill({json:expired});
      }
      if(name==='/v1/transactions/'+signature(7)&&req.method()==='GET'){
        if(url.search){
          verifications.push([url.search,req.headers().authorization==='Bearer '+token]);
          const result=paired(7),block=paired(8).witness.block;
          result.legacyObservationHash=result.witness.observationHash;
          result.witness.observationHash=hash(['xone-solana-receipt-witness/2',result.legacyObservationHash,block]);
          result.witness.block=block;
          if(verifications.length===1)block.parentSlot--;
          return route.fulfill({json:result});
        }
        reads.push(name);
        const result=paired(7);
        if(reads.length===2)result.witness.slot++;
        return route.fulfill({json:result});
      }
    }
    unexpected.push(req.method()+' '+name);
    await route.abort();
  });
  await page.addInitScript(({origin,token})=>{
    if(new URLSearchParams(location.search).has('blockedStorage')){
      sessionStorage.clear();
      const store=sessionStorage;
      window.savedKeys=()=>Object.keys(store);
      window.storageDenied=0;
      Object.defineProperty(window,'sessionStorage',{get(){
        window.storageDenied++;
        throw new DOMException('Session storage disabled','SecurityError');
      }});
      return;
    }
    sessionStorage.setItem('xone-api-token:'+origin,token);
  },{origin,token});
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  assert.equal(await page.inputValue('#chainKey'),'evm:8453');
  assert(await page.isDisabled('#receiptRefresh'));
  await page.click('#receiptHistory summary');
  assert.equal(await page.inputValue('#historyChain'),chainKey);
  assert.deepEqual(history,[]);
  const rows=page.locator('#historyItems .history-open');
  const first={chainKey,limit:5,activeOnly:true,refresh:false};
  async function load(id,body,count) {
    const index=history.length;
    const received=page.waitForResponse(r=>r.url()===origin+tracked);
    await page.click('#'+id);
    await received;
    await page.waitForFunction(n=>document.querySelectorAll('#historyItems .history-open').length===n,count);
    assert.deepEqual(history.slice(index),[{body,admin:true}]);
  }
  await load('historyLoad',first,5);
  assert(await page.isDisabled('#historyPrev'));
  const expiryText=/双源 RPC 过期复查.*主节点高度 81.*见证节点高度 83.*仍可复查/;
  assert.match(await page.locator('#historyItems li').last().innerText(),expiryText);
  await rows.last().click();
  assert.match(await page.innerText('#transactionReceipt'),expiryText);
  await page.click('#receiptRefresh');
  await page.locator('#transactionReceipt').filter({hasText:'保留上次结果'}).waitFor();
  assert.match(await page.innerText('#transactionReceipt'),expiryText);
  const second={...first,after:signature(6)};
  await load('historyNext',second,2);
  assert(await page.isDisabled('#historyNext'));
  await load('historyPrev',first,5);
  await load('historyNext',second,2);
  await load('historyRefresh',{...second,refresh:true},2);
  await page.waitForFunction(()=>document.querySelector('#historyItems li').textContent.includes('RECEIPT_STALE_RPC'));
  assert.match(await page.innerText('#historyStatus'),/1\s*笔刷新失败/);
  await rows.nth(1).click();
  assert.equal(await rows.nth(1).getAttribute('aria-pressed'),'true');
  const selected=page.locator('#transactionReceipt');
  const verify=page.locator('#receiptVerifyBlock');
  assert(await verify.isHidden());
  assert((await selected.innerText()).includes(signature(8)));
  assert((await selected.innerText()).includes('到账 971'));
  assert.match(await selected.innerText(),/中间账户 .*余额净增 7（不计入最终到账）.*留存租金 2039280 lamports/);
  assert.match(await selected.innerText(),/双源 RPC 核对一致/);
  assert.match(await selected.innerText(),/区块 1{31}2 · 父槽 121 · 签名位置 2\/3 · 未独立验证共识最终性/);
  assert.match(await page.locator('#historyItems li').nth(1).innerText(),/双源 RPC 核对一致/);
  await rows.first().click();
  assert((await selected.innerText()).includes(signature(7)));
  assert(!(await selected.innerText()).includes('到账 971'));
  assert.deepEqual(reads,[]);
  await page.click('#receiptRefresh');
  await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('到账 971'));
  const updated=await page.locator('#historyItems li').first().innerText();
  assert(updated.includes(signature(7))&&updated.includes('已最终确认'));
  assert.match(updated,/双源 RPC 核对一致/);
  assert.match(await selected.innerText(),/双源 RPC 核对一致/);
  assert(!updated.includes('RECEIPT_STALE_RPC'));
  assert.doesNotMatch(await page.innerText('#historyStatus'),/[1-9]\d*\s*笔刷新失败/);
  assert.equal(await rows.first().getAttribute('aria-pressed'),'true');
  assert.equal(await page.locator('#historyItems [aria-pressed=true]').count(),1);
  await rows.first().click();
  assert((await selected.innerText()).includes('到账 971'));
  assert.equal(reads.length,1);
  assert(await page.isDisabled('#walletSubmit'));
  for(const [name,width,height] of [['desktop',1360,1080],['mobile',390,844]]){
    await page.setViewportSize({width,height});
    assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
    await page.locator('.receipt-panel:has(#receiptHistory)').screenshot({path:path.join(output,name+'.png')});
  }
  await page.click('#receiptRefresh');
  await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('保留上次结果'));
  assert.match(await selected.innerText(),/到账 971.*双源 RPC 核对一致/);
  assert.equal(await page.locator('#historyItems li').first().innerText(),updated);
  assert.deepEqual(verifications,[]);
  assert(await verify.isVisible());
  await verify.click();
  await page.waitForFunction(()=>!document.querySelector('#receiptVerifyBlock').disabled);
  assert.match(await selected.innerText(),/保留上次结果.*到账 971/);
  assert.equal(await page.locator('#historyItems li').first().innerText(),updated);
  await verify.click();
  await verify.waitFor({state:'hidden'});
  assert.match(await selected.innerText(),/到账 971.*父槽 121 · 签名位置 2\/3/);
  assert.match(await page.locator('#historyItems li').first().innerText(),/父槽 121/);
  await page.click('#receiptRefresh');
  await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('保留上次结果'));
  assert.match(await selected.innerText(),/保留上次结果.*父槽 121/);
  assert(await verify.isHidden());
  await page.check('#historyAll');
  assert.equal(await rows.count(),0);
  const all={...first,activeOnly:false};
  await load('historyLoad',all,5);
  await rows.first().click();
  assert((await selected.innerText()).includes(signature(2)));
  assert((await selected.innerText()).includes('已最终确认'));
  assert.match(await selected.innerText(),/单源 RPC/);
  assert(await verify.isHidden());
  assert.match(await page.locator('#historyItems li').first().innerText(),/单源 RPC/);

  // Delay consumption after the response is buffered. Even aborting the
  // transport cannot remove the need to check the active Router and token.
  for(const [field,value] of [['apiToken','fixture-replacement'],['apiBase',origin+'/alt']]){
    await page.evaluate(tracked=>{
      const original=window.fetch;
      window.historyDelayed=false;
      window.fetch=async(...args)=>{
        const response=await original(...args);
        if(new URL(response.url).pathname===tracked){
          const text=await response.text();
          window.fetch=original;
          window.historyDelayed=true;
          await new Promise(resolve=>{window.releaseHistory=resolve;});
          return new Response(text,{headers:{'Content-Type':'application/json'}});
        }
        return response;
      };
    },tracked);
    await page.click('#historyLoad');
    await page.waitForFunction(()=>window.historyDelayed);
    const metadata=page.waitForResponse(r=>r.url().endsWith('/v1/quote-options'));
    await page.fill('#'+field,value);
    await page.dispatchEvent('#'+field,'change');
    await metadata;
    await page.evaluate(async()=>{
      window.releaseHistory();
      await new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)));
    });
    assert.equal(await rows.count(),0);
    assert(!(await selected.innerText()).includes(signature(2)));
    assert(await page.isDisabled('#receiptRefresh'));
  }
  assert(!await page.evaluate(token=>document.body.innerText.includes(token)||location.href.includes(token)||
    Object.keys(sessionStorage).some(key=>key.startsWith('xone-last-transaction:')),token));
  await page.goto(origin+'/?blockedStorage=1&api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.locator('#receiptRecovery').filter({hasText:'会话存储不可用'}).waitFor();
  assert(await page.isDisabled('#receiptRefresh'));
  await page.uncheck('#autoRefresh');
  assert.equal(await page.inputValue('#apiToken'),'');
  await page.fill('#apiToken',token);
  await page.dispatchEvent('#apiToken','change');
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.click('#receiptHistory summary');
  await load('historyLoad',first,5);
  await rows.first().click();
  assert((await selected.innerText()).includes(signature(2)));
  assert(await page.evaluate(()=>window.storageDenied>0&&window.savedKeys().length===0));
  // Dispatch the refresh without moving focus, as a poll can also occur
  // while the administrator is still editing the Router address.
  await page.fill('#apiBase',origin+'/alt');
  const beforeChange=await page.evaluate(async()=>{
    const original=window.fetch;
    let requests=0;
    window.fetch=(...args)=>{requests++;return original(...args);};
    document.querySelector('#refreshButton').click();
    await new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)));
    window.fetch=original;
    return {requests,focus:document.activeElement.id};
  });
  assert.deepEqual(beforeChange,{requests:0,focus:'apiBase'});
  const switched=page.waitForResponse(r=>r.url()===origin+'/alt/v1/quote-options');
  await page.dispatchEvent('#apiBase','change');
  const router=await switched;
  assert.equal(await router.request().headerValue('authorization'),null);
  assert.equal(await page.inputValue('#apiToken'),'');
  assert.equal(await rows.count(),0);
  assert(await page.isDisabled('#receiptRefresh'));
  assert.deepEqual(unexpected,[]);
  assert.deepEqual(errors,[]);
  assert.equal(reads.length,3);
  assert.equal(expiryReads,1);
  assert.deepEqual(verifications,[['?verifyBlock=true',true],['?verifyBlock=true',true]]);
  const report={passed:true,controlledRouter:true,historyRequests:history.length,singleReads:reads.length+expiryReads,
    blockVerifications:verifications.length,broadcasts:0};
  await writeFile(path.join(output,'result.json'),JSON.stringify(report,null,2));
  console.log(JSON.stringify(report));
} finally {
  await browser.close();
}
