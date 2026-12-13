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
const output=process.env.XONE_BROWSER_OUTPUT || path.join(root,'integration/artifacts/local/orca-execution-browser');
await mkdir(output,{recursive:true});
const mime={'.html':'text/html; charset=utf-8','.js':'application/javascript; charset=utf-8','.css':'text/css; charset=utf-8'};
const allowed={'/':'index.html','/src/app.js':'src/app.js','/src/model.js':'src/model.js','/src/wallet.js':'src/wallet.js','/src/styles.css':'src/styles.css'};
const server=createServer(async(req,res)=>{try{const file=allowed[new URL(req.url,'http://local').pathname];if(!file){res.writeHead(204);return res.end();}res.writeHead(200,{'Content-Type':mime[path.extname(file)]});res.end(await readFile(path.join(root,'frontend',file)));}catch{res.writeHead(500);res.end();}});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const origin=`http://127.0.0.1:${server.address().port}`;
const infoFile=path.join(output,'harness-info.json');
await import('node:fs/promises').then(fs=>fs.rm(infoFile,{force:true}));
const log=createWriteStream(path.join(output,'harness.log'));
const child=spawn(process.env.XONE_HARNESS_BIN || path.join(root,'dex-router/target/debug/examples/orca_frontend_harness'),[infoFile,origin],{cwd:root,env:{...process.env,XONE_SOLANA_PYTHON_PATH:process.env.XONE_SOLANA_PYTHON_PATH||path.join(root,'integration/artifacts/local/r01-solana-rebuild/python')},stdio:['ignore','pipe','pipe']});
child.stdout.pipe(log);child.stderr.pipe(log);
let browser,page;const checks=[];const report={passed:false,checks,publicTransactionsSubmitted:false,productionReady:false};
try {
  let info;const started=Date.now();
  for(let i=0;i<3000;i++){try{info=JSON.parse(await readFile(infoFile,'utf8'));break;}catch{}if(child.exitCode!==null)throw new Error(`harness exit ${child.exitCode}`);await new Promise(r=>setTimeout(r,100));}
  assert(info,'harness startup timeout');report.harnessStartupMs=Date.now()-started;assert.equal(info.cases.length,20);
  browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});const context=await browser.newContext({viewport:{width:1360,height:1080},locale:'zh-CN',acceptDownloads:true});
  await context.addInitScript(({caller,api})=>{
    const alphabet='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';let n=0n;for(const c of caller)n=n*58n+BigInt(alphabet.indexOf(c));const publicKey=new Uint8Array(32);for(let i=31;i>=0;i--){publicKey[i]=Number(n&255n);n>>=8n;}
    const account={address:caller,publicKey,chains:['solana:mainnet'],features:['solana:signTransaction']};const wallet={version:'1.0.0',name:'Xone controlled Orca wallet',icon:'data:image/svg+xml,<svg xmlns="http://www.w3.org/2000/svg"/>',chains:['solana:mainnet'],accounts:[account],features:{'standard:connect':{version:'1.0.0',connect:async()=>({accounts:[account]})},'solana:signTransaction':{version:'1.0.0',supportedTransactionVersions:['legacy'],signTransaction:async input=>{const response=await fetch(`${api}/test/sign`,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({transaction:btoa(String.fromCharCode(...input.transaction))})});const signed=await response.json();return[{signedTransaction:Uint8Array.from(atob(signed.signedTransaction),c=>c.charCodeAt(0))}];}}}};
    window.addEventListener('wallet-standard:app-ready',e=>e.detail.register(wallet));window.dispatchEvent(new CustomEvent('wallet-standard:register-wallet',{detail:api=>api.register(wallet)}));
  },{caller:info.cases[0].bank.caller,api:info.cases[0].api});
  page=await context.newPage();const errors=[];page.on('pageerror',e=>errors.push(e.message));await page.goto(`${origin}/?api=${encodeURIComponent(info.cases[0].api)}`);await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');
  for(const entry of info.cases){
    const b=entry.bank;const options=b.preparationOptions;const name=`${entry.index}_${b.executionScenario}`;
    const loaded=page.waitForResponse(r=>r.url()===`${entry.api}/v1/quote-options`&&r.status()===200);await page.fill('#apiBase',entry.api);await page.locator('#apiBase').dispatchEvent('change');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');const metadata=await(await loaded).json();const c=metadata.chains.find(c=>c.chainKey===b.pool.chain_key);assert(c);const model=c.protocolViews.find(v=>v.protocol===b.pool.protocol);
    assert.equal(model.capabilities.modelVersion,'xone-protocol-capabilities/43');
    assert.equal(model.capabilities.executionPreparation,true);
    assert.equal(model.capabilities.nativeFunding,true);
    assert.equal(model.capabilities.independentSimulation,true);
    assert.equal(model.capabilities.walletSubmission,true);
    assert.equal(model.capabilities.productionReady,false);
    await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.selectOption('#chainKey',b.pool.chain_key);await page.selectOption('#sellToken',b.pool[b.zeroForOne?'token0':'token1']);await page.selectOption('#buyToken',b.pool[b.zeroForOne?'token1':'token0']);await page.selectOption('#quoteKind',b.exactOut?'EXACT_OUT':'EXACT_IN');await page.fill('#caller',b.caller);await page.fill('#recipient',b.recipient);await page.fill('#amount',b.exactOut?b.target:b.sellAmount);if(b.exactOut)await page.fill('#maxSell','1000000000000000');
    const quoted=page.waitForResponse(r=>/\/v1\/quote(-exact-out)?$/.test(new URL(r.url()).pathname)&&r.request().method()==='POST');await page.click('#calculateButton');const response=await quoted;assert.equal(response.status(),200,await response.text());const q=await response.json();await page.waitForFunction(()=>document.querySelector('#stateBadge').textContent==='报价成功');assert.equal(q.routes.length,1);assert.equal(q.routes[0].amount_in,b.requiredInput);assert.equal(q.routes[0].amount_out,b.actualOutput);assert.equal(q.protocolViewIds[`${b.pool.protocol}@${b.pool.adapter_version}`],model.viewId);
    await page.fill('#sourceAccount',options.sourceTokenAccount||'');await page.fill('#destinationAccount',options.destinationTokenAccount||'');for(const field of['createDestinationAta','wrapSourceSol','refundWrappedSource','unwrapDestinationSol'])if(await page.locator(`#${field}`).isChecked())await page.uncheck(`#${field}`);for(const field of['wrapSourceSol','refundWrappedSource','unwrapDestinationSol','createDestinationAta'])if(options[field]){assert(await page.locator(`#${field}`).isEnabled(),field);await page.check(`#${field}`);}await page.check('#simulatePreparation');await page.click('#prepareButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('RPC模拟到账'),null,{timeout:30000});
    const download=page.waitForEvent('download');await page.click('#downloadButton');const file=path.join(output,`orca-${entry.index}-preparation.json`);await(await download).saveAs(file);const p=JSON.parse(await readFile(file,'utf8'));assert.equal(p.quotedInput,b.requiredInput);assert.equal(p.quotedOutput,b.actualOutput);assert.equal(p.computeUnitLimit,1400000);assert.equal(p.instructions[0].programId,'ComputeBudget111111111111111111111111111111');assert.equal(p.signed,false);assert.equal(p.accounts,undefined);assert(p.accountSnapshot.snapshotHash);checks.push(`orca_execution_${name}_bound_quote_rpc_and_unsigned`);
    await page.click('#independentButton');await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('独立本地SBF模拟通过'),null,{timeout:30000});assert((await page.locator('#preparation').innerText()).includes('RPC账户快照，非历史银行证明'));checks.push(`orca_execution_${name}_same_capture_original_sbf`);const independentStats=await(await fetch(`${entry.api}/test/stats`,{method:'POST'})).json();assert.equal(independentStats.accountReads,1);assert.equal(independentStats.sendCalls,0);
    await page.click('#walletConnect');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('已连接'));await page.click('#walletSign');await page.waitForFunction(()=>document.querySelector('#walletStatus').textContent.includes('尚未广播'),null,{timeout:30000});assert(await page.locator('#walletSubmit').isDisabled());await page.check('#confirmSubmission');const sent=page.waitForResponse(r=>new URL(r.url()).pathname.endsWith('/submit')&&r.request().method()==='POST');await page.click('#walletSubmit');const submitted=await sent;assert.equal(submitted.status(),200,await submitted.text());const r=await submitted.json();await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});
    const receipt=await(await fetch(`${entry.api}/v1/transactions/${encodeURIComponent(r.signature)}`,{headers:{Authorization:`Bearer ${info.token}`}})).json();assert.equal(receipt.state,'FINALIZED');assert.equal(receipt.settlement.actualInput,b.requiredInput);assert.equal(receipt.settlement.actualOutput,b.actualOutput);assert.equal(receipt.settlement.payerLamportDelta,p.expectedPayerLamportDelta);assert.equal(receipt.settlement.actualPersistentRentLamports,String(BigInt(p.rentLamports)-BigInt(p.rentRefundLamports)));await writeFile(path.join(output,`orca-${entry.index}-receipt.json`),JSON.stringify(receipt,null,2));checks.push(`orca_execution_${name}_wallet_single_send_real_settlement`);
    const beforeReload=await(await fetch(`${entry.api}/test/stats`,{method:'POST'})).json();assert.equal(beforeReload.sendCalls,1);assert.equal(beforeReload.accountReads,2);
    await page.screenshot({path:path.join(output,`orca-${entry.index}-complete.png`),fullPage:true});await page.reload();await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'),null,{timeout:30000});const stats=await(await fetch(`${entry.api}/test/stats`,{method:'POST'})).json();assert.equal(stats.sendCalls,1);assert.deepEqual(stats,beforeReload);checks.push(`orca_execution_${name}_reload_without_resend_or_refetch`);console.log(`Orca case ${entry.index} complete`);
  }
  await page.setViewportSize({width:390,height:844});await page.screenshot({path:path.join(output,'mobile.png'),fullPage:true});assert(await page.evaluate(()=>document.documentElement.scrollWidth<=window.innerWidth));checks.push('orca_execution_mobile_without_horizontal_overflow');assert.deepEqual(errors,[]);report.passed=true;
}catch(error){report.error=error.stack;if(page){report.uiFailure=await page.evaluate(()=>({preparation:document.querySelector('#preparation')?.textContent,wallet:document.querySelector('#walletStatus')?.textContent,receipt:document.querySelector('#transactionReceipt')?.textContent,error:document.querySelector('#error')?.textContent})).catch(()=>null);await page.screenshot({path:path.join(output,'failure.png'),fullPage:true}).catch(()=>{});}throw error;
}finally{await writeFile(path.join(output,'result.json'),JSON.stringify(report,null,2));await browser?.close();child.kill('SIGTERM');server.close();log.end();}
console.log(JSON.stringify({passed:true,checks:checks.length}));
