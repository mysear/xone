// Rust HTTP captures with locally configured executors. These records exercise
// unsigned templates without attesting to RPC checks, execution or deployment.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import test from 'node:test';
import {encodeTransactionTemplate, parseQuoteResponse, singleBuildAvailable, singleBuildMatches} from '../src/model.js';
import {hash, verifyInChromium} from './build-fixture.js';

const address = '0x' + 'de'.repeat(20);
const flipDigest = value => (parseInt(value[0], 16) ^ 1).toString(16) + value.slice(1);
const increment = n => String(BigInt(n) + 1n);
const directory = process.env.XONE_SINGLE_BROWSER_DIR;
const captures = [
  ['curve-ng', 'EXACT_IN'],
  ...['v4','infinity-cl','infinity-bin'].flatMap(tag =>
    [[tag + '-exact-in', 'EXACT_IN'], [tag + '-exact-out', 'EXACT_OUT']])
];

function rehash(build) {
  // Change both transaction copies and their digests. The independent source
  // for these assertions is the quoted operation, not the duplicated template.
  const bound = build.binding;
  bound.transaction = structuredClone(build.transaction);
  if (Object.hasOwn(bound, 'binding_hash')) {
    bound.binding_hash = '';
    build.bindingHash = bound.binding_hash = hash([build.planHash, bound]);
  } else {
    build.bindingHash = hash(bound);
  }
  if (build.callerApproval) build.callerApproval.bindingHash = build.bindingHash;
  delete build.buildHash;
  build.buildHash = hash(build);
}

async function load(tag, kind) {
  const path = directory ? resolve(directory, tag + '.json') : new URL('./single/' + tag + '.json', import.meta.url);
  const input = parseQuoteResponse(await readFile(path, 'utf8'));
  const {quote, build, chain, request} = input;
  assert.equal(quote.kind, kind);
  assert.equal(request.caller, input.caller);
  assert.equal(request.recipient, quote.executionBinding.recipient);
  assert.equal(singleBuildAvailable(quote, chain), true);
  assert.deepEqual(parseQuoteResponse(encodeTransactionTemplate(build)), build);
  const canonical = structuredClone(build);
  rehash(canonical);
  assert.deepEqual(canonical, build, 'independent template and transaction digests');
  const examples = [{name:'original', input, expected:true}];
  const pool = c => c.chain.pools.find(p => p.poolId === c.quote.executionBinding.touchedPoolIds[0]);
  function reject(name, mutate, refresh = true) {
    const copy = structuredClone(input);
    mutate(copy.build, copy);
    if (refresh) rehash(copy.build);
    assert.notDeepEqual(copy, input, name);
    examples.push({name, input:copy, expected:false});
  }
  reject('build digest', b => b.buildHash = flipDigest(b.buildHash), false);
  reject('binding digest', b => {
    b.bindingHash = flipDigest(b.bindingHash);
    delete b.buildHash;
    b.buildHash = hash(b);
  }, false);
  reject('caller', (_, c) => c.caller = address);
  reject('executor', b => {
    b.transaction.to = address;
    if (b.callerApproval) b.callerApproval.spender = address;
  });
  reject('snapshot', b => b.snapshotRef.canonical_epoch++);
  reject('disabled endpoint', (_, c) => pool(c).transactionBuildEndpoint = null);
  reject('view', (_, c) => c.chain.viewId = flipDigest(c.chain.viewId));
  reject('quote binding', b => b.executionBindingHash = flipDigest(b.executionBindingHash));
  reject('adapter', b => b.executionAdapterVersion = 'unrecognized');
  reject('quote costs', b => b.costsHash = flipDigest(b.costsHash));
  reject('fee recipient', b => b.executorFee.recipient = address);
  reject('fee amount', b => b.executorFee.amount = '1');
  reject('unexpected approval transaction', b => b.approvalTransaction = b.transaction);
  reject('independent execution', b => b.independentExecutionVerified = true);
  reject('production readiness', b => b.productionReady = true);
  reject('native value', b => b.transaction.value = increment(b.transaction.value));
  if (build.callerApproval) {
    assert.equal(build.callerApproval.status, 'UNKNOWN');
    assert.equal(build.callerApproval.requiredInput, quote.maxSellAmount ?? quote.consumedIn);
    reject('spender', b => b.callerApproval.spender = address);
    reject('approval token', b => b.callerApproval.token = address);
    reject('approval owner', b => b.callerApproval.owner = address);
    reject('approval amount', b => b.callerApproval.requiredInput = increment(b.callerApproval.requiredInput));
    reject('invented allowance', b => b.callerApproval.observedAllowance = '1');
    reject('invented permission', b => b.callerApproval.status = 'SUFFICIENT');
  } else {
    assert.equal(build.transaction.value, quote.maxSellAmount ?? quote.consumedIn);
    reject('native approval', b => b.callerApproval = {spender:address});
  }
  if (tag === 'curve-ng') {
    assert.equal(singleBuildAvailable({...quote, kind:'EXACT_OUT'}, chain), false);
    reject('coin array', (_, c) => pool(c).execution.curveNg.assets.reverse());
    reject('sell index', b => b.binding.sell_index++);
    reject('buy index', b => b.binding.buy_index++);
    reject('pool code', b => b.binding.pool_code_sha256 = flipDigest(b.binding.pool_code_sha256));
    reject('minimum', b => b.binding.minimum_received = increment(b.binding.minimum_received));
    reject('input', b => b.binding.input = increment(b.binding.input));
  } else {
    reject('manager', b => b.binding.manager = address);
    reject('executor code', b => b.binding.executor_code_sha256 = flipDigest(b.binding.executor_code_sha256));
    reject('pool state', b => b.binding.pool_state_hash = flipDigest(b.binding.pool_state_hash));
    reject('token code', b => {
      const [token] = Object.keys(b.tokenCodeSha256);
      b.tokenCodeSha256[token] = flipDigest(b.tokenCodeSha256[token]);
    });
    reject('output limit', b => b.binding.output_limit = increment(b.binding.output_limit));
    reject('input limit', b => b.binding.input_limit = increment(b.binding.input_limit));
    if (build.nativeRefund) {
      assert.equal(build.nativeRefund.recipient, input.caller);
      reject('native refund destination', b => b.nativeRefund.recipient = address);
      reject('native refund limit', b => b.nativeRefund.paidLimit = increment(b.nativeRefund.paidLimit));
    } else {
      reject('unexpected refund', b => b.nativeRefund = {recipient:address});
    }
    if (kind === 'EXACT_OUT') reject('settlement', b => b.routeSettlements[0].routeIndex++);
    if (build.binding.infinity) {
      reject('vault', b => b.binding.infinity.vault = address);
      reject('vault type', b => b.binding.infinity.is_bin = !b.binding.infinity.is_bin);
    }
  }
  reject('selector', b => b.transaction.data = '0x00000000' + b.transaction.data.slice(10));
  reject('extra bytes', b => b.transaction.data += '00');
  const words = tag === 'curve-ng' ? 6 : tag.startsWith('v4-') ? 11 : 12;
  assert.equal(build.transaction.data.length, 10 + 64 * words);
  for (let i = 1; i <= words; i++) {
    reject('ABI word ' + i, b => {
      const data = b.transaction.data, end = 10 + 64 * i;
      b.transaction.data = data.slice(0, end - 1) + (data[end - 1] === '0' ? '1' : '0') + data.slice(end);
    });
  }
  return examples;
}

for (const [tag, kind] of captures) {
  test(tag + ' binds the unsigned call, approval and fees to the quote', async t => {
    const fixtures = await load(tag, kind);
    for (const {input:{build, quote, caller, chain}, expected, name} of fixtures) {
      assert.equal(await singleBuildMatches(build, quote, caller, chain), expected, name);
    }
    t.diagnostic(tag + ' templates checked: ' + fixtures.length);
  });
}

if (process.env.XONE_SINGLE_CHROME === '1') {
  test('Chromium verifies each single-swap ABI against its quote', async () => {
    await verifyInChromium(captures, load, 'singleBuildMatches');
  });
}
