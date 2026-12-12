// Captured from the Rust quote/options handlers and template builder with
// controlled node observations. Freshness is checked at the UI boundary.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {resolve} from 'node:path';
import test from 'node:test';
import {fileURLToPath} from 'node:url';
import {parseQuoteResponse, tridentBuildMatches} from '../src/model.js';

const directory = process.env.XONE_TRIDENT_BROWSER_DIR;
const address = '0x' + 'de'.repeat(20);
const digest = 'ab'.repeat(32);
const increment = n => String(BigInt(n) + 1n);

function wire(value) {
  if (typeof value === 'bigint') return value.toString();
  if (Array.isArray(value)) return '[' + value.map(wire).join(',') + ']';
  if (value && typeof value === 'object') {
    return '{' + Object.keys(value).sort().map(k => JSON.stringify(k) + ':' + wire(value[k])).join(',') + '}';
  }
  return JSON.stringify(value);
}

function hash(value) {
  const canonical = wire(value).replace(/[<>&\u2028\u2029]/g,
    c => '\\u' + c.charCodeAt().toString(16).padStart(4, '0'));
  return createHash('sha256').update(canonical).digest('hex');
}

function rehash(build) {
  build.binding.transaction = structuredClone(build.transaction);
  build.binding.binding_hash = '';
  const binding = hash([build.planHash, build.binding]);
  build.binding.binding_hash = build.bindingHash = build.callerApproval.bindingHash = binding;
  delete build.buildHash;
  build.buildHash = hash(build);
}

function cases(input) {
  const {build, quote} = input;
  const canonical = structuredClone(build);
  rehash(canonical);
  assert.deepEqual(canonical, build, 'independent binding and template digest');
  const examples = [{name: 'unchanged', input, expected: true}];
  // A node can simulate the quoted debit even when ExactOut still needs
  // additional allowance for its higher cap. Keep these two gates distinct.
  const covered = structuredClone(input);
  const {binding, callerApproval, nodeObservation} = covered.build;
  const enough = binding.quoted_input === binding.input;
  Object.assign(nodeObservation, {
    allowance: binding.quoted_input, balance: binding.quoted_input,
    simulation: {spent: binding.quoted_input, received: binding.quoted_output},
    gasEstimate: {blockHash: build.snapshotRef.block.hash, gasUnits: 21000,
      baseFeePerGas: '1', estimatedBaseFee: '21000'}
  });
  Object.assign(callerApproval, {
    observedAllowance: binding.quoted_input, status: enough ? 'SUFFICIENT' : 'APPROVAL_REQUIRED',
    additionalApprovalNative: enough ? '0' : null
  });
  rehash(covered.build);
  examples.push({name: 'pinned debit covered', input: covered, expected: true});
  for (const [name, alter] of [
    ['simulation debit', obs => obs.simulation.spent = increment(binding.quoted_input)],
    ['simulation credit', obs => obs.simulation.received = increment(binding.quoted_output)],
    ['gas block', obs => obs.gasEstimate.blockHash = '0x' + digest],
    ['gas cost', obs => obs.gasEstimate.estimatedBaseFee = '21001']
  ]) {
    const copy = structuredClone(covered);
    alter(copy.build.nodeObservation);
    rehash(copy.build);
    examples.push({name, input: copy, expected: false});
  }
  function reject(name, mutate, refresh = true) {
    const copy = structuredClone(input);
    mutate(copy.build, copy);
    if (refresh) rehash(copy.build);
    assert.notDeepEqual(copy, input, name);
    examples.push({name, input: copy, expected: false});
  }
  reject('build digest', b => b.buildHash = digest, false);
  reject('binding digest', b => {
    b.bindingHash = b.binding.binding_hash = b.callerApproval.bindingHash = digest;
    delete b.buildHash;
    b.buildHash = hash(b);
  }, false);
  reject('caller', (_, c) => c.caller = address);
  reject('snapshot', b => b.snapshotRef.canonical_epoch++);
  reject('quote binding', b => b.executionBindingHash = digest);
  reject('adapter', b => b.executionAdapterVersion = 'unknown');
  reject('fee digest', b => b.costsHash = digest);
  reject('fee recipient', b => b.executorFee.recipient = address);
  reject('fee amount', b => b.executorFee.amount = '1');
  reject('production claim', b => b.productionReady = true);
  reject('independent execution claim', b => b.independentExecutionVerified = true);
  reject('native payment', b => b.transaction.value = '1');
  reject('replaced executor', b => {
    b.transaction.to = b.binding.executor.contract.address = b.callerApproval.spender = address;
  });
  reject('executor code', b => b.binding.executor.contract.code_sha256 = digest);
  reject('pool state', b => b.binding.pool_state_hashes[0] = digest);
  reject('pool code', b => b.binding.code_dependencies[quote.executionBinding.touchedPoolIds[0]] = digest);
  reject('input ceiling', b => b.callerApproval.requiredInput = b.binding.input = increment(b.binding.input));
  reject('minimum output', b => b.binding.min_output = increment(b.binding.min_output));
  reject('quoted input', b => b.binding.quoted_input = increment(b.binding.quoted_input));
  reject('quoted output', b => b.binding.quoted_output = increment(b.binding.quoted_output));
  for (const field of ['owner', 'spender', 'token']) {
    reject('approval ' + field, b => b.callerApproval[field] = address);
  }
  reject('approval amount', b => b.callerApproval.requiredInput = increment(b.callerApproval.requiredInput));
  reject('approval observation', b => b.nodeObservation.allowance = increment(b.nodeObservation.allowance));
  reject('approval status', b => {
    b.callerApproval.status = b.callerApproval.status === 'SUFFICIENT' ? 'APPROVAL_REQUIRED' : 'SUFFICIENT';
  });
  reject('settlement', b => b.routeSettlements[0].routeIndex++);
  reject('selector', b => {
    b.transaction.data = (quote.kind === 'EXACT_OUT' ? '0x31326eda' : '0x2c12ea13') + b.transaction.data.slice(10);
  });
  reject('trailing data', b => b.transaction.data += '00');
  const words = ['offset', 'sell token', 'buy token', 'input', 'output', 'recipient', 'deadline', 'path length'];
  for (const id of quote.executionBinding.touchedPoolIds) words.push('pool ' + id, 'twap ' + id);
  assert.equal(build.transaction.data.length, 10 + words.length * 64);
  for (const [i, name] of words.entries()) {
    reject('ABI ' + name, b => {
      const data = b.transaction.data, end = 10 + 64 * (i + 1);
      b.transaction.data = data.slice(0, end - 1) + (data[end - 1] === '0' ? '1' : '0') + data.slice(end);
    });
  }
  if (quote.executionBinding.touchedPoolIds.length === 2) {
    // Move each pool together with its TWAP flag and state digest, then
    // recompute both hashes. Only the quote dictates the execution order.
    const data = build.transaction.data;
    const head = data.slice(0, 10 + 8 * 64);
    const first = data.slice(head.length, head.length + 128);
    const second = data.slice(head.length + 128);
    reject('swapped pool order', b => {
      b.transaction.data = head + second + first;
      b.binding.pool_state_hashes.reverse();
    });
    reject('repeated pool', b => {
      b.transaction.data = head + first + first;
      b.binding.pool_state_hashes[1] = b.binding.pool_state_hashes[0];
    });
    reject('second pool TWAP metadata', (_, c) => {
      const secondId = quote.executionBinding.touchedPoolIds[1];
      const meta = c.chain.pools.find(pool => pool.poolId === secondId).execution;
      meta.tridentTwap = !meta.tridentTwap;
    });
  }
  return examples;
}

const captures = [
  ['EXACT_IN', 1], ['EXACT_OUT', 1], ['EXACT_IN', 2], ['EXACT_OUT', 2]
];

async function load(kind, hops) {
  const file = (hops === 2 ? 'multi-' : '') + (kind === 'EXACT_IN' ? 'exact-in.json' : 'exact-out.json');
  const path = directory ? resolve(directory, file) : new URL('./trident/' + file, import.meta.url);
  const input = parseQuoteResponse(await readFile(path, 'utf8'));
  assert.equal(input.quote.kind, kind);
  assert.equal(input.quote.executionBinding.touchedPoolIds.length, hops);
  assert.equal(input.quote.executionBinding.steps.length, hops);
  return cases(input);
}

for (const [kind, hops] of captures) {
  test(`Trident ${kind} (${hops} hops) validates encoded operations after rebuilding both digests`, async t => {
    const fixtures = await load(kind, hops);
    for (const {name, input: {build, quote, caller, chain}, expected} of fixtures) {
      assert.equal(await tridentBuildMatches(build, quote, caller, chain), expected, name);
    }
    t.diagnostic(kind + ' templates checked: ' + fixtures.length);
  });
}

if (process.env.XONE_TRIDENT_CHROME === '1') {
  test('Chromium independently verifies Trident HTTP captures and changed templates', async () => {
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
      for (const [kind, hops] of captures) {
        const fixtures = await load(kind, hops);
        const results = await page.evaluate(async raw => {
          const model = await import('/src/model.js');
          return Promise.all(model.parseQuoteResponse(raw).map(({input: {build, quote, caller, chain}}) =>
            model.tridentBuildMatches(build, quote, caller, chain)));
        }, wire(fixtures));
        fixtures.forEach(({expected, name}, i) => assert.equal(results[i], expected, `${kind} (${hops} hops) ${name}`));
      }
    } finally {
      await browser.close();
    }
  });
}
