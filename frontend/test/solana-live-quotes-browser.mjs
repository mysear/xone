import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createRequire} from 'node:module';

const require = createRequire(import.meta.url);
const {chromium} = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const {router, token, chain, pools, markets, snapshot, hops, historyGaps} = JSON.parse(readFileSync(0, 'utf8'));
const url = new URL('http://127.0.0.1:5173');
url.searchParams.set('api', router);

const browser = await chromium.launch({headless: true, channel: process.env.XONE_CHROME_CHANNEL || 'chrome'});
try {
  const page = await browser.newPage({locale: 'zh-CN'});
  const loaded = page.waitForResponse(response =>
    response.url() === router + '/v1/quote-options' && response.status() === 200);
  await page.goto(url.href);
  await page.uncheck('#autoQuote');
  await page.uncheck('#autoRefresh');
  if (token) {
    await page.locator('#apiToken').fill(token);
    await page.locator('#apiToken').press('Tab');
  }
  const metadata = await (await loaded).json();
  const view = metadata.chains.find(item => item.chainKey === chain);
  assert(view?.ready);
  assert.deepEqual(view.snapshotRef, snapshot);
  await page.selectOption('#chainKey', chain);
  const rows = page.locator('#poolTable tbody tr');
  const labels = await rows.locator('td:first-child').allTextContents();
  const ids = await rows.locator('td:last-child').allTextContents();
  assert.deepEqual(Object.fromEntries(ids.map((id, index) => [id, labels[index]])), pools);
  const maxHops = Number(await page.locator('#maxHops').getAttribute('max'));
  assert.equal(maxHops, metadata.limits.maxHops);
  assert(maxHops >= hops);
  const snapshotLabel = chain + ' / ' + snapshot.block.number_or_slot;
  await page.locator('#chainSnapshot').filter({hasText: snapshotLabel}).waitFor();

  for (const market of markets) {
    const {sell, buy} = market;
    await page.selectOption('#sellToken', sell);
    await page.selectOption('#buyToken', buy);
    for (const exactOut of [false, true]) {
      const kind = exactOut ? 'EXACT_OUT' : 'EXACT_IN';
      const amount = exactOut ? '15000' : '1000000';
      const endpoint = exactOut ? '/v1/quote-exact-out' : '/v1/quote';
      await page.selectOption('#quoteKind', kind);
      await page.fill('#amount', amount);
      if (exactOut) await page.fill('#maxSell', '1000000');
      for (const limit of new Set([1, hops])) {
        await page.fill('#maxHops', String(limit));
        const next = page.waitForResponse(response =>
          response.url() === router + endpoint && response.request().method() === 'POST');
        await page.click('#calculateButton');
        const response = await next;
        const quote = await response.json();
        const request = response.request().postDataJSON();
        assert.deepEqual(
          [request.chainKey, request.sellToken, request.buyToken, request.kind, request.constraints.maxHops],
          [chain, sell, buy, kind, limit],
        );
        assert.equal(request[exactOut ? 'buyAmount' : 'sellAmount'], amount);
        if (exactOut) assert.equal(request.maxSellAmount, '1000000');
        assert(!Object.hasOwn(request, 'caller') && !Object.hasOwn(request, 'recipient'));
        if (limit < hops) {
          assert.equal(response.status(), 404, JSON.stringify(quote));
          assert.equal(quote.error, 'NO_ROUTE');
          await page.locator('#error').filter({hasText: '当前币对至少需要 2 跳'}).waitFor();
          continue;
        }
        assert.equal(response.status(), 200, JSON.stringify(quote));
        assert.equal(quote.estimateOnly, true);
        assert.equal(quote.quoteViewId, view.viewId);
        assert.deepEqual(quote.snapshotRef, snapshot);
        const candidates = exactOut ? market.exact_out_candidates : market.exact_in_candidates;
        assert.deepEqual(new Set(quote.quality.candidatePoolIds), new Set(candidates ?? ids));
        assert.equal(quote.routes.length, 1);
        const {edges, tokens} = quote.routes[0].path || quote.routes[0];
        assert.equal(edges.length, hops);
        assert.deepEqual(edges.map(edge => edge.pool_id), exactOut ? market.exact_out_pools : market.exact_in_pools);
        assert.equal(tokens[0], sell);
        assert.equal(tokens.at(-1), buy);
        for (const [index, edge] of edges.entries()) {
          const pool = view.pools.find(item => item.poolId === edge.pool_id);
          assert(pool, edge.pool_id);
          assert.equal(edge.protocol, pools[edge.pool_id]);
          assert.deepEqual([pool.token0, pool.token1].sort(), tokens.slice(index, index + 2).sort());
        }
        if (exactOut) {
          assert.equal(quote.grossBuyAmount, amount);
          assert.equal(quote.requiredSellAmount, market.exact_out_input);
        } else {
          assert.equal(quote.grossBuyAmount, market.exact_in_output);
        }
        await page.getByTestId('buy-amount').and(page.getByText(quote.grossBuyAmount, {exact: true})).waitFor();
        await page.locator('#result .route').filter({hasText: tokens.join(' → ')}).waitFor();
        await page.locator('#result .route').filter({hasText: edges.map(edge => edge.pool_id).join(' → ')}).waitFor();
        await page.locator('#result .details > div').filter({hasText: snapshotLabel}).waitFor();
        if (historyGaps !== undefined) {
          assert.equal(quote.quality.historyIndependent, true);
          assert.deepEqual(quote.quality.historyGaps, historyGaps);
          const history = page.locator('#result .details > div').filter({hasText: '快照记录的历史缺口'});
          if (historyGaps.length) {
            const ranges = historyGaps.map(({from, to}) => from === to ? String(from) : `${from}–${to}`);
            await history.filter({hasText: `槽位 ${ranges.join('、')}`}).waitFor();
          } else {
            assert.equal(await history.count(), 0);
          }
        }
      }
    }
  }
} finally {
  await browser.close();
}
