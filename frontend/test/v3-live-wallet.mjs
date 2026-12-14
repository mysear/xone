// The quote was selected by the running harness. Both build requests go back
// to that same loopback Router while its quote and the VM snapshot are live.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {isDeepStrictEqual} from 'node:util';
import path from 'node:path';
import {parseQuoteResponse} from '../src/model.js';
import {v3WireHash} from '../src/keccak.js';

const frontend=fileURLToPath(new URL('../',import.meta.url));
const assets=new Set(['/','/src/app.js','/src/model.js','/src/wallet.js',
  '/src/evm-wallet.js','/src/evm-signer.js','/src/keccak.js','/src/styles.css','/src/v3-policy.js']);
const methods=new Set(['eth_requestAccounts','eth_accounts','eth_chainId','eth_getBlockByNumber',
  'eth_getBalance','eth_getTransactionCount','eth_call','eth_getCode','eth_signTransaction']);

export async function liveWalletHandoff({dir,prefix,url,template,quote,wallet,req:original}){
  assert.match(url,/^http:\/\/127\.0\.0\.1:\d+$/);
  assert.match(prefix,/^(split-)?(ZERO_FOR_ONE|ONE_FOR_ZERO)-EXACT_(IN|OUT)$/);
  const load=name=>readFile(path.join(dir,name+'.json'),'utf8');
  const [options,rawQuote]=await Promise.all([load('quote-options'),load(prefix+'-quote')]);
  assert(isDeepStrictEqual(parseQuoteResponse(rawQuote),quote));
  const maxHops=Math.min(3,parseQuoteResponse(options).limits.maxHops);
  const {quoteId,executionBinding:b,kind}=quote;
  const endpoint='/v1/quotes/'+encodeURIComponent(quoteId)+'/build';
  const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
  const browser=await chromium.launch({channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
  let stage='setup',fault='',authorized=false;
  let quotes=0,builds=0,accounts=0,signatures=0,downloads=0,archives=0,wire,transactionHash;
  try{
    const page=await browser.newPage({acceptDownloads:true,serviceWorkers:'block'});
    page.setDefaultTimeout(12000);
    page.on('pageerror',()=>{fault='page';});
    page.on('download',file=>{
      if(stage==='download' && file.suggestedFilename()==='xone-v3-'+transactionHash+'.txt' && ++downloads===1)return;
      if(stage==='archive' && file.suggestedFilename()==='xone-v3-receipt-'+transactionHash+'.json' && ++archives===1)return;
      fault='download';
    });
    await page.exposeFunction('vmRequest',async payload=>{
      const {method}=payload;
      try{
        assert(authorized && methods.has(method));
        if(method==='eth_requestAccounts')assert(++accounts===1);
        if(method==='eth_signTransaction')assert(accounts===1 && ++signatures===1);
        const result=await wallet.request(payload);
        if(method==='eth_signTransaction'){
          wire=typeof result==='string'?result:result.raw;
          transactionHash=v3WireHash(wire);
        }
        return {result};
      }catch(error){
        if((error.code===-32000 || error.code===-32001) &&
            /^(unknown block|header not found|block not found)$/i.test(error.message))
          return {error:{code:error.code,message:error.message}};
        fault=methods.has(method)?method:'unexpected wallet request';
        return {error:{message:'VM request denied'}};
      }
    });
    await page.addInitScript(()=>{
      window.ethereum={async request(payload){
        const {result,error}=await window.vmRequest(payload);
        if(error)throw Object.assign(new Error(error.message),error);
        return result;
      }};
    });
    await page.route('**/*',async route=>{
      const req=route.request(),target=new URL(req.url()),name=target.pathname;
      const json=body=>route.fulfill({contentType:'application/json',body});
      try{
        assert(target.origin===url && !target.username && !target.password);
        if(req.method()==='GET'){
          if(name==='/favicon.ico')return route.fulfill({status:204});
          if(assets.has(name))return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
          if(name==='/v1/quote-options')return json(options);
        }
        assert(req.method()==='POST' && !target.search);
        const body=req.postDataJSON();
        if(name==='/v1/quotes'){
          // The page explicitly supplies the default hop limit. All other
          // fields must match the selected request sent by captureQuote.
          assert(++quotes===1 && isDeepStrictEqual(body,{...original,constraints:{maxHops}}));
          return json(rawQuote);
        }
        assert(name===endpoint && quotes===1 && body.checkV3LocalSimulation===true);
        const signed=++builds===2;
        if(signed){
          assert(authorized && signatures===1 && wire && isDeepStrictEqual(body,{
            checkV3LocalSimulation:true,
            checkV3Signed:{signedTransaction:wire,buildHash:template.buildHash,transactionHash}
          }));
        }else assert(builds===1 && !authorized && Object.keys(body).length===1);
        const response=await fetch(url+endpoint,{method:'POST',headers:{'content-type':'application/json'},
          body:req.postDataBuffer(),redirect:'error',signal:AbortSignal.timeout(10000)});
        assert(response.status===200);
        const raw=await response.text(),reply=parseQuoteResponse(raw);
        assert(reply.quoteId===quoteId && reply.buildHash===template.buildHash && reply.submitted===false);
        if(signed)assert(reply.signatureVerified===true && reply.transactionHash===transactionHash &&
          reply.caller===b.caller && !raw.includes(wire.slice(2)));
        return json(raw);
      }catch{
        fault='loopback request '+stage;
        return route.abort();
      }
    });
    stage='quote';
    await page.goto(url+'/?api='+encodeURIComponent(url));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    await page.selectOption('#sellToken',b.sellToken);
    await page.selectOption('#buyToken',b.buyToken);
    await page.selectOption('#quoteKind',kind);
    await page.fill('#amount',kind==='EXACT_OUT'?quote.buyAmount:quote.sellAmount);
    if(kind==='EXACT_OUT')await page.fill('#maxSell',quote.inputBudget);
    await page.fill('#caller',b.caller);
    await page.fill('#recipient',b.recipient);
    await page.check('#v3LocalTemplate');
    stage='build';
    await page.click('#prepareButton');
    await page.waitForSelector('#v3WalletSign');
    assert(builds===1 && !accounts && !signatures && await page.isDisabled('#v3WalletSign'));
    assert((await page.textContent('#v3SignedRouter'))===url);
    await page.check('#v3WalletTrust');
    assert(!accounts && !signatures);
    stage='sign and verify';
    authorized=true;
    await page.click('#v3WalletSign');
    await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
    assert(builds===2 && accounts===1 && signatures===1 && !downloads && !fault);
    assert(await page.isHidden('#v3BroadcastPanel') && await page.isDisabled('#v3Broadcast'));
    assert((await page.textContent('#v3WalletStatus')).includes(transactionHash));
    stage='download';
    const [file]=await Promise.all([page.waitForEvent('download'),page.click('#v3SignedDownload')]);
    let downloaded;
    try{downloaded=await readFile(await file.path(),'utf8');}
    finally{await file.delete();}
    assert(!fault && downloads===1 && downloaded===wire && v3WireHash(downloaded)===transactionHash &&
      await page.isDisabled('#v3SignedDownload'));
    // The signed export is spent. The separate accounting archive must still
    // identify those exact bytes without another signature or wallet call.
    authorized=false;
    stage='archive';
    const [archive]=await Promise.all([page.waitForEvent('download'),page.click('#v3SaveReceipt')]);
    let bytes;
    try{bytes=await readFile(await archive.path());}
    finally{await archive.delete();}
    assert.equal(await page.textContent('#v3ReceiptDigest'),createHash('sha256').update(bytes).digest('hex'));
    const raw=bytes.toString('utf8');
    assert(!raw.toLowerCase().includes(downloaded.slice(2).toLowerCase()));
    const receipt=parseQuoteResponse(raw);
    assert.deepEqual(Object.keys(receipt).sort(),['chain','quote','template','transactionHash']);
    assert(receipt.transactionHash===transactionHash && isDeepStrictEqual(receipt.template,template) &&
      isDeepStrictEqual(receipt.quote,quote) && receipt.chain.chainKey===quote.chainKey);
    assert(!fault && archives===1 && downloads===1 && signatures===1 && accounts===1 && builds===2 &&
      await page.isDisabled('#v3SignedDownload'));
    return {wire:downloaded,transactionHash};
  }catch(error){
    // Playwright and RPC diagnostics can contain a broadcastable transaction.
    const frame=String(error?.stack).match(/v3-live-wallet\.mjs:\d+:\d+/)?.[0];
    console.error('V3 local browser stage',stage,fault,frame);
    throw new Error('V3 live wallet handoff failed: '+(fault||stage));
  }finally{
    await browser.close();
  }
}
