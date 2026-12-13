import {createServer} from 'node:http';
import {readFile,writeFile,mkdir,rm} from 'node:fs/promises';
import {createWriteStream} from 'node:fs';
import {spawn} from 'node:child_process';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import path from 'node:path';
import assert from 'node:assert/strict';
import {hash} from './build-fixture.js';
const require=createRequire(import.meta.url),{chromium}=require(process.env.PLAYWRIGHT_MODULE||'playwright');
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'../..');
const output=process.env.XONE_EVM_RPC_BROWSER_OUTPUT||path.join(root,'integration/artifacts/local/evm-rpc-browser');
await mkdir(output,{recursive:true});const infoFile=path.join(output,'info.json');await rm(infoFile,{force:true});
const {ethers}=require(path.join(root,'integration/.runtime/stable-reference/node_modules/ethers'));
const allowed={'/':'index.html','/src/app.js':'src/app.js','/src/model.js':'src/model.js','/src/wallet.js':'src/wallet.js','/src/styles.css':'src/styles.css','/src/keccak.js':'src/keccak.js'};
allowed['/src/evm-signer.js']='src/evm-signer.js';
const server=createServer(async(req,res)=>{try{const file=allowed[new URL(req.url,'http://local').pathname];if(!file){res.writeHead(404);return res.end();}res.setHeader('Content-Type',file.endsWith('.js')?'application/javascript':file.endsWith('.css')?'text/css':'text/html');res.end(await readFile(path.join(root,'frontend',file)));}catch{res.writeHead(500);res.end();}});
await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));const origin=`http://127.0.0.1:${server.address().port}`;
const target=process.env.CARGO_TARGET_DIR||path.join(root,'dex-router/target');
const child=spawn(path.join(target,'debug/examples/evm_preparation_frontend_harness'),[infoFile,origin],{cwd:root,stdio:['ignore','pipe','pipe']});
const log=createWriteStream(path.join(output,'harness.log'));child.stdout.pipe(log);child.stderr.pipe(log);
const report={passed:false,checks:[],scope:'RETAINED_ORIGINAL_STATE_LOOPBACK_RPC_BROWSER',publicTransactionsSubmitted:false,production_ready:false};let browser,page;
try{
 let info;for(let i=0;i<600;i++){try{info=JSON.parse(await readFile(infoFile,'utf8'));break;}catch{}if(child.exitCode!==null)throw Error(`harness exited ${child.exitCode}`);await new Promise(resolve=>setTimeout(resolve,100));}assert(info,'harness startup timeout');
 browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});page=await browser.newPage({viewport:{width:1360,height:1100},locale:'zh-CN'});
 await page.addInitScript(()=>{
  sessionStorage.setItem('xone-api-base:'+location.pathname+location.search,'http://127.0.0.1:1');
  localStorage.setItem('xone-api-base','http://127.0.0.1:1');
 });
 const optionsUrl=info.api+'/v1/quote-options';
 await page.route(optionsUrl,async route=>{
  const response=await route.fetch();
  if(!response.ok())return route.fulfill({response});
  const options=await response.json();
  options.limits.maxHops=1;
  return route.fulfill({response,json:options});
 });
 await page.goto(`${origin}/?api=${encodeURIComponent(info.api)}`);await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');
 await page.waitForFunction(()=>Array.from(document.querySelector('#chainKey').options).some(o=>o.value==='evm:31337'));
 assert.equal(await page.locator('#apiBase').inputValue(),info.api);
 assert.equal(await page.locator('#amount').inputValue(),'');
 await page.selectOption('#chainKey','evm:31337');await page.selectOption('#sellToken',info.request.sellToken);await page.selectOption('#buyToken',info.request.buyToken);
 const maxHops=page.locator('#maxHops');
 assert.equal(await maxHops.getAttribute('max'),'1');
 assert.equal(await maxHops.inputValue(),'1');
 await page.unroute(optionsUrl);
 await page.click('#refreshButton');
 await page.waitForFunction(()=>Number(document.querySelector('#maxHops').max)>=2);
 assert(Number(await maxHops.getAttribute('max'))>=2);
 assert.equal(await maxHops.inputValue(),String(Math.min(3,Number(await maxHops.getAttribute('max')))));
 report.checks.push('explicit_router_url_and_restored_hop_limit_after_refresh');
 await maxHops.fill('2');
 assert.match(await page.locator('#executionAddressHint').textContent(),/非零小写 EVM 地址/);
 assert(await page.locator('#evmFeeOptions').isVisible());assert(await page.locator('#sourceAccount').isHidden());assert(await page.locator('.wallet-panel').isHidden());report.checks.push('evm_fees_and_account_controls_are_chain_specific');
 const wallet=ethers.Wallet.createRandom(),other=ethers.Wallet.createRandom();
 const caller=wallet.address.toLowerCase();
 let exactIn;
 for(const kind of ['EXACT_IN','EXACT_OUT']){
  await page.selectOption('#quoteKind',kind);
  if(kind==='EXACT_IN')await page.fill('#amount',info.request.sellAmount);
  else {await page.fill('#amount',exactIn.grossBuyAmount);await page.fill('#maxSell',info.request.sellAmount);}
  await page.fill('#caller','');await page.fill('#recipient','');
  const endpoint=kind==='EXACT_IN'?'/v1/quote':'/v1/quote-exact-out';
  const isQuote=r=>r.url()===info.api+endpoint&&r.request().method()==='POST';
  let estimate;
  for (const trigger of ['manual','enter','automatic']) {
   const response=page.waitForResponse(isQuote);
   if(trigger==='manual')await page.click('#calculateButton');
   else if(trigger==='enter')await page.press('#amount','Enter');
   else await page.check('#autoQuote');
   const raw=await response;
   estimate=await raw.json();
   assert.equal(raw.status(),200,JSON.stringify(estimate));
   assert.equal(estimate.estimateOnly,true);
   assert.equal(estimate.quoteId,undefined);
   assert.equal(estimate.executionBinding,undefined);
   assert.equal(estimate.executionBindingHash,undefined);
   const body=raw.request().postDataJSON();
   assert.equal(body.caller,undefined);
   assert.equal(body.recipient,undefined);
   assert.equal(body.constraints.maxHops,2);
   await page.waitForFunction(amount=>document.querySelector('[data-testid="buy-amount"]')?.textContent===amount,estimate.grossBuyAmount);
   assert.equal(await page.locator('#error').textContent(),'');
   assert.equal(await page.locator('#preparation').textContent(),'');
   await page.uncheck('#autoQuote');
   report.checks.push(`${kind}_${trigger}_estimate_omits_accounts_and_uses_selected_hops`);
  }
  if(kind==='EXACT_IN')exactIn=estimate;
  await page.getByRole('heading',{name:'兑换量估算'}).waitFor();
  await page.click('#prepareButton');
  await page.locator('#preparation').filter({hasText:'请填写调用方和收款方地址'}).waitFor();
  assert.equal(await page.locator('#error').textContent(),'');
  await page.fill('#caller',caller);await page.fill('#recipient',info.request.recipient);
  assert((await page.locator('#result').innerText()).includes(estimate.grossBuyAmount));
  report.checks.push(`${kind}_estimate_survives_address_changes_and_has_no_quote_id`);
  await page.waitForFunction(()=>!document.querySelector('#prepareButton').disabled);
  const fundedResponse=page.waitForResponse(r=>r.url()===info.api+'/v1/quotes'&&r.request().method()==='POST');
  const preparedResponse=page.waitForResponse(r=>r.url().endsWith('/prepare-evm')&&r.request().method()==='POST');
  await page.click('#prepareButton');
  const funded=await fundedResponse, q=await funded.json();
  assert.equal(funded.status(),200,JSON.stringify(q));
  assert.equal(funded.request().postDataJSON().mode,kind);
  assert.equal(funded.request().postDataJSON().kind,undefined);
  assert.equal(funded.request().postDataJSON().verification,'FAST');
  assert.equal(q.verification.level,'INDICATIVE');
  assert.equal(funded.request().postDataJSON().caller,caller);
  assert.equal(funded.request().postDataJSON().recipient,info.request.recipient);
  const prepRaw=await preparedResponse;const prep=await prepRaw.json();assert.equal(prepRaw.status(),200,JSON.stringify(prep));assert.equal(prep.ready,true);assert.equal(prep.quoteKind,kind);assert.equal(prep.quoteId,q.quoteId);assert.equal(prep.quoteViewId,q.quoteViewId);assert.equal(prep.signed,false);assert.equal(prep.submitted,false);assert.equal(prep.chainFeesComplete,false);assert.equal(prep.transaction.type,'0x2');report.checks.push(`${kind}_rpc_preparation_matches_current_quote`);
  await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('EVM账户检查通过'));
  assert.equal(funded.request().postDataJSON().statePolicy,undefined);
  assert.equal(q.validity.maxBlock,null);
  assert.equal(q.observedHead,null);
  assert.equal(q.finality,'UNKNOWN');
  const details=await page.innerText('#result');
  assert(details.includes('执行绑定：xone-execution-binding/1 · '+q.executionBindingHash));
  assert(details.includes('执行顺序：1.1 '+q.executionBinding.steps[0].poolId));
  assert(details.includes('池适配器：'+q.executionBinding.steps[0].protocol+' · '+q.executionBinding.steps[0].adapterVersion));
  assert(details.includes('响应时快照年龄：'+q.stateAgeMs+' 毫秒'));
  assert(details.includes('链头观测：未请求'));
  assert(details.includes('报价到期时间：'+new Date(q.validity.expiresAtMs).toISOString()));
  assert(await page.locator('#independentButton').isDisabled());assert(await page.locator('#walletSign').isDisabled());assert(await page.locator('#walletSubmit').isDisabled());report.checks.push(`${kind}_independent_and_wallet_boundaries_stay_closed`);
  const downloaded=page.waitForEvent('download');await page.click('#downloadButton');const download=await downloaded;const destination=path.join(output,`${kind}-download.json`);await download.saveAs(destination);assert.deepEqual(JSON.parse(await readFile(destination,'utf8')),prep);report.checks.push(`${kind}_download_preserves_rpc_and_unsigned_commitments`);
  await writeFile(path.join(output,`${kind}-preparation.json`),JSON.stringify(prep,null,2)+'\n');
  await page.screenshot({path:path.join(output,`${kind}-complete.png`),fullPage:true});
  const unsigned=JSON.parse(await readFile(destination,'utf8')).unsignedTransaction;
  const {type,chainId,to,value,data,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,accessList}=ethers.utils.parseTransaction(unsigned);
  assert.equal(chainId,31337);
  const template={type,chainId,to,value,data,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,accessList};
  const url=info.api+'/v1/quotes/'+encodeURIComponent(q.quoteId)+'/preparations/'+prep.preparationHash+'/verify-evm';
  let verificationRequests=0;
  const countChecks=req=>{if(req.url()===url && req.method()==='POST')verificationRequests++;};
  page.on('request',countChecks);
  const submitSignature=async signer=>{
    const wire=await signer.signTransaction(template);
    const digest=ethers.utils.keccak256(wire);
    await page.fill('#preparedHash',digest);
    await page.fill('#preparedWire',wire);
    assert(await page.isDisabled('#preparedCheck'));
    await page.check('#preparedTrust');
    const response=signer===wallet? page.waitForResponse(r=>r.url()===url && r.request().method()==='POST'):
      page.locator('#preparedStatus').filter({hasText:'核签未通过'}).waitFor();
    await page.click('#preparedCheck');
    const raw=await response;
    assert((await page.inputValue('#preparedWire'))==='');
    assert(!await page.isChecked('#preparedTrust'));
    if(raw)assert(!(await raw.text()).includes(wire));
    return raw;
  };
  await page.click('#preparedVerify summary');
  assert(await page.isHidden('#preparedRegisterOption'));
  assert(await page.isHidden('#preparedRegister'));
  await submitSignature(other);
  assert.equal(verificationRequests,0);
  const verifiedSignature=await submitSignature(wallet);
  page.off('request',countChecks);
  assert.equal(verificationRequests,1);
  assert.equal(verifiedSignature.status(),200);
  const signatureResult=await verifiedSignature.json();
  assert.equal(signatureResult.signer,caller);
  assert.equal(signatureResult.submitted,false);
  assert.equal(signatureResult.productionReady,false);
  await page.locator('#preparedStatus').filter({hasText:'签名和交易模板一致'}).waitFor();
  assert(await page.isDisabled('#walletSubmit'));
  await page.fill('#preparedWire','0x02');
  await page.fill('#evmGasLimit','500001');
  assert(await page.isHidden('#preparedVerify'));
  assert((await page.inputValue('#preparedWire'))==='');
  assert.equal(await page.textContent('#preparedStatus'),'');
  await page.fill('#evmGasLimit','500000');
  report.checks.push(kind+'_prepared_signature_wrong_signer_valid_signer_and_invalidation');
  const changeWire=async route=>{
    if(route.request().method()!=='POST')return route.continue();
    const response=await route.fetch(),p=await response.json();
    assert.equal(p.ready,true);
    const component=p.component.preparation??p.component;
    component.unsigned_transaction=p.unsignedTransaction=p.unsignedTransaction.slice(0,-2)+'80';
    delete component.preparation_hash;
    component.preparation_hash=hash(component);
    if (p.component.preparation) {
      delete p.component.exact_out_preparation_hash;
      p.component.exact_out_preparation_hash=hash(p.component);
    }
    p.rpcPreparation.component=p.component;
    delete p.rpcPreparation.rpc_preparation_hash;
    p.rpcPreparation.rpc_preparation_hash=hash(p.rpcPreparation);
    delete p.preparationHash;
    p.preparationHash=hash(p);
    return route.fulfill({response,json:p});
  };
  await page.route('**/prepare-evm',changeWire);
  await page.click('#prepareButton');
  await page.locator('#preparation').filter({hasText:'EVM交易准备与当前报价、账户或费用不一致'}).waitFor();
  assert(await page.isDisabled('#downloadButton'));
  assert(await page.isDisabled('#independentButton'));
  await page.unroute('**/prepare-evm',changeWire);
  report.checks.push(kind+'_rehashed_unsigned_wire_rejected');
  // The response with an altered digest must not reach transaction preparation.
  const changedBinding=route=>route.request().method()==='POST'
    ? route.fulfill({status:200,headers:{'access-control-allow-origin':origin},json:{...q,executionBindingHash:'0'.repeat(64)}})
    : route.continue();
  await page.route(info.api+'/v1/quotes',changedBinding);
  const sent=[];
  const track=req=>{if(req.method()==='POST')sent.push(new URL(req.url()).pathname);};
  page.on('request',track);
  await page.click('#prepareButton');
  await page.locator('#preparation').filter({hasText:'交易计划与请求、执行顺序或费用不一致'}).waitFor();
  assert.deepEqual(sent,['/v1/quotes']);
  assert(await page.isDisabled('#downloadButton'));
  assert(!(await page.innerText('#result')).includes(q.quoteId));
  page.off('request',track);
  await page.unroute(info.api+'/v1/quotes',changedBinding);
  (report.simulatedBinding??=[]).push(kind+'_reject_changed_execution_binding');
  // This loopback RPC harness has no independent simulation worker.
  const posts=[];
  const recordPost=req=>{if(req.method()==='POST')posts.push(new URL(req.url()).pathname);};
  page.on('request',recordPost);
  await page.selectOption('#quoteVerification','VERIFIED');
  assert(await page.locator('#downloadButton').isDisabled());
  await page.getByRole('heading',{name:'兑换量估算'}).waitFor();
  assert(!(await page.locator('#result').textContent()).includes(q.quoteId));
  const verified=page.waitForResponse(r=>r.url()===info.api+'/v1/quotes'&&r.request().method()==='POST');
  await page.click('#prepareButton');
  const denied=await verified;
  assert.deepEqual(denied.request().postDataJSON(),{...funded.request().postDataJSON(),verification:'VERIFIED'});
  assert.equal(denied.status(),422);
  assert.equal((await denied.json()).error,'INDEPENDENT_SIMULATION_UNAVAILABLE');
  await page.locator('#preparation').filter({hasText:'INDEPENDENT_SIMULATION_UNAVAILABLE'}).waitFor();
  assert(await page.locator('#downloadButton').isDisabled());
  await page.selectOption('#quoteVerification','FAST');
  page.off('request',recordPost);
  assert.deepEqual(posts,['/v1/quotes']);
  report.checks.push(`${kind}_verified_retracts_fast_quote_and_never_falls_back`);
  await page.click('#prepareButton');
  await page.waitForFunction(()=>!document.querySelector('#downloadButton').disabled);
  await page.fill('#maxAgeBlocks','0');
  assert(await page.isDisabled('#downloadButton'));
  assert.equal(await page.locator('[data-testid="buy-amount"]').count(),0);
  await page.fill('#maxAgeBlocks','');
  await page.click('#calculateButton');
  await page.locator('[data-testid="buy-amount"]').waitFor();
  await page.click('#prepareButton');
  await page.waitForFunction(()=>!document.querySelector('#downloadButton').disabled);
  await page.fill('#recipient','');assert(await page.locator('#downloadButton').isDisabled());
  await page.getByRole('heading',{name:'兑换量估算'}).waitFor();
  await page.fill('#recipient',info.request.recipient);
  await page.fill('#evmPriorityFee','4000000000');assert(await page.locator('#downloadButton').isDisabled());await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('优先费不能大于'));
  assert(await page.locator('#downloadButton').isDisabled());await page.fill('#evmPriorityFee','1000000000');report.checks.push(`${kind}_changed_fee_parameters_invalidate_old_wire_and_reject_bad_budget`);
 }
 const isExactIn=r=>r.url()===info.api+'/v1/quote'&&r.request().method()==='POST';
 const exactOutAmount=await page.locator('[data-testid="buy-amount"]').textContent();
 await page.fill('#caller','');
 await page.fill('#recipient','');
 await page.check('#autoQuote');
 const exactOutReverseResponse=page.waitForResponse(isExactIn);
 await page.click('#flipButton');
 assert.equal(await page.inputValue('#quoteKind'),'EXACT_IN');
 assert.equal(await page.inputValue('#amount'),exactOutAmount);
 assert.equal(await page.inputValue('#maxSell'),'');
 const exactOutReverse=await exactOutReverseResponse, exactOutReverseEstimate=await exactOutReverse.json();
 assert.equal(exactOutReverse.status(),200,JSON.stringify(exactOutReverseEstimate));
 const exactOutReverseBody=exactOutReverse.request().postDataJSON();
 assert.equal(exactOutReverseBody.sellToken,info.request.buyToken);
 assert.equal(exactOutReverseBody.buyToken,info.request.sellToken);
 assert.equal(exactOutReverseBody.sellAmount,exactOutAmount);
 for(const field of ['caller','recipient','buyAmount','maxSellAmount']) assert.equal(exactOutReverseBody[field],undefined);
 await page.waitForFunction(amount=>document.querySelector('[data-testid="buy-amount"]')?.textContent===amount,exactOutReverseEstimate.grossBuyAmount);
 report.checks.push('exact_out_flip_requotes_previous_output_as_fixed_reverse_input');
 await page.uncheck('#autoQuote');

 await page.selectOption('#quoteKind','EXACT_OUT');
 await page.fill('#amount',exactIn.grossBuyAmount);
 await page.fill('#maxSell',info.request.sellAmount);
 await page.click('#flipButton');
 assert.equal(await page.inputValue('#quoteKind'),'EXACT_OUT');
 assert.equal(await page.inputValue('#amount'),'');
 assert.equal(await page.inputValue('#maxSell'),'');
 await page.locator('#result').filter({hasText:'请输入目标买入数量和最大卖出数量'}).waitFor();
 report.checks.push('unquoted_exact_out_flip_clears_both_amounts');
 await page.click('#flipButton');

 await page.selectOption('#quoteKind','EXACT_IN');
 await page.fill('#amount',info.request.sellAmount);
 await page.click('#flipButton');
 assert.equal(await page.inputValue('#amount'),'');
 await page.locator('#result').filter({hasText:'请输入新卖出币种的数量'}).waitFor();
 report.checks.push('unquoted_exact_in_flip_clears_old_amount');

 await page.fill('#caller','');
 await page.fill('#recipient','');
 await page.fill('#amount',info.request.sellAmount);
 const forwardResponse=page.waitForResponse(isExactIn);
 await page.click('#calculateButton');
 const forward=await forwardResponse, forwardEstimate=await forward.json();
 assert.equal(forward.status(),200,JSON.stringify(forwardEstimate));
 await page.waitForFunction(amount=>document.querySelector('[data-testid="buy-amount"]')?.textContent===amount,forwardEstimate.grossBuyAmount);

 await page.click('#flipButton');
 assert.equal(await page.inputValue('#sellToken'),info.request.buyToken);
 assert.equal(await page.inputValue('#buyToken'),info.request.sellToken);
 assert.equal(await page.inputValue('#amount'),forwardEstimate.grossBuyAmount);
 const reverseResponse=page.waitForResponse(isExactIn);
 await page.check('#autoQuote');
 const reverse=await reverseResponse, reverseEstimate=await reverse.json();
 assert.equal(reverse.status(),200,JSON.stringify(reverseEstimate));
 const reverseBody=reverse.request().postDataJSON();
 assert.equal(reverseBody.sellToken,info.request.buyToken);
 assert.equal(reverseBody.buyToken,info.request.sellToken);
 assert.equal(reverseBody.sellAmount,forwardEstimate.grossBuyAmount);
 assert.equal(reverseBody.constraints.maxHops,2);
 assert.equal(reverseBody.caller,undefined);
 assert.equal(reverseBody.recipient,undefined);
 await page.waitForFunction(amount=>document.querySelector('[data-testid="buy-amount"]')?.textContent===amount,reverseEstimate.grossBuyAmount);
 report.checks.push('exact_in_flip_requotes_previous_output_as_reverse_input');

 // Keep injected UI failures separate from the real Router and RPC checks.
 const headers={'access-control-allow-origin':origin,'access-control-expose-headers':'Retry-After'};
 let estimates=0;
 await page.route(info.api+'/v1/quote',route=>{
  if(route.request().method()!=='POST')return route.continue();
  ++estimates;
  if(estimates===1)return route.fulfill({status:429,headers:{...headers,'retry-after':'2'},json:{error:'RATE_LIMITED'}});
  if(estimates===2)return route.fulfill({status:504,headers,json:{error:'BUDGET_EXHAUSTED'}});
  if(estimates===3)return route.fulfill({status:504,headers,json:{error:'TRAVERSAL_BUDGET_EXHAUSTED'}});
  return route.fulfill({status:200,headers,json:{...reverseEstimate,
   quality:{...reverseEstimate.quality,budgetExhausted:true,budgetReasons:['ALLOCATION_DEADLINE','POOL_LIMIT']}}});
 });
 await page.click('#calculateButton');
 await page.locator('#error').filter({hasText:'间隔 2 秒'}).waitFor();
 await page.locator('#retryNotice').filter({hasText:'Router 限流'}).waitFor();
 await page.fill('#amount','12345');
 await page.press('#amount','Enter');
 await page.locator('#retryNotice').waitFor({state:'hidden',timeout:5000});
 assert.equal(estimates,1);
 await page.click('#calculateButton');
 await page.locator('#error').filter({hasText:'报价计算超时'}).waitFor();
 assert.equal(await page.locator('[data-testid="buy-amount"]').count(),0);
 await page.click('#calculateButton');
 await page.locator('#error').filter({hasText:'池状态遍历上限'}).waitFor();
 await page.uncheck('#autoQuote');
 await page.fill('#amount',forwardEstimate.grossBuyAmount);
 await page.click('#calculateButton');
 await page.locator('#result').filter({hasText:'路线分配超时 / 每跳候选池上限'}).waitFor();
 await page.route(info.api+'/v1/quotes',route=>route.request().method()==='POST'
  ? route.fulfill({status:504,headers,json:{error:'BUDGET_EXHAUSTED'}}) : route.continue());
 await page.fill('#caller',info.request.caller);
 await page.fill('#recipient',info.request.recipient);
 await page.click('#prepareButton');
 await page.locator('#preparation').filter({hasText:'报价计算超时'}).waitFor();
 assert.equal(await page.innerText('#resultHeading'),'兑换量估算');

 const watermark={numberOrSlot:'12345678',journalSeq:'9007199254740993',canonicalEpoch:'2',
  onlineGeneration:'1',timestampMs:'1700000000000',blockHash:'0x'+'a'.repeat(64)};
 const stale={error:'STATE_TOO_OLD',chainKey:'evm:31337',stateWatermark:watermark};
 const notice=page.locator('#stateNotice');
 await page.route(info.api+'/v1/quotes',route=>route.request().method()==='POST'
  ? route.fulfill({status:503,headers,json:stale}) : route.continue());
 await page.click('#prepareButton');
 await notice.filter({hasText:'报价快照已过期'}).waitFor();
 assert.match(await notice.innerText(),/区块 12345678.*日志序号 9007199254740993/);
 assert.equal(await page.locator('[data-testid="buy-amount"]').count(),0);
 for (const id of ['downloadButton','independentButton','walletSign','walletSubmit']) {
  assert(await page.isDisabled('#'+id),id);
 }
 const wrongChain=route=>route.request().method()==='POST'
  ? route.fulfill({status:503,headers,json:{...stale,error:'CHAIN_NOT_READY',chainKey:'evm:1'}})
  : route.continue();
 await page.route(info.api+'/v1/quote',wrongChain);
 await page.click('#calculateButton');
 await notice.filter({hasText:'当前链未就绪'}).waitFor();
 assert.doesNotMatch(await notice.innerText(),/12345678|9007199254740993|evm:1/);
 await page.unroute(info.api+'/v1/quote',wrongChain);
 await page.click('#calculateButton');
 await page.locator('[data-testid="buy-amount"]').waitFor();
 assert.equal(await notice.textContent(),'');
 report.simulatedQuoteState=['stale_trade_clears_estimate_and_actions','wrong_chain_ignored','manual_retry_recovers'];

 const headPolicy={consistency:'HEAD',maxAgeBlocks:0};
 await page.route(info.api+'/v1/quote',route=>route.request().method()==='POST'
  ? route.fulfill({status:200,headers,json:{...reverseEstimate,statePolicy:headPolicy,
      observedHead:reverseEstimate.snapshotRef.block,observedAtMs:Date.now(),stateAgeBlocks:0}})
  : route.continue());
 await page.fill('#maxAgeBlocks','0');
 const headResponse=page.waitForResponse(isExactIn);
 await page.click('#calculateButton');
 assert.deepEqual((await headResponse).request().postDataJSON().statePolicy,headPolicy);
 await page.locator('#result').filter({hasText:'快照落后量：0 / 0 区块'}).waitFor();
 assert((await page.innerText('#result')).includes('最终性：未知'));
 const tradeResponse=page.waitForResponse(r=>r.url()===info.api+'/v1/quotes'&&r.request().method()==='POST');
 await page.click('#prepareButton');
 assert.deepEqual((await tradeResponse).request().postDataJSON().statePolicy,headPolicy);
 await notice.filter({hasText:'报价快照已过期'}).waitFor();
 report.simulatedFreshness=['head_zero_estimate','head_zero_trade'];

 // Receipt lookups have no AbortSignal and can also report busy workers.
 const legacySignature='1'.repeat(64);
 await page.route(info.api+'/v1/transactions/'+legacySignature,route=>route.request().method()==='GET'
  ? route.fulfill({status:429,headers:{...headers,'retry-after':'60'},json:{error:'SUBMISSION_BUSY'}})
  : route.continue());
 await page.evaluate(([api,signature])=>sessionStorage.setItem('xone-last-transaction:'+api,signature),[info.api,legacySignature]);
 await page.reload();
 await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('SUBMISSION_BUSY'));
 assert(await page.isVisible('#retryNotice'));
 await page.fill('#apiBase',origin);
 await page.locator('#apiBase').dispatchEvent('change');
 assert(await page.isHidden('#retryNotice'));
 report.simulatedQuoteErrors=['rate_limit_cooldown','budget_timeouts','ordered_budget_reasons','receipt_busy_router_change'];
 report.passed=true;
}catch(error){report.error=String(error.stack||error);if(page)await page.screenshot({path:path.join(output,'failure.png'),fullPage:true}).catch(()=>{});throw error;}
finally{await writeFile(path.join(output,'report.json'),JSON.stringify(report,null,2)+'\n');await browser?.close();child.kill('SIGTERM');server.close();log.end();}
console.log(JSON.stringify({passed:true,checks:report.checks.length,publicTransactionsSubmitted:false}));
