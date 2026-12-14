// Use the real HTTP evidence exported by the local worker. No external RPC.
import assert from 'node:assert/strict';
import {mkdir,readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {parseQuoteResponse} from '../src/model.js';
import {keccak256} from '../src/keccak.js';
import {pancakeWalletProvider} from './pancake-wallet-rpc.js';
import {pancakeTestSignature} from './pancake-test-signer.mjs';
import {checkPancakeBroadcast} from './pancake-broadcast-check.mjs';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const frontend=fileURLToPath(new URL('../',import.meta.url));
const origin='http://127.0.0.1:18479';
// Only the isolated local fixture wallet signs. Keep bytes out of logs and reports.
async function manualCheck(page,prepared,register=false,foreign=false){
  await page.evaluate(async wire=>{
    const {keccak256}=await import('/src/keccak.js');
    for(const [id,value] of [['preparedHash',keccak256(wire)],['preparedWire',wire]]){
      const input=document.getElementById(id);
      if(input.disabled) throw Error('manual input unavailable');
      input.value=value;
      input.dispatchEvent(new Event('input',{bubbles:true}));
    }
  },await pancakeTestSignature(prepared,foreign));
  if(register) await page.check('#preparedRegister');
  await page.check('#preparedTrust');
  await page.click('#preparedCheck');
}
const cases=[];
for(const mode of ['proof','header','refresh','context','discovery','code','rpc']){
  const name='pancake-'+mode+'.json';
  const rows=parseQuoteResponse(await readFile(path.join(process.env.XONE_PANCAKE_PREP_DIR,name),'utf8'));
  assert.equal(rows.length,4);
  cases.push(...rows.map(row=>({...row,mode})));
}
const policy=await readFile(path.join(frontend,'src/pancake-policy.js'),'utf8');
assert(policy.includes('const approved=[];'));
const rpc=cases.filter(c=>c.mode==='rpc');
const contexts=cases.filter(c=>c.mode==='context');
const broadcastCases=[{...rpc[0],broadcast:'disabled'},...[...rpc,...contexts].map(c=>({...c,broadcast:'approved'}))];
const broadcasts=[];
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
const errors=[],results=[];
try{
  for(const {chain,request,quote,prepared,evidence,mode,review,verified:verification,registered,broadcast} of [...cases,...broadcastCases]){
    const code=mode==='code'||mode==='rpc',discovery=mode==='discovery'||code,context=mode==='context'||discovery,header=mode!=='proof',refresh=mode==='refresh'||context;
    const page=await browser.newPage({viewport:{width:390,height:844},locale:'zh-CN'});
    page.setDefaultTimeout(8000);
    page.on('pageerror',error=>errors.push(error.message));
    await page.clock.setFixedTime(new Date(quote.validity.expiresAtMs-2500));
    const base='/v1/quotes/'+quote.quoteId;
    const target=base+'/preparations/'+prepared.preparationHash+'/simulate-evm';
    const {sourceAccountProofs:proof,...plain}=evidence;
    const calls=[];
    const wire=await pancakeTestSignature(prepared);
    const walletCase=mode==='rpc'||!!broadcast;
    if(walletCase){
      assert.equal(verification.transactionHash,keccak256(wire));
      assert.equal(registered.tracking.transactionHash,verification.transactionHash);
      assert.equal(registered.tracking.registration.simulationReviewHash,evidence.simulationReviewHash);
      assert.equal(review.simulationReviewHash,evidence.simulationReviewHash);
    }
    const reviews=[],verifications=[],receipts=[];
    let reviewed=review && {...review,simulationReviewHash:'0'.repeat(64)};
    let registration=registered;
    let response=plain;
    const reply=(route,value)=>route.fulfill({contentType:'application/json',
      body:JSON.stringify(value,(_,v)=>typeof v==='bigint'?JSON.rawJSON(v.toString()):v)});
    await page.route('**/*',async route=>{
      const req=route.request(),url=new URL(req.url()),name=url.pathname;
      if(url.origin===origin){
        if(name==='/favicon.ico')return route.fulfill({status:204});
        if(name==='/src/pancake-policy.js' && broadcast==='approved'){
          const allow=[{chainKey:quote.chainKey,target:prepared.transaction.to,codeSha256:prepared.binding.executor.code_sha256}];
          return route.fulfill({contentType:'text/javascript',body:policy.replace('const approved=[];','const approved='+JSON.stringify(allow)+';')});
        }
        if(['/', '/src/app.js','/src/model.js','/src/wallet.js','/src/evm-wallet.js','/src/keccak.js','/src/evm-signer.js',
            '/src/pancake-policy.js','/src/direct-v2-broadcast.js','/src/styles.css'].includes(name))
          return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
        if(name==='/v1/quote-options') return reply(route,{chains:[chain],limits:{maxHops:1}});
        if(req.method()==='POST' && name==='/v1/quotes') return reply(route,quote);
        if(req.method()==='POST' && name===base+'/prepare-evm') return reply(route,prepared);
        if(review && req.method()==='POST' && name===target.replace('simulate-evm','review-evm') &&
            req.headers().authorization==='Bearer local-admin'){
          reviews.push(req.postDataJSON());
          return reply(route,!broadcast && reviews.length===3?{...review,simulationReviewHash:'0'.repeat(64)}:await reviewed);
        }
        if(broadcast && req.method()==='POST' && name==='/v1/transactions/pancake-v3/receipt' &&
            req.headers().authorization==='Bearer local-admin'){
          receipts.push(req.postDataJSON());
          return reply(route,{chainKey:quote.chainKey,transactionHash:keccak256(wire),status:'PENDING',
            authority:'NODE_OBSERVATION',independentExecutionVerified:false,productionReady:false,
            swap:registered.tracking.registration.swap,receipt:null});
        }
        if(req.method()==='POST' && name===target.replace('simulate-evm','verify-evm') &&
            req.headers().authorization==='Bearer local-admin'){
          const {transactionHash,simulationReviewHash,persistBinding,signedTransaction}=req.postDataJSON();
          if(signedTransaction!==wire) errors.push('unexpected test signature');
          verifications.push({simulationReviewHash,persistBinding});
          if(persistBinding) return reply(route,{...registration,transactionHash,
            tracking:{...registration.tracking,transactionHash}});
          if(!context) return reply(route,{quoteId:quote.quoteId,preparationHash:prepared.preparationHash,
            transactionHash,signer:prepared.transaction.from,signatureVerified:true,templateMatched:true,
            submitted:false,productionReady:false});
          return reply(route,{...verification,transactionHash});
        }
        if(req.method()==='POST' && name===target && req.headers().authorization==='Bearer local-admin'){
          calls.push(req.postData()===null?null:req.postDataJSON());
          return reply(route,await response);
        }
      }
      errors.push(req.method()+' '+name);
      return route.abort();
    });
    await page.addInitScript(origin=>sessionStorage.setItem('xone-api-token:'+origin,'local-admin'),origin);
    if(walletCase){
      assert(review);
      const {transaction,snapshotRef:{block},rpcObservations}=prepared;
      await page.addInitScript(pancakeWalletProvider,{prepared:{transaction,snapshotRef:{block},rpcObservations},wire,install:true});
    }
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    const choice=page.locator('#pancakeSourceMode');
    assert(await choice.isHidden());
    await page.selectOption('#sellToken',request.sellToken);
    await page.selectOption('#buyToken',request.buyToken);
    await page.selectOption('#quoteKind',quote.kind);
    await page.fill('#amount',request.sellAmount??request.buyAmount);
    if(quote.kind==='EXACT_OUT') await page.fill('#maxSell',request.maxSellAmount);
    await page.fill('#caller',request.caller);
    await page.fill('#recipient',request.recipient);
    await page.click('#prepareButton');
    await choice.waitFor();
    assert.equal(await choice.inputValue(),discovery?'discovery':context?'context':'local');
    assert.equal((await choice.locator('option:checked').textContent()).includes('交易准备时核验的合约代码'),code);
    const status=page.locator('#preparation');
    const simulate=()=>page.click('#independentButton');
    if(!context){
      await simulate();
      await status.filter({hasText:'未请求 RPC 状态证明'}).waitFor();
      await choice.selectOption(mode);
    }
    if(context){
      if(walletCase){
        await page.click('#preparedVerify summary');
        await page.click('#preparedWalletConnect');
        await page.locator('#preparedWalletStatus').filter({hasText:request.caller}).waitFor();
        assert(await page.isDisabled('#preparedWalletTrust'));
        assert(await page.isDisabled('#preparedTrust') && await page.isDisabled('#preparedCheck'));
      }
      const options=await choice.evaluate(s=>[...s.options].filter(o=>!o.disabled).map(o=>o.value));
      assert.deepEqual(options,discovery?['discovery']:
        chain.pools[0].execution.pancakeStorageDiscovery===true?['context','discovery']:['context']);
      const verified={...proof};
      delete verified[code?'preparedCode':discovery?'storageDiscovery':'executionContext'];
      response={...plain,sourceAccountProofs:verified};
    }else if(refresh){
      const {refreshed,...verified}=proof;
      assert.equal(refreshed,true);
      response={...plain,sourceAccountProofs:verified};
    }else if(header){
      // Keep the same state root and counts but drop the requested header assurance.
      response={...plain,sourceAccountProofs:{...proof,
        authority:'RPC_OBSERVED_HEADER_STATE_ROOT',headerHashVerified:false}};
    }
    await simulate();
    await status.filter({hasText:'独立模拟失败'}).waitFor();
    // A response requested before a selection change cannot publish success.
    const canSwitch=!context||(!discovery&&chain.pools[0].execution.pancakeStorageDiscovery===true);
    if(canSwitch){
      let release;
      response=new Promise(resolve=>{release=resolve;});
      const started=page.waitForRequest(origin+target);
      await simulate();
      await started;
      await choice.selectOption(context?'discovery':refresh?'header':header?'proof':'local');
      release(evidence);
      await choice.selectOption(mode);
      assert.match(await status.textContent(),/模拟模式已变化/);
    }
    response=evidence;
    await simulate();
    await status.filter({hasText:header?'已核对报价区块头哈希，未验证共识和最终性':'未独立验证区块头'}).waitFor();
    const summary=await status.textContent();
    assert(summary.includes(proof.accounts+' 个账户和 '+proof.storageSlots+' 个存储槽'));
    assert(summary.includes('执行费 '+evidence.fees.evmFeeWei+' wei'));
    assert(summary.includes('生产资格未开放'));
    assert.equal(summary.includes('已用证明刷新本次模拟状态'),refresh);
    assert.equal(summary.includes('仅按上海规则投影模拟'),context);
    assert.equal(summary.includes('自动补齐并验证了'),discovery);
    assert.equal(summary.includes('已使用交易准备时核验的 5 份合约代码'),code);
    if(discovery) assert(summary.includes('自动补齐并验证了 '+proof.storageDiscovery.addedSlots+' 个存储槽'));
    const wanted={checkPancakeSourceState:true};
    if(header) wanted.checkPancakeSourceHeader=true;
    if(refresh) wanted.refreshPancakeSourceState=true;
    if(context) wanted.refreshPancakeBlockContext=true;
    if(discovery) wanted.discoverPancakeStorage=true;
    assert.deepEqual(calls,context?(canSwitch?[wanted,wanted,wanted]:[wanted,wanted]):[null,wanted,wanted,wanted]);
    if(walletCase){
      const c=proof.executionContext,trust=page.locator('#preparedWalletTrust');
      const attempt=async()=>{
        await trust.check();
        await page.click('#preparedWalletSign');
        await page.locator('#preparedStatus').filter({hasText:'模拟复查或签名未完成'}).waitFor();
      };
      const prompts=()=>page.evaluate(()=>window.ethereum.signed.length);
      await attempt();
      assert.equal(await prompts(),0);
      assert.equal(reviews.length,0);
      await page.evaluate(c=>{
        const hex=x=>'0x'+BigInt(x).toString(16);
        Object.assign(window.ethereum.head,{hash:c.blockHash,timestamp:hex(c.timestamp),gasLimit:hex(c.gasLimit),
          baseFeePerGas:hex(c.baseFee),mixHash:c.prevrandao,miner:c.coinbase});
      },c);
      if(broadcast){
        reviewed=review;
        const outcome=await checkPancakeBroadcast(page,{
          approved:broadcast==='approved',quote,prepared,wire,reviews,verifications,receipts,
          reviewHash:evidence.simulationReviewHash,
          invalidate:bad=>{reviewed=bad?{...review,simulationReviewHash:'0'.repeat(64)}:review;}
        });
        broadcasts.push({mode,kind:quote.kind,forward:request.sellToken===chain.pools[0].token0,outcome});
        await page.close();
        continue;
      }
      await attempt();
      assert.equal(await prompts(),0);
      const reviewBody={simulationReviewHash:evidence.simulationReviewHash};
      assert.deepEqual(reviews,[reviewBody]);
      reviewed=review;
      // Router review changes while the prompt is open.
      await attempt();
      assert.deepEqual(reviews,[reviewBody,reviewBody,reviewBody]);
      assert.equal(await prompts(),1);
      // H+1 changes while the prompt is open. Stop before the second review.
      await page.evaluate(()=>{window.ethereum.onPrompt=()=>{
        const {head}=window.ethereum;
        head.hash=head.hash.slice(0,-1)+(head.hash.endsWith('0')?'1':'0');
      };});
      await attempt();
      assert.equal(await prompts(),2);
      assert.equal(reviews.length,4);
      assert.equal(verifications.length,0);
      await page.evaluate(hash=>{
        window.ethereum.head.hash=hash;
        delete window.ethereum.onPrompt;
      },c.blockHash);
      await trust.check();
      await page.click('#preparedWalletSign');
      await page.locator('#preparedStatus').filter({hasText:'签名和交易模板一致'}).waitFor();
      assert.deepEqual(reviews,Array(6).fill(reviewBody));
      assert.deepEqual(verifications,[{...reviewBody,persistBinding:undefined}]);
      // A new simulation cancels an outstanding prompt.
      await page.evaluate(()=>{window.ethereum.onPrompt=()=>new Promise(resolve=>{window.releasePrompt=resolve;});});
      await trust.check();
      await page.click('#preparedWalletSign');
      await page.waitForFunction(()=>!!window.releasePrompt);
      response=plain;
      await simulate();
      await status.filter({hasText:'独立模拟失败'}).waitFor();
      await page.evaluate(()=>window.releasePrompt());
      assert.equal(reviews.length,7);
      assert.equal(verifications.length,1);
      assert(await trust.isDisabled() && !await trust.isChecked());
      assert(await page.isDisabled('#preparedTrust'));
      response=evidence;
      await simulate();
      await status.filter({hasText:'本地EVM独立执行通过'}).waitFor();
      const outcome=text=>page.locator('#preparedStatus').filter({hasText:text}).waitFor();
      // A valid review must not authorize a different payer's signature.
      const reviewedCount=reviews.length;
      await manualCheck(page,prepared,true,true);
      await outcome('本地核签未通过，未发送签名原文');
      assert.equal(reviews.length,reviewedCount);
      assert.equal(verifications.length,1);
      reviewed={...review,simulationReviewHash:'0'.repeat(64)};
      await manualCheck(page,prepared);
      await outcome('模拟复查未通过');
      assert.equal(verifications.length,1);
      reviewed=review;
      await manualCheck(page,prepared);
      await outcome('本次未登记');
      assert.deepEqual(verifications[1],{...reviewBody,persistBinding:undefined});
      for(const mutation of ['missing','wrong','valid']){
        registration=structuredClone(registered);
        const binding=registration.tracking.registration;
        if(mutation==='missing') delete binding.simulationReviewHash;
        if(mutation==='wrong') binding.simulationReviewHash='0'.repeat(64);
        await manualCheck(page,prepared,true);
        await outcome(mutation==='valid'?'已登记，可读取跟踪首页复查':'核签或登记结果未确认');
      }
      assert.deepEqual(verifications.slice(2),Array(3).fill({...reviewBody,persistBinding:true}));
      // Hold review open. Even an identical simulation invalidates consent.
      for(const expire of [false,true]){
        let release;
        reviewed=new Promise(resolve=>{release=resolve;});
        const started=page.waitForRequest(origin+target.replace('simulate-evm','review-evm'));
        await manualCheck(page,prepared);
        await started;
        if(expire) await page.clock.setFixedTime(new Date(quote.validity.expiresAtMs));
        else await simulate();
        release(review);
        if(expire) await page.locator('#preparedVerify').waitFor({state:'hidden'});
        else await status.filter({hasText:'本地EVM独立执行通过'}).waitFor();
        assert(!await page.isChecked('#preparedTrust') && await page.isDisabled('#preparedCheck'));
        assert.equal(verifications.length,5);
      }
      assert.deepEqual(reviews,Array(14).fill(reviewBody));
    }
    if(!context){
      await page.click('#preparedVerify summary');
      await manualCheck(page,prepared);
      await page.locator('#preparedStatus').filter({hasText:'本次未登记'}).waitFor();
      assert.deepEqual(reviews,[]);
      assert.deepEqual(verifications,[{simulationReviewHash:undefined,persistBinding:undefined}]);
      await choice.selectOption('local');
      assert.match(await status.textContent(),/模拟模式已变化/);
      await choice.selectOption('refresh');
    }
    await page.fill('#evmGasLimit','499999');
    assert(await choice.isHidden());
    assert.equal(await choice.inputValue(),'local');
    results.push({kind:quote.kind,forward:request.sellToken===chain.pools[0].token0,header,refresh,context,discovery,code,fileless:mode==='rpc',requests:calls.length,reviews:reviews.length,verifications:verifications.length});
    await page.close();
  }
  assert.deepEqual(errors,[]);
  assert.equal(broadcasts.filter(b=>b.mode==='rpc').length,5);
  assert.equal(broadcasts.filter(b=>b.mode==='context').length,4);
  const report=JSON.stringify({passed:true,intercepted:true,results,broadcasts});
  if(process.env.XONE_BROWSER_OUTPUT){
    await mkdir(process.env.XONE_BROWSER_OUTPUT,{recursive:true});
    await writeFile(path.join(process.env.XONE_BROWSER_OUTPUT,'proof-browser.json'),report);
  }
  console.log(report);
}finally{
  await browser.close();
}
