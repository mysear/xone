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
const opWeth = '0x4200000000000000000000000000000000000006';
const fixedPairs = [
  ['evm:1', weth, usdc, ['uniswap-v2', 'uniswap-v3', 'uniswap-v2']],
  ['evm:8453', opWeth, '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
    ['uniswap-v3', 'aerodrome-v2-volatile', 'aerodrome-slipstream-context']],
  ['evm:10', opWeth, '0x0b2c639c533813f4aa9d7837caf62653d097ff85',
    ['uniswap-v3', 'velodrome-v2-volatile']],
  ['evm:42161', '0x82af49447d8a07e3bd95bd0d56f35241523fbab1',
    '0xaf88d065e77c8cc2239327c5edb3a432268e5831', ['uniswap-v3']],
  ['evm:56', '0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c',
    '0x55d398326f99059ff775485246999027b3197955', ['pancake-v2']],
  ['evm:137', '0x0d500b1d8e8ef31e21c99d1db9a6444d3adf1270',
    '0x3c499c542cef5e3811e1192ce70d8cc03d5c3359', ['uniswap-v3']],
  ['evm:43114', '0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7',
    '0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e', ['lfj-lb-v21']],
];
const browser = await chromium.launch({headless: true, channel: process.env.XONE_CHROME_CHANNEL || 'chrome'});
try {
  const page = await browser.newPage({locale: 'zh-CN'});
  await page.goto(url.href);
  await page.uncheck('#autoQuote');
  await page.uncheck('#autoRefresh');
  const metadataResponse = await page.request.get(api + '/v1/quote-options');
  assert.equal(metadataResponse.status(), 200);
  const metadata = await metadataResponse.json();
  await page.selectOption('#chainKey', 'evm:1');
  await page.selectOption('#sellToken', usdc);
  await page.selectOption('#buyToken', dai);
  await page.fill('#maxHops', '2');
  await page.fill('#amount', '100000000');
  const shownAmount = page.getByTestId('buy-amount');

  async function calculate({sell, buy, amount, hops, status, maxSell, chain = 'evm:1'}) {
    const exactOut = maxSell !== undefined;
    const endpoint = exactOut ? '/v1/quote-exact-out' : '/v1/quote';
    const responsePromise = page.waitForResponse(response =>
      response.url() === api + endpoint && response.request().method() === 'POST');
    await page.click('#calculateButton');
    const response = await responsePromise;
    const quote = await response.json();
    assert.equal(response.status(), status, JSON.stringify(quote));
    const request = response.request().postDataJSON();
    assert.equal(request.chainKey, chain);
    assert.equal(request.kind, exactOut ? 'EXACT_OUT' : 'EXACT_IN');
    assert.equal(request.sellToken, sell);
    assert.equal(request.buyToken, buy);
    if (exactOut) {
      assert.equal(request.buyAmount, amount);
      assert.equal(request.maxSellAmount, maxSell);
    } else {
      assert.equal(request.sellAmount, amount);
    }
    assert.equal(request.constraints.maxHops, hops);
    assert.equal(Object.hasOwn(request, 'caller'), false);
    assert.equal(Object.hasOwn(request, 'recipient'), false);
    if (status === 200) {
      const view = metadata.chains.find(item => item.chainKey === chain);
      assert.equal(quote.estimateOnly, true);
      assert.equal(quote.quoteViewId, view.viewId);
      assert.deepEqual(quote.snapshotRef, view.snapshotRef);
      assert(BigInt(quote.grossBuyAmount) > 0n, chain);
      if (exactOut) {
        assert.equal(quote.grossBuyAmount, amount);
        assert(BigInt(quote.requiredSellAmount) > 0n);
        assert(BigInt(quote.requiredSellAmount) <= BigInt(maxSell));
      }
      await page.getByText(quote.grossBuyAmount, {exact: true}).and(shownAmount).waitFor();
      const routes = page.locator('#result .route');
      const snapshot = chain + ' / ' + view.snapshotRef.block.number_or_slot;
      await page.locator('#chainSnapshot').filter({hasText: snapshot}).waitFor();
      await page.locator('#result .details > div').filter({hasText: snapshot}).waitFor();
      assert(quote.routes.length > 0, chain);
      assert.equal(await routes.count(), quote.routes.length);
      for (const [index, route] of quote.routes.entries()) {
        const {edges, tokens} = route.path || route;
        assert.equal(tokens[0], sell);
        assert.equal(tokens.at(-1), buy);
        assert.equal(edges.length, tokens.length - 1);
        assert(edges.length <= hops);
        const poolIds = [];
        for (const [hop, edge] of edges.entries()) {
          const pool = view.pools.find(candidate => candidate.poolId === edge.pool_id);
          assert(pool, edge.pool_id);
          assert.equal(edge.protocol, pool.protocol);
          assert.deepEqual([pool.token0, pool.token1].sort(), tokens.slice(hop, hop + 2).sort());
          poolIds.push(edge.pool_id);
        }
        const rendered = await routes.nth(index).textContent();
        assert(rendered.includes(tokens.join(' → ')), rendered);
        assert(rendered.includes(poolIds.join(' → ')), rendered);
      }
    }
    return quote;
  }

  const forward = await calculate({sell: usdc, buy: dai, amount: '100000000', hops: 2, status: 200});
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
  for (const route of restored.routes) assert.deepEqual(route.path.tokens, [dai, weth, usdc]);

  await page.selectOption('#quoteKind', 'EXACT_OUT');
  assert.equal(await page.inputValue('#amount'), '');
  const reverseSellLimit = (2n * BigInt(forward.grossBuyAmount)).toString();
  for (const [sell, buy, amount, maxSell] of [
    [usdc, dai, forward.grossBuyAmount, '200000000'],
    [dai, usdc, restored.grossBuyAmount, reverseSellLimit],
  ]) {
    await page.selectOption('#sellToken', sell);
    await page.selectOption('#buyToken', buy);
    await page.fill('#amount', amount);
    await page.fill('#maxSell', maxSell);
    const quote = await calculate({sell, buy, amount, maxSell, hops: 2, status: 200});
    for (const route of quote.routes) assert.deepEqual(route.tokens, [sell, weth, buy]);
  }
  const hint = page.locator('#error');
  await page.selectOption('#buyToken', weth);
  assert.equal(await page.inputValue('#amount'), '');
  assert.equal(await page.inputValue('#maxSell'), reverseSellLimit);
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

  const exactOutQuote = await calculate({sell: usdc, buy: weth, amount: '1000000000000000',
    maxSell: '100000000', hops: 2, status: 200});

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
  await page.uncheck('#autoQuote');

  for (const [chain, sell, buy, protocols] of fixedPairs) {
    await page.selectOption('#chainKey', chain);
    const rows = page.locator('#poolTable tbody tr');
    const displayed = await rows.locator('td:first-child').allTextContents();
    assert.deepEqual(displayed.sort(), protocols.slice().sort(), chain);
    const view = metadata.chains.find(item => item.chainKey === chain);
    assert.deepEqual(
      (await rows.locator('td:last-child').allTextContents()).sort(),
      view.pools.map(pool => pool.poolId).sort(),
      chain,
    );
    const limit = await page.locator('#maxHops').getAttribute('max');
    assert.equal(Number(limit), metadata.limits.maxHops);
    assert(Number(limit) >= 2, `${chain} hop limit: ${limit}`);
    await page.selectOption('#sellToken', sell);
    await page.selectOption('#buyToken', buy);
    await page.fill('#maxHops', '1');
    const amount = chain === 'evm:137' ? '1000000000000000000' : '100000000000000';
    await page.fill('#amount', amount);
    const direct = await calculate({chain, sell, buy, amount, hops: 1, status: 200});
    await page.click('#flipButton');
    assert.equal(await page.inputValue('#amount'), direct.grossBuyAmount);
    const flipped = await calculate({chain, sell: buy, buy: sell, amount: direct.grossBuyAmount, hops: 1, status: 200});
    await page.selectOption('#quoteKind', 'EXACT_OUT');
    for (const [input, output, target, budget] of [
      [buy, sell, flipped.grossBuyAmount, direct.grossBuyAmount],
      [sell, buy, direct.grossBuyAmount, amount],
    ]) {
      await page.selectOption('#sellToken', input);
      await page.selectOption('#buyToken', output);
      await page.fill('#amount', target);
      const maxSell = (2n * BigInt(budget)).toString();
      await page.fill('#maxSell', maxSell);
      await calculate({chain, sell: input, buy: output, amount: target, maxSell, hops: 1, status: 200});
    }
    await page.selectOption('#quoteKind', 'EXACT_IN');
  }
  console.log('Verified published pools, rendered routes and snapshots, and address-free ExactIn and ExactOut in both directions on seven EVM chains.');
} finally {
  await browser.close();
}
