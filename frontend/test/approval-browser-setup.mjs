// Serve the real app and ordered Router responses without network access.
import {fileURLToPath} from 'node:url';
import {isDeepStrictEqual} from 'node:util';
import {encodeTransactionTemplate} from '../src/model.js';

export async function openApprovalPage(page,{now,provider,request,steps}){
  const origin='http://127.0.0.1:18494';
  const {kind,...fields}=request;
  const unexpected=[],files=[],walletCalls=[];
  await page.clock.setFixedTime(new Date(now));
  page.on('download',file=>files.push(file));
  page.on('pageerror',error=>unexpected.push(error.message));
  await page.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url()),path=url.pathname;
    if(url.origin===origin && req.method()==='GET'){
      if(path==='/favicon.ico')return route.fulfill({status:204});
      if(path==='/' || /^\/src\/[\w-]+\.(js|css)$/.test(path))
        return route.fulfill({path:fileURLToPath(new URL('..'+(path==='/'?'/index.html':path),import.meta.url))});
    }
    const [method,endpoint,body,result]=steps[0]??[];
    if(url.origin===origin && !url.search && path===endpoint && req.method()===method &&
      (method==='GET'||isDeepStrictEqual(req.postDataJSON(),body))){
      steps.shift();
      return route.fulfill({contentType:'application/json',body:encodeTransactionTemplate(result)});
    }
    unexpected.push(path);
    return route.abort();
  });
  await page.exposeFunction('readApprovalWallet',async req=>{
    walletCalls.push(req.method);
    if(!/^eth_(get\w+|chainId|accounts|requestAccounts|call)$/.test(req.method)){
      unexpected.push(req.method);
      throw Error('Unexpected wallet action');
    }
    // Playwright drops custom Error fields, including the JSON-RPC code.
    try{return {result:await provider.request(req)};}
    catch(error){
      if(error.code===-32000)return {error:{code:error.code,message:error.message}};
      throw error;
    }
  });
  await page.addInitScript(()=>{
    const events=new Map();
    window.ethereum={request:async req=>{
        const {result,error}=await window.readApprovalWallet(req);
        if(error)throw Object.assign(Error(error.message),{code:error.code});
        return result;
      },
      on:(name,fn)=>events.set(name,fn),removeListener:name=>events.delete(name),
      emit:name=>events.get(name)?.([])};
  });
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  await page.uncheck('#autoQuote');
  for(const id of ['chainKey','sellToken','buyToken'])await page.selectOption('#'+id,fields[id]);
  await page.selectOption('#quoteKind',kind);
  await page.selectOption('#quoteVerification',fields.verification);
  await page.fill('#amount',kind==='EXACT_IN'?fields.sellAmount:fields.buyAmount);
  if(kind==='EXACT_OUT')await page.fill('#maxSell',fields.maxSellAmount);
  await page.fill('#slippageBps',String(fields.slippageBps));
  await page.fill('#maxHops',String(fields.constraints.maxHops));
  for(const id of ['caller','recipient'])await page.fill('#'+id,fields[id]);
  return {unexpected,files,walletCalls};
}
