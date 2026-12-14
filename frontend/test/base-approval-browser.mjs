// Real quotation and funding responses, an isolated read-only wallet, and
// no registration, signature or broadcast endpoint.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {isDeepStrictEqual} from 'node:util';
import {encodeTransactionTemplate,parseQuoteResponse} from '../src/model.js';
import {validateApprovalPackage} from '../src/evm-approval-receipt.js';
import {baseApprovalFixture} from './base-approval-fixture.mjs';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18494';
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
const downloads=[];

async function exercise(config,fault=''){
  const {quote,build,request,options,provider,now}=await baseApprovalFixture(config);
  const {kind,...fields}=request;
  const page=await browser.newPage({serviceWorkers:'block'});
  page.setDefaultTimeout(8000);
  const unexpected=[],files=[],walletCalls=[];
  const steps=[['GET','/v1/quote-options',null,options],['POST','/v1/quotes',{...fields,mode:kind},quote],
    ['POST','/v1/quotes/'+quote.quoteId+'/build',{checkBaseFunding:true},build]];
  if(fault==='spender')build.callerApproval.spender=fields.caller;
  if(fault==='balance'){
    // Keep the funding report internally consistent to exercise the
    // low-balance message separately from the malformed-spender rejection.
    Object.assign(build.callerBalance,{observedBalance:'0',status:'INSUFFICIENT'});
    build.blockers.splice(-1,0,'CALLER_BALANCE_REQUIRED');
    delete build.buildHash;
    build.buildHash=createHash('sha256').update(encodeTransactionTemplate(build)).digest('hex');
  }
  try{
    await page.clock.setFixedTime(new Date(now));
    page.on('download',file=>files.push(file));
    page.on('pageerror',error=>unexpected.push(error.message));
    await page.route('**/*',async route=>{
      const req=route.request(),url=new URL(req.url()),path=url.pathname;
      if(url.origin===origin && req.method()==='GET'){
        if(path==='/favicon.ico')return route.fulfill({status:204});
        if(path==='/' || /^\/src\/[\w-]+\.(js|css)$/.test(path))
          return route.fulfill({path:fileURLToPath(new URL('..'+(path==='/'?'/index.html':path),import.meta.url))});
      }
      const [method,endpoint,body,result]=steps[0]??[];
      if(url.origin===origin && !url.search && path===endpoint && req.method()===method &&
        (method==='GET'||isDeepStrictEqual(req.postDataJSON(),body))){
        steps.shift();
        return route.fulfill({contentType:'application/json',body:encodeTransactionTemplate(result)});
      }
      unexpected.push(path);
      return route.abort();
    });
    await page.exposeFunction('readBase',async req=>{
      walletCalls.push(req.method);
      if(!/^eth_(get\w+|chainId|accounts|requestAccounts|call)$/.test(req.method)){
        unexpected.push(req.method);
        throw Error('Unexpected wallet action');
      }
      // Playwright drops custom Error fields, including the JSON-RPC code.
      try{return {result:await provider.request(req)};}
      catch(error){
        if(error.code===-32000)return {error:{code:error.code,message:error.message}};
        throw error;
      }
    });
    await page.addInitScript(()=>{
      const events=new Map();
      window.ethereum={request:async req=>{
          const {result,error}=await window.readBase(req);
          if(error)throw Object.assign(Error(error.message),{code:error.code});
          return result;
        },
        on:(name,fn)=>events.set(name,fn),removeListener:name=>events.delete(name),
        emit:name=>events.get(name)?.([])};
    });
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    for(const id of ['chainKey','sellToken','buyToken'])await page.selectOption('#'+id,fields[id]);
    await page.selectOption('#quoteKind',kind);
    await page.selectOption('#quoteVerification',fields.verification);
    await page.fill('#amount',kind==='EXACT_IN'?fields.sellAmount:fields.buyAmount);
    if(kind==='EXACT_OUT')await page.fill('#maxSell',fields.maxSellAmount);
    await page.fill('#slippageBps',String(fields.slippageBps));
    await page.fill('#maxHops',String(fields.constraints.maxHops));
    for(const id of ['caller','recipient'])await page.fill('#'+id,fields[id]);
    await page.click('#baseApprovalQuote');
    await page.waitForFunction(()=>!document.querySelector('#baseApprovalQuote').disabled);
    assert.deepEqual(unexpected,[]);
    assert.equal(steps.length,0);
    assert.equal(walletCalls.length,0);
    assert(await page.isDisabled('#downloadButton'));
    assert(await page.isDisabled('#evmRegSign'));
    if(config.allowance==='sufficient' || fault==='spender' || fault==='balance'){
      assert(await page.isHidden('#evmApprovalPanel'));
      if(!fault)assert.match(await page.textContent('#preparation'),/授权额度充足/);
      if(fault==='balance')assert.match(await page.textContent('#preparation'),/卖币余额不足/);
      return;
    }
    await page.click('#evmApprovalCheck');
    await page.locator('#evmApprovalConsent:enabled').waitFor();
    assert(walletCalls.includes('eth_getProof') && walletCalls.includes('eth_call'));
    assert(await page.isDisabled('#evmApprovalDownload'));
    await page.check('#evmApprovalConsent');
    assert(await page.isEnabled('#evmApprovalDownload'));
    if(fault==='account')await page.evaluate(()=>window.ethereum.emit('accountsChanged'));
    else if(fault==='form')await page.fill('#recipient',fields.caller);
    else if(fault==='changed' || fault==='expiry'){
      provider.changed=fault==='changed';
      if(fault==='expiry')await page.locator('#evmApprovalDownload').evaluate((button,end)=>{
        button.addEventListener('click',()=>{Date.now=()=>end;},{capture:true,once:true});
      },quote.validity.expiresAtMs+1000);
      await page.click('#evmApprovalDownload');
    }else{
      const file=page.waitForEvent('download');
      await page.click('#evmApprovalDownload');
      const pkg=validateApprovalPackage(parseQuoteResponse(await readFile(await (await file).path(),'utf8')));
      assert.equal(pkg.token,fields.sellToken);
      assert.equal(pkg.owner,fields.caller);
      assert.equal(pkg.quoteId,quote.quoteId);
      assert.equal(pkg.spender,build.transaction.to);
      assert.equal(pkg.requiredInput,build.binding.max_input);
      assert.equal(pkg.observedAllowance,config.allowance);
      assert.equal(pkg.amount,config.allowance==='0'?build.binding.max_input:'0');
      assert.equal(pkg.executionAdapterVersion,build.executionAdapterVersion);
      downloads.push(pkg);
    }
    await page.locator('#evmApprovalPanel').waitFor({state:'hidden'});
    assert.equal(files.length,fault?0:1);
    assert.deepEqual(unexpected,[]);
  }catch(error){
    console.error(config,fault,unexpected,steps.length,await page.textContent('#preparation'),
      await page.textContent('#evmApprovalStatus'));
    throw error;
  }finally{await page.close();}
}

try{
  for(const slip of [true,false])for(const exactOut of [false,true])for(const reverse of [false,true])
    for(const allowance of ['0','1'])await exercise({slip,exactOut,reverse,allowance});
  await exercise({allowance:'sufficient'});
  for(const fault of ['spender','balance','account','form','changed','expiry'])await exercise({allowance:'0'},fault);
  assert.equal(downloads.length,16);
  await writeFile(join(process.env.XONE_BASE_APPROVAL_DIR,'downloads.json'),encodeTransactionTemplate(downloads));
  console.log('Base authorization browser verified 16 unsigned downloads, sufficient funding and 6 rejection cases.');
}finally{await browser.close();}
