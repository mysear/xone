// Execute the exact Rust calldata against the in-memory Router02 deployment.
const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {verifyGrid} = require('../acceptance/ordered_large_grid.cjs');

function quote(root, output, binding) {
  const bin = process.env.XONE_GRID_BIN;
  assert.ok(bin && output, 'set XONE_GRID_BIN and provide a new report path');
  const input = path.resolve(output + '.binding.json');
  const result = path.resolve(output + '.grid.json');
  for (const file of [output, input, result]) assert.ok(!fs.existsSync(file), 'file exists: ' + file);
  fs.writeFileSync(input, JSON.stringify(binding) + '\n', {flag:'wx'});
  execFileSync(path.resolve(bin), ['--ignored', '--exact', 'ordered_large_grid'], {
    cwd: path.join(root, 'dex-router/crates/quote-api'),
    env: {...process.env, XONE_ORDERED_INPUT:input, XONE_GRID_OUTPUT:result},
    stdio: ['ignore', 2, 2],
  });
  const digest = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
  return {grid: JSON.parse(fs.readFileSync(result)), bindingSha256:digest(input), gridSha256:digest(result)};
}

// Each original pair emits Sync after updating reserves and then Swap.
// Checking both for each fill also observes the shared pool's intermediate state.
function swapTrace(receipt, iface, binding, expected) {
  const logs = receipt.logs.filter(l => [iface.getEventTopic('Sync'), iface.getEventTopic('Swap')].includes(l.topics[0]));
  assert.equal(logs.length, 2 * expected.length);
  return expected.map((hop, i) => {
    const [sync, swap] = logs.slice(2*i, 2*i+2);
    assert.equal(sync.address.toLowerCase(), hop.poolId);
    assert.equal(swap.address.toLowerCase(), hop.poolId);
    const {reserve0, reserve1} = iface.decodeEventLog('Sync', sync.data, sync.topics);
    const event = iface.decodeEventLog('Swap', swap.data, swap.topics);
    assert.equal(event.sender.toLowerCase(), binding.executor.router.target);
    const pool = binding.pools.find(p => p.pool_id === hop.poolId);
    const forward = hop.from === pool.token0;
    assert.equal(hop.to, forward ? pool.token1 : pool.token0);
    const amounts = [event.amount0In,event.amount1In,event.amount0Out,event.amount1Out].map(String);
    assert.deepEqual(amounts, forward ? [hop.amountIn,'0','0',hop.amountOut] : ['0',hop.amountIn,hop.amountOut,'0']);
    assert.deepEqual([String(reserve0),String(reserve1)], [hop.reserve0,hop.reserve1]);
    return {poolId:hop.poolId, amounts, reserve0:String(reserve0), reserve1:String(reserve1)};
  });
}

async function replayGrid({root, binding, tokens, pairs, provider, signer, batch, router, restore, output}) {
  const {grid, bindingSha256, gridSha256} = quote(root, output, binding);
  const checks = verifyGrid(binding, grid);
  assert.equal(checks.rows.length, 4);
  const {caller, recipient} = binding;
  const token = address => tokens[binding.tokens.indexOf(address)];
  const read = async () => ({
    wallets: await Promise.all(tokens.map(async t => (await Promise.all([
      t.balanceOf(caller), t.balanceOf(recipient), t.balanceOf(batch.address), t.balanceOf(router.address),
      t.allowance(caller,batch.address), t.allowance(batch.address,router.address),
    ])).map(String))),
    reserves: await Promise.all(pairs.map(async (pair, i) => {
      const {token0,token1} = binding.pools[i];
      const [r,x,y] = await Promise.all([pair.getReserves(),token(token0).balanceOf(pair.address),token(token1).balanceOf(pair.address)]);
      const amounts = r.slice(0,2).map(String);
      assert.deepEqual(amounts,[String(x),String(y)]);
      return amounts;
    })),
  });
  const initial = await read();
  assert.deepEqual(initial.reserves, binding.pools.map(p => [p.reserve0,p.reserve1]));
  const cases = [];
  for (const [i, check] of checks.rows.entries()) {
    const {transaction:tx, request, binding_hash} = grid.rows[i];
    assert.equal(tx.to, binding.executor.target);
    assert.equal(tx.from, caller);
    assert.equal(tx.value, '0');
    const send = data => signer.sendTransaction({from:tx.from, to:tx.to, data, value:tx.value, gasLimit:3000000});
    const receipt = await (await send(tx.data)).wait();
    assert.equal(receipt.status, 1);
    const block = await provider.getBlock(receipt.blockHash);
    assert.equal(block.parentHash, binding.block.hash);
    assert.deepEqual(block.transactions, [receipt.transactionHash]);
    const actual = await provider.getTransaction(receipt.transactionHash);
    assert.equal(actual.data, tx.data);
    assert.equal(actual.from.toLowerCase(), caller);
    assert.equal(actual.to.toLowerCase(), tx.to);
    const swaps = swapTrace(receipt, pairs[0].interface, binding, check.swaps);
    const after = await read();
    const wallets = initial.wallets.map(row => row.slice());
    const sell = binding.tokens.indexOf(request.sellToken), buy = binding.tokens.indexOf(request.buyToken);
    wallets[sell][0] = String(BigInt(wallets[sell][0]) - BigInt(check.spent));
    wallets[buy][1] = String(BigInt(wallets[buy][1]) + BigInt(check.received));
    assert.deepEqual(after, {wallets, reserves:check.reserves});
    await restore();

    // Tighten the economic limit by one atom, expire the transaction, and
    // withdraw one atom of allowance. Reverts must roll back the first leg.
    const args = batch.interface.decodeFunctionData('execute', tx.data);
    const encode = (input, minimum, deadline) => batch.interface.encodeFunctionData('execute',
      [args.exactOut, args.recipient, input, minimum, deadline, args.legs]);
    const limit = check.exactOut
      ? encode(BigInt(check.spent)-1n, args.output, args.deadline)
      : encode(args.input, BigInt(check.received)+1n, args.deadline);
    const expired = encode(args.input, args.output, binding.block.timestamp_ms / 1000);
    const failures = {};
    for (const [reason, data] of [['limit',limit], ['deadline',expired], ['allowance',tx.data]]) {
      if (reason === 'allowance') await (await tokens[sell].approve(batch.address, BigInt(check.spent)-1n)).wait();
      const before = reason === 'allowance' ? await read() : initial;
      const failure = await send(data);
      await assert.rejects(failure.wait(), e => e.receipt?.status === 0 && e.receipt.logs.length === 0);
      assert.deepEqual(await read(), before);
      failures[reason] = failure.hash;
      await restore();
    }
    cases.push({binding_hash, kind:request.kind, sellToken:request.sellToken, buyToken:request.buyToken,
      spent:check.spent, received:check.received, gridBest:check.gridBest, tx:receipt.transactionHash,
      gasUsed:String(receipt.gasUsed), swaps, after, failures});
  }
  return {authority:'LOCAL_ORDERED_V2_ROUTER_GRID', bindingSha256, gridSha256, initial,
    mutations:checks.mutations, cases};
}

module.exports = {replayGrid};
