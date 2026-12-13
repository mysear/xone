/** Chromium playground with a controlled Router. Intercept all browser traffic. */
import assert from 'node:assert/strict';
import {mkdir,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const frontend=fileURLToPath(new URL('../',import.meta.url));
const output=process.env.XONE_BROWSER_OUTPUT||path.join(frontend,'../integration/artifacts/local/evm-history-browser');
await mkdir(output,{recursive:true});
const origin='http://127.0.0.1:18472';
const token='fixture-evm-admin';
const tracked='/v1/transactions/evm/tracked';
const base='evm:8453',avax='evm:43114';
const hash=i=>'0x'+i.toString(16).padStart(64,'0');
const address=i=>'0x'+String(i).repeat(40);
const spent='9007199254740993123',received='9007199254740993127';
function keys(i){
  return {transactionHash:hash(i),bindingHash:hash(i+10).slice(2),quoteId:'xo-'+hash(i+20).slice(2)};
}
function row(i,refresh=null){
  return {...keys(i),status:'REGISTERED',revision:0,reorganizations:0,refresh};
}
const observation=status=>({status,revision:1,reorganizations:0});
function receipt(chainKey,i){
  const status='SUCCESS';
  const blockHash=hash(90),blockNumber='0x2f10001';
  const journal={revision:1,reorganizations:0,recovered:true,checkPending:true,checkBalances:false,checkWitness:false};
  const result={
    ...keys(i),chainKey,status,blockHash,blockNumber,transactionIndex:'0x1',genesisHash:hash(80),
    authority:'NODE_OBSERVATION',bindingSource:'SIGNED_BUILD',quoteVerified:false,finalized:false,
    submitted:false,broadcast:false,verified:false,pending:null,journal
  };
  if(chainKey===base){
    result.settlement={status,spent,received,unspentLimit:'17',recipient:address(3),sellToken:address(1),
      buyToken:address(2),gasUsed:150000,feeModel:'JOVIAN',legs:[],fees:{
        model_version:'xone-op-chain-cost/1',attributes_sha256:'1'.repeat(64),encoded_transaction_sha256:'2'.repeat(64),
        effective_gas_price:'20',execution_fee:'3000000',base_fee_to_vault:'2700000',
        priority_fee_to_beneficiary:'300000',l1_data_fee:'20001',operator_fee:'300',operator_gas_limit_reserve:'400',
        gross_charge:'3020301',upfront_charge:'4020401',maximum_funding:'4020401',
        execution_gas_refund:'1000000',operator_gas_refund:'100',total_gas_refund:'1000100'
      }};
  }else{
    Object.assign(journal,{checkFinality:false,checkStateProof:false,checkTokenProof:false});
    result.balancesVerified=false;
    result.receiptCommitment={kind:'coreth',anchorHash:blockHash,anchorNumber:blockNumber,
      receiptsRoot:hash(91),windowStart:blockNumber,windowEnd:blockNumber};
    result.settlement={status,spent,received,intermediateDelivered:'1003',intermediateSpent:'980',
      intermediateSurplus:'23',nonce:'9',gasUsed:'180000',effectiveGasPrice:'25000000000',nativeFee:'4500000000000000'};
  }
  return result;
}

function withReview(chainKey,i){
  const result=receipt(chainKey,i);
  const summary={kind:'EXACT_IN',spent,received:String(BigInt(received)+1n),minOutput:received,maxInput:spent,
    nonce:'9',gasLimit:'200000',maxFeePerGas:'25000000000',maxPriorityFeePerGas:'2'};
  if(chainKey===base){
    const s=result.settlement;
    const sellToken='0x4200000000000000000000000000000000000006';
    const buyToken='0x833589fcd6edb6e08f4c7c32d4f71b54bda02913';
    const legs=[
      {pool:'0xd0b53d9277642d899df5c87a3966a349a798f224',amount:'1'},
      {pool:'0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59',amount:String(BigInt(spent)-1n)}
    ];
    Object.assign(summary,{sellToken,buyToken,recipient:s.recipient,legs,maxFeePerGas:'20'});
    Object.assign(s,{sellToken,buyToken,unspentLimit:'0',legs:legs.map(({pool,amount},index)=>
      ({pool,spent:amount,received:index?String(BigInt(received)-1n):'1'}))});
    Object.assign(s.fees,{operator_gas_limit_reserve:'300',upfront_charge:'4020301',maximum_funding:'4020301',
      operator_gas_refund:'0',total_gas_refund:'1000000'});
  }else Object.assign(summary,{kind:'EXACT_OUT',received,midInput:'980',intermediateSurplus:'23'});
  return {...result,registrationReview:summary};
}

const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
const calls=[],unexpected=[],errors=[];
try {
  const page=await browser.newPage({viewport:{width:1360,height:1080},locale:'zh-CN'});
  page.on('pageerror',e=>errors.push(e.message));
  let reply;
  await page.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url()),name=url.pathname;
    if(url.origin===origin){
      if(name==='/favicon.ico')return route.fulfill({status:204});
      if(['/', '/src/app.js','/src/model.js','/src/wallet.js','/src/styles.css'].includes(name)){
        return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
      }
      if(name==='/v1/quote-options'||name==='/alt/v1/quote-options'){
        return route.fulfill({json:{chains:[{chainKey:base,ready:false,pools:[],tokens:[]}],limits:{maxHops:4}}});
      }
      if(req.method()==='POST'&&name===reply?.endpoint){
        const {json}=reply;
        reply=null;
        calls.push({name,body:req.postDataJSON(),admin:req.headers().authorization==='Bearer '+token});
        return route.fulfill({json});
      }
    }
    unexpected.push(req.method()+' '+name);
    await route.abort();
  });
  await page.addInitScript(({origin,token})=>sessionStorage.setItem('xone-api-token:'+origin,token),{origin,token});
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  await page.click('#evmHistory summary');
  assert.equal(await page.inputValue('#evmHistoryChain'),base);
  assert.deepEqual(calls,[]);
  const items=page.locator('#evmHistoryItems');
  const rows=items.locator('li .evm-history-open');
  const detail=page.locator('#evmHistoryReceipt');
  const status=page.locator('#evmHistoryStatus');
  async function action(button,endpoint,body,json){
    const before=calls.length;
    reply={endpoint,json};
    const response=page.waitForResponse(r=>r.url()===origin+endpoint);
    await button.click();
    await response;
    await page.waitForFunction(()=>!document.querySelector('#evmHistoryLoad').disabled);
    assert.deepEqual(calls.slice(before),[{name:endpoint,body,admin:true}]);
  }
  async function list(id,body,records,nextAfter=null,stopped=null){
    await action(page.locator('#evmHistory'+id),tracked,body,{chainKey:body.chainKey,items:records,nextAfter,stopped});
    assert.equal(await rows.count(),records.length);
  }
  async function verify(chainKey,i){
    const {transactionHash,bindingHash}=keys(i);
    const endpoint='/v1/transactions/'+(chainKey===base?'base-split':'lfj')+'/receipt';
    const check=json=>action(rows.first(),endpoint,{transactionHash,bindingHash,persist:true,checkPending:true},json);
    // Older registrations still expose the settlement but have no original estimate.
    await check(receipt(chainKey,i));
    const text=await detail.innerText();
    assert(!text.includes('Router 登记摘要') && !text.includes('到账差额'));
    assert(text.includes(spent)&&text.includes(received),text);
    assert(text.includes(chainKey===base?'3020301':'4500000000000000'),text);
    if(chainKey===avax)assert(text.includes('中间币退款 23'),text);
    assert((await items.locator('li').first().innerText()).includes('成功'));
    assert(await page.isDisabled('#walletSubmit'));
    assert(await page.isDisabled('#receiptRefresh'));
    const reviewed=withReview(chainKey,i);
    await check(reviewed);
    const recovered=await detail.innerText();
    assert(recovered.includes('Router 登记摘要') &&
      recovered.includes('支出差额 0 · 到账差额 '+(chainKey===base?'-1':'0')));
    reviewed.registrationReview.gasLimit='21000';
    await check(reviewed);
    assert((await detail.innerText()).includes('核对失败') && !(await detail.innerText()).includes('到账差额'));
    await check(withReview(chainKey,i));
    assert.equal(await detail.innerText(),recovered);
  }

  const first={chainKey:base,limit:4,refresh:false};
  const initial=[1,2,3,4].map(i=>row(i));
  await list('Load',first,initial,hash(4));
  assert(await page.isDisabled('#evmHistoryPrev'));
  await list('Next',{...first,after:hash(4)},[row(5)]);
  assert(await page.isDisabled('#evmHistoryNext'));
  await list('Prev',first,initial,hash(4));
  const pool=page.locator('#evmHistory input[name=checkPoolBalances]');
  await pool.check();
  const refresh={...first,refresh:true,checks:{checkPoolBalances:true}};
  await list('Refresh',refresh,[row(1,observation('PENDING')),row(2,{error:'TRANSACTION_RPC_UNAVAILABLE'})],
    hash(2),'RATE_LIMITED');
  assert((await items.innerText()).includes('TRANSACTION_RPC_UNAVAILABLE'));
  assert.match(await status.innerText(),/RATE_LIMITED|限流|额度/);
  await list('Continue',{...refresh,after:hash(2)},[row(3,{error:'SIMULATION_TIMEOUT'}),
    row(4,observation('REVERTED')),row(5,observation('NOT_OBSERVED'))]);
  await pool.uncheck();
  await verify(base,3);
  await page.locator('#evmHistory').screenshot({path:path.join(output,'desktop.png')});

  await page.selectOption('#evmHistoryChain',avax);
  assert.equal(await rows.count(),0);
  assert(!(await detail.textContent()).includes(spent));
  const other={...first,chainKey:avax};
  await list('Load',other,[row(6)]);
  await verify(avax,6);
  await page.setViewportSize({width:390,height:844});
  assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
  await page.locator('#evmHistory').screenshot({path:path.join(output,'mobile.png')});
  await page.check('#evmHistory input[name=checkAllowance]');
  await list('Refresh',{...other,refresh:true,checks:{checkAllowance:true}},
    [{...row(6),status:'SUCCESS',revision:1,refresh:{error:'EVM_NODE_RECEIPT_MISMATCH'}}]);
  assert((await items.innerText()).includes('EVM_NODE_RECEIPT_MISMATCH'));

  // Hold an already buffered response across a Router change. The abort
  // signal alone cannot discard a response after its body has been read.
  await page.evaluate(tracked=>{
    const fetchNow=window.fetch;
    window.fetch=async(...args)=>{
      const response=await fetchNow(...args);
      if(new URL(response.url).pathname!==tracked)return response;
      window.fetch=fetchNow;
      const text=await response.text();
      await new Promise(resolve=>{window.releasePage=resolve;});
      return new Response(text,{headers:{'Content-Type':'application/json'}});
    };
  },tracked);
  reply={endpoint:tracked,json:{chainKey:avax,items:[row(6)],nextAfter:null,stopped:null}};
  await page.click('#evmHistoryLoad');
  await page.waitForFunction(()=>typeof window.releasePage==='function');
  assert.deepEqual(calls.at(-1),{name:tracked,body:other,admin:true});
  const metadata=page.waitForResponse(r=>r.url()===origin+'/alt/v1/quote-options');
  await page.fill('#apiBase',origin+'/alt');
  await page.dispatchEvent('#apiBase','change');
  assert.equal((await metadata).request().headers().authorization,undefined);
  await page.evaluate(async()=>{
    window.releasePage();
    await new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)));
  });
  assert.equal(await rows.count(),0);
  assert(!(await detail.textContent()).includes(spent));
  assert.equal(await page.inputValue('#apiToken'),'');
  assert.deepEqual(unexpected,[]);
  assert.deepEqual(errors,[]);
  assert(!await page.evaluate(token=>document.body.innerText.includes(token)||location.href.includes(token)||
    Object.keys(sessionStorage).some(key=>key.startsWith('xone-last-transaction:')),token));
  const report={passed:true,controlledRouter:true,historyRequests:calls.filter(c=>c.name===tracked).length,
    receiptRequests:calls.filter(c=>c.name!==tracked).length,legacyReceipts:2,restoredReviews:2,
    invalidReviewsRejected:2,broadcasts:0};
  await writeFile(path.join(output,'result.json'),JSON.stringify(report,null,2));
  console.log(JSON.stringify(report));
} finally {
  await browser.close();
}
