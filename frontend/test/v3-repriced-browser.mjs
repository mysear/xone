// Exercise the public receipt panel while the competing swap is still in
// the isolated VM. Both RPCs are read-only views of the same test ledger.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {encodeTransactionTemplate} from '../src/model.js';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18493',url='https://v3-witness.invalid/rpc';
const headers={'access-control-allow-origin':origin,'access-control-allow-methods':'POST',
  'access-control-allow-headers':'content-type'};

export async function reviewRepricedBrowser({build,quote,chain,transactionHash,node,result}){
  const r=result.replacementReceipt;
  assert.equal(result.status,'PENDING');
  assert.equal(r.hash,result.replacement.transactionHash);
  const buffer=Buffer.from(encodeTransactionTemplate({template:build,quote,chain,transactionHash}));
  const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
  try{
    const page=await browser.newPage(),primary=node(),witness=node(),unexpected=[];
    page.on('pageerror',error=>unexpected.push(error.message));
    async function read(provider,request){
      try{
        assert.match(request.method,/^eth_(get\w+|chainId|call)$/);
        return {result:await provider.request(request)};
      }catch(error){
        if(error.code!==-32000)unexpected.push(request.method+' '+error.message);
        return {error:{code:error.code,message:error.message}};
      }
    }
    await page.exposeFunction('walletRead',req=>read(primary,req));
    await page.addInitScript(()=>{
      window.ethereum={async request(req){
        const {error,result}=await window.walletRead(req);
        if(error)throw Object.assign(new Error(error.message),error);
        return result;
      }};
    });
    let witnessed=0;
    await page.route('**/*',async route=>{
      const req=route.request(),u=new URL(req.url()),path=u.pathname;
      if(u.href===url){
        if(req.method()==='OPTIONS')return route.fulfill({status:204,headers});
        const payload=req.postDataJSON();
        witnessed++;
        return route.fulfill({headers,json:{jsonrpc:'2.0',id:payload.id,...await read(witness,payload)}});
      }
      if(u.origin===origin && req.method()==='GET'){
        if(path==='/favicon.ico')return route.fulfill({status:204});
        if(path==='/' || /^\/src\/[\w-]+\.(js|css)$/.test(path))
          return route.fulfill({path:fileURLToPath(new URL('..'+(path==='/'?'/index.html':path),import.meta.url))});
        if(path==='/v1/quote-options')return route.fulfill({contentType:'application/json',
          body:encodeTransactionTemplate({chains:[chain],limits:{maxHops:3}})});
      }
      unexpected.push(req.url());
      return route.abort();
    });
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    await page.click('#v3Receipt summary');
    await page.setInputFiles('#v3ReceiptFile',{name:'v3.json',mimeType:'application/json',buffer});
    await page.fill('#v3ExpectedHash',createHash('sha256').update(buffer).digest('hex'));
    for(const dual of [false,true]){
      if(dual){
        await page.check('#v3WitnessEnabled');
        await page.fill('#v3WitnessUrl',url);
      }
      await page.click('#v3ReceiptCheck');
      await page.waitForFunction(()=>!document.querySelector('#v3ReceiptCheck').disabled);
      const text=await page.textContent('#v3ReceiptStatus');
      assert.deepEqual(unexpected,[]);
      for(const value of [transactionHash,'原交易 PENDING',dual?'双节点暂无原交易回执':'钱包节点暂无原交易回执',
        r.hash,r.blockHash,'未独立验证最终性','替换交易 '+r.status,'输入上限 '+r.inputLimit,'实耗 '+r.spent,
        '实收 '+r.received,'未使用额度 '+r.unusedInput,'收录块末剩余授权 '+r.allowanceAfter,
        '替换交易执行费 '+r.feeWei+' wei','原执行费上限 '+r.originalGasBudgetWei+' wei',
        ...(r.gasPrice!==undefined?['Gas 单价 '+r.gasPrice+' wei']:
          ['每 Gas 费用上限 '+r.maxFeePerGas+' wei','优先费上限 '+r.maxPriorityFeePerGas+' wei'])])
        assert(text.includes(value),value+' missing in '+text);
      assert.equal(text.includes('实际执行费超出原执行费上限'),BigInt(r.feeWei)>BigInt(r.originalGasBudgetWei));
      if(r.payerNetDebitWei!==undefined)assert(text.includes('付款人净扣款 '+r.payerNetDebitWei+' wei'));
      assert.doesNotMatch(text,/undefined|NaN|已覆盖交易区块/);
      assert.equal(witnessed>0,dual);
      if(!dual){
        assert.doesNotMatch(text,/finalized|检查点|COVERED/);
        continue;
      }
      const coverage='替换交易 COVERED · 双节点 finalized 标签已覆盖替换交易区块 · 检查点 '+
        r.blockNumber+' · '+r.blockHash+' · 检查点即收录块 · 未独立验证最终性。';
      assert(text.includes(coverage),text);
      const reads=witnessed;
      await page.fill('#v3ReplacementNumber',r.blockNumber);
      assert.equal(await page.textContent('#v3ReceiptStatus'),'');
      await page.click('#v3ReceiptCheck');
      assert.match(await page.textContent('#v3ReceiptStatus'),/替换交易的区块高度和哈希也需成对填写/);
      assert.equal(witnessed,reads);
      await page.fill('#v3ReplacementHash',r.blockHash);
      assert.equal(await page.textContent('#v3ReceiptStatus'),'');
      await page.click('#v3ReceiptCheck');
      await page.waitForFunction(()=>!document.querySelector('#v3ReceiptCheck').disabled);
      const checked=await page.textContent('#v3ReceiptStatus');
      assert(witnessed>reads && checked.includes('原交易 PENDING') && checked.includes(coverage),checked);
      assert.deepEqual(unexpected,[]);
    }
  }finally{await browser.close();}
}
