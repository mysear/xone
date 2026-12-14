// Replay the Router's own responses through the unmodified web app. Neither
// Playwright traces nor page diagnostics may be retained with signed bytes.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {isDeepStrictEqual} from 'node:util';
import {fileURLToPath} from 'node:url';
import {parseQuoteResponse} from '../src/model.js';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18476',token='local-registration-flow';
export const registrationAssets=new Set(['/index.html','/src/app.js','/src/model.js','/src/styles.css',
  '/src/wallet.js','/src/evm-wallet.js','/src/keccak.js','/src/evm-signer.js','/src/direct-v2-broadcast.js',
  '/src/direct-v2-receipt.js','/src/evm-account-proof.js','/src/evm-block-transactions.js','/src/evm-block-roots.js',
  '/src/router02-receipt.js','/src/direct-v2-op-fees.js','/src/v3-op-fees.js','/src/op-data-fees.js']);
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
  const funded=await runRegistrationFlow(input,expected,preflight,stage,false);
  if(funded)await runRegistrationFlow(input,expected,preflight,stage,true);
}

async function runRegistrationFlow(input,expected,preflight,stage,drift){
  const {options,request,quote,funding,build,signed,registered}=parseQuoteResponse(input);
  const {kind, ...fields}=request;
  // The transaction endpoint names the original quote's kind "mode".
  const order={...fields,mode:kind};
  const base=order.chainKey==='evm:8453',fees=signed.fees;
  const endpoint='/v1/quotes/'+encodeURIComponent(quote.quoteId)+'/build';
  const steps=[
    ['GET','/v1/quote-options',null,options],
    ['POST','/v1/quotes',order,quote],
    ...(base?[['POST',endpoint,{checkBaseFunding:true},funding]]:[]),
    ['POST',endpoint,{[base?'checkBaseFees':'checkLfjPreflight']:fees},build],
    ['POST',endpoint,{[base?'checkBaseSigned':'checkLfjSigned']:{...signed,persistBinding:true}},registered]
  ];
  const signatureIndex=steps.length-1;
  let index=0,unexpected=false,signing=false,signatures=0,consented=false;
  const policy=await readFile(new URL('../src/registration-policy.js',import.meta.url),'utf8');
  assert(policy.includes('const approved=[];'));
  const deployment={chainKey:order.chainKey,target:expected.to,codeSha256:build.binding.executor.code_sha256,
    adapterVersion:build.executionAdapterVersion};
  const key='xone:direct-v2:broadcast:v1:'+order.chainKey+':'+expected.from.toLowerCase()+':'+BigInt(expected.nonce);
  // Only Base ExactOut has sufficient funds in the signed fee report.
  // Alternate acknowledgement by direction there and by order kind on LFJ.
  const lost=base?order.sellToken.toLowerCase()>order.buyToken.toLowerCase():kind==='EXACT_OUT';
  const outcome=lost?'UNKNOWN':'SUBMITTED';
  let broadcasting=false,sends=0,changed=false;
  // Only the final broadcaster sees changed Base allowance evidence or
  // changed LFJ bytecode (intermediate USDC on mixed, input on single).
  const asset=build.executionAdapterVersion==='xone-lfj-v3/1'?
    '0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e':order.sellToken;
  const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
  try{
    const page=await browser.newPage({serviceWorkers:'block'});
    page.setDefaultTimeout(6000);
    page.on('pageerror',()=>{unexpected=true;});
    const nowMs=quote.validity.expiresAtMs-4000,reads=preflight(nowMs),recheck=preflight(nowMs);
    const finalReads=preflight(nowMs);
    await page.clock.setFixedTime(new Date(nowMs));
    await page.route('**/*',async route=>{
      const req=route.request(),url=new URL(req.url());
      const name=url.pathname==='/'?'/index.html':url.pathname;
      if(url.origin===origin && req.method()==='GET'){
        if(name==='/favicon.ico')return route.fulfill({status:204});
        if(name==='/src/registration-policy.js')return route.fulfill({contentType:'application/javascript',
          body:policy.replace('const approved=[];','const approved='+JSON.stringify([deployment])+';')});
        if(registrationAssets.has(name))return route.fulfill({path:fileURLToPath(new URL('..'+name,import.meta.url))});
      }
      const [method,path,body,response]=steps[index]??[];
      if(url.origin===origin && !url.search && req.method()===method && name===path &&
          req.headers().authorization==='Bearer '+token && (index!==signatureIndex || consented) &&
          (method==='GET' || isDeepStrictEqual(req.postDataJSON(),body))){
        index++;
        return route.fulfill({contentType:'application/json',body:encode(response)});
      }
      unexpected=true;
      await route.abort();
    });
    await page.exposeFunction('walletRequest',({method,params,reserved})=>{
      if(method==='eth_requestAccounts'||method==='eth_accounts')return {result:[expected.from]};
      if(method==='eth_chainId')return {result:expected.chainId};
      if(broadcasting && method==='eth_sendRawTransaction' && !sends && reserved &&
          finalReads.complete() && isDeepStrictEqual(params,[signed.signedTransaction])){
        sends++;
        return lost?{error:{code:-32000,message:'Lost response'}}:{result:signed.transactionHash};
      }
      if(broadcasting){
        try{
          const response=finalReads.read(method,params);
          if(drift && base && method==='eth_getProof' && params[0]===asset &&
              params[1].length===2 && params[2].blockHash===finalReads.head.hash){
            const proof=structuredClone(response.result);
            proof.storageProof[1].value='0x0';
            changed=true;
            return {result:proof};
          }
          if(drift && !base && method==='eth_getCode' && params[0]===asset && params[1].blockHash===finalReads.head.hash){
            changed=true;
            return {result:'0x6000'};
          }
          return response;
        }
        catch{unexpected=true;throw new Error('Unexpected submission request');}
      }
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
    await page.addInitScript(({origin,token,key,hash})=>{
      sessionStorage.setItem('xone-api-token:'+origin,token);
      window.ethereum={
        async request(args){
          // Preserve the numeric provider error code across Playwright.
          const stored=JSON.parse(localStorage.getItem(key));
          const reserved=stored?.transactionHash===hash && stored.status==='UNKNOWN';
          const {result,error}=await window.walletRequest({...args,reserved});
          if(error)throw error;
          return result;
        },
        on(){},removeListener(){}
      };
    },{origin,token,key,hash:signed.transactionHash});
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
    stage(['options request','quote request',unexpected?'build request':'quote validation',
      ...(base?['funding validation']:[]),'preview validation'][index]??'unexpected request');
    if(index===2 && !unexpected){
      const message=await page.locator('#preparation').innerText();
      // Report only a fixed label, never the Router or wallet message.
      for(const label of ['报价类型','快照年龄','报价费用','交易计划','报价已失效','视图','路线']){
        if(message.includes(label))stage('quote validation '+label);
      }
    }
    assert(index===signatureIndex && !unexpected && !signatures);
    assert(await field('Quote').inputValue()===quote.quoteId && await field('Sign').isEnabled());
    assert((await field('Preview').innerText()).includes('已对照当前交易报价'));
    assert(await field('Verify').isDisabled() && !await field('Persist').isChecked());
    stage('wallet signature');
    signing=true;
    await field('Sign').click();
    await page.waitForFunction(()=>!document.querySelector('#evmRegSign').disabled);
    signing=false;
    assert(signatures===1 && recheck.complete() && index===signatureIndex && !unexpected);
    const signedStatus=await field('Status').innerText();
    assert(signedStatus.includes(reads.head.hash) && signedStatus.includes(BigInt(reads.head.number).toString()));
    assert(await field('Hash').inputValue()===signed.transactionHash);
    assert(await field('Wire').inputValue()===signed.signedTransaction);
    assert(await field('BroadcastPanel').isHidden());
    stage('explicit registration');
    await field('Persist').check();
    assert(await field('Verify').isDisabled() && !await field('Trust').isChecked());
    await field('Trust').check();
    assert(index===signatureIndex && !unexpected);
    consented=true;
    await field('Verify').click();
    await field('History').waitFor({state:'visible'});
    const status=await field('Status').innerText();
    assert(status.includes('已登记') && status.includes('未广播') && status.includes(signed.transactionHash));
    assert(!await field('Wire').inputValue() && !status.includes(signed.signedTransaction));
    assert(index===steps.length && signatures===1 && !unexpected);
    // The wallet's later top-up cannot replace missing funding in the
    // signed Base fee report at the quote block.
    const funded=!base || registered.signedEnvelope.fees.nativeBalanceCoversMaximum;
    if(funded){
      stage('separate broadcast approval');
      await field('BroadcastPanel').waitFor({state:'visible'});
      assert(!await field('BroadcastConsent').isChecked() && await field('Broadcast').isDisabled());
      await field('BroadcastConsent').check();
      assert(await field('Broadcast').isEnabled() && sends===0);
      stage(drift?(base?'refuse changed Base allowance proof':'refuse changed LFJ token before submission'):'wallet submission '+outcome);
      broadcasting=true;
      await field('Broadcast').evaluate(button=>{button.click();button.click();});
      if(drift){
        await field('Status').filter({hasText:'广播未确认'}).waitFor();
        assert(changed && !sends && signatures===1 && !unexpected);
        assert(await field('BroadcastPanel').isHidden() && !await field('Wire').inputValue());
        assert(await page.evaluate(k=>localStorage.getItem(k)===null,key));
        return;
      }
      await field('Status').filter({hasText:outcome}).waitFor();
      broadcasting=false;
      assert(sends===1 && signatures===1 && !unexpected && finalReads.complete());
      assert(await page.evaluate(({key,outcome,wire})=>{
        const stored=JSON.parse(localStorage.getItem(key));
        return stored?.status===outcome && !JSON.stringify(localStorage).includes(wire) &&
          !JSON.stringify(sessionStorage).includes(wire) && !document.documentElement.outerHTML.includes(wire);
      },{key,outcome,wire:signed.signedTransaction}));
    }else{
      stage('insufficient maximum funding');
      assert(await field('BroadcastPanel').isHidden() && await field('Broadcast').isDisabled());
      assert(!sends && await page.evaluate(k=>localStorage.getItem(k)===null,key));
    }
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
    if(!funded)return false;
    stage('local receipt recovery '+outcome);
    steps.push(steps[0],['POST',direct.endpoint,direct.body,direct.json]);
    await page.reload();
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.click('#evmHistory summary');
    if(!base)await page.selectOption('#evmHistoryChain',order.chainKey);
    const record=page.locator('#evmHistoryLocal button').filter({hasText:signed.transactionHash});
    await record.waitFor();
    assert(index===steps.length-1 && !unexpected && (await record.innerText()).includes(outcome));
    await record.click();
    await page.waitForFunction(()=>document.querySelector('#evmHistoryReceipt').textContent.includes('节点未观察到交易'));
    const recovered=await page.locator('#evmHistoryReceipt').innerText();
    assert(recovered.includes(signed.transactionHash) && recovered.includes(quote.quoteId));
    assert(index===steps.length && signatures===1 && sends===1 && !unexpected);
    return true;
  }finally{
    await browser.close();
  }
}
