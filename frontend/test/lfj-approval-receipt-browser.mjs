import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {isDeepStrictEqual} from 'node:util';
import {receiptSamples} from './lfj-approval-receipt-fixture.mjs';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18577';
const rows=await receiptSamples();
const pendingRows=await receiptSamples(true);
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try{
  const page=await browser.newPage({serviceWorkers:'block'});
  page.setDefaultTimeout(8000);
  const unexpected=[];
  let expected,requests=0,hold,queue=[];
  page.on('pageerror',e=>unexpected.push(e.message));
  await page.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url());
    if(url.origin===origin && req.method()==='GET'){
      const path=url.pathname;
      if(path==='/favicon.ico')return route.fulfill({status:204});
      if(path==='/'||/^\/src\/[\w-]+\.(?:js|css)$/.test(path))
        return route.fulfill({path:fileURLToPath(new URL('..'+(path==='/'?'/index.html':path),import.meta.url))});
      if(path==='/v1/quote-options')return route.fulfill({json:{chains:[{chainKey:'evm:43114',ready:true,
        pools:[],tokens:[rows[0].pkg.token,rows[0].pkg.spender]}],limits:{maxHops:2}}});
    }
    if(req.method()==='POST' && req.url()===origin+'/v1/transactions/lfj/approval-receipt' &&
       expected && isDeepStrictEqual(req.postDataJSON(),expected.request)){
      requests++;
      const {response}=expected;
      expected=queue.shift();
      if(hold){
        hold.seen();
        await hold.promise;
        return route.abort();
      }
      return route.fulfill({json:response});
    }
    unexpected.push(url.pathname);
    return route.abort();
  });
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  const field=key=>page.locator('#evmApprovalReceipt'+key);
  await page.click('#evmApprovalReceipt summary');
  const upload=pkg=>field('File').setInputFiles({name:'lfj.json',mimeType:'application/json',
    buffer:Buffer.from(JSON.stringify(pkg))});
  await upload({...rows[0].pkg,submitted:true});
  await field('Status').filter({hasText:'核账未通过'}).waitFor();
  assert(await field('Check').isDisabled());
  for(const route of ['single','mixed']){
    for(const mode of ['approve','reset','revert','absent']){
      const row=rows.find(r=>r.route===route && r.mode===mode);
      await field('Clear').click();
      await upload(row.pkg);
      await field('Terms').filter({hasText:row.pkg.spender}).waitFor();
      assert(await field('Lfj').isVisible() && await field('WitnessEnabled').isHidden());
      assert((await field('ConsentText').innerText()).includes(origin));
      await field('Hash').fill(row.request.transactionHash);
      await field('Consent').check();
      if(mode!=='absent'){
        await field('LfjFinality').check();
        assert(await field('LfjWitness').isChecked() && await field('LfjWitness').isDisabled());
        await field('LfjProof').check();
        assert(await field('Check').isDisabled());
        await field('Consent').check();
      }
      expected=row;
      await field('Check').click();
      await field('Status').filter({hasText:row.response.status}).waitFor();
      const text=await field('Status').innerText();
      assert(text.includes(row.request.transactionHash));
      if(mode!=='absent')assert(text.includes('额度存储证明') && text.includes('finalized'));
      assert(await field('Check').isDisabled());
    }
  }
  assert.equal(requests,8);
  for(const route of ['single','mixed']){
    const get=mode=>pendingRows.find(r=>r.route===route && r.mode===mode);
    const original=get('pending'),unseen=get('unseen'),candidate=get('replacedPending'),settled=get('replaced');
    const query=async(sequence,match)=>{
      const count=requests;
      [expected,...queue]=sequence;
      await field('Consent').check();
      await field('Check').click();
      await field('Status').filter({hasText:match}).waitFor();
      assert.equal(requests-count,sequence.length);
      assert(await field('Check').isDisabled());
      return field('Status').innerText();
    };
    await field('Clear').click();
    await upload(original.pkg);
    await field('Terms').filter({hasText:original.pkg.spender}).waitFor();
    await field('Hash').fill(original.request.transactionHash);
    await field('LfjPending').check();
    await field('LfjWitness').check();
    await query([unseen],'NOT_OBSERVED');
    assert(await field('LfjReplacement').isDisabled());
    await query([original],'PENDING');
    await field('Consent').check();
    await field('LfjReplacement').fill(original.request.transactionHash);
    assert(await field('Consent').isDisabled());
    await field('LfjReplacement').fill(settled.request.transactionHash);
    assert(await field('Check').isDisabled());
    assert((await field('ConsentText').innerText()).includes('替换哈希'));
    const wrong=structuredClone(candidate);
    wrong.response.pending.nonce='9';
    await query([original,wrong],'核账未通过');
    await query([unseen,candidate,original],'核账未通过');
    const waiting=await query([original,candidate,original,candidate],'调费替换候选');
    assert(waiting.includes('无法确认替换') && !waiting.includes('SUCCESS'));
    const success=await query([unseen,settled,unseen,settled],'SUCCESS');
    assert(success.includes('NOT_OBSERVED') && success.includes(original.request.transactionHash) &&
      success.includes(settled.request.transactionHash) && success.includes('费率已变化'));
    await field('LfjFinality').check();
    const {anchorNumber,anchorHash}=settled.response.receiptCommitment;
    const withFinality=(offset,byte)=>{
      const sample=structuredClone(settled);
      sample.request.checkFinality=true;
      sample.response.finality={anchorNumber,anchorHash,finalizedTagCoversAnchor:true,
        commonNumber:'0x'+(BigInt(anchorNumber)+offset).toString(16),commonHash:'0x'+byte.repeat(32)};
      return sample;
    };
    const earlier=withFinality(1n,'ae'),later=withFinality(2n,'bf');
    await query([unseen,later,unseen,earlier],'核账未通过');
    await query([unseen,earlier,unseen,withFinality(1n,'cf')],'核账未通过');
    const advanced=await query([unseen,earlier,unseen,later],'SUCCESS');
    assert(advanced.includes('共同高度 '+BigInt(later.response.finality.commonNumber)));
    await field('LfjFinality').uncheck();
    await query([unseen,candidate,unseen,candidate],'收录发生变化');
    assert(await field('LfjReplacement').isDisabled());
    await query([original],'PENDING');
    await field('LfjWitness').uncheck();
    assert(await field('LfjReplacement').isDisabled());
  }
  const absent=rows.find(r=>r.route==='mixed' && r.mode==='absent');
  await field('Clear').click();
  await upload(absent.pkg);
  await field('Terms').filter({hasText:absent.pkg.spender}).waitFor();
  await field('Hash').fill(absent.request.transactionHash);
  expected={...absent,response:{...absent.response,owner:absent.pkg.spender}};
  await field('Consent').check();
  await field('Check').click();
  await field('Status').filter({hasText:'核账未通过'}).waitFor();
  expected=absent;
  hold=Promise.withResolvers();
  const seen=Promise.withResolvers();
  hold.seen=seen.resolve;
  await field('Consent').check();
  await field('Check').click();
  await seen.promise;
  await field('Hash').fill(rows[0].request.transactionHash);
  hold.resolve();
  assert(await field('Check').isDisabled());
  assert.equal(await field('Status').innerText(),'');
  await field('Clear').click();
  assert(await field('Lfj').isHidden() && await field('WitnessEnabled').isVisible());
  assert.deepEqual(unexpected,[]);
  console.log('LFJ approval receipts: both routes, pending, repricing, reorg, consent, mismatch and cancellation passed.');
}finally{await browser.close();}
