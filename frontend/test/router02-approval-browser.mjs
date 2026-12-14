// A real loopback Router and the wallet read the same controlled path bank.
// Only the isolated VM signs and executes. The page has no send method.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {createServer} from 'node:http';
import {createHash} from 'node:crypto';
import {mkdtemp,readFile,rm,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {fileURLToPath} from 'node:url';
import {encodeTransactionTemplate,parseQuoteResponse} from '../src/model.js';
import {createApprovalVm} from './router02-approval-vm.mjs';

const root=fileURLToPath(new URL('../../',import.meta.url));
const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const examples=process.env.EXAMPLE_DIR||join(process.env.CARGO_TARGET_DIR||join(root,'dex-router/target'),'debug/examples');
const server=createServer(async(req,res)=>{
  const {pathname}=new URL(req.url,'http://localhost');
  if(pathname!=='/' && !/^\/src\/[\w-]+\.(?:js|css)$/.test(pathname)){
    res.writeHead(404).end();
    return;
  }
  const file=pathname==='/'?'index.html':pathname;
  try{
    const bytes=await readFile(join(root,'frontend',file));
    res.setHeader('Content-Type',file.endsWith('.js')?'text/javascript':file.endsWith('.css')?'text/css':'text/html');
    res.end(bytes);
  }catch(error){
    res.writeHead(error.code==='ENOENT'?404:500).end();
  }
});
let origin;
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const pairs=c=>c.path.slice(1).map((to,i)=>c.pools.find(({token0,token1})=>
  (token0===c.path[i] && token1===to)||(token1===c.path[i] && token0===to)).pool_id);

async function ready(child,file){
  for(let i=0;i<300;i++){
    assert(child.exitCode===null && child.signalCode===null,'path harness exited');
    try{return JSON.parse(await readFile(file,'utf8'));}
    catch(error){if(error.code!=='ENOENT')throw error;}
    await delay(100);
  }
  throw Error('path harness startup timeout');
}

async function review(browser,info,c,vm,fault){
  const {api,request:r,exactOutRequest}=info;
  const {header,allowance}=vm.state;
  const page=await browser.newPage({acceptDownloads:true,locale:'zh-CN',serviceWorkers:'block'});
  const unexpected=[],proofs=new Map();
  let downloads=0,simulations=0,corruptions=0,damage=false;
  page.setDefaultTimeout(15000);
  page.on('pageerror',error=>unexpected.push(error.message));
  page.on('download',()=>downloads++);
  try{
    await page.exposeFunction('walletRPC',async req=>{
      const {method,params=[]}=req;
      if(/sign|send/i.test(method)){
        unexpected.push(method);
        throw Error('wallet is read-only');
      }
      const result=await vm.request(req);
      if(result===null)return null;
      if(method==='eth_call' && params[0].data.startsWith('0x095ea7b3'))simulations++;
      if(method==='eth_getProof'){
        const [address,,pin]=params;
        assert.equal(pin.requireCanonical,true);
        if(!proofs.has(pin.blockHash))proofs.set(pin.blockHash,new Set());
        proofs.get(pin.blockHash).add(address);
        if(damage && address===fault && pin.blockHash!==header.hash){
          const broken=structuredClone(result);
          broken.accountProof[0]='0x80';
          corruptions++;
          return broken;
        }
      }
      return result;
    });
    await page.addInitScript(()=>{
      window.ethereum={on(){},removeListener(){},async request(req){
        const result=await window.walletRPC(req);
        if(result===null)throw Object.assign(Error('unknown block'),{code:-32000});
        return result;
      }};
    });
    await page.goto(origin+'/?api='+encodeURIComponent(api));
    await page.uncheck('#autoQuote');
    await page.uncheck('#autoRefresh');
    const options=page.waitForResponse(res=>res.url()===api+'/v1/quote-options' &&
      res.request().method()==='GET' && res.status()===200);
    await page.fill('#apiToken',info.token);
    await page.locator('#apiToken').dispatchEvent('change');
    const chain=parseQuoteResponse(await (await options).text()).chains.find(row=>row.chainKey===c.fixture.state_anchor.chain_key);
    assert.equal(chain.snapshotRef.block.hash,header.hash);
    await page.waitForFunction(()=>Array.from(document.querySelector('#chainKey').options).some(o=>o.value==='evm:31337'));
    await page.selectOption('#chainKey','evm:31337');
    for(const id of ['sellToken','buyToken'])await page.selectOption('#'+id,r[id]);
    for(const id of ['caller','recipient'])await page.fill('#'+id,r[id]);
    await page.fill('#maxHops',String(c.path.length-1));
    const gas=String(c.transaction_context.gas_limit),price=c.transaction_context.gas_price;
    await page.fill('#evmGasLimit',gas);
    await page.fill('#evmMaxFee',price);
    await page.fill('#evmPriorityFee','1');
    await page.fill('#evmFeeBudget',String(BigInt(gas)*BigInt(price)));
    await page.selectOption('#quoteKind',c.kind);
    const exactOut=c.kind==='EXACT_OUT';
    await page.fill('#amount',exactOut?exactOutRequest.buyAmount:r.sellAmount);
    if(exactOut)await page.fill('#maxSell',exactOutRequest.maxSellAmount);

    const response=async match=>{
      const res=await page.waitForResponse(r=>r.request().method()==='POST' && match(r.url()));
      const body=await res.text();
      assert.equal(res.status(),200,body.slice(0,300));
      return [parseQuoteResponse(body),res.request().postData()?res.request().postDataJSON():null];
    };
    const [[q,{mode,...params}],[p,fees]]=await Promise.all([
      response(url=>url===api+'/v1/quotes'),response(url=>url.endsWith('/prepare-evm')),
      page.click('#prepareButton')
    ]);
    assert.equal(q.kind,c.kind);
    assert.equal(mode,q.kind);
    assert.equal(q.snapshotRef.block.hash,header.hash);
    assert.equal(p.snapshotRef.block.hash,header.hash);
    assert.equal(q.routes.length,1);
    assert.deepEqual((q.routes[0].path??q.routes[0]).tokens,c.path);
    assert.equal(p.quoteId,q.quoteId);
    const limit=exactOut?q.maxSellAmount:q.sellAmount;
    assert.equal(p.inputLimit,limit);
    assert.equal(p.callerApproval.requiredInput,limit);
    assert.equal(p.callerApproval.observedAllowance,allowance);
    if(exactOut)assert(BigInt(limit)>BigInt(q.consumedIn));
    if(vm.state.payerNonce!==undefined){
      assert.equal(p.fundingObservation.pending_nonce,String(vm.state.payerNonce));
      assert.equal(p.fundingObservation.native_balance,vm.state.payerBalance);
    }
    if(BigInt(allowance)>1n){
      assert.equal(allowance,limit);
      assert.equal(p.ready,true);
      assert.deepEqual(p.blockers,[]);
      assert.equal(BigInt(p.transaction.nonce),BigInt(vm.state.payerNonce));
      await page.locator('#independentButton:enabled').waitFor();
      const [[evidence]]=await Promise.all([
        response(url=>url.endsWith('/simulate-evm')),page.click('#independentButton')
      ]);
      assert.equal(evidence.apiPreparationHash,p.preparationHash);
      assert.equal(evidence.planHash,q.planHash);
      assert.equal(evidence.quoteViewId,q.quoteViewId);
      assert.equal(evidence.verification.success,true);
      assert.equal(evidence.outcome.actual_input_consumed,q.consumedIn);
      assert.equal(evidence.outcome.actual_buy_amount,q.grossBuyAmount);
      assert.equal(q.consumedIn,c.amount_in);
      assert.equal(q.grossBuyAmount,c.amount_out);
      assert.deepEqual(evidence.costs.callerApproval,{...p.callerApproval,authority:'PROVIDED_LOCAL_STATE'});
      await page.locator('#preparation').filter({hasText:'本地EVM独立执行通过'}).waitFor();
      await page.click('#router02WalletCheck');
      await page.locator('#router02WalletStatus').filter({hasText:'钱包节点只读复核通过'}).waitFor();
      assert.equal(downloads,0);
      assert.deepEqual(unexpected,[]);
      return {info,p,q,fields:{...params,kind:mode},chain,fees};
    }
    assert.deepEqual(p.blockers,['EVM_APPROVAL_REQUIRED']);
    assert.equal(p.ready,false);
    await page.locator('#evmApprovalCheck:enabled').waitFor();
    assert.equal(proofs.size,0);
    assert(await page.isDisabled('#downloadButton'));
    await page.click('#evmApprovalCheck');
    await page.locator('#evmApprovalConsent:enabled').waitFor();
    const expected=new Set([r.caller,c.executor.target,c.executor.factory,...c.path,...pairs(c)]);
    assert.equal(proofs.size,2);
    assert(proofs.has(header.hash));
    for(const addresses of proofs.values())assert.deepEqual(addresses,expected);
    const head=[...proofs.keys()].find(hash=>hash!==header.hash);
    assert.equal(simulations,1);
    assert(await page.isDisabled('#evmApprovalDownload'));
    await page.check('#evmApprovalConsent');
    damage=Boolean(fault);
    proofs.clear();
    const download=fault?null:page.waitForEvent('download');
    await page.click('#evmApprovalDownload');
    await page.locator('#evmApprovalPanel').waitFor({state:'hidden'});
    assert(await page.isDisabled('#evmApprovalDownload'));
    assert.deepEqual(unexpected,[]);
    if(fault){
      assert.equal(corruptions,1);
      assert.equal(downloads,0);
      assert.equal(simulations,1);
      return;
    }
    const file=await download;
    assert.equal(downloads,1);
    assert.equal(simulations,2);
    for(const key of [header.hash,head])assert.deepEqual(proofs.get(key),expected);
    assert.equal(file.suggestedFilename(),'xone-approval-'+q.quoteId+'.json');
    const saved=parseQuoteResponse(await readFile(await file.path(),'utf8'));
    assert.equal(saved.signed,false);
    assert.equal(saved.submitted,false);
    assert.equal(saved.quoteBlockHash,header.hash);
    assert.equal(saved.blockHash,head);
    assert.equal(saved.preparationHash,p.preparationHash);
    assert.equal(saved.bindingHash,p.bindingHash);
    assert.equal(saved.quoteId,q.quoteId);
    assert.equal(saved.observedAllowance,allowance);
    assert.equal(saved.requiredInput,limit);
    const amount=allowance==='0'?limit:'0';
    assert.equal(saved.action,allowance==='0'?'APPROVE':'RESET');
    assert.equal(saved.amount,amount);
    assert.deepEqual(saved.transaction,{from:r.caller,to:c.path[0],value:'0x0',chainId:'0x7a69',
      data:'0x095ea7b3'+word(c.executor.target)+word(amount)});
    return saved;
  }catch(error){
    console.error(c.id,allowance,{fault,simulations,corruptions,downloads,unexpected},
      (await page.textContent('#preparation')).slice(0,140),(await page.textContent('#error')).slice(0,180),
      (await page.textContent('#router02WalletStatus')).slice(0,120));
    throw error;
  }finally{await page.close();}
}

async function withRouter(c,vm,dir,step,work){
  let child;
  try{
    const file=join(dir,step+'-info.json'),state=join(dir,step+'-state.json');
    await writeFile(state,JSON.stringify(vm.state),{flag:'wx'});
    child=spawn(join(examples,'evm_dynamic_fee_harness'),[file,origin],{cwd:root,stdio:['ignore','ignore','inherit'],
      env:{...process.env,XONE_EVM_PATH_CASE:c.id,XONE_EVM_APPROVAL_STATE:state,XONE_EVM_PREPARED_HTTP:'bank'}});
    await once(child,'spawn');
    const info=await ready(child,file);
    assert.match(info.api,/^http:\/\/127\.0\.0\.1:\d+$/);
    assert.deepEqual(info.pathCase.path,c.path);
    assert.equal(info.pathCase.id,c.id);
    assert.equal(info.pathCase.syntheticHeader,false);
    return await work(info);
  }finally{
    if(child?.pid && child.exitCode===null && child.signalCode===null){
      const exit=once(child,'exit');
      child.kill();
      await exit;
    }
  }
}

async function displayReplacement(browser,api,node,archive,r,peer){
  const page=await browser.newPage({locale:'zh-CN',serviceWorkers:'block'});
  try{
    await page.goto(origin+'/?api='+encodeURIComponent(api));
    await page.uncheck('#autoQuote');
    await page.uncheck('#autoRefresh');
    await page.exposeFunction('readReplacement',async req=>{
      try{return await node.request(req);}
      catch(error){
        if(error.code===-32000)return 'unknownBlock';
        throw error;
      }
    });
    await page.evaluate(()=>{
      window.ethereum={on(){},removeListener(){},async request(req){
        const result=await window.readReplacement(req);
        if(result==='unknownBlock')throw Object.assign(Error('unknown block'),{code:-32000});
        return result;
      }};
    });
    const buffer=Buffer.from(encodeTransactionTemplate(archive));
    await page.click('#router02Receipt summary');
    await page.setInputFiles('#router02ReceiptFile',{name:'review.json',mimeType:'application/json',buffer});
    await page.fill('#router02ExpectedHash',createHash('sha256').update(buffer).digest('hex'));
    await page.fill('#router02ReceiptHash',archive.transactionHash);
    await page.click('#router02ReceiptCheck');
    await page.locator('#router02ReceiptCheck:enabled').waitFor();
    const text=await page.textContent('#router02ReceiptStatus');
    for(const part of [archive.transactionHash,'PENDING',r.hash,'替换交易 '+r.status,'实耗 '+r.spent,
      '实收 '+r.received,'输入上限 '+r.inputLimit,'剩余授权 '+r.allowanceAfter,
      '替换交易执行费 '+r.feeWei+' wei','每 Gas 费用上限 '+r.maxFeePerGas+' wei',
      '优先费上限 '+r.maxPriorityFeePerGas+' wei','不能据此认定原交易成交'])
      assert(text.includes(part),text);
    assert(!text.includes('finalized'));
    const url='https://router02-witness.invalid/rpc';
    const headers={'access-control-allow-origin':origin,'access-control-allow-methods':'POST',
      'access-control-allow-headers':'content-type'};
    let tags=0;
    await page.route(url,async route=>{
      const req=route.request();
      if(req.method()==='OPTIONS')return route.fulfill({status:204,headers});
      const payload=req.postDataJSON(),json={jsonrpc:'2.0',id:payload.id};
      if(payload.method==='eth_getBlockByNumber' && payload.params[0]==='finalized')tags++;
      try{json.result=await peer.request(payload);}
      catch(error){
        if(error.code!==-32000)throw error;
        json.error={code:-32000,message:'unknown block'};
      }
      return route.fulfill({headers,json});
    });
    await page.check('#router02WitnessEnabled');
    await page.fill('#router02WitnessUrl',url);
    await page.fill('#router02ReplacementNumber',r.blockNumber);
    await page.fill('#router02ReplacementHash',r.blockHash);
    await page.click('#router02ReceiptCheck');
    await page.locator('#router02ReceiptCheck:enabled').waitFor();
    const paired=await page.textContent('#router02ReceiptStatus');
    assert(tags>=2,paired);
    for(const part of [archive.transactionHash,'PENDING',r.hash,'替换交易 '+r.status,
      '替换交易 COVERED','双节点 finalized 标签已覆盖替换交易区块','检查点 '+r.blockNumber+' · '+r.blockHash])
      assert(paired.includes(part),paired);
    assert(!paired.includes('双节点 finalized 标签已覆盖交易区块'));
  }finally{await page.close();}
}

async function run(browser,c,allowance,dir){
  const vm=await createApprovalVm(c,allowance);
  try{
    // A Router instance sees one snapshot. Start again at the actual
    // inclusion block after each approval, without restoring the wallet.
    const fault=allowance==='0' && c.path.length>2?c.path[1]:pairs(c).at(-1);
    const approvals=[],quotes=new Set();
    const payer=c.fixture.accounts.find(row=>row.address===c.transaction.from);
    let nonce=BigInt(payer.nonce),balance=BigInt(payer.balance);
    for(const action of allowance==='0'?['APPROVE']:['RESET','APPROVE']){
      const approval=await withRouter(c,vm,dir,action,async info=>{
        if(!approvals.length)await review(browser,info,c,vm,fault);
        return review(browser,info,c,vm);
      });
      assert.equal(approval.action,action);
      assert(!quotes.has(approval.quoteId));
      quotes.add(approval.quoteId);
      const receipt=await vm.execute(approval);
      assert.equal(receipt.allowanceAfter,approval.amount);
      assert.equal(receipt.nonce,String(nonce));
      nonce++;
      balance-=BigInt(receipt.feeWei);
      await vm.refresh();
      assert.equal(vm.state.header.hash,receipt.blockHash);
      assert.equal(vm.state.header.parentHash,approval.blockHash);
      assert.equal(vm.state.allowance,approval.amount);
      assert.equal(vm.state.payerBalance,String(balance));
      assert.equal(BigInt(vm.state.payerNonce),nonce);
      approvals.push({action,quoteId:approval.quoteId,quoteBlockHash:approval.quoteBlockHash,
        amount:approval.amount,requiredInput:approval.requiredInput,...receipt});
    }
    const swap=await withRouter(c,vm,dir,'swap',async info=>{
      const build=await review(browser,info,c,vm);
      const {p,q}=build;
      assert(!quotes.has(q.quoteId));
      assert.equal(p.inputLimit,approvals.at(-1).amount);
      const receipt=await vm.swap(build,displayReplacement.bind(null,browser,info.api));
      assert.equal(receipt.nonce,String(nonce));
      assert.equal(receipt.status,'SUCCESS');
      assert.equal(receipt.spent,q.consumedIn);
      assert.equal(receipt.received,q.grossBuyAmount);
      assert.equal(receipt.allowanceAfter,String(BigInt(p.inputLimit)-BigInt(receipt.spent)));
      return {quoteId:q.quoteId,quoteBlockHash:q.snapshotRef.block.hash,inputLimit:p.inputLimit,...receipt};
    });
    console.log(JSON.stringify({id:c.id,initialAllowance:allowance,rejected:fault,approvals,swap,
      publicTransactionsSubmitted:false}));
  }finally{await vm.close();}
}

const corpus=JSON.parse(await readFile(join(root,'dex-router/test/contracts/v2-path-execution.json'),'utf8'));
const ids=process.argv.slice(2);
if(!ids.length)for(const kind of ['EXACT_IN','EXACT_OUT'])for(const hops of [2,3])
  for(const reverse of [false,true])ids.push([kind,hops,reverse].join('-'));
assert.equal(new Set(ids).size,ids.length);
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try{
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  origin='http://127.0.0.1:'+server.address().port;
  for(const id of ids){
    assert.match(id,/^EXACT_(IN|OUT)-[123]-(true|false)$/);
    const c=corpus.cases.find(c=>c.id===id);
    assert.equal(c.expected.status,1);
    for(const allowance of ['0','1']){
      const dir=await mkdtemp(join(tmpdir(),'xone-approval-path-'));
      try{await run(browser,c,allowance,dir);}
      finally{await rm(dir,{recursive:true,force:true});}
    }
  }
  console.log('Router02 approval, fresh quote, signed swap and failed proof rechecks:',2*ids.length);
}finally{server.close();await browser.close();}
