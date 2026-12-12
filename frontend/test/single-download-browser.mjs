// Real app and downloads with captured Router replies. Never contacts a node.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {resolve} from 'node:path';
import {fileURLToPath} from 'node:url';
import {parseQuoteResponse} from '../src/model.js';

const {chromium} = createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE || 'playwright');
const origin = 'http://127.0.0.1:8153';
const assets = new Map([
  ['/', 'index.html'], ['/src/styles.css', 'src/styles.css'], ['/src/app.js', 'src/app.js'],
  ['/src/model.js', 'src/model.js'], ['/src/wallet.js', 'src/wallet.js']
]);
const captures = ['curve-ng', ...['v4','infinity-cl','infinity-bin'].flatMap(name =>
  [name + '-exact-in', name + '-exact-out'])];

function reply(route, value) {
  const body = JSON.stringify(value, (_, v) => typeof v === 'bigint' ? JSON.rawJSON(String(v)) : v);
  return route.fulfill({contentType:'application/json', body});
}

async function check(page, name) {
  const path = process.env.XONE_SINGLE_BROWSER_DIR
    ? resolve(process.env.XONE_SINGLE_BROWSER_DIR, name + '.json')
    : new URL('./single/' + name + '.json', import.meta.url);
  const {request, quote, chain, build} = parseQuoteResponse(await readFile(path, 'utf8'));
  const tampered = structuredClone(build);
  tampered.transaction.data += '00';
  const errors = [], quotes = [], builds = [], downloads = [];
  let corrupt = false;
  page.setDefaultTimeout(10000);
  page.on('pageerror', e => errors.push(e.message));
  page.on('download', d => downloads.push(d.suggestedFilename()));
  await page.clock.setFixedTime(new Date(quote.validity.expiresAtMs - 5000));
  await page.route('**/*', route => {
    const req = route.request(), url = new URL(req.url());
    if (url.origin !== origin) return route.abort();
    const asset = assets.get(url.pathname);
    if (asset) return route.fulfill({path:fileURLToPath(new URL('../' + asset, import.meta.url))});
    if (url.pathname === '/favicon.ico') return route.fulfill({status:204});
    if (url.pathname === '/v1/quote-options') return reply(route, {limits:{maxHops:8}, chains:[chain]});
    if (req.method() === 'POST' && url.pathname === '/v1/quotes') {
      quotes.push(req.postDataJSON());
      return reply(route, quote);
    }
    if (req.method() === 'POST' && url.pathname === '/v1/quotes/' + quote.quoteId + '/build') {
      builds.push(req.postDataJSON());
      return reply(route, corrupt ? tampered : build);
    }
    errors.push(req.method() + ' ' + url.pathname);
    return route.abort();
  });

  await page.goto(origin + '/?api=' + encodeURIComponent(origin));
  await page.uncheck('#autoQuote');
  await page.uncheck('#autoRefresh');
  await page.waitForSelector('#prepareButton:enabled');
  await page.selectOption('#chainKey', request.chainKey);
  await page.selectOption('#sellToken', request.sellToken);
  await page.selectOption('#buyToken', request.buyToken);
  await page.selectOption('#quoteKind', request.kind);
  await page.selectOption('#quoteVerification', request.verification);
  const maxHops = request.constraints?.maxHops ?? 1;
  await page.fill('#maxHops', String(maxHops));
  await page.fill('#slippageBps', String(request.slippageBps));
  await page.fill('#amount', request.sellAmount ?? request.buyAmount);
  if (request.kind === 'EXACT_OUT') await page.fill('#maxSell', request.maxSellAmount);
  await page.fill('#caller', request.caller);
  await page.fill('#recipient', request.recipient);

  const download = page.locator('#downloadButton');
  const prepare = async () => {
    await page.click('#prepareButton');
    await page.waitForFunction(() => /交易模板可下载|交易模板与当前报价不一致/.test(
      document.querySelector('#preparation').textContent));
    await page.waitForSelector('#prepareButton:enabled');
    assert.equal(await page.isDisabled('#independentButton'), true);
    const {kind, ...fields} = request;
    assert.deepEqual(quotes.at(-1), {...fields, mode:kind, constraints:{maxHops}});
    assert.deepEqual(builds.at(-1), {});
    return page.textContent('#preparation');
  };
  const message = await prepare();
  assert.match(message, /交易模板可下载/);
  assert.ok(message.includes(build.transaction.to));
  assert.ok(message.includes('最高扣款 ' + (quote.maxSellAmount ?? quote.consumedIn)));
  assert.ok(message.includes(build.callerApproval ? '授权状态待确认' : '无需代币授权'));
  if (build.nativeRefund) assert.ok(message.includes(build.nativeRefund.recipient));
  const [file] = await Promise.all([page.waitForEvent('download'), download.click()]);
  assert.deepEqual(parseQuoteResponse(await readFile(await file.path(), 'utf8')), build);

  corrupt = true;
  assert.match(await prepare(), /交易模板与当前报价不一致/);
  assert.equal(await download.isDisabled(), true);
  corrupt = false;
  assert.match(await prepare(), /交易模板可下载/);
  // The contract deadline uses whole seconds, even for a subsecond quote TTL.
  await page.clock.setFixedTime(new Date(Math.floor(quote.validity.expiresAtMs / 1000) * 1000));
  await download.evaluate(button => button.click());
  await page.waitForSelector('#downloadButton:disabled');
  assert.match(await page.textContent('#preparation'), /已过期/);
  assert.deepEqual(downloads, ['xone-template-' + quote.quoteId + '.json']);
  assert.equal(quotes.length, 3);
  assert.equal(builds.length, 3);
  assert.deepEqual(errors, []);
}

const browser = await chromium.launch({channel:process.env.XONE_CHROME_CHANNEL || 'chrome'});
try {
  for (const name of captures) {
    const page = await browser.newPage({acceptDownloads:true});
    try {
      await check(page, name);
      console.log(name, 'download matched, tampered template and expired download refused');
    } finally {
      await page.close();
    }
  }
} finally {
  await browser.close();
}
