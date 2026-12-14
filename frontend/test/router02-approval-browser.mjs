// A real loopback Router and the wallet read the same controlled path bank.
// Only the isolated VM runs downloaded calls. The page has no send method.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {createServer} from 'node:http';
import {mkdtemp,readFile,rm,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {fileURLToPath} from 'node:url';
import {parseQuoteResponse} from '../src/model.js';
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
    await page.fill('#apiToken',info.token);
    await page.locator('#apiToken').dispatchEvent('change');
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
      return parseQuoteResponse(body);
    };
    const [q,p]=await Promise.all([
      response(url=>url===api+'/v1/quotes'),response(url=>url.endsWith('/prepare-evm')),
      page.click('#prepareButton')
    ]);
    assert.equal(q.kind,c.kind);
    assert.equal(q.snapshotRef.block.hash,header.hash);
    assert.equal(q.routes.length,1);
    assert.deepEqual((q.routes[0].path??q.routes[0]).tokens,c.path);
    assert.deepEqual(p.blockers,['EVM_APPROVAL_REQUIRED']);
    assert.equal(p.ready,false);
    assert.equal(p.quoteId,q.quoteId);
    const limit=exactOut?q.maxSellAmount:q.sellAmount;
    assert.equal(p.inputLimit,limit);
    assert.equal(p.callerApproval.requiredInput,limit);
    assert.equal(p.callerApproval.observedAllowance,allowance);
    if(exactOut)assert(BigInt(limit)>BigInt(q.consumedIn));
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
      (await page.textContent('#preparation')).slice(0,140),(await page.textContent('#error')).slice(0,180));
    throw error;
  }finally{await page.close();}
}

async function run(browser,c,allowance,dir){
  const vm=await createApprovalVm(c,allowance);
  let child;
  try{
    const file=join(dir,'info.json'),state=join(dir,'state.json');
    await writeFile(state,JSON.stringify(vm.state),{flag:'wx'});
    child=spawn(join(examples,'evm_dynamic_fee_harness'),[file,origin],{cwd:root,stdio:['ignore','ignore','inherit'],
      env:{...process.env,XONE_EVM_PATH_CASE:c.id,XONE_EVM_APPROVAL_STATE:state,XONE_EVM_PREPARED_HTTP:'bank'}});
    await once(child,'spawn');
    const info=await ready(child,file);
    assert.match(info.api,/^http:\/\/127\.0\.0\.1:\d+$/);
    assert.deepEqual(info.pathCase.path,c.path);
    assert.equal(info.pathCase.id,c.id);
    // Exercise both intermediate-token and non-first-pair proof failures.
    const fault=allowance==='0' && c.path.length>2?c.path[1]:pairs(c).at(-1);
    await review(browser,info,c,vm,fault);
    const approval=await review(browser,info,c,vm);
    const receipt=await vm.execute(approval);
    assert.equal(String(receipt.allowanceAfter),approval.amount);
    console.log(JSON.stringify({id:c.id,action:approval.action,amount:approval.amount,rejected:fault,
      feeWei:String(receipt.feeWei),hash:receipt.hash,status:'SUCCESS',publicTransactionsSubmitted:false}));
  }finally{
    if(child?.pid && child.exitCode===null && child.signalCode===null){
      const exit=once(child,'exit');
      child.kill();
      await exit;
    }
    await vm.close();
  }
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
  console.log('Router02 path approval VM executions and failed proof rechecks:',2*ids.length);
}finally{server.close();await browser.close();}
