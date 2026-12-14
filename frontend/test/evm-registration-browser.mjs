/** Intercept every browser request. Only public synthetic fixtures are used. */
import assert from 'node:assert/strict';
import {mkdir,readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {isDeepStrictEqual} from 'node:util';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {hashes,registrationFixture} from './evm-registration-fixture.js';
import {keccak256} from '../src/keccak.js';
import {walletReads,walletRead} from './evm-wallet-rpc.js';
import {directObservation} from './evm-registration-flow.mjs';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const frontend=fileURLToPath(new URL('../',import.meta.url));
const output=process.env.XONE_BROWSER_OUTPUT||path.join(frontend,'../integration/artifacts/local/evm-registration-browser');
await mkdir(output,{recursive:true});
const origin='http://127.0.0.1:18473',token='fixture-registration-admin';
const base='evm:8453',avax='evm:43114';
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try {
  const page=await browser.newPage({viewport:{width:1360,height:1080},locale:'zh-CN'});
  page.setDefaultTimeout(10000);
  // The synthetic calldata deadline is the final second of 2099.
  await page.clock.install({time:new Date('2099-12-31T23:50:00Z')});
  let reply=null,requests=0,unexpected=0,errors=0;
  page.on('pageerror',()=>errors++);
  await page.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url()),name=url.pathname;
    if(url.origin===origin && !url.search && req.method()==='POST' && name===reply?.endpoint){
      const {body,json,status,hold}=reply;
      reply=null;
      requests++;
      if(hold)await hold;
      if(req.headers().authorization==='Bearer '+token && isDeepStrictEqual(req.postDataJSON(),body))
        return route.fulfill({json,status});
    }else if(url.origin===origin && req.method()==='GET'){
      if(name==='/favicon.ico')return route.fulfill({status:204});
      // Seed only the previous step's quote. Keep the preview, wallet and
      // consent handlers unchanged and exercise them through the real DOM.
      if(name==='/src/app.js'){
        const source=await readFile(path.join(frontend,name),'utf8');
        return route.fulfill({contentType:'application/javascript',
          body:source+'\nwindow.seedQuote=q=>{state.quote=q;};'});
      }
      if(['/', '/src/model.js','/src/wallet.js','/src/evm-wallet.js','/src/keccak.js','/src/evm-signer.js',
        '/src/registration-policy.js','/src/direct-v2-broadcast.js','/src/styles.css'].includes(name))
        return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
      if(name==='/v1/quote-options'||name==='/alt/v1/quote-options')
        return route.fulfill({json:{chains:[base,avax].map(chainKey=>({chainKey,ready:true,pools:[],
          tokens:['0x'+'8'.repeat(40),'0x'+'9'.repeat(40)]})),limits:{maxHops:4}}});
    }
    unexpected++;
    await route.abort();
  });
  await page.addInitScript(({origin,token})=>sessionStorage.setItem('xone-api-token:'+origin,token),{origin,token});
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  const field=name=>page.locator('#evmReg'+name);
  const panel=page.locator('#evmRegistration');
  await panel.locator('summary').click();
  async function action(f,button,body,json,status=200){
    const endpoint='/v1/quotes/'+f.quoteId+'/build';
    reply={endpoint,body,json,status};
    const received=page.waitForResponse(r=>r.url()===origin+endpoint && r.request().method()==='POST');
    await field(button).click();
    await received;
    assert(!reply && unexpected===0);
  }
  async function build(f,current=false){
    await field('Chain').selectOption(f.chainKey);
    await field('Quote').fill(f.quoteId);
    await field('Gas').fill(f.fees.gasLimit);
    await field('MaxFee').fill(f.fees.maxFeePerGas);
    await field('Priority').fill(f.fees.maxPriorityFeePerGas);
    assert(await field('Download').isDisabled());
    if(current)await field('Current').click();
    assert(await field('Sign').isDisabled());
    await action(f,'Build',{[f.chainKey===base?'checkBaseFees':'checkLfjLatest']:f.fees},f.result);
    await page.waitForFunction(()=>!document.querySelector('#evmRegDownload').disabled);
    assert((await field('Preview').innerText()).includes('预估网络费'));
    assert(await field('Verify').isDisabled());
    assert(!await field('Persist').isChecked());
    const download=page.waitForEvent('download');
    await field('Download').click();
    const file=await download;
    const chunks=[];
    for await(const chunk of await file.createReadStream())chunks.push(chunk);
    const fees=f.chainKey===base?f.result.opFees.estimate:f.result.lfjFees;
    assert(Buffer.concat(chunks).toString().trim()===fees.unsignedTransaction);
    await file.delete();
  }
  async function confirm(f,persist){
    await field('Hash').fill(f.transactionHash);
    await field('Wire').fill(f.signedTransaction);
    await field('Persist').setChecked(persist);
    assert(await field('Verify').isDisabled());
    await field('Trust').check();
    assert(await field('Verify').isEnabled());
  }
  async function cleared(){
    assert(await field('Verify').isDisabled());
    assert(await field('Download').isDisabled());
    assert(!await field('Trust').isChecked());
    assert(!await field('Wire').inputValue());
    assert(!await field('Hash').inputValue());
    assert(!await field('Preview').innerText());
  }
  async function verify(f,persist,denied=false,fromWallet=false){
    if(fromWallet){
      assert(await field('Hash').inputValue()===f.transactionHash);
      assert(await field('Wire').inputValue()===f.signedTransaction);
      assert(!await field('Trust').isChecked() && await field('Verify').isDisabled());
      await field('Persist').setChecked(persist);
      await field('Trust').check();
    }else await confirm(f,persist);
    const request={fees:f.fees,transactionHash:f.transactionHash,bindingHash:f.result.bindingHash,
      signedTransaction:f.signedTransaction,persistBinding:persist};
    const verified=structuredClone(f.verified);
    if(!persist)delete verified.signedEnvelope.bindingPersisted;
    await action(f,'Verify',{[f.chainKey===base?'checkBaseSigned':'checkLfjSigned']:request},
      denied?{error:f.signedTransaction}:verified,denied?403:200);
    await page.waitForFunction(denied=>{
      const text=document.querySelector('#evmRegStatus').textContent;
      return denied?/失败|拒绝|无权|未通过|权限|无法确认/.test(text):text.includes('核签通过');
    },denied);
    assert(!await field('Wire').inputValue());
    assert(!await field('Trust').isChecked());
    assert(await field('Verify').isDisabled());
    assert(await field('History').isVisible()===(!denied && persist));
    assert(await field('Receipt').isVisible()===(!denied && persist));
    assert(await field('BroadcastPanel').isHidden() && await field('Broadcast').isDisabled());
    if(!denied){
      const status=await field('Status').innerText();
      assert(status.includes('未广播') && status.includes(persist?'已登记':'未登记'));
    }
    assert(!await page.evaluate(value=>[location.href,document.documentElement.outerHTML,
      JSON.stringify(sessionStorage),JSON.stringify(localStorage)].some(text=>text.includes(value)),f.signedTransaction));
  }
  for(const [chain,width,name] of [[base,1360,'desktop'],[avax,390,'mobile']]){
    const f=registrationFixture(chain);
    await page.setViewportSize({width,height:950});
    await build(f);
    const before=requests;
    for(const bad of [{transactionHash:hashes[chain===base?avax:base]},
      {transactionHash:keccak256(f.foreign),signedTransaction:f.foreign}]){
      await confirm({...f,...bad},chain===avax);
      await field('Verify').click();
      await page.waitForFunction(()=>document.querySelector('#evmRegStatus').textContent.includes('与模板不符') &&
        !document.querySelector('#evmRegWire').value);
      assert.equal(requests,before);
      assert.equal(unexpected,0);
      assert(!await field('Wire').inputValue() && !await field('Trust').isChecked());
    }
    await verify(f,chain===avax);
    assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
    await panel.screenshot({path:path.join(output,name+'.png')});
    if(chain===avax){
      // No tracked-list request is accepted by this route. Responses must
      // match this registration even after a failed or delayed observation.
      const direct=revision=>directObservation(chain,f.quoteId,f.transactionHash,f.result.bindingHash,revision);
      const detail=page.locator('#evmHistoryReceipt');
      for(const revision of [1,2,3]){
        reply=direct(revision);
        if(revision===2)reply.json.bindingHash='a'.repeat(64);
        const received=page.waitForResponse(r=>r.url()===origin+direct(revision).endpoint);
        await field('Receipt').click();
        await received;
        await page.waitForFunction(()=>!document.querySelector('#evmRegReceipt').disabled);
        const message=await detail.innerText();
        assert(message.includes(f.transactionHash));
        assert(message.includes(revision===2?'核对失败':'节点未观察到交易'));
      }
      let releaseReceipt;
      reply={...direct(4),hold:new Promise(resolve=>{releaseReceipt=resolve;})};
      const started=page.waitForRequest(r=>r.url()===origin+direct(4).endpoint);
      await field('Receipt').click();
      await started;
      assert(await field('Receipt').isDisabled());
      await page.selectOption('#evmHistoryChain',base);
      releaseReceipt();
      assert(!await detail.innerText());
      await field('History').click();
      assert(await page.locator('#evmHistory').evaluate(node=>node.open));
      assert.equal(await page.inputValue('#evmHistoryChain'),avax);
      await field('Chain').selectOption(base);
      assert(!await field('Receipt').isVisible());
      assert(!await detail.innerText());
    }
  }
  const f=registrationFixture(base);
  await page.uncheck('#autoQuote');
  await page.fill('#amount','1000');
  await page.fill('#caller',f.result.transaction.from);
  await page.fill('#recipient','0x'+'6'.repeat(40));
  await field('Chain').selectOption(avax);
  await field('Fetch').click();
  assert((await field('Status').innerText()).includes('网络须与报价网络一致'));
  await field('Chain').selectOption(base);
  await field('Gas').fill('20999');
  await field('Fetch').click();
  assert((await field('Status').innerText()).includes('Gas 上限或费率无效'));
  await field('Gas').fill(f.fees.gasLimit);
  await field('MaxFee').fill(f.fees.maxFeePerGas);
  await field('Priority').fill(f.fees.maxPriorityFeePerGas);
  for(const [status,error] of [[503,'STATE_TOO_OLD'],[400,'QUOTE_EXPIRED']]){
    await page.route(origin+'/v1/quotes',route=>route.fulfill({status,json:{error}}),{times:1});
    const received=page.waitForResponse(r=>r.url()===origin+'/v1/quotes');
    await field('Fetch').click();
    await received;
    await page.waitForFunction(()=>!document.querySelector('#evmRegFetch').disabled);
    assert((await field('Status').innerText()).includes(error));
    assert(await field('Build').isEnabled() && await page.isEnabled('#prepareButton'));
    await cleared();
  }
  // Hold the quote response while the user changes fees. Neither a second
  // click nor the cancelled request may trigger a build.
  let release,quotes=0;
  const held=new Promise(resolve=>{release=resolve;});
  await page.route(origin+'/v1/quotes',async route=>{
    quotes++;
    await held;
    await route.fulfill({status:400,json:{error:'obsolete quote error'}});
  });
  const started=page.waitForRequest(req=>req.url()===origin+'/v1/quotes');
  await field('Fetch').click();
  await started;
  assert(await field('Fetch').isDisabled() && await field('Build').isDisabled());
  await field('Fetch').evaluate(button=>button.click());
  await field('Priority').fill('3');
  release();
  await page.waitForFunction(()=>!document.querySelector('#prepareButton').disabled);
  await page.unroute(origin+'/v1/quotes');
  assert.equal(quotes,1);
  assert(!await field('Quote').inputValue() && !await field('Status').innerText());
  await cleared();
  await build(f);
  await verify(f,true,true);
  await build(f);
  await confirm(f,true);
  await field('Hash').fill('0x'+'7'.repeat(64));
  assert(!await field('Trust').isChecked());
  assert(await field('Verify').isDisabled());
  await field('Hash').fill(f.transactionHash);
  assert(await field('Verify').isDisabled());
  await field('Trust').check();
  await field('Gas').fill('550000');
  await cleared();
  await build(f);
  await confirm(f,true);
  const changed=page.waitForResponse(r=>r.url()===origin+'/alt/v1/quote-options');
  await page.fill('#apiBase',origin+'/alt');
  await page.dispatchEvent('#apiBase','change');
  await changed;
  await cleared();
  const restored=page.waitForResponse(r=>r.url()===origin+'/v1/quote-options');
  await page.fill('#apiBase',origin);
  await page.dispatchEvent('#apiBase','change');
  await restored;
  const reads=walletReads(f.result,undefined,await page.evaluate(()=>Date.now()));
  let badRead=null,ignoredPin=false,revoked=false;
  await page.exposeFunction('readWalletState',({method,params})=>{
    try{
      const result=walletRead(reads,method,params);
      if(badRead==='allowance' && method==='eth_call' && params[0].data.startsWith('0xdd62ed3e')){
        revoked=true;
        return {result:'0x'+'0'.repeat(64)};
      }
      if(method===badRead)return {result:method==='eth_getBalance'?'0x0':'0x'+'0'.repeat(128)};
      return {result};
    }catch(error){
      if(!reads.some(r=>r.error===error))throw error;
      if(badRead==='ignoredPin' && method==='eth_getCode'){
        ignoredPin=true;
        return {result:reads.find(r=>r.method===method && !r.error).result};
      }
      return {error};
    }
  });
  await page.evaluate(({account,raw,foreign})=>{
    const listeners=new Map();
    const wallet=window.testWallet={methods:[],deny:true,delay:false,release:null,
      emit(event,data){for(const fn of listeners.get(event)||[])fn(data);}};
    window.ethereum={
      on(event,fn){
        if(!listeners.has(event))listeners.set(event,new Set());
        listeners.get(event).add(fn);
      },
      removeListener(event,fn){listeners.get(event)?.delete(fn);},
      async request({method,params}){
        wallet.methods.push(method);
        if(method==='eth_requestAccounts'||method==='eth_accounts')return [account];
        if(method==='eth_chainId')return '0x2105';
        if(method==='eth_signTransaction'){
          if(wallet.deny)throw Error(raw);
          if(wallet.delay)await new Promise(resolve=>{wallet.release=resolve;});
          return wallet.wrongSigner?foreign:raw;
        }
        const {result,error}=await window.readWalletState({method,params});
        if(error)throw error;
        return result;
      }
    };
  },{account:f.result.transaction.from,raw:f.signedTransaction,foreign:f.foreign});
  async function connect(){
    await field('Connect').click();
    await page.waitForFunction(account=>document.querySelector('#evmRegWallet').textContent.includes(account),
      f.result.transaction.from);
  }
  await connect();
  await build(f);
  assert(await field('Sign').isDisabled()); // Pasted ID alone cannot authorize a wallet request.
  await page.evaluate(q=>window.seedQuote(q),f.quote);
  await build(f,true);
  assert(await field('Sign').isEnabled());
  assert(!await page.evaluate(()=>testWallet.methods.some(method=>!['eth_chainId','eth_requestAccounts'].includes(method))));
  // Ignore a pin, underfund the account or change the simulation. None
  // may reach the prompt. Retrying requires fresh reads and consent.
  for(const method of ['ignoredPin','eth_getBalance','eth_call']){
    badRead=method;
    const count=await page.evaluate(()=>testWallet.methods.length);
    await field('Sign').click();
    await page.waitForFunction(()=>!document.querySelector('#evmRegSign').disabled);
    const attempted=await page.evaluate(n=>testWallet.methods.slice(n),count);
    assert(method==='ignoredPin'?ignoredPin:attempted.includes(method));
    assert(!attempted.includes('eth_signTransaction'));
    assert(!await field('Wire').inputValue() && !await field('Hash').inputValue());
    assert(await field('Verify').isDisabled());
  }
  badRead=null;
  await field('Sign').click();
  await page.waitForFunction(()=>!document.querySelector('#evmRegSign').disabled);
  assert(!await field('Wire').inputValue() && !await field('Hash').inputValue());
  assert(!((await field('Status').innerText()).includes(f.signedTransaction)));
  assert(await field('Verify').isDisabled());
  const beforeWrongSigner=requests;
  await page.evaluate(()=>{testWallet.deny=false;testWallet.wrongSigner=true;});
  await field('Sign').click();
  await page.waitForFunction(()=>!document.querySelector('#evmRegSign').disabled);
  assert(!await field('Wire').inputValue() && !await field('Hash').inputValue());
  assert(await field('Verify').isDisabled());
  assert.equal(requests,beforeWrongSigner);
  assert.equal(unexpected,0);
  // The initial checks pass. Revoke allowance only while the prompt is
  // open, then ensure no signed bytes reach the form or Router.
  await page.evaluate(()=>{testWallet.wrongSigner=false;testWallet.delay=true;});
  await field('Sign').click();
  await page.waitForFunction(()=>!!testWallet.release);
  badRead='allowance';
  await page.evaluate(()=>{testWallet.delay=false;testWallet.release();});
  await page.waitForFunction(()=>!document.querySelector('#evmRegSign').disabled);
  assert(revoked);
  assert(!await field('Wire').inputValue() && !await field('Hash').inputValue());
  assert(await field('Verify').isDisabled());
  assert.equal(requests,beforeWrongSigner);
  badRead=null;
  await field('Sign').click();
  await page.waitForFunction(()=>document.querySelector('#evmRegWire').value.length>0);
  const head=walletRead(reads,'eth_getBlockByNumber',['latest',false]);
  assert((await field('Status').innerText()).includes(head.hash));
  await verify(f,false,false,true);
  // Even a successful wallet registration cannot enable the empty policy.
  await build(f,true);
  await field('Sign').click();
  await page.waitForFunction(()=>document.querySelector('#evmRegWire').value.length>0);
  await verify(f,true,false,true);
  for(const [event,data] of [['accountsChanged',[]],['chainChanged','0xa86a']]){
    if(event==='chainChanged')await connect();
    await build(f,true);
    await page.evaluate(()=>{testWallet.delay=true;testWallet.release=null;});
    await field('Sign').click();
    await page.waitForFunction(()=>!!testWallet.release);
    await page.evaluate(([event,data])=>{
      testWallet.emit(event,data);
      testWallet.release();
    },[event,data]);
    assert(!await field('Hash').inputValue() && !await field('Wire').inputValue());
    assert(await field('Verify').isDisabled() && await field('Sign').isDisabled());
  }
  const methods=await page.evaluate(()=>testWallet.methods);
  const allowed=new Set(['eth_requestAccounts','eth_accounts','eth_chainId','eth_signTransaction',...reads.map(r=>r.method)]);
  assert(methods.every(m=>allowed.has(m)));
  assert.equal(methods.filter(m=>m==='eth_signTransaction').length,7);
  await page.evaluate(()=>window.seedQuote(null));
  await build(f);
  await confirm(f,false);
  await page.clock.fastForward(600000);
  await cleared();
  assert((await field('Status').innerText()).includes('过期'));
  assert.equal(requests,20);
  assert.equal(unexpected,0);
  assert.equal(errors,0);
  const report={passed:true,controlledRouter:true,builds:11,verifyOnly:2,registered:2,denied:1,
    walletIgnoredPinRejected:true,walletInsufficientBalanceRejected:true,walletSimulationMismatchRejected:true,
    walletSigned:2,broadcastDisabled:true,walletRefused:1,walletRevokedAfterPrompt:true,wrongSignerBlockedLocally:{manual:2,wallet:1},
    lateWalletResultsRejected:2,pastedIdSigningDisabled:true,
    directReceiptReads:4,receiptMismatchRejected:true,lateReceiptCancelled:true,
    quoteInputGuards:true,quoteErrorsPreserved:2,lateQuoteRejected:true,duplicateBlocked:true,
    hashMismatchesRejectedLocally:2,hashReconfirmation:true,routerReset:true,expired:true,broadcasts:0};
  await writeFile(path.join(output,'result.json'),JSON.stringify(report,null,2));
  console.log(JSON.stringify(report));
}finally{
  await browser.close();
}
