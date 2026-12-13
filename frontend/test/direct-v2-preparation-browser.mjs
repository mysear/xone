import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {encodeTransactionTemplate, parseQuoteResponse, quoteRequest} from '../src/model.js';

const {chromium} = createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE || 'playwright');
const dir = process.env.XONE_DIRECT_V2_FIXTURE_DIR;
assert(dir, 'Set XONE_DIRECT_V2_FIXTURE_DIR to the Rust fixture export');
// Fulfil every request locally, including the initial page and browser modules.
const origin = 'http://127.0.0.1:8080';
const browser = await chromium.launch({headless:true, channel:process.env.XONE_CHROME_CHANNEL || 'chrome'});
try {
  for (const name of ['56-forward-EXACT_IN', '8453-forward-EXACT_OUT', '10-reverse-EXACT_OUT', '56-forward-EXACT_OUT']) {
    const {options, fields, q, fees, ready, blocked, now} =
      parseQuoteResponse(await readFile(join(dir, name+'.json'), 'utf8'));
    // Simulate a catalog also supporting the original Router02 path.
    const dual = name === '56-forward-EXACT_OUT';
    if (dual) options.chains[0].pools[0].execution.evmPreparation = true;
    const page = await browser.newPage({locale:'zh-CN', acceptDownloads:true});
    page.setDefaultTimeout(7000);
    const requests = [], errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.clock.setFixedTime(new Date(now));
    let answer = ready;
    const preparePath = '/v1/quotes/'+encodeURIComponent(q.quoteId)+'/prepare-direct-v2';
    const json = body => ({contentType:'application/json', body:encodeTransactionTemplate(body)});
    await page.route('**/*', async route => {
      const req = route.request(), url = new URL(req.url()), path = url.pathname;
      if (url.origin === origin) {
        if (path === '/' || /^\/src\/[\w-]+\.(?:js|css)$/.test(path)) {
          return route.fulfill({path:new URL('..'+(path === '/' ? '/index.html' : path), import.meta.url).pathname});
        }
        if (path === '/favicon.ico') return route.fulfill({status:204});
        if (path === '/v1/quote-options') return route.fulfill(json(options));
        if (req.method() === 'POST' && (path === '/v1/quotes' || path === preparePath)) {
          requests.push([path, req.postDataJSON()]);
          return route.fulfill(json(path === preparePath ? answer : q));
        }
      }
      errors.push('Unexpected request '+path);
      return route.abort();
    });
    try {
      await page.goto(origin+'/');
      await page.uncheck('#autoQuote');
      await page.uncheck('#autoRefresh');
      await page.selectOption('#chainKey', fields.chainKey);
      await page.selectOption('#sellToken', fields.sellToken);
      await page.selectOption('#buyToken', fields.buyToken);
      await page.selectOption('#quoteKind', fields.kind);
      await page.selectOption('#quoteVerification', fields.verification);
      await page.fill('#maxHops', '1');
      await page.fill('#amount', fields.sellAmount ?? fields.buyAmount);
      if (fields.maxSellAmount) await page.fill('#maxSell', fields.maxSellAmount);
      await page.fill('#caller', fields.caller);
      await page.fill('#recipient', fields.recipient);
      await page.fill('#evmFeeBudget', fees.max_network_fee);
      assert.match(await page.textContent('#poolTable'), /DirectV2/);
      assert.equal(await page.isVisible('#directV2Choice'), dual);
      if (dual) {
        assert(!await page.isChecked('#directV2Choice'));
        await page.check('#directV2Choice');
      }
      await page.click('#prepareButton');
      await page.locator('#downloadButton:enabled').waitFor();
      const summary = await page.innerText('#preparation');
      for (const text of ['DirectV2',ready.requiredInput,ready.unusedInputBudget,ready.executor.target,
        ready.maxNetworkFee, ...(ready.opFees ? ['L1 数据费','运营商费用'] : [])]) assert(summary.includes(text), text);
      assert(await page.isDisabled('#independentButton'));
      assert(await page.isHidden('#preparedWallet'));
      const download = page.waitForEvent('download');
      await page.click('#downloadButton');
      const file = await download;
      assert.deepEqual(parseQuoteResponse(await readFile(await file.path(), 'utf8')), ready);
      await file.delete();
      await page.fill('#evmFeeBudget', String(BigInt(fees.max_network_fee)+1n));
      assert(await page.isDisabled('#downloadButton'));
      await page.fill('#evmFeeBudget', fees.max_network_fee);
      answer = blocked;
      await page.click('#prepareButton');
      await page.locator('#preparation').filter({hasText:'EVM_APPROVAL_REQUIRED'}).waitFor();
      assert(await page.isDisabled('#downloadButton'));
      assert(await page.isDisabled('#independentButton'));
      const pair = [['/v1/quotes', quoteRequest(fields).body], [preparePath, fees]];
      answer = ready;
      await page.click('#prepareButton');
      await page.locator('#downloadButton:enabled').waitFor();
      const lateDownloads = [];
      page.on('download', file => lateDownloads.push(file.suggestedFilename()));
      await page.clock.setFixedTime(new Date(q.validity.expiresAtMs + 1));
      await page.locator('#downloadButton:disabled').waitFor();
      assert.match(await page.innerText('#preparation'), /过期/);
      assert.deepEqual(lateDownloads, []);
      assert.deepEqual(requests, [...pair, ...pair, ...pair]);
      assert.deepEqual(errors, []);
      console.log(name, dual ? 'dual' : 'direct', 'verified catalog, download, fee edit invalidation, approval blocker, expiry');
    } catch (error) {
      console.error(name, errors, requests.map(([path]) => path),
        (await page.locator('#preparation, #error, #healthBadge').allTextContents()).join(' ').slice(0, 350));
      throw error;
    } finally {
      await page.close();
    }
  }
} finally {
  await browser.close();
}
