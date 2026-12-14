// Real quotation, funding and fee responses, an isolated read-only wallet, and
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

function rehash(build){
  delete build.buildHash;
  build.buildHash=createHash('sha256').update(encodeTransactionTemplate(build)).digest('hex');
}

async function exercise(config,fault='',reviewFees=true){
  const {quote,build,request,options,provider,now,feesRequest,feesBuild}=await baseApprovalFixture(config);
  const {kind,...fields}=request;
  const sufficient=config.allowance==='sufficient';
  const endpoint='/v1/quotes/'+quote.quoteId+'/build';
  const page=await browser.newPage({serviceWorkers:'block'});
  page.setDefaultTimeout(8000);
  const unexpected=[],files=[],walletCalls=[];
  const steps=[['GET','/v1/quote-options',null,options],['POST','/v1/quotes',{...fields,mode:kind},quote],
    ['POST',endpoint,{checkBaseFunding:true},build]];
  if(reviewFees && sufficient && !['fundingEdit','fundingExpiry'].includes(fault)){
    assert.deepEqual(feesBuild.binding,build.binding);
    assert.equal(feesBuild.executionAdapterVersion,build.executionAdapterVersion);
    assert.equal(feesBuild.quoteId,quote.quoteId);
    steps.push(['POST',endpoint,feesRequest,feesBuild]);
  }
  if(fault==='spender')build.callerApproval.spender=fields.caller;
  if(fault==='balance'){
    // Keep the funding report internally consistent to exercise the
    // low-balance message separately from the malformed-spender rejection.
    Object.assign(build.callerBalance,{observedBalance:'0',status:'INSUFFICIENT'});
    build.blockers.splice(-1,0,'CALLER_BALANCE_REQUIRED');
    rehash(build);
  }
  // These still look sufficient to the standalone fee preview. They must
  // match the preceding funding response from the same block as well.
  if(fault==='binding'){
    feesBuild.binding.binding_hash=feesBuild.bindingHash=feesBuild.callerApproval.bindingHash='2'.repeat(64);
    rehash(feesBuild);
  }
  if(fault==='allowance'){
    feesBuild.callerApproval.observedAllowance=String(BigInt(build.callerApproval.observedAllowance)+1n);
    rehash(feesBuild);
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
    if(reviewFees){
      const fees=feesRequest?.checkBaseFees??{gasLimit:'600000',maxFeePerGas:'7',maxPriorityFeePerGas:'5'};
      await page.click('#evmRegistration summary');
      await page.fill('#evmRegGas',fees.gasLimit);
      await page.fill('#evmRegMaxFee',fees.maxFeePerGas);
      await page.fill('#evmRegPriority',fees.maxPriorityFeePerGas);
      if(fault.endsWith('Edit') || fault.endsWith('Expiry')){
        // Interleave the change after the HTTP response arrives, before
        // the app consumes its body. Aborting fetch alone cannot save it.
        await page.evaluate(({fault,end})=>{
          const text=Response.prototype.text;
          let builds=0;
          Response.prototype.text=async function(){
            const raw=await text.call(this);
            if(this.url.endsWith('/build') && ++builds===(fault.startsWith('fees')?2:1)){
              if(fault.endsWith('Expiry'))Date.now=()=>end;
              else{
                const field=document.querySelector('#evmRegPriority');
                field.value='4';
                field.dispatchEvent(new Event('input',{bubbles:true}));
              }
            }
            return raw;
          };
        },{fault,end:quote.validity.expiresAtMs+1000});
      }
    }
    await page.click(reviewFees?'#evmRegFetch':'#baseApprovalQuote');
    await page.waitForFunction(()=>!document.querySelector('#baseApprovalQuote').disabled &&
      !document.querySelector('#evmRegFetch').disabled);
    assert.deepEqual(unexpected,[]);
    assert.equal(steps.length,0);
    assert.equal(walletCalls.length,0);
    assert(await page.isDisabled('#downloadButton'));
    assert(await page.isDisabled('#evmRegSign'));
    assert(await page.isDisabled('#evmRegVerify'));
    const status=await page.textContent('#evmRegStatus');
    const preview=await page.textContent('#evmRegPreview');
    if(reviewFees && sufficient && !fault){
      assert(await page.isHidden('#evmApprovalPanel'));
      assert.equal(await page.inputValue('#evmRegQuote'),quote.quoteId);
      for(const part of ['已对照当前交易报价',build.transaction.to,fields.recipient,build.executionAdapterVersion,
        quote.snapshotRef.block.hash,'预估网络费 '+feesBuild.opFees.estimate.totalFee+' wei'])assert(preview.includes(part));
      const file=page.waitForEvent('download');
      await page.click('#evmRegDownload');
      assert.equal(await readFile(await (await file).path(),'utf8'),feesBuild.opFees.estimate.unsignedTransaction);
      assert.deepEqual(walletCalls,[]);
      assert.deepEqual(unexpected,[]);
      return;
    }
    assert.equal(preview,'');
    assert(await page.isDisabled('#evmRegDownload'));
    if(sufficient || fault==='spender' || fault==='balance'){
      assert(await page.isHidden('#evmApprovalPanel'));
      if(!fault)assert.match(await page.textContent('#preparation'),/授权额度充足/);
      if(fault==='balance')assert.match(status,/余额不足/);
      if(['spender','binding','allowance'].includes(fault))assert.match(status,/不一致/);
      if(fault.endsWith('Expiry'))assert.match(status,/过期/);
      if(fault.endsWith('Edit')){
        assert.equal(await page.inputValue('#evmRegPriority'),'4');
        assert.equal(status,'');
      }
      assert.equal(files.length,0);
      return;
    }
    if(reviewFees)assert.match(status,/授权不足/);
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
      if(reviewFees)downloads.push(pkg);
    }
    await page.locator('#evmApprovalPanel').waitFor({state:'hidden'});
    assert.equal(files.length,fault?0:1);
    assert.deepEqual(unexpected,[]);
  }catch(error){
    console.error(config,fault,unexpected,steps.length,await page.textContent('#preparation'),
      await page.textContent('#evmApprovalStatus'),await page.textContent('#evmRegStatus'));
    throw error;
  }finally{await page.close();}
}

try{
  for(const slip of [true,false])for(const exactOut of [false,true])for(const reverse of [false,true])
    for(const allowance of ['0','1','sufficient'])await exercise({slip,exactOut,reverse,allowance});
  await exercise({allowance:'sufficient'},'',false);
  await exercise({allowance:'0'},'',false);
  for(const fault of ['spender','balance','account','form','changed','expiry'])await exercise({allowance:'0'},fault);
  for(const fault of ['binding','allowance','fundingEdit','feesEdit','fundingExpiry','feesExpiry'])
    await exercise({allowance:'sufficient'},fault);
  assert.equal(downloads.length,16);
  await writeFile(join(process.env.XONE_BASE_APPROVAL_DIR,'downloads.json'),encodeTransactionTemplate(downloads));
  console.log('Base verified 16 approval and 8 unsigned swap downloads, 2 standalone checks and 12 rejection cases.');
}finally{await browser.close();}
