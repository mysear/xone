// Replay the Router's own responses through the unmodified web app. Neither
// Playwright traces nor page diagnostics may be retained with signed bytes.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {isDeepStrictEqual} from 'node:util';
import {fileURLToPath} from 'node:url';
import {parseQuoteResponse} from '../src/model.js';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18476',token='local-registration-flow';
const assets=new Set(['/index.html','/src/app.js','/src/model.js','/src/styles.css',
  '/src/wallet.js','/src/evm-wallet.js','/src/keccak.js','/src/evm-signer.js']);
const encode=value=>JSON.stringify(value,(_,v)=>typeof v==='bigint'?JSON.rawJSON(v.toString()):v);

// Only this observation is synthetic. The separate Rust recovery sequence
// checks PENDING and SUCCESS with the same hashes and the actual handlers.
export function directObservation(chainKey,quoteId,transactionHash,bindingHash,revision=1){
  return {
    endpoint:'/v1/transactions/'+(chainKey==='evm:8453'?'base-split':'lfj')+'/receipt',
    body:{transactionHash,bindingHash,persist:true,checkPending:true},
    json:{chainKey,quoteId,transactionHash,bindingHash,genesisHash:'0x'+'9'.repeat(64),
      status:'NOT_OBSERVED',authority:'NODE_OBSERVATION',bindingSource:'SIGNED_BUILD',
      quoteVerified:false,finalized:false,submitted:false,broadcast:false,verified:false,
      pending:null,settlement:null,blockHash:null,blockNumber:null,transactionIndex:null,
      journal:{revision,reorganizations:0,recovered:true,checkPending:true,checkBalances:false,checkWitness:false}}
  };
}

export async function checkRegistrationFlow(input,expected,preflight,stage){
  const {options,request,quote,build,signed,registered}=parseQuoteResponse(input);
  const {kind, ...fields}=request;
  // The transaction endpoint names the original quote's kind "mode".
  const order={...fields,mode:kind};
  const base=order.chainKey==='evm:8453',fees=signed.fees;
  const endpoint='/v1/quotes/'+encodeURIComponent(quote.quoteId)+'/build';
  const steps=[
    ['GET','/v1/quote-options',null,options],
    ['POST','/v1/quotes',order,quote],
    ['POST',endpoint,{[base?'checkBaseFees':'checkLfjLatest']:fees},build],
    ['POST',endpoint,{[base?'checkBaseSigned':'checkLfjSigned']:{...signed,persistBinding:true}},registered]
  ];
  let index=0,unexpected=false,signing=false,signatures=0,consented=false;
  const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
  try{
    const page=await browser.newPage({serviceWorkers:'block'});
    page.setDefaultTimeout(6000);
    page.on('pageerror',()=>{unexpected=true;});
    const nowMs=quote.validity.expiresAtMs-4000,reads=preflight(nowMs),recheck=preflight(nowMs);
    await page.clock.setFixedTime(new Date(nowMs));
    await page.route('**/*',async route=>{
      const req=route.request(),url=new URL(req.url());
      const name=url.pathname==='/'?'/index.html':url.pathname;
      if(url.origin===origin && req.method()==='GET'){
        if(name==='/favicon.ico')return route.fulfill({status:204});
        if(assets.has(name))return route.fulfill({path:fileURLToPath(new URL('..'+name,import.meta.url))});
      }
      const [method,path,body,response]=steps[index]??[];
      if(url.origin===origin && !url.search && req.method()===method && name===path &&
          req.headers().authorization==='Bearer '+token && (index!==3 || consented) &&
          (method==='GET' || isDeepStrictEqual(req.postDataJSON(),body))){
        index++;
        return route.fulfill({contentType:'application/json',body:encode(response)});
      }
      unexpected=true;
      await route.abort();
    });
    await page.exposeFunction('walletRequest',({method,params})=>{
      if(method==='eth_requestAccounts'||method==='eth_accounts')return {result:[expected.from]};
      if(method==='eth_chainId')return {result:expected.chainId};
      if(signing && method!=='eth_signTransaction'){
        try{return (signatures?recheck:reads).read(method,params);}
        catch{unexpected=true;throw new Error('Unexpected wallet read');}
      }
      if(method==='eth_signTransaction' && signing && !signatures && reads.complete() && isDeepStrictEqual(params,[expected])){
        signatures++;
        return {result:signed.signedTransaction};
      }
      unexpected=true;
      throw new Error('Unexpected wallet call');
    });
    await page.addInitScript(({origin,token})=>{
      sessionStorage.setItem('xone-api-token:'+origin,token);
      window.ethereum={
        async request(args){
          // Preserve the numeric provider error code across Playwright.
          const {result,error}=await window.walletRequest(args);
          if(error)throw error;
          return result;
        },
        on(){},removeListener(){}
      };
    },{origin,token});
    stage('options');
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    stage('quote form');
    for(const key of ['chainKey','sellToken','buyToken'])await page.selectOption('#'+key,order[key]);
    await page.selectOption('#quoteKind',kind);
    await page.selectOption('#quoteVerification',order.verification);
    await page.fill('#amount',kind==='EXACT_IN'?order.sellAmount:order.buyAmount);
    if(kind==='EXACT_OUT')await page.fill('#maxSell',order.maxSellAmount);
    await page.fill('#slippageBps',String(order.slippageBps));
    await page.fill('#maxHops',String(order.constraints.maxHops));
    for(const key of ['caller','recipient'])await page.fill('#'+key,order[key]);
    stage('wallet connection');
    const field=id=>page.locator('#evmReg'+id);
    await page.click('#evmRegistration summary');
    await field('Chain').selectOption(order.chainKey);
    await field('Gas').fill(fees.gasLimit);
    await field('MaxFee').fill(fees.maxFeePerGas);
    await field('Priority').fill(fees.maxPriorityFeePerGas);
    await field('Connect').click();
    await page.waitForFunction(account=>document.querySelector('#evmRegWallet').textContent.includes(account),expected.from);
    assert(index===1 && !unexpected && !signatures);
    stage('quote and preview');
    await field('Fetch').click();
    await page.waitForFunction(()=>!document.querySelector('#evmRegFetch').disabled);
    stage(['options request','quote request',unexpected?'build request':'quote validation','preview validation'][index]??'unexpected request');
    if(index===2 && !unexpected){
      const message=await page.locator('#preparation').innerText();
      // Report only a fixed label, never the Router or wallet message.
      for(const label of ['报价类型','快照年龄','报价费用','交易计划','报价已失效','视图','路线']){
        if(message.includes(label))stage('quote validation '+label);
      }
    }
    assert(index===3 && !unexpected && !signatures);
    assert(await field('Quote').inputValue()===quote.quoteId && await field('Sign').isEnabled());
    assert((await field('Preview').innerText()).includes('已对照当前交易报价'));
    assert(await field('Verify').isDisabled() && !await field('Persist').isChecked());
    stage('wallet signature');
    signing=true;
    await field('Sign').click();
    await page.waitForFunction(()=>!document.querySelector('#evmRegSign').disabled);
    signing=false;
    assert(signatures===1 && recheck.complete() && index===3 && !unexpected);
    const signedStatus=await field('Status').innerText();
    assert(signedStatus.includes(reads.head.hash) && signedStatus.includes(BigInt(reads.head.number).toString()));
    assert(await field('Hash').inputValue()===signed.transactionHash);
    assert(await field('Wire').inputValue()===signed.signedTransaction);
    stage('explicit registration');
    await field('Persist').check();
    assert(await field('Verify').isDisabled() && !await field('Trust').isChecked());
    await field('Trust').check();
    assert(index===3 && !unexpected);
    consented=true;
    await field('Verify').click();
    await field('History').waitFor({state:'visible'});
    const status=await field('Status').innerText();
    assert(status.includes('已登记') && status.includes('未广播') && status.includes(signed.transactionHash));
    assert(!await field('Wire').inputValue() && !status.includes(signed.signedTransaction));
    assert(index===steps.length && signatures===1 && !unexpected);
    stage('post-expiry direct receipt');
    await page.clock.setFixedTime(new Date(quote.validity.expiresAtMs+1000));
    const direct=directObservation(order.chainKey,quote.quoteId,signed.transactionHash,signed.bindingHash);
    steps.push(['POST',direct.endpoint,direct.body,direct.json]);
    await field('Receipt').click();
    await page.waitForFunction(()=>document.querySelector('#evmHistoryReceipt').textContent.includes('节点未观察到交易'));
    const detail=await page.locator('#evmHistoryReceipt').innerText();
    assert(detail.includes(signed.transactionHash) && detail.includes(quote.quoteId) &&
      !detail.includes(signed.signedTransaction) && !detail.includes('到账差额'));
    assert(index===steps.length && signatures===1 && !unexpected);
  }finally{
    await browser.close();
  }
}
