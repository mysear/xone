import assert from 'node:assert/strict';
import {createRequire} from 'node:module';

const require = createRequire(import.meta.url);
const {chromium} = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const frontend = process.env.XONE_FRONTEND_URL || 'http://127.0.0.1:5173';
const api = new URL(process.env.XONE_ROUTER_URL || 'http://127.0.0.1:18080').origin;
const url = new URL(frontend);
url.searchParams.set('api', api);

const usdc = '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48';
const dai = '0x6b175474e89094c44da98b954eedeac495271d0f';
const weth = '0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2';
const browser = await chromium.launch({headless: true, channel: process.env.XONE_CHROME_CHANNEL || 'chrome'});
try {
  const page = await browser.newPage({locale: 'zh-CN'});
  await page.goto(url.href);
  await page.uncheck('#autoQuote');
  await page.uncheck('#autoRefresh');
  await page.selectOption('#chainKey', 'evm:1');
  await page.selectOption('#sellToken', usdc);
  await page.selectOption('#buyToken', dai);
  await page.fill('#maxHops', '2');
  await page.fill('#amount', '100000000');

  async function calculate({sell, buy, amount, hops, status}) {
    const responsePromise = page.waitForResponse(response =>
      response.url() === api + '/v1/quote' && response.request().method() === 'POST');
    await page.click('#calculateButton');
    const response = await responsePromise;
    const quote = await response.json();
    assert.equal(response.status(), status, JSON.stringify(quote));
    const request = response.request().postDataJSON();
    assert.equal(request.kind, 'EXACT_IN');
    assert.equal(request.sellToken, sell);
    assert.equal(request.buyToken, buy);
    assert.equal(request.sellAmount, amount);
    assert.equal(request.constraints.maxHops, hops);
    assert.equal(Object.hasOwn(request, 'caller'), false);
    assert.equal(Object.hasOwn(request, 'recipient'), false);
    return quote;
  }

  const shownAmount = page.locator('[data-testid="buy-amount"]');
  const forward = await calculate({sell: usdc, buy: dai, amount: '100000000', hops: 2, status: 200});
  assert.equal(forward.estimateOnly, true);
  assert(forward.routes.length > 0);
  for (const route of forward.routes) assert.deepEqual(route.path.tokens, [usdc, weth, dai]);
  await shownAmount.filter({hasText: forward.grossBuyAmount}).waitFor();

  await page.selectOption('#sellToken', dai);
  await page.selectOption('#buyToken', usdc);
  assert.equal(await page.inputValue('#amount'), '');
  await page.locator('#error').filter({hasText: '请按新币种的最小单位填写数量'}).waitFor();
  await page.selectOption('#sellToken', usdc);
  await page.fill('#amount', '100000000');
  await page.selectOption('#buyToken', dai);
  assert.equal(await page.inputValue('#amount'), '100000000');
  await calculate({sell: usdc, buy: dai, amount: '100000000', hops: 2, status: 200});
  await shownAmount.filter({hasText: forward.grossBuyAmount}).waitFor();

  await page.click('#flipButton');
  assert.equal(await page.inputValue('#amount'), forward.grossBuyAmount);
  await page.fill('#maxHops', '1');
  const reverse = {sell: dai, buy: usdc, amount: forward.grossBuyAmount};
  const blocked = await calculate({...reverse, hops: 1, status: 404});
  assert.equal(blocked.error, 'NO_ROUTE');
  await page.locator('#error').filter({hasText: '当前币对至少需要 2 跳'}).waitFor();

  await page.fill('#maxHops', '2');
  await page.fill('#amount', '100000000');
  const smallReverse = await calculate({...reverse, amount: '100000000', hops: 2, status: 404});
  assert.equal(smallReverse.error, 'NO_ROUTE');
  const amountHint = page.locator('#error').filter({hasText: '请按当前卖出币种的最小单位填写数量'});
  assert.doesNotMatch(await amountHint.textContent(), /最大跳数/);

  await page.fill('#amount', reverse.amount);
  const restored = await calculate({...reverse, hops: 2, status: 200});
  assert.equal(restored.estimateOnly, true);
  assert(restored.routes.length > 0);
  for (const route of restored.routes) assert.deepEqual(route.path.tokens, [dai, weth, usdc]);
  await shownAmount.filter({hasText: restored.grossBuyAmount}).waitFor();

  await page.selectOption('#quoteKind', 'EXACT_OUT');
  assert.equal(await page.inputValue('#amount'), '');
  await page.fill('#amount', restored.grossBuyAmount);
  await page.fill('#maxSell', forward.grossBuyAmount);
  const fixedOutput = page.waitForResponse(response =>
    response.url() === api + '/v1/quote-exact-out' && response.request().method() === 'POST');
  await page.click('#calculateButton');
  const unsupported = await fixedOutput;
  assert.equal(unsupported.status(), 404);
  assert.equal((await unsupported.json()).error, 'NO_ROUTE');
  const hint = page.locator('#error');
  await hint.filter({hasText: '当前池图没有支持这对币种和方向的固定输出路线'}).waitFor();
  assert.doesNotMatch(await hint.textContent(), /最大跳数/);
  await page.selectOption('#buyToken', weth);
  assert.equal(await page.inputValue('#amount'), '');
  assert.equal(await page.inputValue('#maxSell'), forward.grossBuyAmount);
  await hint.filter({hasText: '请按新币种的最小单位填写数量'}).waitFor();
  await page.fill('#amount', '1000000000000000');
  await page.selectOption('#sellToken', usdc);
  assert.equal(await page.inputValue('#amount'), '1000000000000000');
  assert.equal(await page.inputValue('#maxSell'), '');

  await page.fill('#maxSell', '100000000');
  const refreshed = page.waitForResponse(response => response.url() === api + '/v1/quote-options');
  await page.click('#refreshButton');
  assert.equal((await refreshed).status(), 200);
  await page.locator('#healthBadge').filter({hasText: '已连接'}).waitFor();
  assert.equal(await page.inputValue('#amount'), '1000000000000000');
  assert.equal(await page.inputValue('#maxSell'), '100000000');

  const fixedOutputResponse = page.waitForResponse(response =>
    response.url() === api + '/v1/quote-exact-out' && response.request().method() === 'POST');
  await page.click('#calculateButton');
  const exactOutResponse = await fixedOutputResponse;
  const exactOutQuote = await exactOutResponse.json();
  assert.equal(exactOutResponse.status(), 200, JSON.stringify(exactOutQuote));
  assert.equal(exactOutQuote.estimateOnly, true);
  await shownAmount.filter({hasText: exactOutQuote.grossBuyAmount}).waitFor();

  await page.check('#autoQuote');
  const autoReverseResponse = page.waitForResponse(response => {
    const request = response.request();
    return response.url() === api + '/v1/quote' && request.method() === 'POST' &&
      request.postDataJSON().sellToken === weth;
  });
  await page.click('#flipButton');
  assert.equal(await page.inputValue('#quoteKind'), 'EXACT_IN');
  assert.equal(await page.inputValue('#amount'), exactOutQuote.grossBuyAmount);
  assert.equal(await page.inputValue('#maxSell'), '');
  const autoReverse = await autoReverseResponse;
  const autoReverseQuote = await autoReverse.json();
  assert.equal(autoReverse.status(), 200, JSON.stringify(autoReverseQuote));
  assert.equal(autoReverseQuote.estimateOnly, true);
  const reverseRequest = autoReverse.request().postDataJSON();
  assert.equal(reverseRequest.buyToken, usdc);
  assert.equal(reverseRequest.sellAmount, exactOutQuote.grossBuyAmount);
  assert.equal(Object.hasOwn(reverseRequest, 'caller'), false);
  assert.equal(Object.hasOwn(reverseRequest, 'recipient'), false);
  await shownAmount.filter({hasText: autoReverseQuote.grossBuyAmount}).waitFor();

  await page.selectOption('#chainKey', 'evm:8453');
  assert.equal(await page.inputValue('#amount'), '');
  assert.equal(await page.inputValue('#maxSell'), '');
  console.log('Verified two-hop round trips, automatic reversal from ExactOut, token-specific amounts, and quote failure hints.');
} finally {
  await browser.close();
}
