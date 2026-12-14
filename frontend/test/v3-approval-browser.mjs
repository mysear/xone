// Replay the API replies and Ganache wallet reads captured by portable-v3-wallet.
// The real page can only read recorded responses. No wallet or Router is contacted.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {isDeepStrictEqual} from 'node:util';
import {encodeTransactionTemplate,parseQuoteResponse} from '../src/model.js';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18492';
const frontend=fileURLToPath(new URL('../',import.meta.url));
const local=process.argv[2]==='--local-31337';
assert.equal(process.argv.length,local?3:2);
const chainId=local?31337:1;
const fixtures=process.env.XONE_V3_APPROVAL_FIXTURES;
const dir=local?join(fixtures,String(chainId)):fixtures;
const load=async(kind,action)=>parseQuoteResponse(await readFile(join(dir,kind+'-'+action+'.json'),'utf8'));

async function exercise(browser,kind,action,fault='',quoteOnly=false){
  const fixture=name=>load((quoteOnly?'QUOTE-':'')+kind,name);
  const {quote:q,build,chain,reads,approval}=await fixture(action);
  if(quoteOnly)assert.equal(build,undefined);
  const binding=q.executionBinding;
  assert.equal(q.chainKey,'evm:'+chainId);
  assert.equal(chain.chainKey,q.chainKey);
  assert.equal(q.kind,kind);
  const page=await browser.newPage({acceptDownloads:true});
  page.setDefaultTimeout(8000);
  await page.clock.setFixedTime(new Date(q.validity.expiresAtMs-5000));
  const unexpected=[],calls=[],downloads=[],recheck=[];
  let recording=reads;
  page.on('pageerror',e=>unexpected.push(e.message));
  page.on('download',d=>downloads.push(d));
  await page.exposeFunction('recorded',({method,params=[]})=>{
    const row=recording.find(r=>r.method===method && isDeepStrictEqual(r.params??[],params));
    if(!row || /sign|send/i.test(method)){
      unexpected.push(method);
      return {error:{message:'Unrecorded request'}};
    }
    if(recording!==reads)recheck.push(row);
    if(!row.error && method==='eth_call' && params[0].data.startsWith('0x095ea7b3'))calls.push(params[0].data);
    return row;
  });
  await page.addInitScript(()=>{
    const listeners=new Map();
    window.ethereum={
      on(event,listener){listeners.set(event,listener);},
      removeListener(event,listener){if(listeners.get(event)===listener)listeners.delete(event);},
      async request(request){
        const {error,result}=await window.recorded(request);
        if(error)throw Object.assign(new Error(error.message),error);
        if(request.method==='eth_requestAccounts')listeners.get('accountsChanged')(result);
        return result;
      }
    };
    window.disconnectWalletForTest=()=>listeners.get('accountsChanged')([]);
  });
  await page.route('**/*',route=>{
    const req=route.request(),url=new URL(req.url()),path=url.pathname;
    const json=value=>route.fulfill({contentType:'application/json',body:encodeTransactionTemplate(value)});
    if(url.origin===origin && req.method()==='GET'){
      if(path==='/favicon.ico')return route.fulfill({status:204});
      if(path==='/' || /^\/src\/[\w-]+\.(js|css)$/.test(path))
        return route.fulfill({path:join(frontend,path==='/'?'index.html':path)});
      if(path==='/v1/quote-options')return json({chains:[chain],limits:{maxHops:3}});
    }
    if(url.origin===origin && req.method()==='POST'){
      if(path==='/v1/quotes')return json(q);
      if(!quoteOnly && path==='/v1/quotes/'+q.quoteId+'/build' && !req.postDataJSON().checkV3Signed)return json(build);
    }
    unexpected.push(path);
    return route.abort();
  });
  try{
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    await page.selectOption('#sellToken',binding.sellToken);
    await page.selectOption('#buyToken',binding.buyToken);
    await page.selectOption('#quoteKind',kind);
    await page.fill('#amount',kind==='EXACT_OUT'?q.buyAmount:q.sellAmount);
    if(kind==='EXACT_OUT')await page.fill('#maxSell','1100000');
    await page.fill('#caller',binding.caller);
    await page.fill('#recipient',binding.recipient);
    assert(await page.isHidden('#v3ApprovalQuote'));
    await page.check('#v3LocalTemplate');
    assert(await page.isVisible('#v3ApprovalQuote'));
    await page.click(quoteOnly?'#v3ApprovalQuote':'#prepareButton');
    await page.waitForFunction(()=>!document.querySelector('#prepareButton').disabled);
    assert(await page.isVisible('#evmApprovalPanel'),await page.textContent('#preparation'));
    assert.equal(await page.isHidden('#v3ApprovalQuote'),!quoteOnly);
    assert.equal(await page.isHidden('#v3WalletReview'),quoteOnly);
    await page.click('#evmApprovalCheck');
    await page.waitForFunction(()=>document.querySelector('#evmApprovalPanel').hidden ||
      !document.querySelector('#evmApprovalConsent').disabled);
    if(action==='SUFFICIENT'){
      assert.match(await page.textContent(quoteOnly?'#preparation':'#v3WalletStatus'),/额度充足/);
      assert(await page.isEnabled('#prepareButton'));
      assert.equal(await page.$eval('#v3SignedPanel',panel=>panel.disabled),quoteOnly);
      for(const id of ['independentButton','v3WalletTrust','downloadButton','v3SaveReceipt'])
        assert.equal(await page.isEnabled('#'+id),!quoteOnly,id);
      assert.equal(calls.length,0);
    }else{
      assert.equal(approval.action,action);
      assert.equal(approval.chainKey,q.chainKey);
      assert.equal(approval.transaction.chainId,'0x'+chainId.toString(16));
      assert(await page.isEnabled('#evmApprovalConsent'),await page.textContent('#preparation'));
      assert((await page.textContent('#evmApprovalStatus')).includes(approval.spender));
      for(const id of ['prepareButton','v3ApprovalQuote','independentButton','v3WalletTrust','downloadButton','v3SaveReceipt','evmApprovalDownload'])
        assert(await page.isDisabled('#'+id));
      await page.check('#evmApprovalConsent');
      if(fault==='account')await page.evaluate(()=>window.disconnectWalletForTest());
      else if(fault==='quote')await page.fill('#amount','2');
      else{
        if(fault==='rollback')recording=(await fixture('SUFFICIENT')).reads;
        if(fault==='changed')recording=(await fixture('CHANGED')).reads;
        await page.click('#evmApprovalDownload');
      }
      await page.waitForSelector('#evmApprovalPanel',{state:'hidden'});
      assert(await page.isEnabled('#prepareButton'));
      if(fault==='changed'||fault==='rollback'){
        const latest=recheck.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]==='latest').result;
        assert.deepEqual(calls,[approval.transaction.data]);
        if(fault==='rollback')assert(BigInt(latest.number)<BigInt(approval.blockNumber));
        else{
          // The original head remains canonical. Finish the new proof and
          // account reads before rejecting a reset that is no longer needed.
          assert.equal(latest.parentHash,approval.blockHash);
          assert.equal(BigInt(latest.number),BigInt(approval.blockNumber)+1n);
          const prior=recheck.findIndex(r=>r.method==='eth_getBlockByNumber' &&
            r.params[0]==='0x'+BigInt(approval.blockNumber).toString(16) && r.result.hash===approval.blockHash);
          assert(prior>=0 && recheck.slice(prior+1).some(r=>r.method==='eth_accounts'));
          assert.equal(recheck.length,recording.length);
        }
      }
      if(!fault){
        const [file]=downloads.length?downloads:[await page.waitForEvent('download')];
        assert.equal(file.suggestedFilename(),'xone-approval-'+q.quoteId+'.json');
        assert.deepEqual(parseQuoteResponse(await readFile(await file.path(),'utf8')),approval);
        assert.deepEqual(calls,[approval.transaction.data,approval.transaction.data]);
      }
    }
    assert.equal(downloads.length,action==='SUFFICIENT'||fault?0:1);
    assert.deepEqual(unexpected,[]);
  }catch(error){
    console.error(kind,action,fault,{quoteOnly},unexpected,(await page.textContent('#preparation')).slice(0,100));
    throw error;
  }finally{await page.close();}
}

const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try{
  for(const quoteOnly of [true,false]){
    for(const kind of ['EXACT_IN','EXACT_OUT']){
      for(const action of ['RESET','APPROVE','SUFFICIENT'])await exercise(browser,kind,action,'',quoteOnly);
    }
    for(const fault of ['account','quote','rollback','changed'])await exercise(browser,'EXACT_OUT','RESET',fault,quoteOnly);
  }
  console.log('V3',local?'31337':'Ethereum','approval browser passed twelve allowance branches and eight invalidation checks before and after build.');
}finally{await browser.close();}
