// One local deployment. Each fee response comes from the same parent block.
const assert = require('node:assert/strict');
const {spawn} = require('node:child_process');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {createInterface} = require('node:readline');
const {verifyFees} = require('../acceptance/ordered_fee_grid.cjs');

const gasPrice = 1_000_000_000;

function trace(logs, iface, binding) {
  const topics = ['Sync', 'Swap'].map(name => iface.getEventTopic(name));
  const events = logs.filter(e => topics.includes(e.topics[0]));
  assert.ok(events.length > 0 && events.length % 2 === 0);
  const swaps = [];
  for (let i = 0; i < events.length; i += 2) {
    const sync = events[i], swap = events[i+1];
    const poolId = sync.address.toLowerCase();
    assert.equal(swap.address.toLowerCase(), poolId);
    assert.ok(binding.pools.some(p => p.pool_id === poolId));
    const {reserve0, reserve1} = iface.decodeEventLog('Sync', sync.data, sync.topics);
    const event = iface.decodeEventLog('Swap', swap.data, swap.topics);
    assert.equal(event.sender.toLowerCase(), binding.executor.router.target);
    const amounts = [event.amount0In, event.amount1In, event.amount0Out, event.amount1Out].map(String);
    swaps.push({poolId, amounts, reserve0:String(reserve0), reserve1:String(reserve1)});
  }
  return swaps;
}

async function executionMeter({binding, tokens, pairs, provider, signer, batch, router, restore}) {
  const {caller, recipient, executor} = binding;
  const token = addr => tokens[binding.tokens.indexOf(addr)];
  const wallets = () => Promise.all(tokens.map(async t => (await Promise.all([
    t.balanceOf(caller), t.balanceOf(recipient), t.balanceOf(batch.address), t.balanceOf(router.address),
    t.allowance(caller, batch.address), t.allowance(caller, router.address), t.allowance(batch.address, router.address),
  ])).map(String)));
  const initial = await wallets();
  const balance = await provider.getBalance(caller);
  return async ({transaction: tx, plan}) => {
    const single = plan.allocation.routes.length === 1;
    const exactOut = plan.allocation.target_output !== undefined;
    const method = exactOut ? 'swapTokensForExactTokens' : 'swapExactTokensForTokens';
    assert.equal(tx.from, caller);
    assert.equal(tx.to, single ? executor.router.target : executor.target);
    assert.equal(tx.value, '0');
    assert.equal(tx.data.slice(0,10), single ? router.interface.getSighash(method) : batch.interface.getSighash('execute'));
    const receipt = await (await signer.sendTransaction({
      from:tx.from, to:tx.to, data:tx.data, value:tx.value, type:0, gasPrice, gasLimit:3000000,
    })).wait();
    assert.equal(receipt.status, 1);
    const [block, mined, nativeAfter, after, reserves] = await Promise.all([
      provider.getBlock(receipt.blockHash), provider.getTransaction(receipt.transactionHash),
      provider.getBalance(caller), wallets(),
      Promise.all(pairs.map(async (pair, i) => {
        const {token0, token1} = binding.pools[i];
        const [r, x, y] = await Promise.all([pair.getReserves(),
          token(token0).balanceOf(pair.address), token(token1).balanceOf(pair.address)]);
        const amounts = r.slice(0, 2).map(String);
        assert.deepEqual(amounts, [String(x), String(y)]);
        return amounts;
      })),
    ]);
    assert.equal(block.parentHash, binding.block.hash);
    assert.deepEqual(block.transactions, [receipt.transactionHash]);
    assert.equal(mined.from.toLowerCase(), caller);
    assert.equal(mined.to.toLowerCase(), tx.to);
    assert.equal(mined.data, tx.data);
    assert.equal(String(mined.value), tx.value);
    assert.equal(String(receipt.effectiveGasPrice), String(gasPrice));
    const cost = receipt.gasUsed.mul(receipt.effectiveGasPrice);
    assert.ok(balance.sub(nativeAfter).eq(cost));
    const sell = binding.tokens.indexOf(plan.context.sell_token);
    const buy = binding.tokens.indexOf(plan.context.buy_token);
    const spent = String(BigInt(initial[sell][0]) - BigInt(after[sell][0]));
    const received = String(BigInt(after[buy][1]) - BigInt(initial[buy][1]));
    const a = plan.allocation;
    assert.equal(spent, exactOut ? a.required_input : a.sell_amount);
    assert.equal(received, exactOut ? a.target_output : a.gross_buy_amount);
    const expected = initial.map(row => row.slice());
    expected[sell][0] = after[sell][0];
    expected[buy][1] = after[buy][1];
    assert.deepEqual(after, expected);
    const swaps = trace(receipt.logs, pairs[0].interface, binding);
    await restore();
    return {tx:receipt.transactionHash, gasUsed:String(receipt.gasUsed),
      effectiveGasPrice:String(receipt.effectiveGasPrice), nativeCost:String(cost),
      spent, received, swaps, reserves};
  };
}

async function replayGrid(context) {
  const {root, binding, output} = context;
  const bin = process.env.XONE_GRID_BIN;
  assert.ok(bin && output, 'set XONE_GRID_BIN and provide a new report path');
  const input = path.resolve(output + '.binding.json');
  const result = path.resolve(output + '.grid.json');
  for (const file of [output, input, result]) assert.ok(!fs.existsSync(file), 'file exists: ' + file);
  fs.writeFileSync(input, JSON.stringify(binding) + '\n', {flag:'wx'});
  const execute = await executionMeter(context);
  const child = spawn(path.resolve(bin), ['--ignored', '--exact', 'ordered_fee_grid', '--nocapture', '--test-threads=1'], {
    cwd:path.join(root, 'dex-router/crates/quote-api'),
    env:{...process.env, XONE_ORDERED_INPUT:input, XONE_GRID_OUTPUT:result},
    stdio:['pipe', 'pipe', 'inherit'],
  });
  const closed = new Promise(resolve => child.once('close', resolve));
  let failure;
  function abort(error) {
    failure ??= error;
    child.kill('SIGKILL');
  }
  child.once('error', abort);
  child.stdin.on('error', abort);
  const timer = setTimeout(() => abort(new Error('fee replay timed out')), 300_000);
  const cache = new Map(), candidates = [];
  try {
    for await (const line of createInterface({input:child.stdout})) {
      if (!line.startsWith('XONE_FEE ')) continue;
      const item = JSON.parse(line.slice('XONE_FEE '.length));
      assert.equal(item.id, candidates.length);
      // All other transaction inputs (including gas price) and the base
      // snapshot are fixed. A changed deadline or amount changes calldata.
      const key = JSON.stringify(item.transaction);
      if (!cache.has(key)) cache.set(key, await execute(item));
      const receipt = cache.get(key);
      candidates.push({...item, receipt});
      const {gasUsed, effectiveGasPrice} = receipt;
      child.stdin.write(JSON.stringify({id:item.id, gasUsed, effectiveGasPrice}) + '\n');
    }
    const code = await closed;
    if (failure) throw failure;
    assert.equal(code, 0, 'Rust ordered fee grid failed');
  } finally {
    clearTimeout(timer);
    if (child.exitCode === null && !child.signalCode) child.kill('SIGKILL');
    await closed;
  }
  const grid = JSON.parse(fs.readFileSync(result));
  const checks = verifyFees(binding, grid, candidates);
  const digest = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
  return {authority:'LOCAL_ORDERED_V2_FEE_GRID', bindingSha256:digest(input), gridSha256:digest(result),
    executions:cache.size, candidates, ...checks};
}

module.exports = {replayGrid};
