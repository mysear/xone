// Replay the recorded V3 local build API with the unmodified page. All network
// traffic is intercepted. The clock is confined to the recorded quote window.
import assert from 'node:assert/strict';
import {readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import path from 'node:path';
import {parseQuoteResponse} from '../src/model.js';
import {hash} from './build-fixture.js';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const frontend=fileURLToPath(new URL('../',import.meta.url));
const origin='http://127.0.0.1:18489';
const dir=path.resolve(process.argv[2]);
const load=file=>readFile(path.join(dir,file),'utf8');
const options=await load('quote-options.json');
const {rows}=JSON.parse(await load('report.json'));
assert.equal(rows.length,4);
const results=[];
const browser=await chromium.launch({channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try{
  for(const row of rows){
    const {prefix,buildHash}=row.build;
    assert.match(prefix,/^(split-)?(ZERO_FOR_ONE|ONE_FOR_ZERO)-EXACT_(IN|OUT)$/);
    const quote=await load(prefix+'-quote.json'),build=await load(prefix+'-build.json');
    const q=parseQuoteResponse(quote),template=parseQuoteResponse(build),b=q.executionBinding;
    const bad=structuredClone(template);
    bad.routeLimits[0].maxInput='0';
    delete bad.buildHash;
    bad.buildHash=hash(bad);
    const altered=JSON.stringify(bad,(_,value)=>typeof value==='bigint'?JSON.rawJSON(value.toString()):value);
    const page=await browser.newPage({acceptDownloads:true,viewport:{width:row.mode==='EXACT_OUT'?390:1360,height:960}});
    page.setDefaultTimeout(10000);
    await page.clock.setFixedTime(new Date(q.validity.expiresAtMs-5000));
    const unexpected=[],requests=[];
    let reply=build,metadata=options,pendingQuote;
    page.on('pageerror',error=>unexpected.push(error.message));
    await page.route('**/*',async route=>{
      const req=route.request(),url=new URL(req.url()),name=url.pathname;
      const json=body=>route.fulfill({contentType:'application/json',body});
      if(url.origin===origin && req.method()==='GET'){
        if(name==='/favicon.ico')return route.fulfill({status:204});
        if(['/', '/src/app.js','/src/model.js','/src/wallet.js','/src/keccak.js','/src/styles.css'].includes(name))
          return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
        if(name==='/v1/quote-options')return json(metadata);
      }
      if(url.origin===origin && req.method()==='POST'){
        if(name==='/v1/quotes'){
          requests.push(req.postDataJSON());
          if(pendingQuote) await pendingQuote;
          return json(quote);
        }
        if(name==='/v1/quotes/'+q.quoteId+'/build'){
          requests.push(req.postDataJSON());
          return json(reply);
        }
      }
      unexpected.push(req.method()+' '+name);
      return route.abort();
    });
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    await page.selectOption('#sellToken',b.sellToken);
    await page.selectOption('#buyToken',b.buyToken);
    await page.selectOption('#quoteKind',q.kind);
    await page.fill('#amount',q.kind==='EXACT_OUT'?q.buyAmount:q.sellAmount);
    if(q.kind==='EXACT_OUT') await page.fill('#maxSell',String(BigInt(q.buyAmount)*11n/10n));
    await page.fill('#caller',b.caller);
    await page.fill('#recipient',b.recipient);
    assert(!await page.isChecked('#v3LocalTemplate'));
    await page.check('#v3LocalTemplate');
    assert(await page.isHidden('#evmFeeOptions'));
    const prepare=async()=>{
      await page.click('#prepareButton');
      await page.waitForFunction(()=>!document.querySelector('#prepareButton').disabled);
      return page.textContent('#preparation');
    };
    const status=await prepare();
    assert.match(status,/V3 本地模拟通过/);
    assert.match(status,/未签名、未广播/);
    const downloaded=page.waitForEvent('download');
    await page.click('#downloadButton');
    const file=await downloaded;
    assert.equal(file.suggestedFilename(),'xone-template-'+q.quoteId+'.json');
    assert.deepEqual(parseQuoteResponse(await readFile(await file.path(),'utf8')),template);
    await file.delete();
    reply=altered;
    assert.match(await prepare(),/交易模板与当前报价不一致/);
    assert(await page.isDisabled('#downloadButton'));
    assert.equal(requests.length,4);
    for(let i=0;i<4;i+=2){
      assert.equal(requests[i].mode,q.kind);
      assert.equal(requests[i].caller,b.caller);
      assert.equal(requests[i].recipient,b.recipient);
      assert.deepEqual(requests[i+1],{checkV3LocalSimulation:true});
    }
    // A metadata refresh may revoke execution while an indicative quote is
    // still pending, even when the pool snapshot and view ID are unchanged.
    const revoked=parseQuoteResponse(options);
    for(const pool of revoked.chains.find(c=>c.chainKey===q.chainKey).pools) delete pool.execution.v3LocalBuild;
    metadata=JSON.stringify(revoked,(_,v)=>typeof v==='bigint'?JSON.rawJSON(v.toString()):v);
    const gate=Promise.withResolvers();
    pendingQuote=gate.promise;
    const started=page.waitForRequest(origin+'/v1/quotes');
    await page.click('#prepareButton');
    const inFlight=await started;
    const aborted=page.waitForEvent('requestfailed',req=>req===inFlight);
    try{
      await page.click('#refreshButton');
      await aborted;
    }finally{gate.resolve();}
    await page.waitForSelector('#v3LocalTemplate',{state:'hidden'});
    assert(!await page.isChecked('#v3LocalTemplate'));
    assert(await page.isVisible('#evmFeeOptions'));
    assert(await page.isDisabled('#downloadButton'));
    assert(await page.isEnabled('#prepareButton'));
    assert.equal(requests.length,5);
    assert.deepEqual(unexpected,[]);
    results.push({prefix,buildHash,downloadMatched:true,invalidated:true,revocationAborted:true});
    await page.close();
  }
  const report={passed:true,intercepted:true,results};
  await writeFile(path.join(dir,'v3-browser.json'),JSON.stringify(report,null,2)+'\n');
  console.log(JSON.stringify(report));
}finally{await browser.close();}
