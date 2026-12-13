// Use the real HTTP evidence exported by the local worker. No external RPC.
import assert from 'node:assert/strict';
import {mkdir,readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {parseQuoteResponse} from '../src/model.js';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const frontend=fileURLToPath(new URL('../',import.meta.url));
const origin='http://127.0.0.1:18479';
const cases=[];
for(const header of [false,true]){
  const name=header?'pancake-header.json':'pancake-proof.json';
  const rows=parseQuoteResponse(await readFile(path.join(process.env.XONE_PANCAKE_PREP_DIR,name),'utf8'));
  assert.equal(rows.length,4);
  cases.push(...rows.map(row=>({...row,header})));
}
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
const errors=[],results=[];
try{
  for(const {chain,request,quote,prepared,evidence,header} of cases){
    const page=await browser.newPage({viewport:{width:390,height:844},locale:'zh-CN'});
    page.setDefaultTimeout(8000);
    page.on('pageerror',error=>errors.push(error.message));
    await page.clock.setFixedTime(new Date(quote.validity.expiresAtMs-2500));
    const base='/v1/quotes/'+quote.quoteId;
    const target=base+'/preparations/'+prepared.preparationHash+'/simulate-evm';
    const {sourceAccountProofs:proof,...plain}=evidence;
    const calls=[];
    let response=plain;
    const reply=(route,value)=>route.fulfill({contentType:'application/json',
      body:JSON.stringify(value,(_,v)=>typeof v==='bigint'?JSON.rawJSON(v.toString()):v)});
    await page.route('**/*',async route=>{
      const req=route.request(),url=new URL(req.url()),name=url.pathname;
      if(url.origin===origin){
        if(name==='/favicon.ico')return route.fulfill({status:204});
        if(['/', '/src/app.js','/src/model.js','/src/wallet.js','/src/keccak.js','/src/styles.css'].includes(name))
          return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
        if(name==='/v1/quote-options') return reply(route,{chains:[chain],limits:{maxHops:1}});
        if(req.method()==='POST' && name==='/v1/quotes') return reply(route,quote);
        if(req.method()==='POST' && name===base+'/prepare-evm') return reply(route,prepared);
        if(req.method()==='POST' && name===target && req.headers().authorization==='Bearer local-admin'){
          calls.push(req.postData()===null?null:req.postDataJSON());
          return reply(route,await response);
        }
      }
      errors.push(req.method()+' '+name);
      return route.abort();
    });
    await page.addInitScript(origin=>sessionStorage.setItem('xone-api-token:'+origin,'local-admin'),origin);
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    const check=page.locator('#checkPancakeSourceState');
    const hash=page.locator('#checkPancakeSourceHeader');
    assert(await check.isHidden() && await hash.isHidden());
    await page.selectOption('#sellToken',request.sellToken);
    await page.selectOption('#buyToken',request.buyToken);
    await page.selectOption('#quoteKind',quote.kind);
    await page.fill('#amount',request.sellAmount??request.buyAmount);
    if(quote.kind==='EXACT_OUT') await page.fill('#maxSell',request.maxSellAmount);
    await page.fill('#caller',request.caller);
    await page.fill('#recipient',request.recipient);
    await page.click('#prepareButton');
    await check.waitFor();
    assert(!await check.isChecked());
    assert(await hash.isDisabled() && !await hash.isChecked());
    const status=page.locator('#preparation');
    const simulate=()=>page.click('#independentButton');
    await simulate();
    await status.filter({hasText:'未请求 RPC 状态证明'}).waitFor();
    await check.check();
    assert(await hash.isEnabled());
    const toggle=header?hash:check;
    if(header){
      await hash.check();
      // Keep the same state root and counts but drop the requested header assurance.
      response={...plain,sourceAccountProofs:{...proof,
        authority:'RPC_OBSERVED_HEADER_STATE_ROOT',headerHashVerified:false}};
    }
    await simulate();
    await status.filter({hasText:'独立模拟失败'}).waitFor();
    // A response requested before a selection change cannot publish success.
    let release;
    response=new Promise(resolve=>{release=resolve;});
    const started=page.waitForRequest(origin+target);
    await simulate();
    await started;
    await toggle.uncheck();
    release(evidence);
    await toggle.check();
    assert.match(await status.textContent(),/证明选项已变化/);
    response=evidence;
    await simulate();
    await status.filter({hasText:header?'已核对报价区块头哈希，未验证共识和最终性':'未独立验证区块头'}).waitFor();
    const summary=await status.textContent();
    assert(summary.includes(proof.accounts+' 个账户和 '+proof.storageSlots+' 个存储槽'));
    assert(summary.includes('执行费 '+evidence.fees.evmFeeWei+' wei'));
    assert(summary.includes('生产资格未开放'));
    const wanted={checkPancakeSourceState:true};
    if(header) wanted.checkPancakeSourceHeader=true;
    assert.deepEqual(calls,[null,wanted,wanted,wanted]);
    await check.uncheck();
    assert(await hash.isDisabled() && !await hash.isChecked());
    assert.match(await status.textContent(),/证明选项已变化/);
    await check.check();
    await hash.check();
    await page.fill('#evmGasLimit','499999');
    assert(await check.isHidden() && !await check.isChecked());
    assert(await hash.isHidden() && !await hash.isChecked() && await hash.isDisabled());
    results.push({kind:quote.kind,forward:request.sellToken===chain.pools[0].token0,header,requests:calls.length});
    await page.close();
  }
  assert.deepEqual(errors,[]);
  const report=JSON.stringify({passed:true,intercepted:true,results});
  if(process.env.XONE_BROWSER_OUTPUT){
    await mkdir(process.env.XONE_BROWSER_OUTPUT,{recursive:true});
    await writeFile(path.join(process.env.XONE_BROWSER_OUTPUT,'proof-browser.json'),report);
  }
  console.log(report);
}finally{
  await browser.close();
}
