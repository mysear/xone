/** Real local Router HTTP + Chromium integration. No quote responses are mocked. */
import {createRequire} from 'node:module';
import {createServer} from 'node:http';
import {spawn} from 'node:child_process';
import {readFile,writeFile,mkdir,stat} from 'node:fs/promises';
import {createWriteStream} from 'node:fs';
import {fileURLToPath} from 'node:url';
import path from 'node:path';
import assert from 'node:assert/strict';
const require=createRequire(import.meta.url);
const {chromium}=require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'../..');
async function boundedWait(promise,message){let timer;try{return await Promise.race([promise,new Promise((_,reject)=>{timer=setTimeout(()=>reject(new Error(message)),30000);})]);}finally{clearTimeout(timer);}}
const output=process.env.XONE_BROWSER_OUTPUT || path.join(root,'integration/artifacts/local/phase57-browser');
await mkdir(output,{recursive:true});
const mime={'.html':'text/html; charset=utf-8','.js':'application/javascript; charset=utf-8','.css':'text/css; charset=utf-8'};
const allowed={'/':'index.html','/src/app.js':'src/app.js','/src/model.js':'src/model.js','/src/wallet.js':'src/wallet.js','/src/styles.css':'src/styles.css'};
const server=createServer(async(req,res)=>{try{const file=allowed[new URL(req.url,'http://local').pathname];if(!file){res.writeHead(204);return res.end();}res.writeHead(200,{'Content-Type':mime[path.extname(file)]});res.end(await readFile(path.join(root,'frontend',file)));}catch{res.writeHead(500);res.end();}});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const origin=`http://127.0.0.1:${server.address().port}`;
const infoFile=path.join(output,'harness-info.json');
await import('node:fs/promises').then(fs=>fs.rm(infoFile,{force:true}));
const log=createWriteStream(path.join(output,'harness.log'));
const child=spawn(process.env.XONE_HARNESS_BIN || path.join(root,'dex-router/target/debug/examples/frontend_harness'),[infoFile,origin],{cwd:root,env:{...process.env,XONE_SOLANA_PYTHON_PATH:process.env.XONE_SOLANA_PYTHON_PATH||path.join(root,'integration/artifacts/local/r01-solana-rebuild/python')},stdio:['ignore','pipe','pipe']});
child.stdout.pipe(log);child.stderr.pipe(log);
let browser,page;const checks=[];const captures=[];const report={passed:false,authority:'controlled original account banks, production Router handler/math, real Chromium UI and read-only execution RPC fixture',checks,publicTransactionsSubmitted:false};
try {
  let info;
  const harnessStarted=Date.now(),startupMs=Number(process.env.XONE_HARNESS_STARTUP_MS||180000);
  assert(Number.isSafeInteger(startupMs)&&startupMs>=1000&&startupMs<=300000);
  for(let i=0;i<Math.ceil(startupMs/100);i++){try{info=JSON.parse(await readFile(infoFile,'utf8'));break;}catch{}if(child.exitCode!==null)throw new Error(`harness exit ${child.exitCode}`);await new Promise(r=>setTimeout(r,100));}
  assert(info,'harness startup timeout');report.harnessStartupMs=Date.now()-harnessStarted;
  report.metadata=await (await fetch(`${info.api}/v1/quote-options`,{headers:{Authorization:`Bearer ${info.token}`}})).json();
  browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL || 'chrome'});
  const context=await browser.newContext({viewport:{width:1360,height:1080},locale:'zh-CN',acceptDownloads:true});
  if(process.env.XONE_TEST_SUBMISSION_DIR){await context.addInitScript(({caller,pumpCaller,curveCaller,api})=>{
    function walletAccount(address){const alphabet='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';let n=0n;for(const c of address)n=n*58n+BigInt(alphabet.indexOf(c));const publicKey=new Uint8Array(32);for(let i=31;i>=0;i--){publicKey[i]=Number(n&255n);n>>=8n;}return{address,publicKey,chains:['solana:mainnet'],features:['solana:signTransaction']};}
    const account=walletAccount(caller);
    window.__xoneSignCalls=0;window.__xoneWalletMode='normal';
    const wallet={version:'1.0.0',name:'Xone controlled test wallet',icon:'data:image/svg+xml,<svg xmlns="http://www.w3.org/2000/svg"/>',chains:['solana:mainnet'],accounts:[account],features:{'standard:connect':{version:'1.0.0',connect:async()=>({accounts:wallet.accounts})},'solana:signTransaction':{version:'1.0.0',supportedTransactionVersions:['legacy'],signTransaction:async input=>{
      window.__xoneSignCalls++;if(window.__xoneWalletMode==='reject')throw new Error('用户拒绝签名');
      const encoded=btoa(String.fromCharCode(...input.transaction));const response=await fetch(`${api}/test/sign`,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({transaction:encoded})});const result=await response.json();const raw=Uint8Array.from(atob(result.signedTransaction),c=>c.charCodeAt(0));
      if(window.__xoneWalletMode==='mutate')raw[70]^=1;
      if(window.__xoneWalletMode==='delay')await new Promise(resolve=>{window.__xoneReleaseWallet=resolve;});
      return[{signedTransaction:raw}];
    }}}};
    window.__xoneUseRaydiumWallet=()=>{wallet.accounts[0]=walletAccount(caller);};
    window.__xoneUsePumpWallet=()=>{wallet.accounts[0]=walletAccount(pumpCaller);};
    window.__xoneUseCurveWallet=()=>{wallet.accounts[0]=walletAccount(curveCaller);};
    window.addEventListener('wallet-standard:app-ready',e=>e.detail.register(wallet));window.dispatchEvent(new CustomEvent('wallet-standard:register-wallet',{detail:api=>api.register(wallet)}));
  },{caller:info.raydiumBank.caller,pumpCaller:info.pumpBank.caller,curveCaller:info.curveBank.caller,api:info.api});}
  page=await context.newPage();const errors=[];page.on('pageerror',e=>errors.push(e.message));
  const mode=async m=>{const r=await fetch(`${info.api}/test/mode`,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({mode:m})});assert.equal(r.status,200);};
  const ready=()=>page.waitForFunction(()=>document.querySelector('#stateBadge').textContent==='报价成功',null,{timeout:30000});
  const quote=async()=>{const response=page.waitForResponse(r=>/\/v1\/quote(-exact-out)?$/.test(new URL(r.url()).pathname)&&r.request().method()==='POST');await page.click('#calculateButton');const r=await response;const data=await r.json();report.lastRequest=r.request().postData();report.lastResponse=data;assert.equal(r.status(),200,JSON.stringify(data));await ready();captures.push(data);return data;};
  await page.goto(`${origin}/?api=${encodeURIComponent(info.api)}`);
  await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');
  await page.waitForFunction(()=>document.querySelector('#chainKey').options.length===3);
  await page.selectOption('#chainKey','solana:mainnet-beta');
  const b=info.bank;
  await page.selectOption('#sellToken', b.pool.token0);
  await page.selectOption('#buyToken', b.pool.token1);
  await page.selectOption('#quoteKind', 'EXACT_OUT');
  await page.fill('#amount', b.target);
  await page.fill('#maxSell', '1000000000000000');
  await page.fill('#maxHops', '1');
  let q = await quote();
  assert.equal(q.requiredSellAmount, b.requiredInput);
  assert.equal(q.grossBuyAmount, b.target);
  assert.equal(q.estimateOnly, true);
  const estimateRequest = JSON.parse(report.lastRequest);
  assert.equal(Object.hasOwn(estimateRequest, 'caller'), false);
  assert.equal(Object.hasOwn(estimateRequest, 'recipient'), false);
  const protocolView = report.metadata.chains.find(c => c.chainKey === 'solana:mainnet-beta').protocolViews[0];
  assert.equal(protocolView.ready, true);
  assert.match(protocolView.capabilities.modelVersion, /^xone-protocol-capabilities\/[1-9]\d*$/);
  assert.equal(q.protocolViewIds[`${b.pool.protocol}@${b.pool.adapter_version}`], protocolView.viewId);
  checks.push('protocol_quote_view_and_versioned_capabilities_match_quote');
  assert((await page.locator('.route').innerText()).includes(b.pool.pool_id));assert((await page.locator('#result').innerText()).includes('solana:mainnet-beta / 300000000'));checks.push('real_exact_out_original_amount_and_route_snapshot_display');
  await page.fill('#caller', b.caller);
  await page.fill('#recipient', b.recipient);
  await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('SOURCE_ACCOUNT_MISSING'));assert(await page.locator('#downloadButton').isDisabled());checks.push('derived_missing_ata_blocks_unsigned_download');
  await page.fill('#sourceAccount',b.sourceTokenAccount);await page.fill('#destinationAccount',b.destinationTokenAccount);
  const boundResponse=page.waitForResponse(r=>r.url().endsWith('/v1/quote-exact-out')&&r.request().method()==='POST');
  await page.click('#prepareButton');const boundQuote=await (await boundResponse).json();
  await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('账户检查通过'),null,{timeout:30000});
  const downloadPromise=page.waitForEvent('download');await page.click('#downloadButton');const download=await downloadPromise;const downloaded=path.join(output,'unsigned-preparation.json');await download.saveAs(downloaded);const prepared=JSON.parse(await readFile(downloaded,'utf8'));assert(prepared.accountSnapshot.snapshotHash);assert.equal(prepared.accountSnapshot.source,'PREPARATION_RPC_CAPTURE');assert.equal(prepared.accounts,undefined);assert.equal(prepared.planHash,boundQuote.planHash);assert.equal(prepared.signed,false);assert.equal(prepared.submitted,false);assert.equal(prepared.simulationRequired,true);assert(prepared.unsignedTransaction);checks.push('read_only_account_check_and_actual_unsigned_transaction_download');
  if(process.env.XONE_TEST_SBF_MANIFEST_DIR){await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});checks.push('actual_cached_unsigned_wire_runs_in_independent_local_sbf');if(process.env.XONE_TEST_RPC_CAPTURE){assert((await page.locator('#preparation').innerText()).includes('RPC账户快照，非历史银行证明'));checks.push('independent_sbf_uses_server_captured_rpc_snapshot_without_wallet_bank');}}
  await page.fill('#destinationAccount','');await page.check('#createDestinationAta');await page.check('#simulatePreparation');
  await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});
  const ataDownloadPromise=page.waitForEvent('download');await page.click('#downloadButton');const ataDownload=await ataDownloadPromise;const ataFile=path.join(output,'ata-preparation.json');await ataDownload.saveAs(ataFile);const ata=JSON.parse(await readFile(ataFile,'utf8'));assert.equal(ata.accountCreation,true);assert.equal(ata.rentLamports,'2039280');assert.equal(ata.simulation.actualInput,'699');assert.equal(ata.simulation.actualOutput,'1000');assert.equal(ata.instructions.length,2);assert.equal(ata.simulation.independentProductionVerification,false);checks.push('actual_create_ata_and_swap_rpc_simulation_and_unsigned_download');
  await mode('rent_balance');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('INSUFFICIENT_RENT_BALANCE'));assert(await page.locator('#downloadButton').isDisabled());checks.push('insufficient_rent_blocks_create_and_swap');await mode('ready');
  await mode('simulation_mismatch');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('SIMULATION_AMOUNT_MISMATCH'));assert(await page.locator('#downloadButton').isDisabled());checks.push('simulation_balance_mismatch_retracts_unsigned_download');await mode('ready');
  await page.uncheck('#createDestinationAta');await page.uncheck('#simulatePreparation');await page.fill('#destinationAccount',b.destinationTokenAccount);
  await mode('delay_preparations');const delayedPrepare=page.waitForRequest(r=>new URL(r.url()).pathname.endsWith('/prepare'));await page.click('#prepareButton');await delayedPrepare;await page.check('#createDestinationAta');await new Promise(r=>setTimeout(r,1800));assert(await page.locator('#downloadButton').isDisabled());assert((await page.locator('#preparation').innerText()).includes('参数已变化'));checks.push('changed_preparation_options_reject_delayed_old_response');await page.uncheck('#createDestinationAta');await mode('ready');
  await mode('frozen');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('PREPARATION_ACCOUNT_INVALID'));assert(await page.locator('#downloadButton').isDisabled());checks.push('frozen_wallet_retracts_previous_preparation');await mode('ready');
  await page.selectOption('#quoteKind','EXACT_IN');await page.fill('#amount','1000');const exactIn=await quote();assert(exactIn.routes[0].path);assert((await page.locator('.route').innerText()).includes(b.pool.pool_id));checks.push('real_exact_in_nested_path_rendering');
  await page.selectOption('#quoteKind', 'EXACT_OUT');
  await page.fill('#maxSell', '1000000000000000');
  await mode('delay_quotes');
  await page.fill('#amount', '900');
  const oldReq = page.waitForRequest(r => r.url().endsWith('/v1/quote-exact-out'));
  await page.click('#calculateButton');
  await oldReq;
  await mode('ready');
  await page.fill('#amount', '1000');
  q = await quote();
  await new Promise(r => setTimeout(r, 1800));
  assert.equal(await page.locator('[data-testid="buy-amount"]').innerText(), '1000');
  checks.push('delayed_real_response_cannot_overwrite_new_inputs');
  await page.selectOption('#chainKey','solana:mainnet-beta');await page.selectOption('#sellToken',b.pool.token0);await page.selectOption('#buyToken',b.pool.token1);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',b.caller);await page.fill('#recipient',b.caller);await page.fill('#amount',b.target);await page.fill('#maxSell','2000');await page.fill('#sourceAccount',b.sourceTokenAccount);await page.fill('#destinationAccount','');await page.uncheck('#createDestinationAta');await page.locator('#destinationAccount').dispatchEvent('change');await page.locator('#recipient').dispatchEvent('change');
  q=await quote();await page.check('#unwrapDestinationSol');await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});
  const unwrapDownload=page.waitForEvent('download');await page.click('#downloadButton');const unwrapFile=path.join(output,'unwrap-preparation.json');await(await unwrapDownload).saveAs(unwrapFile);const unwrap=JSON.parse(await readFile(unwrapFile,'utf8'));assert.equal(unwrap.unwrapDestinationSol,true);assert.equal(unwrap.settlementAsset,'native:solana:sol');assert.equal(unwrap.expectedNativeRefundLamports,'2040280');assert.equal(unwrap.expectedPayerLamportDelta,'-4000');assert.equal(unwrap.simulation.actualOutput,'1000');assert.equal(unwrap.simulation.temporaryAccountClosed,true);assert.equal(unwrap.instructions.length,4);assert((await page.locator('#preparation').innerText()).includes('SOL'));checks.push('output_wsol_unwraps_to_native_sol_with_rent_refund_actual_wire');
  await page.fill('#recipient',b.recipient);await page.locator('#recipient').dispatchEvent('change');assert(await page.locator('#unwrapDestinationSol').isDisabled());assert(await page.locator('#downloadButton').isDisabled());await page.fill('#recipient',b.caller);await page.locator('#recipient').dispatchEvent('change');await page.fill('#destinationAccount',b.destinationTokenAccount);await page.locator('#destinationAccount').dispatchEvent('change');assert(await page.locator('#unwrapDestinationSol').isDisabled());await page.fill('#destinationAccount','');await page.locator('#destinationAccount').dispatchEvent('change');checks.push('unwrap_recipient_and_explicit_destination_guards_revoke_wire');
  await page.uncheck('#unwrapDestinationSol');await page.uncheck('#simulatePreparation');await page.fill('#recipient',b.recipient);await page.fill('#destinationAccount',b.destinationTokenAccount);q=await quote();
  await mode('advance');
  const refreshed = page.waitForResponse(response =>
    response.url() === `${info.api}/v1/quote-options` && response.status() === 200);
  await page.click('#refreshButton');
  const options = await (await refreshed).json();
  const updatedChain = options.chains.find(chain => chain.chainKey === q.chainKey);
  assert(updatedChain?.viewId);
  assert.notEqual(updatedChain.viewId, q.quoteViewId);
  await page.locator('#result').filter({hasText: '报价条件已更新'}).waitFor();
  assert.equal(await page.locator('[data-testid="buy-amount"]').count(), 0);
  assert(await page.locator('#downloadButton').isDisabled());
  checks.push('new_quote_view_retracts_old_amount_and_transaction');
  await mode('suspend');await page.click('#refreshButton');await page.waitForFunction(()=>document.querySelector('#stateBadge').textContent==='未就绪');assert(await page.locator('#calculateButton').isDisabled());await mode('restore');await page.click('#refreshButton');await page.waitForFunction(()=>!document.querySelector('#calculateButton').disabled);checks.push('parser_scope_withdrawal_and_recovery');
  const c=info.amm;await page.selectOption('#chainKey','solana:amm-local');await page.selectOption('#sellToken',c.pool.token0);await page.selectOption('#buyToken',c.pool.token1);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',c.pool.pump.user);await page.fill('#recipient',c.pool.pump.user);await page.fill('#amount',c.target);
  await page.fill('#maxSell', '1000000000000000');
  const aq=await quote();assert.equal(aq.requiredSellAmount,c.required_input);assert.equal(aq.grossBuyAmount,c.actual_output);assert.equal(BigInt(aq.outputSurplus),BigInt(c.actual_output)-BigInt(c.target));assert(!(await page.locator('#prepareButton').isDisabled()));checks.push('real_pump_swap_minimum_sell_and_original_surplus');
  await page.check('#autoQuote');
  const automatic=page.waitForResponse(r=>r.url().endsWith('/v1/quote-exact-out') && r.request().method()==='POST');await page.fill('#amount','2');const autoResponse=await automatic;const autoBody=await autoResponse.json();assert.equal(autoResponse.status(),200,JSON.stringify(autoBody));await ready();assert.equal(await page.locator('[data-testid="buy-amount"]').innerText(),autoBody.grossBuyAmount);checks.push('debounced_input_automatically_requests_real_router_quote');await page.uncheck('#autoQuote');
  const w=info.wsolBank;
  await page.uncheck('#autoQuote');const wrapOptions=page.waitForResponse(r=>r.url()===`${info.wsolApi}/v1/quote-options`&&r.status()===200);
  await page.fill('#apiBase',info.wsolApi);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await wrapOptions;
  await page.selectOption('#chainKey','solana:mainnet-beta');await page.selectOption('#sellToken',w.pool.token1);await page.selectOption('#buyToken',w.pool.token0);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',w.caller);await page.fill('#recipient',w.recipient);await page.fill('#amount',w.target);await page.fill('#maxSell','2000');await page.fill('#sourceAccount','');await page.fill('#destinationAccount',w.destinationTokenAccount);
  q=await quote();assert.equal(q.requiredSellAmount,w.requiredInput);await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('SOURCE_ACCOUNT_MISSING'));checks.push('wsol_missing_source_requires_explicit_wrap_opt_in');
  await page.check('#wrapSourceSol');await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});
  const wrappedDownload=page.waitForEvent('download');await page.click('#downloadButton');const wrapped=await wrappedDownload;const wrapFile=path.join(output,'wrap-preparation.json');await wrapped.saveAs(wrapFile);const wrap=JSON.parse(await readFile(wrapFile,'utf8'));assert.equal(wrap.sourceAccountCreation,true);assert.equal(wrap.wrapLamports,'1472');assert.equal(wrap.expectedResidualWsol,'8');assert.equal(wrap.totalFundingLamports,'2045752');assert.equal(wrap.simulation.actualInput,'1464');assert.equal(wrap.simulation.actualOutput,'1000');assert.equal(wrap.instructions.length,4);assert.equal(wrap.sourceWsolRetained,true);assert((await page.locator('#preparation').innerText()).includes('余额仍保留为WSOL'));checks.push('actual_create_wsol_transfer_sync_swap_simulation_download');
  await page.uncheck('#wrapSourceSol');assert(await page.locator('#downloadButton').isDisabled());await page.check('#wrapSourceSol');checks.push('wrap_option_change_immediately_revokes_old_wire');
  await page.check('#refundWrappedSource');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});
  const refundDownload=page.waitForEvent('download');await page.click('#downloadButton');const refundFile=path.join(output,'refund-preparation.json');await(await refundDownload).saveAs(refundFile);const refund=JSON.parse(await readFile(refundFile,'utf8'));assert.equal(refund.refundWrappedSource,true);assert.equal(refund.sourceWsolRetained,false);assert.equal(refund.expectedNativeRefundLamports,'2039288');assert.equal(refund.expectedPayerLamportDelta,'-6464');assert.equal(refund.simulation.temporaryAccountClosed,true);assert.equal(refund.instructions.length,6);assert.notEqual(refund.sourceTokenAccount,w.sourceTokenAccount);checks.push('isolated_input_refunds_unused_sol_and_rent_actual_wire');
  await page.fill('#sourceAccount',w.sourceTokenAccount);await page.locator('#sourceAccount').dispatchEvent('change');assert(await page.locator('#refundWrappedSource').isDisabled());assert(await page.locator('#downloadButton').isDisabled());await page.fill('#sourceAccount','');await page.locator('#sourceAccount').dispatchEvent('change');checks.push('explicit_source_disables_temp_refund_and_revokes_wire');
  await page.check('#refundWrappedSource');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});
  const t=info.token2022Bank;const tokenOptions=page.waitForResponse(r=>r.url()===`${info.token2022Api}/v1/quote-options`&&r.status()===200);await page.fill('#apiBase',info.token2022Api);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await tokenOptions;
  await page.selectOption('#chainKey','solana:mainnet-beta');await page.selectOption('#sellToken',t.pool.token1);await page.selectOption('#buyToken',t.pool.token0);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',t.caller);await page.fill('#recipient',t.recipient);await page.fill('#amount','1000');await page.fill('#maxSell','2000');await page.fill('#sourceAccount',t.sourceTokenAccount);await page.fill('#destinationAccount','');await page.uncheck('#wrapSourceSol');await page.check('#createDestinationAta');await page.check('#simulatePreparation');
  q=await quote();assert.equal(q.requiredSellAmount,'1502');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});const tokenDownload=page.waitForEvent('download');await page.click('#downloadButton');const tokenFile=path.join(output,'token2022-preparation.json');await(await tokenDownload).saveAs(tokenFile);const token=JSON.parse(await readFile(tokenFile,'utf8'));assert.equal(token.destinationAccountSize,182);assert.equal(token.destinationTokenAccount,t.canonicalDestination);assert.equal(token.destinationRentLamports,'2157600');assert.equal(token.totalFundingLamports,'2162600');assert.equal(token.expectedDestinationTransferFee,'26');assert.equal(token.simulation.actualOutput,'1000');assert.equal(token.simulation.destinationTransferFee,'26');assert.equal(token.instructions.length,2);assert((await page.locator('#preparation').innerText()).includes('Token2022转账费 26'));checks.push('token2022_immutable_ata_extension_rent_and_net_credit_real_download');
  await page.uncheck('#createDestinationAta');assert(await page.locator('#downloadButton').isDisabled());await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('DESTINATION_ACCOUNT_MISSING'));assert(await page.locator('#downloadButton').isDisabled());await page.check('#createDestinationAta');checks.push('token2022_creation_opt_out_revokes_wire_and_missing_ata_blocks');
  await page.fill('#sourceAccount','');await page.check('#wrapSourceSol');await page.check('#refundWrappedSource');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});const tokenRefundDownload=page.waitForEvent('download');await page.click('#downloadButton');const tokenRefundFile=path.join(output,'token2022-refund-preparation.json');await(await tokenRefundDownload).saveAs(tokenRefundFile);const tokenRefund=JSON.parse(await readFile(tokenRefundFile,'utf8'));assert.equal(tokenRefund.rentLamports,'4196880');assert.equal(tokenRefund.rentRefundLamports,'2039280');assert.equal(tokenRefund.expectedPayerLamportDelta,'-2164102');assert.equal(tokenRefund.expectedDestinationTransferFee,'26');assert.equal(tokenRefund.simulation.temporaryAccountClosed,true);assert.equal(tokenRefund.instructions.length,7);checks.push('token2022_ata_and_isolated_sol_refund_compose_with_distinct_rents');
  if(process.env.XONE_TEST_SBF_MANIFEST_DIR){await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});assert((await page.locator('#preparation').innerText()).includes('到账 1000'));checks.push('token2022_refund_independent_sbf_verifies_native_and_withheld_amounts');}
  const ray=info.raydiumBank;const rayOptions=page.waitForResponse(r=>r.url()===`${info.raydiumApi}/v1/quote-options`&&r.status()===200);await page.fill('#apiBase',info.raydiumApi);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await rayOptions;
  await page.selectOption('#chainKey','solana:mainnet-beta');await page.selectOption('#sellToken',ray.pool.token0);await page.selectOption('#buyToken',ray.pool.token1);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',ray.caller);await page.fill('#recipient',ray.recipient);await page.fill('#sourceAccount',ray.sourceTokenAccount);await page.fill('#destinationAccount',ray.destinationTokenAccount);await page.fill('#amount',ray.target);await page.fill('#maxSell',ray.requiredInput);for(const option of ['createDestinationAta','wrapSourceSol','refundWrappedSource','unwrapDestinationSol'])if(await page.locator('#'+option).isChecked())await page.uncheck('#'+option);q=await quote();assert.equal(q.requiredSellAmount,ray.requiredInput);assert(await page.locator('#createDestinationAta').isEnabled());assert(await page.locator('#wrapSourceSol').isEnabled());assert(await page.locator('#unwrapDestinationSol').isDisabled());checks.push('raydium_advertises_explicit_classic_funding_and_keeps_unwrap_context_guard');
  await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});const rayDownload=page.waitForEvent('download');await page.click('#downloadButton');const rayFile=path.join(output,'raydium-preparation.json');await(await rayDownload).saveAs(rayFile);const rayPrep=JSON.parse(await readFile(rayFile,'utf8'));assert.equal(rayPrep.instructions.length,1);assert.equal(rayPrep.instructions[0].programId,'CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C');assert.equal(rayPrep.simulation.actualInput,ray.requiredInput);assert.equal(rayPrep.simulation.actualOutput,ray.target);assert.equal(rayPrep.signed,false);assert.equal(rayPrep.submitted,false);checks.push('raydium_real_http_original_sbf_simulation_and_actual_unsigned_download');
  if(process.env.XONE_TEST_SBF_MANIFEST_DIR){await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});checks.push('raydium_independent_sbf_verifies_actual_unsigned_wire');await page.fill('#destinationAccount','');assert(await page.locator('#independentButton').isDisabled());assert(await page.locator('#downloadButton').isDisabled());await page.fill('#destinationAccount',ray.destinationTokenAccount);await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});checks.push('changed_preparation_revokes_independent_evidence');}
  if(process.env.XONE_TEST_SUBMISSION_DIR){
    await page.click('#walletConnect');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('已连接'));
    await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});
    await page.evaluate(()=>{window.__xoneWalletMode='reject';});await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('用户拒绝签名'));assert(await page.locator('#walletSubmit').isDisabled());checks.push('wallet_user_refusal_cannot_broadcast');
    await page.evaluate(()=>{window.__xoneWalletMode='mutate';});await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('修改'));assert(await page.locator('#walletSubmit').isDisabled());checks.push('wallet_modified_message_is_rejected_before_broadcast');
    await page.evaluate(()=>{window.__xoneWalletMode='delay';});await page.click('#walletSign');await page.waitForFunction(()=>typeof window.__xoneReleaseWallet==='function');await page.fill('#amount','900');await page.evaluate(()=>window.__xoneReleaseWallet());await page.waitForTimeout(200);assert(await page.locator('#walletSubmit').isDisabled());checks.push('changed_quote_rejects_delayed_wallet_signature');
    await page.evaluate(()=>{window.__xoneWalletMode='normal';});await page.fill('#amount',ray.target);q=await quote();await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});
    await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('尚未广播'),null,{timeout:30000});assert(await page.locator('#walletSubmit').isDisabled());
    let stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'})).json();assert.equal(stats.raydiumSendCalls,0);checks.push('real_wallet_signature_is_verified_without_sending');
    await page.check('#confirmSubmission');const submitted=page.waitForResponse(r=>new URL(r.url()).pathname.endsWith('/submit')&&r.request().method()==='POST');await page.click('#walletSubmit');const sent=await submitted;assert.equal(sent.status(),200,await sent.text());await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});const receiptText=await page.locator('#transactionReceipt').innerText();assert(receiptText.includes(`实际输入 ${ray.requiredInput} / 到账 ${ray.target}`));checks.push('explicit_confirmation_sends_signed_wire_and_verifies_final_receipt');await page.screenshot({path:path.join(output,'wallet-complete.png'),fullPage:true});
    const receipt=await sent.json();const finalReceipt=await(await fetch(`${info.raydiumApi}/v1/transactions/${encodeURIComponent(receipt.signature)}`,{headers:{Authorization:`Bearer ${info.token}`}})).json();assert.equal(finalReceipt.state,'FINALIZED');assert.equal(finalReceipt.settlement.actualOutput,ray.target);await writeFile(path.join(output,'wallet-receipt.json'),JSON.stringify(finalReceipt,null,2));stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'})).json();assert.equal(stats.raydiumSendCalls,1);
    await page.reload();await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});assert(await page.locator('#walletSubmit').isDisabled());assert.equal(await page.evaluate(()=>window.__xoneSignCalls),0);stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'})).json();assert.equal(stats.raydiumSendCalls,1);checks.push('page_reload_recovers_receipt_without_resigning_or_resending');
  }
  if(process.env.XONE_TEST_RPC_CAPTURE){
    await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');
    const pump=info.pumpBank;const readyOptions=page.waitForResponse(r=>r.url()===`${info.pumpApi}/v1/quote-options`&&r.status()===200);await page.fill('#apiBase',info.pumpApi);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await readyOptions;
    await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.selectOption('#chainKey','solana:mainnet-beta');await page.selectOption('#sellToken',pump.pool.token0);await page.selectOption('#buyToken',pump.pool.token1);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',pump.caller);await page.fill('#recipient',pump.recipient);await page.fill('#amount','1000');await page.fill('#maxSell','2000');await page.fill('#sourceAccount',pump.sourceTokenAccount);await page.fill('#destinationAccount',pump.destinationTokenAccount);await page.fill('#maxHops','1');q=await quote();assert.equal(q.requiredSellAmount,'1');assert.equal(q.grossBuyAmount,'48185');assert.equal(q.minBuyAmount,'1000');assert.equal(q.outputSurplus,'47185');checks.push('pump_swap_surplus_remains_distinct_from_exact_out_minimum');
    await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});const pumpDownload=page.waitForEvent('download');await page.click('#downloadButton');const pumpFile=path.join(output,'pump-amm-preparation.json');await(await pumpDownload).saveAs(pumpFile);const prepared=JSON.parse(await readFile(pumpFile,'utf8'));assert.equal(prepared.requiredInput,'1');assert.equal(prepared.quotedOutput,'48185');assert.equal(prepared.minBuyAmount,'1000');assert.equal(prepared.instructions[0].programId,'pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA');assert.equal(prepared.feeLamports,'5000');checks.push('pump_swap_actual_unsigned_download_and_original_sbf_credit');
    await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});assert((await page.locator('#preparation').innerText()).includes('到账 48185'));checks.push('pump_swap_rpc_capture_independent_original_program_simulation');
    if(process.env.XONE_TEST_SUBMISSION_DIR){
      await page.evaluate(()=>window.__xoneUsePumpWallet());await page.click('#walletConnect');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('已连接'));await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('尚未广播'),null,{timeout:30000});assert(await page.locator('#walletSubmit').isDisabled());await page.check('#confirmSubmission');const response=page.waitForResponse(r=>new URL(r.url()).pathname.endsWith('/submit'));await page.click('#walletSubmit');const sent=await response;assert.equal(sent.status(),200,await sent.text());await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});const receipt=await sent.json();const full=await(await fetch(`${info.pumpApi}/v1/transactions/${encodeURIComponent(receipt.signature)}`,{headers:{Authorization:`Bearer ${info.token}`}})).json();assert.equal(full.state,'FINALIZED');assert.equal(full.settlement.actualInput,'1');assert.equal(full.settlement.actualOutput,'48185');assert.equal(full.settlement.minBuyAmount,'1000');assert.equal(full.settlement.feeLamports,'5000');await writeFile(path.join(output,'pump-amm-receipt.json'),JSON.stringify(full,null,2));await page.screenshot({path:path.join(output,'pump-amm-complete.png'),fullPage:true});checks.push('pump_swap_wallet_confirmation_single_send_and_real_surplus_receipt');
      await page.reload();await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});assert((await page.locator('#transactionReceipt').innerText()).includes('实际输入 1 / 到账 48185'));const stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'})).json();assert.equal(stats.pumpSendCalls,1);assert.equal(stats.raydiumSendCalls,1);checks.push('pump_swap_receipt_resumes_after_reload_without_duplicate_send');
    }
  }
  await page.screenshot({path:path.join(output,'desktop.png'),fullPage:true});
  if(process.env.XONE_TEST_RPC_CAPTURE){
    await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');
    const pump=info.curveBank;const readyOptions=page.waitForResponse(r=>r.url()===`${info.curveApi}/v1/quote-options`&&r.status()===200);await page.fill('#apiBase',info.curveApi);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await readyOptions;
    await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.selectOption('#chainKey','solana:mainnet-beta');await page.selectOption('#sellToken',pump.pool.token0);await page.selectOption('#buyToken',pump.pool.token1);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',pump.caller);await page.fill('#recipient',pump.recipient);await page.fill('#amount','1000');await page.fill('#maxSell','2000');await page.fill('#sourceAccount',pump.sourceTokenAccount);await page.fill('#destinationAccount',pump.destinationTokenAccount);await page.fill('#maxHops','1');q=await quote();assert.equal(q.requiredSellAmount,'1');assert.equal(q.grossBuyAmount,'10971');assert.equal(q.minBuyAmount,'1000');assert.equal(q.outputSurplus,'9971');checks.push('pump_native_curve_surplus_remains_distinct_from_exact_out_minimum');
    await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});const pumpDownload=page.waitForEvent('download');await page.click('#downloadButton');const pumpFile=path.join(output,'pump-curve-preparation.json');await(await pumpDownload).saveAs(pumpFile);const prepared=JSON.parse(await readFile(pumpFile,'utf8'));assert.equal(prepared.requiredInput,'1');assert.equal(prepared.quotedOutput,'10971');assert.equal(prepared.minBuyAmount,'1000');assert.equal(prepared.instructions[0].programId,'6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P');assert.equal(prepared.feeLamports,'5000');assert.equal(prepared.destinationNativeSol,true);assert.equal(prepared.expectedPayerLamportDelta,'5971');assert((await page.locator('#preparation').innerText()).includes('原生SOL收款'));checks.push('pump_native_curve_actual_unsigned_download_and_original_sbf_credit');
    await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});assert((await page.locator('#preparation').innerText()).includes('到账 10971'));checks.push('pump_native_curve_rpc_capture_independent_original_program_simulation');
    if(process.env.XONE_TEST_SUBMISSION_DIR){
      await page.evaluate(()=>window.__xoneUseCurveWallet());await page.click('#walletConnect');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('已连接'));await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('尚未广播'),null,{timeout:30000});assert(await page.locator('#walletSubmit').isDisabled());await page.check('#confirmSubmission');const response=page.waitForResponse(r=>new URL(r.url()).pathname.endsWith('/submit'));await page.click('#walletSubmit');const sent=await response;assert.equal(sent.status(),200,await sent.text());await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});const receipt=await sent.json();const full=await(await fetch(`${info.curveApi}/v1/transactions/${encodeURIComponent(receipt.signature)}`,{headers:{Authorization:`Bearer ${info.token}`}})).json();assert.equal(full.state,'FINALIZED');assert.equal(full.settlement.actualInput,'1');assert.equal(full.settlement.actualOutput,'10971');assert.equal(full.settlement.minBuyAmount,'1000');assert.equal(full.settlement.feeLamports,'5000');assert.equal(full.settlement.payerLamportDelta,'5971');await writeFile(path.join(output,'pump-curve-receipt.json'),JSON.stringify(full,null,2));await page.screenshot({path:path.join(output,'pump-curve-complete.png'),fullPage:true});checks.push('pump_native_curve_wallet_confirmation_single_send_and_real_surplus_receipt');
      await page.reload();await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});assert((await page.locator('#transactionReceipt').innerText()).includes('实际输入 1 / 到账 10971'));const stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'})).json();assert.equal(stats.curveSendCalls,1);assert.equal(stats.raydiumSendCalls,1);checks.push('pump_native_curve_receipt_resumes_after_reload_without_duplicate_send');
    }
  }
  await page.screenshot({path:path.join(output,'desktop.png'),fullPage:true});
  if(process.env.XONE_TEST_RPC_CAPTURE){
    const bank=info.curveAtaBank;const options=page.waitForResponse(r=>r.url()===`${info.curveAtaApi}/v1/quote-options`&&r.status()===200);
    await page.fill('#apiBase',info.curveAtaApi);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await options;
    await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.selectOption('#chainKey','solana:mainnet-beta');await page.selectOption('#sellToken',bank.pool.token1);await page.selectOption('#buyToken',bank.pool.token0);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',bank.caller);await page.fill('#recipient',bank.recipient);await page.fill('#amount','1000');await page.fill('#maxSell','2000');await page.fill('#sourceAccount',bank.sourceTokenAccount);await page.fill('#destinationAccount',bank.destinationTokenAccount);await page.fill('#maxHops','1');await page.uncheck('#createDestinationAta');q=await quote();assert.equal(q.requiredSellAmount,'3');assert.equal(q.grossBuyAmount,'1000');
    await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('DESTINATION_ACCOUNT_MISSING'));assert(await page.locator('#downloadButton').isDisabled());checks.push('native_curve_missing_ata_requires_explicit_creation');
    await page.check('#createDestinationAta');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});const download=page.waitForEvent('download');await page.click('#downloadButton');const file=path.join(output,'pump-curve-ata-preparation.json');await(await download).saveAs(file);const prep=JSON.parse(await readFile(file,'utf8'));assert.equal(prep.accountCreation,true);assert.equal(prep.rentLamports,'2039280');assert.equal(prep.totalFundingLamports,'2044284');assert.equal(prep.expectedPayerLamportDelta,'-2044283');assert.equal(prep.quotedInput,'3');assert.equal(prep.instructions.length,2);checks.push('native_curve_ata_create_and_swap_actual_unsigned_keeps_rent_separate');
    await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});checks.push('native_curve_ata_creation_runs_in_captured_independent_sbf');
    if(process.env.XONE_TEST_SUBMISSION_DIR){
      await page.evaluate(()=>window.__xoneUseCurveWallet());await page.click('#walletConnect');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('已连接'));await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('尚未广播'),null,{timeout:30000});await page.check('#confirmSubmission');const sentResponse=page.waitForResponse(r=>new URL(r.url()).pathname.endsWith('/submit'));await page.click('#walletSubmit');const sent=await sentResponse;assert.equal(sent.status(),200,await sent.text());await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});
      const receipt=await sent.json();const full=await(await fetch(`${info.curveAtaApi}/v1/transactions/${encodeURIComponent(receipt.signature)}`,{headers:{Authorization:`Bearer ${info.token}`}})).json();assert.equal(full.state,'FINALIZED');assert.equal(full.settlement.actualInput,'3');assert.equal(full.settlement.actualOutput,'1000');assert.equal(full.settlement.feeLamports,'5000');assert.equal(full.settlement.payerLamportDelta,'-2044283');assert((await page.locator('#transactionReceipt').innerText()).includes('用户SOL净变动 -2044283'));await writeFile(path.join(output,'pump-curve-ata-receipt.json'),JSON.stringify(full,null,2));await page.screenshot({path:path.join(output,'pump-curve-ata-complete.png'),fullPage:true});checks.push('native_curve_created_ata_wallet_receipt_reports_real_trade_fee_and_native_debit');
      const stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(stats.curveAtaSendCalls,1);await page.reload();await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});const after=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(after.curveAtaSendCalls,1);checks.push('native_curve_created_ata_receipt_resumes_without_second_send');
    }
  }
  if(process.env.XONE_TEST_RPC_CAPTURE){
    for(const [position,entry]of info.funding.entries()){
      const b=entry.bank,options=b.preparationOptions,name=b.fundingScenario;
      const loaded=page.waitForResponse(r=>r.url()===`${entry.api}/v1/quote-options`&&r.status()===200);
      await page.fill('#apiBase',entry.api);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await loaded;
      await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.selectOption('#chainKey','solana:mainnet-beta');
      await page.selectOption('#sellToken',b.pool[b.zeroForOne?'token0':'token1']);await page.selectOption('#buyToken',b.pool[b.zeroForOne?'token1':'token0']);
      await page.selectOption('#quoteKind',b.exactOut?'EXACT_OUT':'EXACT_IN');await page.fill('#caller',b.caller);await page.fill('#recipient',b.recipient);await page.fill('#amount',b.exactOut?b.target:b.sellAmount);if(b.exactOut)await page.fill('#maxSell','1000000000000000');
      await page.fill('#sourceAccount',options.sourceTokenAccount||'');await page.fill('#destinationAccount',options.destinationTokenAccount||'');
      for(const id of ['createDestinationAta','wrapSourceSol','refundWrappedSource','unwrapDestinationSol'])if(await page.locator('#'+id).isChecked())await page.uncheck('#'+id);
      q=await quote();
      if(options.wrapSourceSol){assert(await page.locator('#wrapSourceSol').isEnabled());await page.check('#wrapSourceSol');}
      if(options.refundWrappedSource){assert(await page.locator('#refundWrappedSource').isEnabled());await page.check('#refundWrappedSource');}
      if(options.unwrapDestinationSol){assert(await page.locator('#unwrapDestinationSol').isEnabled());await page.check('#unwrapDestinationSol');}
      if(options.createDestinationAta){assert(await page.locator('#createDestinationAta').isEnabled());await page.check('#createDestinationAta');}
      await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});
      const download=page.waitForEvent('download');await page.click('#downloadButton');const file=path.join(output,`pump-funding-${entry.index}-preparation.json`);await(await download).saveAs(file);const p=JSON.parse(await readFile(file,'utf8'));assert.equal(p.quotedInput,b.requiredInput);assert.equal(p.quotedOutput,b.actualOutput);assert.equal(p.refundWrappedSource,!!options.refundWrappedSource);assert.equal(p.unwrapDestinationSol,!!options.unwrapDestinationSol);assert.equal(p.sourceAccountCreation,!!options.wrapSourceSol);checks.push(`pump_funding_${name}_actual_unsigned_and_rpc_settlement`);
      await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});checks.push(`pump_funding_${name}_independent_captured_original_sbf`);
      if(process.env.XONE_TEST_SUBMISSION_DIR){
        await page.evaluate(()=>window.__xoneUsePumpWallet());await page.click('#walletConnect');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('已连接'));await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('尚未广播'),null,{timeout:30000});assert(await page.locator('#walletSubmit').isDisabled());
        let stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(stats.fundingSendCalls[position],0);
        await page.check('#confirmSubmission');const pending=page.waitForResponse(r=>new URL(r.url()).pathname.endsWith('/submit'));await page.click('#walletSubmit');const sent=await pending;assert.equal(sent.status(),200,await sent.text());await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});const receipt=await sent.json();const full=await(await fetch(`${entry.api}/v1/transactions/${encodeURIComponent(receipt.signature)}`,{headers:{Authorization:`Bearer ${info.token}`}})).json();assert.equal(full.state,'FINALIZED');assert.equal(full.settlement.actualInput,b.requiredInput);assert.equal(full.settlement.actualOutput,b.actualOutput);assert.equal(full.settlement.payerLamportDelta,p.expectedPayerLamportDelta);assert.equal(full.settlement.actualPersistentRentLamports,(BigInt(p.rentLamports)-BigInt(p.rentRefundLamports)).toString());
        await writeFile(path.join(output,`pump-funding-${entry.index}-receipt.json`),JSON.stringify(full,null,2));await page.screenshot({path:path.join(output,`pump-funding-${entry.index}-complete.png`),fullPage:true});checks.push(`pump_funding_${name}_wallet_explicit_single_send_real_receipt`);
        await page.reload();await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(stats.fundingSendCalls[position],1);checks.push(`pump_funding_${name}_reload_resumes_without_resend`);
      }
    }
  }
  for (const entry of [...info.orcaQuotes, ...info.rayclmmQuotes, ...info.v3Quotes]) {
    const loaded = page.waitForResponse(response =>
      response.url() === `${entry.api}/v1/quote-options` && response.status() === 200);
    await page.fill('#apiBase', entry.api);
    await page.locator('#apiBase').dispatchEvent('change');
    await page.fill('#apiToken', info.token);
    await page.locator('#apiToken').dispatchEvent('change');
    const metadata = await (await loaded).json();
    await page.uncheck('#autoQuote');
    await page.uncheck('#autoRefresh');
    const chainKey = entry.cases[0].pool.chain_key;
    await page.selectOption('#chainKey', chainKey);
    assert.equal(new URL(page.url()).searchParams.get('api'), entry.api);
    assert((await page.locator('#transactionReceipt').innerText()).includes('当前 Router 暂无'));
    assert(await page.locator('#receiptRefresh').isDisabled());
    assert(!(await page.locator('#walletStatus').innerText()).includes('已有发送记录'));
    for (const c of entry.cases) {
      const pool = c.pool;
      await page.selectOption('#sellToken', pool[c.zeroForOne ? 'token0' : 'token1']);
      await page.selectOption('#buyToken', pool[c.zeroForOne ? 'token1' : 'token0']);
      await page.selectOption('#quoteKind', 'EXACT_OUT');
      await page.fill('#caller', '');
      await page.fill('#recipient', '');
      await page.fill('#amount', c.target);
      await page.fill('#maxSell', '18446744073709551615');
      q = await quote();
      assert.equal(q.estimateOnly, true);
      assert.equal(q.requiredSellAmount, c.requiredInput);
      assert.equal(q.grossBuyAmount, c.target);
      assert.equal(q.outputSurplus, '0');
      assert.equal(q.routes[0].factory, pool.v3?.factory || pool.orca_whirlpool?.program_id || pool.raydium_clmm.program_id);
      const request = JSON.parse(report.lastRequest);
      assert.equal(Object.hasOwn(request, 'caller'), false);
      assert.equal(Object.hasOwn(request, 'recipient'), false);

      const poolOptions = metadata.chains.find(chain => chain.chainKey === chainKey)
        ?.pools.find(candidate => candidate.poolId === pool.pool_id);
      assert(poolOptions);
      if (poolOptions.execution?.preparation) {
        await page.fill('#caller', entry.caller || '9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso');
        await page.fill('#recipient', entry.recipient || '4pKpaEbYfLmCba11Zz9o1V2Ter2FR1mdoeaQ1abjqXxE');
        for (const id of ['createDestinationAta', 'wrapSourceSol', 'refundWrappedSource', 'unwrapDestinationSol']) {
          if (await page.locator(`#${id}`).isChecked()) await page.uncheck(`#${id}`);
        }
        await page.fill('#sourceAccount', '');
        await page.fill('#destinationAccount', '');
        const refused = page.waitForResponse(response =>
          new URL(response.url()).pathname.endsWith('/prepare') && response.request().method() === 'POST');
        await page.click('#prepareButton');
        const response = await refused;
        assert.notEqual(response.status(), 200);
        const failure = await response.json();
        assert(failure.error);
        assert.equal(failure.unsignedTransaction, undefined);
        await page.locator('#preparation').filter({hasText: failure.error}).waitFor();
        await page.fill('#sourceAccount', '9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso');
        assert(await page.locator('#downloadButton').isDisabled());
        await page.fill('#sourceAccount', '');
      } else {
        assert.equal(await page.locator('#prepareButton').innerText(), '获取交易报价');
      }
      assert(await page.locator('#downloadButton').isDisabled());
      assert(await page.locator('#independentButton').isDisabled());
      assert(await page.locator('#walletSign').isDisabled());
      assert(await page.locator('#walletSubmit').isDisabled());
      checks.push(`${c.profile}_${c.zeroForOne ? 'forward' : 'reverse'}_exact_out_math_fixture_does_not_borrow_execution_accounts`);
    }
    checks.push(`${entry.cases[0].profile}_account_edits_do_not_create_unsigned_for_unqualified_bank`);
    await page.screenshot({path:path.join(output,`${entry.cases[0].profile}-exact-out.png`),fullPage:true});
  }
  if(process.env.XONE_TEST_RPC_CAPTURE&&process.env.XONE_TEST_SUBMISSION_DIR){
    checks.push('orca_router_switch_clears_foreign_receipt_and_signature_status');
    const original=info.funding[3].api,other=info.orcaQuotes[0].api;
    async function switchRouter(address){const loaded=page.waitForResponse(r=>r.url()===`${address}/v1/quote-options`&&r.status()===200);await page.fill('#apiBase',address);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await loaded;}
    await switchRouter(original);await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});
    const restoredText=await page.locator('#transactionReceipt').innerText();assert(restoredText.includes(`${info.funding[3].bank.pool.token1} → ${info.funding[3].bank.pool.token0}`));assert(restoredText.includes('回执报价'));const stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(stats.fundingSendCalls[3],1);checks.push('return_to_original_router_restores_saved_receipt_without_resend');
    let held,begin;const started=new Promise(r=>{begin=r;});let release;const released=new Promise(r=>{release=r;});
    const pattern=`${original}/v1/transactions/**`;await page.route(pattern,async route=>{if(!held){held=route;begin();await released;await route.abort('failed');}else await route.continue();});
    await page.click('#receiptRefresh');await boundedWait(started,'receipt interception timeout');await switchRouter(other);assert((await page.locator('#transactionReceipt').innerText()).includes('当前 Router 暂无'));await switchRouter(original);await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});
    const failed=page.waitForEvent('requestfailed',r=>r===held.request());release();await failed;await page.evaluate(()=>new Promise(requestAnimationFrame));await page.unroute(pattern);
    assert((await page.locator('#transactionReceipt').innerText()).includes('已最终确认'));assert(!(await page.locator('#transactionReceipt').innerText()).includes('回执查询未完成'));const after=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(after.fundingSendCalls[3],1);checks.push('late_old_receipt_error_cannot_overwrite_restored_current_router_receipt');
    const refund=info.funding[1],b=refund.bank;await switchRouter(refund.api);await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.selectOption('#chainKey','solana:mainnet-beta');await page.selectOption('#sellToken',b.pool.token1);await page.selectOption('#buyToken',b.pool.token0);await page.selectOption('#quoteKind','EXACT_OUT');await page.fill('#caller',b.caller);await page.fill('#recipient',b.recipient);await page.fill('#amount','1000');await page.fill('#maxSell','18446744073709551615');await page.fill('#sourceAccount','');await page.fill('#destinationAccount',b.preparationOptions.destinationTokenAccount);q=await quote();await page.check('#wrapSourceSol');await page.check('#refundWrappedSource');await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});await page.evaluate(()=>window.__xoneUsePumpWallet());await page.click('#walletConnect');await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('尚未广播'),null,{timeout:30000});await page.check('#confirmSubmission');
    let observed,sendReady,sendRejected,finishSend;const sendObserved=new Promise((resolve,reject)=>{sendReady=resolve;sendRejected=reject;});const sendRelease=new Promise(r=>{finishSend=r;});
    const submitPattern=`${refund.api}/v1/quotes/**/submit`;await page.route(submitPattern,async route=>{try{const response=await route.fetch();assert.equal(response.status(),200,await response.text());observed=await response.json();sendReady();await sendRelease;await route.fulfill({response});}catch(error){sendRejected(error);await route.abort('failed').catch(()=>{});}});
    await page.click('#walletSubmit');await boundedWait(sendObserved,'submit observation timeout');await switchRouter(other);assert((await page.locator('#transactionReceipt').innerText()).includes('当前 Router 暂无'));finishSend();await page.waitForResponse(r=>r.url().startsWith(refund.api)&&new URL(r.url()).pathname.endsWith('/submit'));await page.unroute(submitPattern);await switchRouter(refund.api);await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});assert((await page.locator('#transactionReceipt').innerText()).includes(observed.signature));const submittedStats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(submittedStats.fundingSendCalls[1],2);checks.push('router_switch_during_submit_preserves_signature_and_restores_receipt_without_resend');
  }
  if(process.env.XONE_TEST_RPC_CAPTURE && info.raydiumFunding?.length) {
    for(const [position,entry]of info.raydiumFunding.entries()) {
      const b=entry.bank,options=b.preparationOptions,name=b.fundingScenario;
      const loaded=page.waitForResponse(r=>r.url()===`${entry.api}/v1/quote-options`&&r.status()===200);
      await page.fill('#apiBase',entry.api);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');await loaded;
      await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.selectOption('#chainKey','solana:mainnet-beta');
      await page.selectOption('#sellToken',b.pool[b.zeroForOne?'token0':'token1']);await page.selectOption('#buyToken',b.pool[b.zeroForOne?'token1':'token0']);await page.selectOption('#quoteKind',b.exactOut?'EXACT_OUT':'EXACT_IN');
      await page.fill('#caller',b.caller);await page.fill('#recipient',b.recipient);await page.fill('#amount',b.exactOut?b.target:b.sellAmount);if(b.exactOut)await page.fill('#maxSell','1000000000000000');
      await page.fill('#sourceAccount',options.sourceTokenAccount||'');await page.fill('#destinationAccount',options.destinationTokenAccount||'');
      for(const key of ['createDestinationAta','wrapSourceSol','refundWrappedSource','unwrapDestinationSol'])if(await page.locator('#'+key).isChecked())await page.uncheck('#'+key);
      await quote();
      for(const key of ['wrapSourceSol','refundWrappedSource','unwrapDestinationSol','createDestinationAta'])if(options[key]){assert(await page.locator('#'+key).isEnabled());await page.check('#'+key);}
      await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});
      const download=page.waitForEvent('download');await page.click('#downloadButton');const file=path.join(output,`ray-funding-${entry.index}-preparation.json`);await(await download).saveAs(file);const p=JSON.parse(await readFile(file,'utf8'));assert.equal(p.quotedInput,b.requiredInput);assert.equal(p.quotedOutput,b.actualOutput);assert.equal(p.refundWrappedSource,!!options.refundWrappedSource);assert.equal(p.unwrapDestinationSol,!!options.unwrapDestinationSol);checks.push(`raydium_funding_${name}_original_rpc_and_unsigned`);
      await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});checks.push(`raydium_funding_${name}_same_capture_original_sbf`);
      if(process.env.XONE_TEST_SUBMISSION_DIR){
        await page.evaluate(()=>window.__xoneUseRaydiumWallet());await page.click('#walletConnect');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('已连接'));await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('尚未广播'),null,{timeout:30000});assert(await page.locator('#walletSubmit').isDisabled());
        let stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(stats.rayFundingSendCalls[position],0);
        await page.check('#confirmSubmission');const response=page.waitForResponse(r=>new URL(r.url()).pathname.endsWith('/submit'));await page.click('#walletSubmit');const sent=await response;assert.equal(sent.status(),200,await sent.text());await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});
        const result=await sent.json(),full=await(await fetch(`${entry.api}/v1/transactions/${encodeURIComponent(result.signature)}`,{headers:{Authorization:`Bearer ${info.token}`}})).json();assert.equal(full.state,'FINALIZED');assert.equal(full.settlement.actualInput,b.requiredInput);assert.equal(full.settlement.actualOutput,b.actualOutput);assert.equal(full.settlement.payerLamportDelta,p.expectedPayerLamportDelta);assert.equal(full.settlement.actualPersistentRentLamports,(BigInt(p.rentLamports)-BigInt(p.rentRefundLamports)).toString());
        await writeFile(path.join(output,`ray-funding-${entry.index}-receipt.json`),JSON.stringify(full,null,2));await page.screenshot({path:path.join(output,`ray-funding-${entry.index}-complete.png`),fullPage:true});checks.push(`raydium_funding_${name}_wallet_single_send_and_real_rent`);
        await page.reload();await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});stats=await(await fetch(`${info.api}/test/wallet-stats`,{method:'POST'})).json();assert.equal(stats.rayFundingSendCalls[position],1);checks.push(`raydium_funding_${name}_reload_receipt_without_resend`);
      }
    }
  }
  await page.setViewportSize({width:390,height:844});await page.screenshot({path:path.join(output,'mobile.png'),fullPage:true});assert(await page.evaluate(()=>document.documentElement.scrollWidth<=window.innerWidth));checks.push('mobile_layout_without_horizontal_overflow');
  assert.deepEqual(errors,[]);checks.push('no_uncaught_browser_errors');
  const allowedOrigin=await fetch(`${info.api}/v1/quote-options`,{headers:{Origin:origin,Authorization:`Bearer ${info.token}`}});assert.equal(allowedOrigin.headers.get('access-control-allow-origin'),origin);
  const denied=await fetch(`${info.api}/v1/quote-options`,{headers:{Origin:'https://not-allowed.invalid',Authorization:`Bearer ${info.token}`}});assert.equal(denied.headers.get('access-control-allow-origin'),null);checks.push('configured_cors_origin_allowed_unknown_origin_denied');
  report.passed=true;report.browser=browser.version();report.quoteCount=captures.length;await writeFile(path.join(output,'quotes.json'),JSON.stringify(captures,null,2));
} catch(e){report.error=e.stack;if(page){report.uiFailure=await page.evaluate(()=>({walletStatus:document.querySelector('#walletStatus')?.textContent,preparation:document.querySelector('#preparation')?.textContent,receipt:document.querySelector('#transactionReceipt')?.textContent,error:document.querySelector('#error')?.textContent,signCalls:window.__xoneSignCalls,mode:window.__xoneWalletMode})).catch(()=>null);await page.screenshot({path:path.join(output,'failure.png'),fullPage:true}).catch(()=>{});}throw e;}
finally {await writeFile(path.join(output,'result.json'),JSON.stringify(report,null,2));if(browser)await browser.close();child.kill('SIGTERM');await new Promise(r=>child.exitCode!==null?r():child.once('exit',r));log.end();await new Promise(r=>server.close(r));console.log(JSON.stringify(report));}
