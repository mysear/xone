import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';

// Preserve all u64 values and reproduce the wire digest independently of the browser.
function wire(value) {
  if (typeof value === 'bigint') return value.toString();
  if (Array.isArray(value)) return '[' + value.map(wire).join(',') + ']';
  if (value && typeof value === 'object') {
    return '{' + Object.keys(value).sort().map(k => JSON.stringify(k) + ':' + wire(value[k])).join(',') + '}';
  }
  return JSON.stringify(value);
}

export function hash(value) {
  const canonical = wire(value).replace(/[<>&\u2028\u2029]/g,
    c => '\\u' + c.charCodeAt().toString(16).padStart(4, '0'));
  return createHash('sha256').update(canonical).digest('hex');
}

export async function verifyInChromium(captures, load, matcher) {
  const {chromium} = createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE || 'playwright');
  const browser = await chromium.launch({channel: process.env.XONE_CHROME_CHANNEL || 'chrome'});
  try {
    const page = await browser.newPage();
    await page.route('**/*', route => {
      const path = new URL(route.request().url()).pathname;
      if (path === '/') return route.fulfill({contentType: 'text/html', body: '<!doctype html>'});
      if (/^\/src\/[a-z0-9-]+\.js$/.test(path)) {
        return route.fulfill({path: fileURLToPath(new URL('..' + path, import.meta.url)), contentType: 'text/javascript'});
      }
      return route.abort();
    });
    await page.goto('http://127.0.0.1/');
    for (const capture of captures) {
      const fixtures = await load(...capture);
      const results = await page.evaluate(async ({raw, matcher}) => {
        const model = await import('/src/model.js');
        return Promise.all(model.parseQuoteResponse(raw).map(({input: {build, quote, caller, chain}}) =>
          model[matcher](build, quote, caller, chain)));
      }, {raw:wire(fixtures), matcher});
      fixtures.forEach(({expected, name}, i) => assert.equal(results[i], expected, `${capture.join(' ')} ${name}`));
    }
  } finally {
    await browser.close();
  }
}
