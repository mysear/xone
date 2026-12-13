import {createServer} from 'node:http';
import {readFile,writeFile,mkdir,rm,copyFile,chmod,mkdtemp} from 'node:fs/promises';
import {createWriteStream} from 'node:fs';
import {spawn} from 'node:child_process';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {tmpdir} from 'node:os';
import {createHash} from 'node:crypto';
import path from 'node:path';
import assert from 'node:assert/strict';
import {hash} from './build-fixture.js';
import {parseQuoteResponse} from '../src/model.js';
const require=createRequire(import.meta.url),{chromium}=require(process.env.PLAYWRIGHT_MODULE||'playwright');
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'../..');
const output=process.env.XONE_EVM_PREPARED_BROWSER_OUTPUT||path.join(root,'integration/artifacts/local/evm-prepared-browser');
await mkdir(output,{recursive:true});
const allowed={'/':'index.html','/src/app.js':'src/app.js','/src/model.js':'src/model.js','/src/wallet.js':'src/wallet.js','/src/styles.css':'src/styles.css'};
const server=createServer(async(req,res)=>{try{const file=allowed[new URL(req.url,'http://local').pathname];if(!file){res.writeHead(404);return res.end();}res.setHeader('Content-Type',file.endsWith('.js')?'application/javascript':file.endsWith('.css')?'text/css':'text/html');res.end(await readFile(path.join(root,'frontend',file)));}catch{res.writeHead(500);res.end();}});
await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));const origin=`http://127.0.0.1:${server.address().port}`;
const target=process.env.CARGO_TARGET_DIR||path.join(root,'integration/.runtime/design-review-target');
const temp=await mkdtemp(path.join(tmpdir(),'xone-prepared-browser-'));
// The harness startup file includes the loopback API token. Never retain it in reports.
const infoFile=path.join(temp,'info.json');
const source=path.join(target,'debug/examples/evm_dynamic_fee_harness'),binary=path.join(temp,'harness');
await copyFile(source,binary);await chmod(binary,0o700);
const sha=bytes=>createHash('sha256').update(bytes).digest('hex');
assert.equal(sha(await readFile(source)),sha(await readFile(binary)));
const child=spawn(binary,[infoFile,origin],{cwd:root,env:{...process.env,XONE_EVM_PREPARED_HTTP:'bank'},stdio:['ignore','pipe','pipe']});
const log=createWriteStream(path.join(output,'harness.log'));child.stdout.pipe(log);child.stderr.pipe(log);
const report={passed:false,checks:[],rejected:{},scope:'RETAINED_ORIGINAL_BANK_RPC_PREPARED_ACTUAL_BROWSER_WORKER',publicTransactionsSubmitted:false,production_ready:false};let browser,page;
const diagnostics=[];
const encode=value=>JSON.stringify(value,(_,v)=>typeof v==='bigint'?JSON.rawJSON(v.toString()):v);
const increment=value=>String(BigInt(value)+1n);
function recommit(e){
 const prepared=e.preparedExecution;
 prepared.simulation=structuredClone(e.outcome);
 delete prepared.commitment_hash;
 prepared.commitment_hash=hash(prepared);
}
async function checkMutations(kind,response,evidence){
 const {commitment_hash,...payload}=evidence.preparedExecution;
 assert.equal(hash(payload),commitment_hash);
 assert.deepEqual(payload.simulation,evidence.outcome);
 const digest='00'.repeat(32);
 const envelope={
  commitment:e=>e.preparedExecution.commitment_hash=digest,
  binding:e=>e.bindingHash=digest,
  snapshot:e=>e.snapshotRef.block.hash='0x'+digest,
  calldata:e=>e.transaction.data='0x',
  executor:e=>e.executor.target='0x'+'00'.repeat(20),
  nonce:e=>e.transactionContext.nonce++,
  fee:e=>e.fees.evmFeeWei=increment(e.fees.evmFeeWei),
  allowance:e=>e.costs.callerApproval.observedAllowance='0',
  approval_status:e=>e.costs.callerApproval.status='UNKNOWN',
  approval_charge:e=>e.costs.approvalNative='1',
  approval_limit:e=>e.costs.callerApproval.requiredInput=increment(e.costs.callerApproval.requiredInput),
  verified:e=>e.verification.verified=true,
  production:e=>e.productionReady=true,
  independent:e=>e.independentExecutionVerified=true,
  divergent_receipt:e=>e.outcome.receipt_hash=digest
 };
 // An attacker can update both copies and the public digest. The browser must
 // still reject a receipt inconsistent with the prepared transaction.
 const committed={
  wire:e=>e.preparedExecution.unsigned_transaction_hash=digest,
  outer:e=>e.preparedExecution.exact_out_preparation_hash=digest,
  simulator:e=>e.outcome.simulator_version='other',
  status:e=>e.outcome.execution.status='REVERT',
  result:e=>e.outcome.execution.output='0x' + digest,
  gas:e=>e.outcome.execution.gas_used++,
  sender_nonce:e=>e.outcome.execution.sender_nonce_after++,
  debit:e=>e.outcome.balances.caller_sell_after=increment(e.outcome.balances.caller_sell_after),
  credit:e=>e.outcome.balances.recipient_buy_after=increment(e.outcome.balances.recipient_buy_after),
  native:e=>e.outcome.native_fees.caller_after=increment(e.outcome.native_fees.caller_after),
  execution_fee:e=>e.outcome.native_fees.execution_fee=increment(e.outcome.native_fees.execution_fee),
  refund:e=>e.outcome.refund='1',
  budget:e=>e.outcome.unused_input_budget=increment(e.outcome.unused_input_budget??'0'),
  allowance_call:e=>e.outcome.observations.find(o=>o.phase==='caller_allowance_before').calldata='0x'
 };
 const success=await page.textContent('#preparation');
 assert.equal(success.match(/本地EVM独立执行通过/g)?.length,1);
 assert(!success.includes('独立模拟失败'));
 await checkReplays(kind,response,evidence,envelope,committed,success);
}
async function checkReplays(kind,response,evidence,envelope,committed,expected){
 const rejected=report.rejected[kind]=[];
 const url=response.url();
 const headers={'access-control-allow-origin':origin,'content-type':'application/json'};
 let body,loading;
 const intercept=async route=>{
  if(route.request().method()!=='POST') return route.continue();
  loading=await page.textContent('#preparation');
  await route.fulfill({headers,body});
 };
 await page.route(url,intercept);
 async function replay(value,name){
  body=encode(value);
  loading=null;
  const pending=page.waitForResponse(r=>r.url()===url && r.request().method()==='POST');
  await page.click('#independentButton');
  assert(await (await pending).text()===body,name);
  assert.equal(loading,'正在模拟交易…',name);
  await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
  return page.textContent('#preparation');
 }
 try{
  for(const [name,change] of Object.entries({...envelope,...committed})){
   const changed=structuredClone(evidence);
   change(changed);
   if(Object.hasOwn(committed,name)) recommit(changed);
   assert(encode(changed)!==encode(evidence),name);
   assert.equal(await replay(changed,name),'独立模拟失败：独立模拟证据与当前EVM交易不一致',kind+' '+name);
   rejected.push(name);
  }
  assert.equal(await replay(evidence,'restored'),expected);
  report.checks.push(`${kind}_valid_retry_replaces_previous_failure`);
 }finally{await page.unroute(url,intercept);}
}
async function simulateWithGas(kind,gas){
 await page.fill('#evmGasLimit',String(gas));
 assert(await page.isDisabled('#independentButton') && await page.isDisabled('#downloadButton'));
 const post=suffix=>page.waitForResponse(r=>r.url().endsWith(suffix)&&r.request().method()==='POST');
 const funded=post('/v1/quotes'),prepared=post('/prepare-evm');
 await page.click('#prepareButton');
 const read=async pending=>{
  const response=await pending;
  assert.equal(response.status(),200);
  return parseQuoteResponse(await response.text());
 };
 const q=await read(funded),p=await read(prepared);
 assert.equal(q.kind,kind);
 assert.equal(p.quoteId,q.quoteId);
 assert.equal(p.ready,true);
 assert.equal(BigInt(p.feeContext.gas_limit),BigInt(gas));
 await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
 const simulated=post('/simulate-evm');
 await page.click('#independentButton');
 const e=await read(simulated);
 assert.equal(e.quoteId,q.quoteId);
 assert.equal(e.apiPreparationHash,p.preparationHash);
 assert.equal(e.preparedExecution.unsigned_transaction_hash,sha(Buffer.from(p.unsignedTransaction.slice(2),'hex')));
 await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
 return {q,p,e,response:await simulated,display:await page.textContent('#preparation')};
}
async function checkLowGas(kind,gas,status){
 const {q,p,e,response,display}=await simulateWithGas(kind,gas);
 const {execution:tx,native_fees:native,balances}=e.outcome;
 const {commitment_hash,...payload}=e.preparedExecution;
 assert.equal(hash(payload),commitment_hash);
 assert.deepEqual(payload.simulation,e.outcome);
 assert.equal(e.verification.success,false);
 assert.equal(tx.status,status);
 assert.equal(e.outcome.matches_plan,false);
 assert.equal(e.outcome.actual_input_consumed,'0');
 assert.equal(e.outcome.actual_buy_amount,'0');
 assert.equal(balances.caller_sell_before,balances.caller_sell_after);
 assert.equal(balances.recipient_buy_before,balances.recipient_buy_after);
 assert.equal(e.outcome.unused_input_budget,kind==='EXACT_OUT'?p.inputLimit:undefined);
 const fee=BigInt(tx.gas_used)*BigInt(e.fees.gasPriceWei);
 const net=BigInt(native.caller_before)-BigInt(native.caller_after);
 assert(fee>0n && fee===net);
 assert.equal(e.fees.evmFeeWei,String(fee));
 const reason=status==='REVERT'?'交易回滚（REVERT）':'执行中止（HALT）';
 const budget=kind==='EXACT_OUT'?' · 未用输入预算 '+p.inputLimit:'';
 assert.equal(display,'本地 EVM 模拟未通过 · '+reason+' · 实际输入 0 / 到账 0（最小单位）'+budget+
  ' · Gas '+tx.gas_used+' · 执行费 '+fee+' wei · 付款人原生币净支出 '+net+' wei · 仅为本地模拟，未广播');
 assert(await page.isDisabled('#walletSign') && await page.isDisabled('#walletSubmit'));
 const key=kind+'-'+status,file=key+'.json';
 // Omit the RPC transcript. Keep the unsigned bytes, amounts and worker receipt for independent checks.
 const {rpcObservations,...publicPreparation}=p;
 await writeFile(path.join(output,file),encode({quote:q,prepared:publicPreparation,evidence:e,display})+'\n');
 diagnostics.push(file);
 await checkReplays(key,response,e,{
  fee:x=>x.fees.evmFeeWei=increment(x.fees.evmFeeWei),
  success:x=>x.verification.success=true
 },{
  credit:x=>x.outcome.actual_buy_amount='1',
  debit:x=>x.outcome.balances.caller_sell_after='0',
  budget:x=>x.outcome.unused_input_budget=increment(x.outcome.unused_input_budget??'0')
 },display);
 report.checks.push(key+'_preserves_fee_and_zero_token_transfers');
}
report.harnessSha256=sha(await readFile(binary));
try{
 let info;for(let i=0;i<300;i++){try{info=JSON.parse(await readFile(infoFile,'utf8'));break;}catch{}if(child.exitCode!==null)throw Error(`harness exited ${child.exitCode}`);await new Promise(resolve=>setTimeout(resolve,100));}assert(info,'harness startup timeout');
 browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});report.browserVersion=browser.version();page=await browser.newPage({viewport:{width:1360,height:1100},locale:'zh-CN'});
 await page.goto(`${origin}/?api=${encodeURIComponent(info.api)}`);await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');
 await page.waitForFunction(()=>Array.from(document.querySelector('#chainKey').options).some(o=>o.value==='evm:31337'));
 await page.selectOption('#chainKey','evm:31337');await page.selectOption('#sellToken',info.request.sellToken);await page.selectOption('#buyToken',info.request.buyToken);await page.fill('#caller',info.request.caller);await page.fill('#recipient',info.request.recipient);await page.fill('#maxHops','1');
 await page.fill('#evmGasLimit','500000');await page.fill('#evmMaxFee','2000000000');await page.fill('#evmPriorityFee','1');await page.fill('#evmFeeBudget','1000000000000000');
 let exactIn;let currentPreparation;
 for(const kind of ['EXACT_IN','EXACT_OUT']){
  await page.selectOption('#quoteKind',kind);if(kind==='EXACT_IN')await page.fill('#amount',info.request.sellAmount);else{await page.fill('#amount',exactIn.grossBuyAmount);await page.fill('#maxSell',info.exactOutRequest.maxSellAmount);}
  const endpoint=kind==='EXACT_IN'?'/v1/quote':'/v1/quote-exact-out';
  const isQuote=r=>r.url()===info.api+endpoint&&r.request().method()==='POST';
  const quoted=page.waitForResponse(isQuote);
  await page.click('#calculateButton');
  const qr=await quoted, estimate=await qr.json();
  assert.equal(qr.status(),200,JSON.stringify(estimate));
  assert.equal(estimate.estimateOnly,true);
  if(kind==='EXACT_IN')exactIn=estimate;
  await page.waitForFunction(()=>!document.querySelector('#prepareButton').disabled);
  const funded=page.waitForResponse(r=>r.url()===info.api+'/v1/quotes'&&r.request().method()==='POST');
  const prepared=page.waitForResponse(r=>r.url().endsWith('/prepare-evm')&&r.request().method()==='POST');
  await page.click('#prepareButton');
  const bound=await funded, q=await bound.json();
  assert.equal(bound.status(),200,JSON.stringify(q));
  assert.equal(bound.request().postDataJSON().mode,kind);
  assert.equal(q.kind,kind);
  const pr=await prepared;const p=await pr.json();assert.equal(pr.status(),200,JSON.stringify(p));assert.equal(p.ready,true);
  await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);report.checks.push(`${kind}_runtime_bank_enables_prepared_independent_action`);
  const simulated=page.waitForResponse(r=>r.url().endsWith('/simulate-evm')&&r.request().method()==='POST');await page.click('#independentButton');const sr=await simulated;const raw=await sr.text();assert.equal(sr.status(),200,raw);const evidence=parseQuoteResponse(raw);
  assert.equal(evidence.apiPreparationHash,p.preparationHash);assert.equal(evidence.planHash,q.planHash);assert.equal(evidence.quoteViewId,q.quoteViewId);
  assert.equal(evidence.preparedExecution.unsigned_transaction_hash,sha(Buffer.from(p.unsignedTransaction.slice(2),'hex')));
  assert.equal(evidence.outcome.actual_buy_amount,q.grossBuyAmount);assert.equal(evidence.outcome.actual_input_consumed,q.consumedIn);assert.equal(evidence.verified,false);
  assert.equal(p.requiredInput,q.consumedIn);
  assert.equal(p.callerApproval.requiredInput,q.maxSellAmount??q.sellAmount);
  assert.equal(p.inputLimit,p.callerApproval.requiredInput);
  assert.deepEqual(evidence.costs.callerApproval,{...p.callerApproval,authority:'PROVIDED_LOCAL_STATE'});
  assert.equal(evidence.costs.approvalNative,'0');
  if(kind==='EXACT_OUT'){
   assert(BigInt(p.inputLimit)>BigInt(q.consumedIn));
   assert.equal(evidence.outcome.unused_input_budget,String(BigInt(p.inputLimit)-BigInt(q.consumedIn)));
  }
  await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('本地EVM独立执行通过'));report.checks.push(`${kind}_actual_wire_hash_balances_fees_and_browser_digest_agree`);
  assert(await page.locator('#walletSign').isDisabled());assert(await page.locator('#walletSubmit').isDisabled());assert(await page.locator('.wallet-panel').isHidden());report.checks.push(`${kind}_wallet_and_production_boundary_stays_closed`);
  await writeFile(path.join(output,`${kind}-evidence.json`),raw+'\n');await page.screenshot({path:path.join(output,`${kind}-desktop.png`),fullPage:true});
  await checkMutations(kind,sr,evidence);
  report.checks.push(`${kind}_contradictory_execution_and_recommitted_receipts_rejected`);
  await checkLowGas(kind,50000,'REVERT');
  // Leave only a small amount over the intrinsic calldata cost so the
  // caller exhausts gas before a nested token transfer can revert.
  await checkLowGas(kind,23200,'HALT');
  const restored=await simulateWithGas(kind,500000);
  currentPreparation=restored.p;
  assert.equal(restored.e.verification.success,true);
  assert(restored.display.includes('本地EVM独立执行通过') && !restored.display.includes('模拟未通过'));
  report.checks.push(kind+'_normal_gas_recovers_after_failed_execution');
 }
 report.checks.push('changed_unsigned_wire_digest_is_rejected_by_browser');
 // Re-prepare after editing fees; the old UI result and transaction cannot survive the change.
 await page.fill('#evmPriorityFee','2');assert(await page.locator('#downloadButton').isDisabled());assert(await page.locator('#independentButton').isDisabled());report.checks.push('changed_fee_context_clears_old_wire_and_independent_evidence');
 const prepAgain=page.waitForResponse(r=>r.url().endsWith('/prepare-evm'));await page.click('#prepareButton');const next=await (await prepAgain).json();assert.notEqual(next.preparationHash,currentPreparation.preparationHash);
 await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
 const last=page.waitForResponse(r=>r.url().endsWith('/simulate-evm'));await page.click('#independentButton');assert.equal((await last).status(),200);await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('本地EVM独立执行通过'));
 await page.setViewportSize({width:390,height:844});await page.screenshot({path:path.join(output,'mobile-complete.png'),fullPage:true});
 assert(await page.locator('#evmFeeOptions').isVisible());report.checks.push('mobile_layout_keeps_fee_and_result_details_visible');
 report.artifacts={};
 for(const file of ['EXACT_IN-evidence.json','EXACT_OUT-evidence.json','EXACT_IN-desktop.png','EXACT_OUT-desktop.png','mobile-complete.png',...diagnostics])report.artifacts[file]=sha(await readFile(path.join(output,file)));
 report.passed=true;
}catch(error){report.error=String(error.stack||error);if(page)await page.screenshot({path:path.join(output,'failure.png'),fullPage:true}).catch(()=>{});throw error;}
finally{await writeFile(path.join(output,'report.json'),JSON.stringify(report,null,2)+'\n');await browser?.close();child.kill('SIGTERM');server.close();log.end();await rm(temp,{recursive:true,force:true});}
console.log(JSON.stringify({passed:true,checks:report.checks.length,publicTransactionsSubmitted:false}));
