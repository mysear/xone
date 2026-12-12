import assert from 'node:assert/strict';

// These harnesses expose pricing but have no configured executor. A funded
// quote is still available. It must not initiate or enable transaction actions.
export async function checkQuoteOnly(page, estimate) {
  const button = page.locator('#prepareButton');
  const gated = async () => {
    for (const id of ['downloadButton', 'independentButton', 'walletSign', 'walletSubmit']) {
      assert(await page.locator('#' + id).isDisabled(), id);
    }
  };
  assert.equal(estimate.estimateOnly, true);
  await gated();
  await page.waitForFunction(() => !document.querySelector('#prepareButton').disabled);
  assert.equal(await button.innerText(), '获取交易报价');
  assert.equal(await page.locator('#quoteVerification').inputValue(), 'FAST');
  const calls = [];
  function observe(request) {
    if (request.method() === 'POST') calls.push(new URL(request.url()).pathname);
  }
  page.on('request', observe);
  try {
    const [response] = await Promise.all([
      page.waitForResponse(r => r.request().method() === 'POST' && r.url().endsWith('/v1/quotes')),
      button.click()
    ]);
    const request = response.request().postDataJSON();
    assert.equal(request.mode, 'EXACT_OUT');
    assert.equal(request.verification, 'FAST');
    const quote = await response.json();
    assert.equal(response.status(), 200, JSON.stringify(quote));
    assert.equal(quote.kind, 'EXACT_OUT');
    assert(quote.quoteId && !quote.estimateOnly);
    assert.equal(quote.quoteViewId, estimate.quoteViewId);
    assert.equal(quote.requiredSellAmount, estimate.requiredSellAmount);
    assert.equal(quote.grossBuyAmount, estimate.grossBuyAmount);
    for (const field of ['caller', 'recipient']) {
      assert.equal(request[field], await page.locator('#' + field).inputValue());
      assert.equal(quote.executionBinding[field], request[field]);
    }
    await page.waitForFunction(() => !document.querySelector('#prepareButton').disabled);
    assert.equal(await page.locator('#resultHeading').innerText(), '交易报价');
    assert.equal(await page.locator('#preparation').innerText(), '当前报价路线尚未提供执行准备能力。');
    assert.equal(await button.innerText(), '获取交易报价');
    await gated();
    assert.deepEqual(calls, ['/v1/quotes']);
  } finally {
    page.off('request', observe);
  }
}
