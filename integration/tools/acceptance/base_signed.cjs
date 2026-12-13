#!/usr/bin/env node
'use strict';

// Local Shanghai execution only. No RPC URL, wallet or signing key enters
// this process. The signed envelope travels over stdin and is never exported.
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {ethers} = require(path.resolve(__dirname, '../../.runtime/stable-reference/node_modules/ethers'));
const {compile} = require('./base_execution.cjs');
const {verifiedTokenAccounts} = require('./base_token_layout.cjs');
const {address, withArchive, word} = require('./grid_v3.cjs');
const {mineOrders} = require('./lfj_receipts.cjs');
const {checkWalletVm} = require('./evm_wallet_vm.cjs');
const slot = (owner, index) => ethers.utils.solidityKeccak256(['uint256', 'uint256'], [owner, index]);
const decimal = value => String(BigInt(value === '0x' ? 0 : value));
const target = '0x0000000000000000000000000000000000002090';
const uni = '0xd0b53d9277642d899df5c87a3966a349a798f224';
const slip = '0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59';
const moduleAddress = '0x090b2a6bb475c00e2256e2095a60887cd710803b';
const reserve = 1n << 160n;

const tokenAbi = new ethers.utils.Interface([
  'function balanceOf(address) view returns (uint256)',
  'function allowance(address,address) view returns (uint256)',
]);
const pointer = '0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';

// Replace only the explicitly modeled funding slots. Keep the archive's
// proxy, pause state and implementation, and track every read during mining.
async function fundTokens(job, pools, sell, owner, recipient, budget, cap) {
  const [weth, usdc] = job.tokens;
  const balanceKey = (token, holder) => slot(holder, token === weth ? 3 : 9);
  const allowance = slot(target, slot(owner, sell === weth ? 4 : 10));
  const accounts = await verifiedTokenAccounts();
  const keys = new Map(accounts.map(a => [a.address, []]));
  for (const token of job.tokens) {
    const account = accounts.find(a => a.address === token);
    const storage = new Map(account.storage);
    const fund = (key, value) => {
      storage.set(key, word(value));
      keys.get(token).push(key);
    };
    for (const p of pools) fund(balanceKey(token, p), reserve);
    fund(balanceKey(token, target), token === sell ? 31n : 37n);
    fund(balanceKey(token, token === sell ? owner : recipient), token === sell ? budget : 0n);
    if (token === sell) fund(allowance, cap);
    if (token === usdc) keys.get(token).push(pointer);
    account.storage = [...storage];
  }
  job.accounts = job.accounts.filter(a => !keys.has(a.address)).concat(accounts);
  return {balanceKey, allowance, keys};
}

function archive(owner, single) {
  const file = single ? process.env.XONE_BASE_SLIPSTREAM_SIGNED_IMAGE : process.env.XONE_BASE_SIGNED_IMAGE;
  const {job} = JSON.parse(fs.readFileSync(file, 'utf8'));
  assert.equal(job.block.chain_key, 'evm:8453');
  assert.equal(job.block.number_or_slot, 63180533);
  assert.equal(job.block.hash, '0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484');
  assert.equal(job.block.timestamp_ms, 1795826482000);
  assert.equal(job.slipstreamOnly === true, single);
  assert.deepEqual(job.pools, single ? [slip] : [uni, slip]);
  assert.deepEqual(job.tokens, ['0x4200000000000000000000000000000000000006',
    '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913']);
  // Pin each inventory separately, including explicitly supplied zero slots.
  assert.equal(crypto.createHash('sha256').update(JSON.stringify(job.accounts)).digest('hex'),
    single ? '10a8b90a3d9a5fcb02673134cd15b30b254d7b2af872456ccf7d798920e4cf17'
      : 'bef6f86932afa5da9f463075e3f037320a3505706e23c37d868992613125f8ba');
  // Only this module's per-origin fee context is modeled for the ephemeral
  // sender. Never substitute the identically numbered WETH mapping.
  const fee = job.accounts.find(a => a.address === moduleAddress);
  const original = fee.storage.find(([key]) => key === slot(job.origin, 3));
  assert.equal(BigInt(original[1]), 0n);
  const modeled = slot(owner, 3);
  fee.storage.push([modeled, original[1]]);
  job.origin = owner;
  return {job, modeled};
}

async function run({signedTransaction, transactionHash, build, budget}) {
  const {binding} = build;
  const tx = ethers.utils.parseTransaction(signedTransaction);
  const owner = tx.from.toLowerCase();
  assert.equal(tx.hash, transactionHash);
  assert.equal(tx.type, 2);
  assert.equal(tx.chainId, 8453);
  assert.equal(tx.nonce, 9);
  assert.equal(tx.to.toLowerCase(), target);
  assert(tx.value.isZero() && tx.gasLimit.eq(600000) && tx.maxFeePerGas.eq(7) && tx.maxPriorityFeePerGas.eq(5));
  assert.deepEqual(tx.accessList, []);
  assert.deepEqual(binding.transaction, {chain_key:'evm:8453', from:owner, to:target, value:'0', data:tx.data});
  const single = build.executionAdapterVersion === 'xone-base-slipstream/1';
  assert(single || build.executionAdapterVersion === 'xone-base-v3-split/1');
  const {job, modeled} = archive(owner, single);
  const {abi, config, runtime} = compile(single ? 'BaseSlipstream' : 'BaseV3Split', target);
  assert.deepEqual(binding.executor, config);
  const method = single ? 'executeSlipstream' : 'execute';
  const args = abi.decodeFunctionData(method, tx.data);
  assert.equal(abi.encodeFunctionData(method, args), tx.data);
  const [exact, zero] = args;
  const [caller, to] = args.slice(single ? 2 : 3);
  const specified = args.slice(single ? 4 : 5, -2).map(BigInt);
  assert.equal(owner, caller.toLowerCase());
  assert.equal(exact, binding.exact_out);
  const recipient = to.toLowerCase();
  const [sell, buy] = zero ? job.tokens : [...job.tokens].reverse();
  const pools = single ? [slip] : args[2] ? [slip, uni] : [uni, slip];
  assert.deepEqual(Object.keys(binding.pool_state_hashes).sort(), [...pools].sort());
  const cap = BigInt(binding.max_input), floor = BigInt(binding.min_output);
  const dx = BigInt(build.baseSimulation.spent), dy = BigInt(build.baseSimulation.received);
  assert.equal(specified.reduce((a, b) => a + b), exact ? dy : dx);
  assert.equal(BigInt(args.at(-2)), exact ? cap : floor);
  assert(BigInt(budget) >= cap && dx > 0n && dx <= cap && dy >= floor && floor > 0n);
  assert.equal(exact ? dy : dx, exact ? floor : cap);
  if (single) {
    // This signed grid uses 50 bps. Check rounding independently of the VM.
    const padded = (dx * 10050n + 9999n) / 10000n;
    if (exact) assert.equal(cap, padded < BigInt(budget) ? padded : BigInt(budget));
    else assert.equal(floor, dy * 9950n / 10000n);
  } else {
    assert.equal(cap, dx);
    assert.equal(floor, dy);
  }
  assert.deepEqual(binding.allowance, {token:sell, owner, spender:target, amount:String(cap)});
  const fundedNative = 100000000n;
  const native = exact ? fundedNative : 5000000n;
  const {balanceKey, allowance, keys} = await fundTokens(job, pools, sell, owner, recipient, BigInt(budget), cap);
  return withArchive(job, {[target]:runtime}, async ({raw, rpc, view, reset, trace}) => {
    const set = (a, key, n) => rpc('evm_setAccountStorageAt', a, key, word(n));
    const read = async (a, key, at = 'latest') => decimal(await rpc('eth_getStorageAt', a, key, at));
    const balance = (token, who) => read(token, balanceKey(token, who));
    async function balances() {
      const point = {
        nonce:decimal(await rpc('eth_getTransactionCount', owner, 'latest')),
        native:decimal(await rpc('eth_getBalance', owner, 'latest')),
        payerSell:await balance(sell, owner), recipientBuy:await balance(buy, recipient),
        executor:{sell:await balance(sell, target), buy:await balance(buy, target)},
        allowance:await read(sell, allowance), pools:{},
      };
      for (const p of pools) point.pools[p] = {sell:await balance(sell, p), buy:await balance(buy, p)};
      return point;
    }
    // Run getters outside the transaction trace so they cannot supply
    // missing execution evidence. Bind both proof sets to explicit heights.
    async function prove(point, height) {
      const check = async (token, fn, args, expected) => {
        const data = tokenAbi.encodeFunctionData(fn, args);
        const result = await rpc('eth_call', {from:owner, to:token, data}, height);
        assert.equal(result, word(expected));
      };
      await check(sell, 'allowance', [owner, target], point.allowance);
      await check(sell, 'balanceOf', [owner], point.payerSell);
      await check(buy, 'balanceOf', [recipient], point.recipientBuy);
      for (const [who, amounts] of [[target, point.executor], ...Object.entries(point.pools)]) {
        await check(sell, 'balanceOf', [who], amounts.sell);
        await check(buy, 'balanceOf', [who], amounts.buy);
      }
      const proofs = {};
      for (const [contract, slots] of keys) {
        proofs[contract] = await rpc('eth_getProof', contract, slots, height);
      }
      point.payerProof = await rpc('eth_getProof', owner, [], height);
      point.executorProof = await rpc('eth_getProof', target, [], height);
      point.poolProofs = {};
      for (const pool of pools) point.poolProofs[pool] = await rpc('eth_getProof', pool, [], height);
      return proofs;
    }
    await rpc('evm_setAccountNonce', owner, '0x9');
    await rpc('evm_setAccountBalance', owner, ethers.utils.hexValue(native));
    // Empty blocks have a constant historical timestamp. Ganache's integer
    // base fee stops decreasing at 7 wei, the cap signed by the fixture.
    await rpc('evm_mine', {blocks:160});
    const root = await rpc('eth_getBlockByNumber', 'latest', false);
    assert(BigInt(root.baseFeePerGas) <= 7n);
    const writes = new Map();
    const payments = [];
    raw.on('ganache:vm:tx:step', ({data}) => {
      if (data.opcode.name !== 'SSTORE') return;
      const a = address(data.address), key = word(data.stack.at(-1));
      if (pools.includes(a)) writes.set(a + ':' + key, [a, key]);
      if (a === sell && key === allowance) payments.push(BigInt(data.stack.at(-2)));
    });
    async function branch(success) {
      const checkpoint = await rpc('evm_snapshot');
      const approval = success ? cap : dx - 1n;
      await set(sell, allowance, approval);
      const parent = await rpc('eth_getBlockByNumber', 'latest', false);
      const expected = success ? 'success' : 'allowance';
      if (exact) {
        await checkWalletVm(rpc, build, signedTransaction, expected);
      } else {
        // The original ExactIn balance covers execution but not the wallet's OP fee bound.
        if (success) await checkWalletVm(rpc, build, signedTransaction, 'balance');
        const checkpointNative = await rpc('evm_snapshot');
        await rpc('evm_setAccountBalance', owner, ethers.utils.hexValue(fundedNative));
        await checkWalletVm(rpc, build, signedTransaction, expected);
        assert(await rpc('evm_revert', checkpointNative));
        assert.equal((await rpc('eth_getBlockByNumber', 'latest', false)).hash, parent.hash);
        assert.equal(BigInt(await rpc('eth_getBalance', owner, 'latest')), native);
      }
      if (!success) {
        const reason = zero ? '0x' : '0x08c379a0' + ethers.utils.defaultAbiCoder.encode(
          ['string'], ['ERC20: transfer amount exceeds allowance']).slice(2);
        await assert.rejects(view(target, tx.data), {data:reason});
      }
      reset();
      payments.length = 0;
      writes.clear();
      const c = {balances, signedTransaction, hash:transactionHash};
      const orders = new Map([[transactionHash, {c, success}]]);
      const {block, rows:[{receipt, before, after}]} = await mineOrders(rpc, orders, job.block.timestamp_ms / 1000);
      assert.equal(block.parentHash, parent.hash);
      const evidence = trace();
      for (const contract of keys.keys()) assert(evidence.executed_runtime_sha256[contract]);
      assert(evidence.storage_reads.includes(sell + ':' + allowance));
      assert(evidence.storage_reads.includes(moduleAddress + ':' + modeled));
      assert(pools.every(p => [...writes.values()].some(([a]) => a === p)));
      assert.equal(before.nonce, '9');
      assert.equal(before.native, String(native));
      assert.equal(before.allowance, String(approval));
      assert.equal(before.payerSell, budget);
      assert.equal(before.recipientBuy, '0');
      assert.deepEqual(before.executor, {sell:'31', buy:'37'});
      assert.deepEqual(after.executor, before.executor);
      const price = BigInt(block.baseFeePerGas) + 5n;
      assert.equal(BigInt(receipt.effectiveGasPrice), price > 7n ? 7n : price);
      const fee = BigInt(receipt.gasUsed) * BigInt(receipt.effectiveGasPrice);
      assert.equal(after.native, String(native - fee));
      assert.equal(after.nonce, '10');
      for (const p of pools) assert.deepEqual(before.pools[p], {sell:String(reserve), buy:String(reserve)});
      if (success) {
        assert.equal(BigInt(before.payerSell) - BigInt(after.payerSell), dx);
        assert.equal(BigInt(after.recipientBuy), dy);
        assert.equal(after.allowance, String(cap - dx));
        const transfers = receipt.logs.filter(log => log.topics[0] === ethers.utils.id('Transfer(address,address,uint256)'));
        assert.equal(transfers.length, 2 * pools.length);
        const swaps = receipt.logs.filter(log => log.topics[0] ===
          ethers.utils.id('Swap(address,address,int256,int256,uint160,uint128,int24)'));
        assert.deepEqual(swaps.map(log => log.address), pools);
        let paid = 0n, delivered = 0n;
        assert.equal(payments.length, pools.length);
        for (const [i, p] of pools.entries()) {
          const spent = BigInt(after.pools[p].sell) - reserve;
          const received = reserve - BigInt(after.pools[p].buy);
          assert(spent > 0n && received > 0n);
          assert.equal(exact ? received : spent, specified[i]);
          paid += spent;
          delivered += received;
          assert.equal(payments[i], cap - paid);
          for (const [log, token, from, to, amount] of [
            [transfers[i * 2], buy, p, recipient, received],
            [transfers[i * 2 + 1], sell, owner, p, spent],
          ]) {
            assert.equal(log.address, token);
            assert.deepEqual(log.topics.slice(1), [word(from), word(to)]);
            assert.equal(log.data, word(amount));
          }
          assert.deepEqual(swaps[i].topics.slice(1), [word(target), word(recipient)]);
          const [a, b] = ethers.utils.defaultAbiCoder.decode(['int256','int256'], swaps[i].data);
          assert.equal(BigInt(zero ? a : b), spent);
          assert.equal(BigInt(zero ? b : a), -received);
        }
        assert.equal(paid, dx);
        assert.equal(delivered, dy);
      } else {
        assert.equal(payments.length, pools.length - 1);
        if (!single) assert(payments[0] < approval);
        assert.deepEqual(after, {...before, native:String(native - fee), nonce:'10'});
        for (const [a, key] of writes.values()) {
          assert.equal(await read(a, key), await read(a, key, parent.number));
        }
      }
      before.proofs = await prove(before, parent.number);
      after.proofs = await prove(after, block.number);
      await rpc('miner_start');
      assert(await rpc('evm_revert', checkpoint));
      assert.equal((await rpc('eth_getBlockByNumber', 'latest', false)).hash, root.hash);
      return {parentHeader:parent, block, receipt, before, after};
    }
    const success = await branch(true);
    const revert = await branch(false);
    const missing = BigInt(success.after.pools[pools.at(-1)].sell) - reserve;
    assert.equal(missing, (single ? BigInt(revert.before.allowance) : payments[0]) + 1n);
    return {success, revert};
  });
}

async function main() {
  const input = JSON.parse(fs.readFileSync(0, 'utf8'));
  process.stdout.write(JSON.stringify(await run(input)));
}

main().catch(error => {
  const locations = String(error.stack).match(/base_signed\.cjs:\d+:\d+/g) || [];
  console.error('Local Base signed replay failed', locations.slice(0, 4).join(' '));
  process.exitCode = 1;
});
