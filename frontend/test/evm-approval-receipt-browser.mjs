import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {approval,ledger} from './evm-approval-receipt-fixture.mjs';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18484';
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try{
  const page=await browser.newPage({locale:'zh-CN',serviceWorkers:'block'});
  page.setDefaultTimeout(8000);
  const pkg=approval(),node=ledger(pkg),unexpected=[];
  page.on('pageerror',()=>unexpected.push('pageerror'));
  await page.route('**/*',route=>{
    const req=route.request(),{origin:host,pathname:path}=new URL(req.url());
    if(req.method()==='GET' && host===origin){
      if(path==='/favicon.ico')return route.fulfill({status:204});
      if(path==='/'||/^\/src\/[\w-]+\.(?:js|css)$/.test(path))
        return route.fulfill({path:fileURLToPath(new URL('..'+(path==='/'?'/index.html':path),import.meta.url))});
      if(path==='/v1/quote-options')return route.fulfill({json:{chains:[{chainKey:'evm:56',ready:true,pools:[],
        tokens:[pkg.token,pkg.spender]}],limits:{maxHops:1}}});
    }
    unexpected.push(req.method());
    return route.abort();
  });
  await page.exposeFunction('readWallet',async request=>{
    try{return {value:await node.request(request)};}
    catch(error){
      if(error.code!==-32000)unexpected.push(request.method);
      return {unknown:true};
    }
  });
  await page.addInitScript(()=>{
    window.ethereum={on(){},removeListener(){},async request(req){
      const reply=await window.readWallet(req);
      if(reply.unknown)throw Object.assign(Error('unknown block'),{code:-32000});
      return reply.value;
    }};
  });
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  const field=name=>page.locator('#evmApprovalReceipt'+name);
  const upload=json=>field('File').setInputFiles({name:'approval.json',mimeType:'application/json',
    buffer:Buffer.from(JSON.stringify(json))});
  await page.click('#evmApprovalReceipt summary');
  await upload({...pkg,signed:true});
  await field('Status').filter({hasText:'核账未通过'}).waitFor();
  assert(await field('Check').isDisabled());
  await upload(pkg);
  await field('Terms').filter({hasText:pkg.spender}).waitFor();
  await field('Hash').fill(node.hash);
  assert(pkg.expiresAtMs<Date.now() && await field('Check').isDisabled());
  assert.deepEqual(node.reads,[]);
  for(const [mode,status,canonical='original'] of [['absent','UNSEEN'],['pending','PENDING'],['mined','SUCCESS'],
    ['absent','UNSEEN'],['absent','核账未通过','missing'],['absent','REORGED','replaced']]){
    node.mode=mode;
    node.canonical=canonical;
    assert(!await field('Consent').isChecked());
    await field('Consent').check();
    await field('Check').click();
    await field('Status').filter({hasText:status}).waitFor();
    assert(await field('Check').isDisabled());
  }
  await field('Clear').click();
  assert.equal(await field('Hash').inputValue(),'');
  assert.equal(await field('Terms').textContent(),'');
  assert.deepEqual([...node.unexpected,...unexpected],[]);
  console.log('Expired authorization package: invalid import rejected, explicit reads, pending, inclusion and reorg passed.');
}finally{await browser.close();}
