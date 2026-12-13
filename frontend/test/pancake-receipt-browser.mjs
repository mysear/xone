/** Replay the sanitized HTTP observations exported by pancake_prepared_signed_vm. */
import assert from 'node:assert/strict';
import {router02Evidence} from './router02-evidence.js';
import {mkdir,readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {evmReceiptStates,pancakeRegistration,preparedSignatureMatches,preparedSignatureRequest,parseQuoteResponse} from '../src/model.js';
import {keccak256} from '../src/keccak.js';
import {pancakeWalletProvider} from './pancake-wallet-rpc.js';
import {pancakeTestSignature} from './pancake-test-signer.mjs';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const frontend=fileURLToPath(new URL('../',import.meta.url));
const output=process.env.XONE_BROWSER_OUTPUT||path.join(frontend,'../integration/artifacts/local/pancake-receipt-browser');
await mkdir(output,{recursive:true});
const rows=JSON.parse(await readFile(path.join(process.env.XONE_PANCAKE_PREP_DIR,'pancake-receipts.json'),'utf8'));
const balances=JSON.parse(await readFile(path.join(process.env.XONE_PANCAKE_PREP_DIR,'pancake-balances.json'),'utf8'));
const witnessed=JSON.parse(await readFile(path.join(process.env.XONE_PANCAKE_PREP_DIR,'pancake-witness.json'),'utf8'));
const tracked=JSON.parse(await readFile(path.join(process.env.XONE_PANCAKE_PREP_DIR,'pancake-tracked.json'),'utf8'));
const registered=JSON.parse(await readFile(path.join(process.env.XONE_PANCAKE_PREP_DIR,'pancake-registered.json'),'utf8'));
assert.equal(registered.length,4);
let form;
for(const kind of ['in','out']) for(const direction of ['forward','reverse']){
  const file=path.join(process.env.XONE_PANCAKE_PREP_DIR,`pancake-${kind}-${direction}-ready.json`);
  const {prepared,quote,chain,request}=parseQuoteResponse(await readFile(file,'utf8'));
  const {verified,pageItem,receipt}=registered.find(r=>r.verified.quoteId===quote.quoteId);
  const expected=pancakeRegistration(quote,prepared,chain);
  const wire=await pancakeTestSignature(prepared);
  const foreign=await pancakeTestSignature(prepared,true);
  assert(keccak256(wire)===pageItem.transactionHash);
  for(const persist of [false,true]){
    await assert.rejects(preparedSignatureRequest(prepared,keccak256(foreign),foreign,persist),/签名人/);
  }
  for(const change of [
    p=>{p.requiredSigners=[request.recipient];},
    p=>{p.callerApproval.owner=request.recipient;},
    p=>{p.binding.transaction.from=request.recipient;},
    p=>{p.transaction.data+='00';},
    p=>{p.transaction.nonce='0x'+(BigInt(p.transaction.nonce)+1n).toString(16);}
  ]){
    const changed=structuredClone(prepared);
    change(changed);
    await assert.rejects(preparedSignatureRequest(changed,keccak256(wire),wire,true));
  }
  assert((await preparedSignatureRequest(prepared,keccak256(wire),wire,true)).persistBinding===true);
  assert(preparedSignatureMatches(prepared,pageItem.transactionHash,verified,expected));
  assert.deepEqual(verified.tracking,pageItem);
  assert.deepEqual(receipt.tracking.registration,expected);
  if(kind==='in' && direction==='forward') form={prepared,quote,chain,request,verified,wire,foreign};
}
assert.deepEqual(tracked.pages.map(p=>p.items.length),[4,1]);
assert.deepEqual(tracked.pages.flatMap(p=>p.items),tracked.receipts.map(r=>r.tracking));
assert.equal(rows.length,16);
assert.equal(balances.length,8);
assert.deepEqual(balances.map(({balances,...row})=>row),rows.filter(row=>row.receipt));
assert.deepEqual(witnessed.map(({witness,finality,...row})=>row),balances);
for(const status of ['NOT_OBSERVED','PENDING','SUCCESS','REVERTED'])
  assert.equal(new Set(rows.filter(r=>r.status===status).map(r=>r.transactionHash)).size,4);
const origin='http://127.0.0.1:18472',token='local-admin',endpoint='/v1/transactions/pancake-v3/receipt';
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
const historyEndpoint='/v1/transactions/pancake-v3/tracked';
const calls=[],historyCalls=[],unexpected=[],errors=[];
const signatureCalls=[];
try{
  const page=await browser.newPage({viewport:{width:390,height:844},locale:'zh-CN'});
  page.setDefaultTimeout(6000);
  page.on('pageerror',error=>errors.push(error.message));
  await page.clock.setFixedTime(new Date(form.quote.validity.expiresAtMs-2500));
  let quotePath='/v1/quotes/'+form.quote.quoteId;
  let verifyPath=quotePath+'/preparations/'+form.prepared.preparationHash+'/verify-evm';
  let verificationGate;
  const respond=(route,value)=>route.fulfill({contentType:'application/json',
    body:JSON.stringify(value,(_,v)=>typeof v==='bigint'?JSON.rawJSON(v.toString()):v)});
  let reply,historyReply;
  await page.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url()),name=url.pathname;
    if(url.origin===origin){
      if(name==='/favicon.ico')return route.fulfill({status:204});
      if(['/', '/src/app.js','/src/model.js','/src/wallet.js','/src/evm-wallet.js','/src/keccak.js','/src/evm-signer.js','/src/styles.css'].includes(name))
        return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
      if(name==='/v1/quote-options'||name==='/alt/v1/quote-options')
        return respond(route,{chains:[form.chain],limits:{maxHops:1}});
      if(req.method()==='POST' && name==='/v1/quotes') return respond(route,form.quote);
      if(req.method()==='POST' && name===quotePath+'/prepare-evm') return respond(route,form.prepared);
      if(req.method()==='POST' && name===verifyPath){
        // Count every attempt, even a mismatched request that would be aborted.
        const body=req.postDataJSON(),transactionHash=keccak256(form.wire);
        signatureCalls.push(body.persistBinding);
        if(body.signedTransaction!==form.wire || body.transactionHash!==transactionHash ||
          req.headers().authorization!=='Bearer '+token) return route.abort();
        if(verificationGate){
          if(body.persistBinding!==undefined || body.simulationReviewHash!==undefined) return route.abort();
          await verificationGate;
        }
        const {tracking,...response}=form.verified;
        if(body.persistBinding) response.tracking={...tracking,transactionHash};
        return respond(route,{...response,transactionHash});
      }
      if(req.method()==='POST' && name===historyEndpoint && historyReply){
        const {json,wait}=historyReply;
        historyReply=null;
        historyCalls.push({body:req.postDataJSON(),admin:req.headers().authorization==='Bearer '+token});
        if(wait) await wait;
        return route.fulfill({json});
      }
      if(req.method()==='POST'&&name===endpoint&&reply){
        const {json,wait}=reply;
        reply=null;
        calls.push({body:req.postDataJSON(),admin:req.headers().authorization==='Bearer '+token});
        if(wait) await wait;
        return route.fulfill({json});
      }
    }
    unexpected.push(req.method()+' '+name);
    await route.abort();
  });
  await page.addInitScript(({origin,token})=>sessionStorage.setItem('xone-api-token:'+origin,token),{origin,token});
  const {transaction,snapshotRef:{block},rpcObservations}=form.prepared;
  await page.addInitScript(pancakeWalletProvider,{prepared:{transaction,snapshotRef:{block},rpcObservations},
    wire:form.wire,install:true});
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  await page.uncheck('#autoQuote');
  await page.fill('#amount',form.request.sellAmount);
  await page.fill('#caller',form.request.caller);
  await page.fill('#recipient',form.request.recipient);
  await page.click('#prepareButton');
  await page.locator('#preparedVerify summary').waitFor().catch(async()=>{
    throw new Error('Pancake form did not prepare: '+await page.locator('#preparation').textContent());
  });
  await page.click('#preparedVerify summary');
  const register=page.locator('#preparedRegister'),trust=page.locator('#preparedTrust'),submit=page.locator('#preparedCheck');
  for(const saveBinding of [false,true])for(const wrong of [true,false]){
    const wire=wrong?form.foreign:form.wire,before=signatureCalls.length;
    assert(await register.isVisible() && !await register.isChecked());
    await page.fill('#preparedHash',keccak256(wire));
    await page.evaluate(value=>{
      const input=document.getElementById('preparedWire');
      input.value=value;
      input.dispatchEvent(new Event('input',{bubbles:true}));
    },wire);
    await trust.check();
    if(saveBinding){
      await register.check();
      assert(await submit.isDisabled() && !await trust.isChecked());
      await trust.check();
    }
    assert.equal(await submit.textContent(),saveBinding?'核签并登记':'仅核验签名');
    await submit.click();
    const expected=wrong?'本地核签未通过，未发送签名原文':
      (saveBinding?'已登记，可读取跟踪首页复查':'本次未登记');
    await page.locator('#preparedStatus').filter({hasText:expected}).waitFor();
    assert.equal(signatureCalls.length,before+(wrong?0:1));
    assert(!await register.isChecked() && !await trust.isChecked() && !await page.inputValue('#preparedWire'));
  }
  assert.deepEqual(signatureCalls,[undefined,true]);
  const connect=page.locator('#preparedWalletConnect'),walletTrust=page.locator('#preparedWalletTrust');
  const walletSign=page.locator('#preparedWalletSign');
  assert(await walletSign.isDisabled() && await walletTrust.isDisabled());
  assert.equal(await page.evaluate(()=>window.ethereum.methods.length),0);
  await connect.click();
  await page.locator('#preparedWalletStatus').filter({hasText:form.request.caller}).waitFor();
  for(const saveBinding of [false,true])for(const wrong of [true,false]){
    const before=signatureCalls.length;
    await page.evaluate(wire=>{window.ethereum.overrideSignature=wire;},wrong?form.foreign:null);
    assert(await walletSign.isDisabled() && !await walletTrust.isChecked());
    await walletTrust.check();
    if(saveBinding){
      await register.check();
      assert(await walletSign.isDisabled() && !await walletTrust.isChecked());
      await walletTrust.check();
    }
    await walletSign.click();
    await page.locator('#preparedStatus').filter({hasText:wrong?'钱包预检或签名未完成':
      saveBinding?'已登记，可读取跟踪首页复查':'本次未登记'}).waitFor();
    assert.equal(signatureCalls.length,before+(wrong?0:1));
    assert(!await page.inputValue('#preparedWire') && !await register.isChecked());
    assert(!await page.evaluate(wire=>document.body.innerText.includes(wire),form.wire));
  }
  assert.deepEqual(signatureCalls,[undefined,true,undefined,true]);
  assert.deepEqual(await page.evaluate(()=>window.ethereum.signed),Array(4).fill(form.prepared.transaction));
  await walletTrust.check();
  await page.evaluate(()=>window.ethereum.emit('chainChanged','0x1'));
  assert(await walletSign.isDisabled() && await walletTrust.isDisabled() && !await walletTrust.isChecked());
  assert(!await page.evaluate(()=>window.ethereum.methods.some(m=>m.startsWith('eth_send'))));
  await page.click('#preparedVerify summary');
  await page.click('#pancakeReceipt summary');
  const input=page.locator('#pancakeHash'),button=page.locator('#pancakeLookup'),result=page.locator('#pancakeResult');
  const option=page.locator('#pancakeBalances');
  const witness=page.locator('#pancakeWitness'),finality=page.locator('#pancakeFinality');
  assert(!await witness.isChecked() && !await finality.isChecked() && await finality.isDisabled());
  assert.equal(await option.isChecked(),false);
  await input.fill('0x00');
  await button.click();
  assert.match(await result.innerText(),/有效的小写/);
  assert.equal(calls.length,0);
  for(const row of rows){
    const {transactionHash,status,receipt}=row;
    await input.fill(transactionHash);
    reply={json:row};
    await button.click();
    await result.filter({hasText:evmReceiptStates[status]}).waitFor();
    assert.deepEqual(calls.at(-1),{body:{transactionHash},admin:true});
    const message=await result.innerText();
    assert(message.includes(transactionHash) && message.includes('未验证最终性'));
    if(receipt) assert(message.includes('网络费 '+receipt.networkFee+' wei') && message.includes(receipt.blockHash));
    else assert(!message.includes('网络费'));
    if(status==='SUCCESS') assert(message.includes('支付 '+receipt.spent+' · 收到 '+receipt.received));
    if(status==='REVERTED') assert(message.includes('无代币收付'));
    assert(await result.evaluate(el=>el.scrollWidth<=el.clientWidth+1));
  }
  const success=rows.find(r=>r.status==='SUCCESS');
  await input.fill(success.transactionHash);
  reply={json:{...success,receipt:{...success.receipt,networkFee:'0'}}};
  await button.click();
  await result.filter({hasText:'核对失败'}).waitFor();
  await option.check();
  assert.equal(await result.textContent(),'');
  for(const row of balances){
    const {transactionHash,status,balances:{before,after,afterPoint,transactionIndex}}=row;
    await input.fill(transactionHash);
    reply={json:row};
    await button.click();
    await result.filter({hasText:'余额和授权核对一致'}).waitFor();
    assert.deepEqual(calls.at(-1),{body:{transactionHash,checkBalances:true},admin:true});
    const message=await result.innerText();
    assert(message.includes(evmReceiptStates[status]) && message.includes('未验证最终性'));
    assert(message.includes('交易索引 '+transactionIndex));
    assert(message.includes(afterPoint==='BLOCK_END'?'区块末':'下一笔交易前'));
    for(const key of Object.keys(before)) assert(message.includes(before[key]+' → '+after[key]));
    assert(await result.evaluate(el=>el.scrollWidth<=el.clientWidth+1));
  }
  await option.uncheck();
  assert.equal(await result.textContent(),'');
  await option.check();
  await input.fill(success.transactionHash);
  reply={json:success};
  await button.click();
  await result.filter({hasText:'核对失败'}).waitFor();
  await witness.check();
  assert.equal(await result.textContent(),'');
  await finality.check();
  for(const row of witnessed){
    const {transactionHash,finality:{status,blockNumber,blockHash}}=row;
    await input.fill(transactionHash);
    reply={json:row};
    await button.click();
    await result.filter({hasText:'双节点观察一致'}).waitFor();
    assert.deepEqual(calls.at(-1),{body:{transactionHash,checkBalances:true,checkWitness:true,checkFinality:true},admin:true});
    const message=await result.innerText();
    assert(message.includes('未独立验证最终性') && message.includes('余额和授权核对一致'));
    assert(message.includes('双节点 finalized '+(status==='COVERED'?'已覆盖':'尚未覆盖')+'交易区块'));
    assert(message.includes('共同检查点 '+blockNumber+' · '+blockHash));
    assert(await result.evaluate(el=>el.scrollWidth<=el.clientWidth+1));
  }
  await witness.uncheck();
  assert(await finality.isDisabled() && !await finality.isChecked());
  assert.equal(await result.textContent(),'');
  await witness.check();
  await finality.check();
  const verified=witnessed.find(row=>row.transactionHash===success.transactionHash && row.status==='SUCCESS');
  await input.fill(success.transactionHash);
  reply={json:{...verified,witness:{sources:2,matched:false}}};
  await button.click();
  await result.filter({hasText:'核对失败'}).waitFor();
  const {finality:checkpoint,...dual}=verified;
  const {witness:matched,...single}=dual;
  const save=page.locator('#pancakePersist'),load=page.locator('#pancakeLoad'),next=page.locator('#pancakeNext');
  const items=page.locator('#pancakeItems li');
  assert(!await save.isChecked() && await next.isDisabled());
  for(const [index,snapshot] of tracked.pages.entries()){
    historyReply={json:snapshot};
    await (index?next:load).click();
    await items.first().waitFor();
    assert.deepEqual(historyCalls.at(-1),{body:index?{limit:4,after:tracked.pages[0].nextAfter}:{limit:4},admin:true});
    assert.equal(await next.isEnabled(),Boolean(snapshot.nextAfter));
    assert.equal(await items.count(),snapshot.items.length);
    for(const [i,t] of snapshot.items.entries()){
      const li=items.nth(i);
      assert((await li.innerText()).includes(t.transactionHash));
      assert(await li.evaluate(el=>el.scrollWidth<=el.clientWidth+1));
      const before=calls.length;
      await li.locator('button').click();
      assert.equal(calls.length,before);
      assert.equal(await input.inputValue(),t.transactionHash);
      assert(!await save.isChecked());
      assert.equal(await option.isChecked(),t.checkBalances);
      assert.equal(await witness.isChecked(),t.checkWitness);
      assert.equal(await finality.isChecked(),t.checkFinality);
      if(t.checkWitness){
        await save.check();
        await witness.uncheck();
        await button.click();
        await result.filter({hasText:'保留已有检查项'}).waitFor();
        assert.equal(calls.length,before);
        await li.locator('button').click();
      }
      await save.check();
      reply={json:tracked.receipts.find(r=>r.transactionHash===t.transactionHash)};
      await button.click();
      await result.filter({hasText:'已保存跟踪记录 · 版本 '+t.revision}).waitFor();
      const body={transactionHash:t.transactionHash,persist:true};
      for(const k of ['checkBalances','checkWitness','checkFinality']) if(t[k]) body[k]=true;
      assert.deepEqual(calls.at(-1),{body,admin:true});
    }
  }
  const bindings=registered.map(r=>r.pageItem).sort((a,b)=>a.transactionHash<b.transactionHash?-1:1);
  historyReply={json:{items:bindings,nextAfter:null}};
  await load.click();
  await items.first().filter({hasText:'已登记'}).waitFor();
  for(const [i,row] of bindings.entries()){
    const li=items.nth(i),terms=row.registration;
    assert((await li.innerText()).includes(terms.quoteId));
    await li.locator('button').click();
    assert(!await save.isChecked());
    const mined=rows.find(r=>r.transactionHash===row.transactionHash && r.status==='SUCCESS');
    reply={json:mined};
    await button.click();
    await result.filter({hasText:'登记报价 '+terms.quoteId}).waitFor();
    const message=await result.innerText();
    assert(message.includes('报价预计支付 '+terms.quotedInput+' · 预计收到 '+terms.quotedOutput));
    assert(message.includes('实际支付 '+mined.receipt.spent+' · 实际收到 '+mined.receipt.received));
    assert(!calls.at(-1).body.persist);
  }
  const last=registered.find(r=>r.pageItem===bindings.at(-1));
  await option.check();
  await witness.check();
  await finality.check();
  await save.check();
  reply={json:last.receipt};
  await button.click();
  await result.filter({hasText:'已保存跟踪记录 · 版本 2'}).waitFor();
  historyReply={json:{...tracked.pages[0],nextAfter:tracked.pages[0].items[0].transactionHash}};
  await load.click();
  await page.locator('#pancakeHistoryStatus').filter({hasText:'读取跟踪记录失败'}).waitFor();
  assert.equal(await items.count(),0);
  await input.fill(success.transactionHash);
  assert(!await save.isChecked());
  await option.check();
  await witness.check();
  await finality.check();
  let resumeHistory;
  historyReply={json:tracked.pages[0],wait:new Promise(resolve=>{resumeHistory=resolve;})};
  const historyStarted=page.waitForRequest(r=>r.url()===origin+historyEndpoint);
  await load.click();
  await historyStarted;
  const historyAborted=page.waitForEvent('requestfailed',{predicate:r=>r.url()===origin+historyEndpoint,timeout:20000});
  for(const [field,json] of [['#pancakeFinality',verified],['#pancakeWitness',dual],['#pancakeBalances',single],
    ['#pancakeHash',success],['#apiBase',success]]){
    let release;
    reply={json,wait:new Promise(resolve=>{release=resolve;})};
    await input.fill(success.transactionHash);
    const started=page.waitForRequest(req=>req.url()===origin+endpoint);
    await button.click();
    await started;
    const aborted=page.waitForEvent('requestfailed',req=>req.url()===origin+endpoint);
    if(field==='#apiBase'||field==='#pancakeHash') await page.fill(field,field==='#apiBase'?origin+'/alt':'0x'+'66'.repeat(32));
    else await page.uncheck(field);
    release();
    await aborted;
    assert.equal(await result.textContent(),'');
    assert(await button.isEnabled());
  }
  assert.equal(await input.inputValue(),'');
  resumeHistory();
  await historyAborted;
  assert.equal(await items.count(),0);
  assert.equal(await page.locator('#pancakeHistoryStatus').innerText(),'');
  assert.equal(historyCalls.length,5);
  assert.equal(calls.length,40+tracked.receipts.length+bindings.length+1);
  // A Router02 preparation still permits only the original manual verification flow.
  form=parseQuoteResponse(await readFile(new URL('./evm-preparation/exact-in.json',import.meta.url),'utf8'));
  quotePath='/v1/quotes/'+form.quote.quoteId;
  // Intercept a local simulation completing while Router02 verification waits.
  // The manual verification has no simulation commitment in this mode.
  for(const pool of form.chain.pools) pool.execution.evmIndependentLocalSimulation=true;
  const {quote:q,prepared:p}=form;
  const prefix=quotePath+'/preparations/'+p.preparationHash;
  verifyPath=prefix+'/verify-evm';
  // This Router02 fixture uses the public local account of the single-hop VM.
  const {ethers}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
  const payer=new ethers.Wallet(ethers.utils.hexZeroPad('0x01',32));
  const {type,chainId,to,value,data,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,accessList}=
    ethers.utils.parseTransaction(p.unsignedTransaction);
  assert(chainId===31337 && payer.address.toLowerCase()===p.transaction.from);
  form.wire=await payer.signTransaction({type,chainId,to,value,data,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,accessList});
  await preparedSignatureRequest(p,keccak256(form.wire),form.wire);
  form.verified={quoteId:q.quoteId,preparationHash:p.preparationHash,signer:p.transaction.from,
    signatureVerified:true,templateMatched:true,submitted:false,productionReady:false};
  const simulation=router02Evidence(form);
  await page.route(origin+prefix+'/simulate-evm',route=>respond(route,simulation));
  await page.clock.setFixedTime(new Date(form.quote.validity.expiresAtMs-2500));
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  await page.uncheck('#autoQuote');
  for(const [id,value] of Object.entries({amount:form.request.sellAmount,caller:form.request.caller,
    recipient:form.request.recipient,evmGasLimit:form.fees.gas_limit,evmMaxFee:form.fees.max_fee_per_gas,
    evmPriorityFee:form.fees.max_priority_fee_per_gas,evmFeeBudget:form.fees.max_network_fee}))
    await page.fill('#'+id,value);
  await page.click('#prepareButton');
  await page.click('#preparedVerify summary');
  assert(await submit.isVisible() && await connect.isHidden() && await register.isHidden());
  let finishVerification;
  verificationGate=new Promise(resolve=>{finishVerification=resolve;});
  await page.fill('#preparedHash',keccak256(form.wire));
  await page.fill('#preparedWire',form.wire);
  await trust.check();
  const verifying=page.waitForRequest(origin+verifyPath);
  await submit.click();
  await verifying;
  await page.click('#independentButton');
  await page.locator('#preparation').filter({hasText:'本地EVM独立执行通过'}).waitFor();
  assert(await trust.isDisabled());
  finishVerification();
  await page.locator('#preparedStatus').filter({hasText:'本次未登记'}).waitFor();
  assert(await trust.isEnabled() && !await trust.isChecked() && !await page.inputValue('#preparedWire'));
  assert.equal(await page.evaluate(()=>window.ethereum.methods.length),0);
  assert.deepEqual(errors,[]);
  assert.deepEqual(unexpected,[]);
  const report={passed:true,controlledRouter:true,vmObservations:rows.length,feeMismatchRejected:true,
    balanceObservations:balances.length,missingBalancesRejected:true,witnessObservations:witnessed.length,
    witnessMismatchRejected:true,trackedPages:tracked.pages.length,restored:tracked.receipts.length,
    registeredQuotes:bindings.length,registrationOptIn:true,invalidCursorRejected:true,cancelledRequests:6,
    walletSignatures:2,wrongSignerRejectedBeforeSubmission:4,router02WalletHidden:true,router02ConcurrentVerification:true,broadcasts:0};
  await writeFile(path.join(output,'result.json'),JSON.stringify(report,null,2)+'\n');
  console.log(JSON.stringify(report));
}finally{
  await browser.close();
}
