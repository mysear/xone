// Replay the preflight responses exported by both LFJ adapters.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {readdir,readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {encodeTransactionTemplate,parseQuoteResponse} from '../src/model.js';
import {lfjApprovalFixture} from './lfj-approval-fixture.mjs';
import {openApprovalPage} from './approval-browser-setup.mjs';

const dir=process.env.XONE_LFJ_PREFLIGHT_DIR;
const names=(await readdir(dir)).filter(name=>/^(single|mixed)-\d+\.json$/.test(name)).sort();
const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
const downloads=[];
const coverage=new Set();

async function exercise(sample,mode,fault=''){
  const build=structuredClone(sample[mode]);
  const {request,quote,options,fees,now,provider}=await lfjApprovalFixture({...sample,build});
  const {kind,...fields}=request;
  if(fault==='spender')build.callerApproval.spender=fields.caller;
  const steps=[['GET','/v1/quote-options',null,options],
    ['POST','/v1/quotes',{...fields,mode:kind},quote],
    ['POST','/v1/quotes/'+quote.quoteId+'/build',{checkLfjPreflight:fees},build]];
  const page=await browser.newPage({serviceWorkers:'block'});
  page.setDefaultTimeout(8000);
  try{
    const {unexpected,files,walletCalls}=await openApprovalPage(page,{request,now,provider,steps});
    await page.click('#evmRegistration summary');
    await page.selectOption('#evmRegChain',fields.chainKey);
    await page.fill('#evmRegGas',fees.gasLimit);
    await page.fill('#evmRegMaxFee',fees.maxFeePerGas);
    await page.fill('#evmRegPriority',fees.maxPriorityFeePerGas);
    if(fault==='edit' || fault==='expired'){
      await page.evaluate(({fault,end})=>{
        const text=Response.prototype.text;
        Response.prototype.text=async function(){
          const raw=await text.call(this);
          if(this.url.endsWith('/build')){
            if(fault==='expired')Date.now=()=>end;
            else{
              const gas=document.querySelector('#evmRegGas');
              gas.value='21000';
              gas.dispatchEvent(new Event('input',{bubbles:true}));
            }
          }
          return raw;
        };
      },{fault,end:quote.validity.expiresAtMs+1000});
    }
    await page.click('#evmRegFetch');
    await page.waitForFunction(()=>!document.querySelector('#evmRegFetch').disabled);
    assert.deepEqual(unexpected,[]);
    assert.equal(steps.length,0);
    assert.deepEqual(walletCalls,[]);
    for(const id of ['evmRegSign','evmRegVerify','downloadButton'])assert(await page.isDisabled('#'+id));
    const status=await page.textContent('#evmRegStatus');
    if(mode==='build' && !fault){
      assert(await page.isHidden('#evmApprovalPanel'));
      assert.match(await page.textContent('#evmRegPreview'),/已对照当前交易报价/);
      const file=page.waitForEvent('download');
      await page.click('#evmRegDownload');
      assert.equal(await readFile(await (await file).path(),'utf8'),build.lfjFees.unsignedTransaction);
      assert.deepEqual(walletCalls,[]);
      assert.deepEqual(unexpected,[]);
      return;
    }
    assert(await page.isDisabled('#evmRegDownload'));
    assert.equal(await page.textContent('#evmRegPreview'),'');
    if(mode==='shortBalance' || ['spender','edit','expired'].includes(fault)){
      assert(await page.isHidden('#evmApprovalPanel'));
      assert.equal(files.length,0);
      if(mode==='shortBalance')assert.match(status,/余额不足/);
      if(fault==='spender')assert.match(status,/无法确认/);
      if(fault==='expired')assert.match(status,/过期/);
      if(fault==='edit')assert.equal(await page.inputValue('#evmRegGas'),'21000');
      return;
    }
    assert.match(status,/授权不足/);
    assert(await page.isVisible('#evmApprovalLfjNotice'));
    await page.click('#evmApprovalCheck');
    await page.locator('#evmApprovalConsent:enabled').waitFor();
    assert(walletCalls.includes('eth_getCode') && walletCalls.includes('eth_call'));
    assert(await page.isDisabled('#evmApprovalDownload'));
    await page.check('#evmApprovalConsent');
    assert(await page.isEnabled('#evmApprovalDownload'));
    if(fault==='account')await page.evaluate(()=>window.ethereum.emit('accountsChanged'));
    else if(fault==='form')await page.fill('#evmRegGas','21000');
    else if(fault==='changed'){
      provider.changed=true;
      await page.click('#evmApprovalDownload');
    }else{
      const file=page.waitForEvent('download');
      await page.click('#evmApprovalDownload');
      const pkg=parseQuoteResponse(await readFile(await (await file).path(),'utf8'));
      assert.equal(pkg.authority,'WALLET_RPC_OBSERVATION');
      assert.equal(pkg.owner,fields.caller);
      assert.equal(pkg.spender,build.transaction.to);
      assert.equal(pkg.token,fields.sellToken);
      assert.equal(pkg.quoteId,quote.quoteId);
      assert.equal(pkg.executionAdapterVersion,build.executionAdapterVersion);
      assert.equal(pkg.observedAllowance,build.callerApproval.observedAllowance);
      assert.equal(pkg.requiredInput,build.binding.max_input);
      assert.equal(pkg.amount,pkg.observedAllowance==='0'?build.binding.max_input:'0');
      downloads.push(pkg);
    }
    await page.locator('#evmApprovalPanel').waitFor({state:'hidden'});
    assert.equal(files.length,fault?0:1);
    assert.deepEqual(unexpected,[]);
  }catch(error){
    console.error(build.executionAdapterVersion,kind,mode,fault,steps.length,
      await page.textContent('#preparation'),await page.textContent('#evmRegStatus'),
      await page.textContent('#evmApprovalStatus'));
    throw error;
  }finally{await page.close();}
}

try{
  for(const name of names){
    const sample=parseQuoteResponse(await readFile(join(dir,name),'utf8'));
    const {request,build}=sample;
    coverage.add([build.executionAdapterVersion,request.sellToken,request.kind].join(':'));
    for(const mode of ['build','shortBalance','shortAllowance','zeroAllowance'])await exercise(sample,mode);
    if(name.endsWith('-0.json')){
      for(const fault of ['spender','edit','expired','account','form','changed'])
        await exercise(sample,'zeroAllowance',fault);
      for(const fault of ['edit','expired'])await exercise(sample,'build',fault);
    }
  }
  assert.equal(coverage.size,8);
  assert.equal(downloads.length,names.length*2);
  assert.equal(new Set(downloads.map(p=>p.token+':'+p.action)).size,8);
  await writeFile(join(dir,'downloads.json'),encodeTransactionTemplate(downloads));
  console.log('LFJ verified',names.length,'swap downloads and low balances,',downloads.length,'approval downloads.');
}finally{await browser.close();}
