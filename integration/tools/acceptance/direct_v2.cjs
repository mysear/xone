#!/usr/bin/env node
'use strict';

// Local execution only. The pair, its implementation and factory come from H.
// Base uses archived WETH/USDC runtimes. Other chains use isolated ledgers.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {createHash} = require('node:crypto');
const {execFileSync} = require('node:child_process');
const {archiveSha256, candidate, compile, prestate} = require('./grid_v2.cjs');
const {prepareSwap} = require('./direct_v2_rpc.cjs');
const {submitSigned} = require('./direct_v2_signed.cjs');
const {installOracle} = require('./base_fee_oracle.cjs');
const {verifiedTokenAccounts} = require('./base_token_layout.cjs');
const root = path.resolve(__dirname, '../../..');
const runtime = require('node:module').createRequire(path.join(root, 'integration/.runtime/stable-reference/package.json'));
const {ethers} = runtime('ethers');
const ganache = runtime('ganache');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const digest = hex => sha(ethers.utils.arrayify(hex));
const executor = '0x00000000000000000000000000000000000d1ec7';
const ids = ['bsc-pancake-v2', 'base-aerodrome-v2', 'optimism-velodrome-v2'];
const maxAllowance = (1n << 256n) - 1n;
const maxUsdcBalance = (1n << 255n) - 1n;
const ledgerSource = preserve => `
contract DirectLedger {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    event Transfer(address indexed from, address indexed to, uint256 amount);
    function seed(address who, uint256 value) external { balanceOf[who] = value; }
    function approve(address spender, uint256 value) external returns (bool) {
        allowance[msg.sender][spender] = value;
        return true;
    }
    function transfer(address to, uint256 amount) external returns (bool) {
        return move(msg.sender, to, amount);
    }
    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        ${preserve ? 'if (allowance[from][msg.sender] != type(uint256).max) ' : ''}allowance[from][msg.sender] -= amount;
        return move(from, to, amount);
    }
    function move(address from, address to, uint256 amount) private returns (bool) {
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        emit Transfer(from, to, amount);
        return true;
    }
}`;

async function execute(contracts, d, p, reference, row, binding, prepare, base) {
  const {transaction: tx, recipient, deadline, index} = binding;
  const {caller, sellToken: sell, buyToken: buy} = row.request;
  const from = prepare?.wallet?.address.toLowerCase() ?? caller;
  const {pool_id: pool} = p;
  const {zero, exactIn, dx, dy} = candidate(row, p, reference);
  const budget = exactIn ? dx : BigInt(row.request.maxSellAmount);
  const unused = budget - dx;
  // A quote limit neither funds the account nor sets its approval.
  const maxMode = prepare?.funding === 'preserve';
  const preserve = base ? sell === base.weth : maxMode;
  const walletFunding = maxMode || prepare?.funding === 'wallet';
  // FiatTokenV2_2 reserves the high balance bit for the blacklist flag.
  // Only the staged balance is bounded. Budget and approvals remain uint256.
  const payer = walletFunding ? dx + 101n :
    sell === base?.usdc && budget > maxUsdcBalance ? maxUsdcBalance : budget;
  assert(payer >= dx);
  const allowance = maxMode ? (exactIn ? dx + 37n : maxAllowance) :
    walletFunding ? dx + (zero ? 0n : 37n) : budget;
  const removedFee = p.stable ? dx * BigInt(p.fee_numerator) / BigInt(p.fee_denominator) : 0n;
  if (!exactIn) {
    assert.equal(row.response.inputBudget, String(budget));
    assert.equal(row.response.unusedInputBudget, String(unused));
    assert(dx <= BigInt(row.response.maxSellAmount) && BigInt(row.response.maxSellAmount) <= budget);
  }
  const iface = new ethers.utils.Interface(contracts.DirectV2Swap.abi);
  const token = new ethers.utils.Interface(contracts.DirectLedger.abi);
  const pair = new ethers.utils.Interface([...contracts.Pair.abi, 'function poolFees() view returns (address)']);
  const encode = (x, y, expiry) => iface.encodeFunctionData('swap',
    [pool, sell, buy, recipient, x, y, expiry]);
  assert.equal(tx.chain_key, p.chain_key);
  assert.equal(tx.from, from);
  assert.equal(tx.to, executor);
  assert.equal(tx.value, '0');
  assert.equal(recipient, row.request.recipient);
  assert.equal(tx.data, encode(dx, dy, deadline));
  if (prepare?.wallet) {
    assert.notEqual(from, caller);
    assert.equal(binding.original_plan_hash, row.response.planHash);
    assert.notEqual(binding.original_plan_hash, binding.plan_hash);
    assert.notEqual(binding.original_binding_hash, binding.binding_hash);
  } else assert.equal(binding.plan_hash, row.response.planHash);
  assert(BigInt(deadline) >= BigInt(d.block.timestamp));
  const provider = ganache.provider({
    chain: {chainId: Number(d.chain_id), hardfork: 'shanghai', time: new Date(Number(BigInt(d.block.timestamp)) * 1000)},
    miner: {timestampIncrement: 0}, wallet: {totalAccounts: 0, unlockedAccounts: [from]}, logging: {quiet: true},
  });
  const rpc = (method, ...params) => provider.request({method, params});
  const word = hex => ethers.utils.hexZeroPad(hex, 32);
  async function restore(address, expected) {
    const account = d.deployments.find(a => a.address.toLowerCase() === address);
    assert(account && account.code !== '0x', address);
    assert.equal(digest(account.code), expected);
    await rpc('evm_setAccountCode', address, account.code);
    for (const {key, value} of account.proof.storageProof)
      await rpc('evm_setAccountStorageAt', address, word(key), word(value));
  }
  async function callAt(height, to, name, ...args) {
    const abi = to === pool ? pair : token;
    const result = await rpc('eth_call', {to, data: abi.encodeFunctionData(name, args)}, height);
    return abi.decodeFunctionResult(name, result);
  }
  const call = (...args) => callAt('latest', ...args);
  const slot = (key, index) => ethers.utils.solidityKeccak256(['uint256', 'uint256'], [key, index]);
  // Mutate only the snapshot branch so revocation does not consume the signed nonce.
  async function revoke() {
    const index = base ? (sell === base.weth ? 4 : 10) : 1;
    const allowance = slot(executor, slot(from, index));
    await rpc('evm_setAccountStorageAt', sell, allowance, word('0x00'));
  }
  let signed;
  async function send(to, data, success = true, prepared) {
    let hash;
    if (prepared && prepare.wallet) {
      assert(success && !signed);
      const feeRecipient = p.stable ? (await call(pool, 'poolFees'))[0].toLowerCase() : null;
      const feeBalance = () => feeRecipient ? amount('latest', sell, 'balanceOf', feeRecipient) : 0n;
      const start = await feeBalance();
      const context = {pool: p, plan: binding.replay_plan, executor_sha256: prepare.executorHash,
        fee_recipient: feeRecipient, inputBudget: budget};
      signed = await submitSigned(prepare, rpc, reference.block, state, revoke, context);
      const end = await feeBalance();
      assert.equal(end - start, removedFee);
      if (feeRecipient) signed.settlement.fee_recipient_balance = {before: String(start), after: String(end)};
      assert.equal(signed.settlement.pool_fee, String(removedFee));
      assert.equal(signed.settlement.spent, String(dx));
      assert.equal(signed.settlement.received, String(dy));
      assert.equal(signed.settlement.unused_budget, String(unused));
      hash = signed.transaction_hash;
    } else {
      hash = await rpc('eth_sendTransaction', prepared ?? {from, to, data, gas: '0x1e8480'});
    }
    const receipt = await rpc('eth_getTransactionReceipt', hash);
    assert.equal(receipt.transactionHash, hash);
    assert.equal(receipt.status, success ? '0x1' : '0x0', 'unexpected status for ' + data.slice(0, 10));
    assert(BigInt(receipt.gasUsed) < 2000000n);
    if (prepared) {
      const mined = await rpc('eth_getTransactionByHash', hash);
      assert.equal(mined.input, data);
      for (const key of ['type', 'chainId', 'nonce', 'from', 'to', 'gas', 'maxFeePerGas',
        'maxPriorityFeePerGas', 'value', 'accessList']) assert.deepEqual(mined[key], prepared[key], key);
    }
    return receipt;
  }
  const write = (to, name, ...args) => send(to, token.encodeFunctionData(name, args));
  async function seed(address, owner, value) {
    if (!base) return write(address, 'seed', owner, value);
    if (address === base.usdc) assert(BigInt(value) <= maxUsdcBalance);
    const key = slot(owner, address === base.weth ? 3 : 9);
    await rpc('evm_setAccountStorageAt', address, key, word(ethers.utils.hexlify(value)));
  }
  const amount = async (height, ...args) => BigInt((await callAt(height, ...args))[0].toString());
  const state = async (height = 'latest') => {
    const balance = (to, who) => amount(height, to, 'balanceOf', who);
    const reserves = (await callAt(height, pool, 'getReserves')).slice(0, 2).map(n => BigInt(n.toString()));
    const poolIn = await balance(sell, pool), poolOut = await balance(buy, pool);
    assert.deepEqual(reserves, zero ? [poolIn, poolOut] : [poolOut, poolIn]);
    return {poolIn, poolOut, payer: await balance(sell, from), recipient: await balance(buy, recipient),
      allowance: await amount(height, sell, 'allowance', from, executor),
      heldIn: await balance(sell, executor), heldOut: await balance(buy, executor)};
  };
  const attempts = [];
  async function settle(name, data, success, prepared) {
    const before = await state();
    const nonce = async () => BigInt(await rpc('eth_getTransactionCount', from, 'latest'));
    const native = async () => BigInt(await rpc('eth_getBalance', from, 'latest'));
    const start = await native(), sequence = await nonce();
    const r = await send(executor, data, success, prepared);
    const after = await state();
    const fee = BigInt(r.gasUsed) * BigInt(r.effectiveGasPrice);
    assert.equal(start - await native(), fee);
    assert.equal(await nonce(), sequence + 1n);
    assert(fee > 0n);
    if (!success) {
      assert.deepEqual(after, before);
      assert.deepEqual(r.logs, []);
    } else {
      assert.deepEqual(after, {payer: before.payer - dx, recipient: before.recipient + dy,
        poolIn: before.poolIn + dx - removedFee, poolOut: before.poolOut - dy,
        allowance: preserve && before.allowance === maxAllowance ? maxAllowance : before.allowance - dx,
        heldIn: before.heldIn, heldOut: before.heldOut});
      assert(r.logs.some(log => log.address === pool));
      for (const [address, source, target, value] of [[sell, from, pool, dx], [buy, pool, recipient, dy]]) {
        const transfers = r.logs.filter(log => log.address === address && log.topics[0] === token.getEventTopic('Transfer'))
          .map(log => token.parseLog(log).args);
        assert.equal(transfers.filter(t => t.from.toLowerCase() === source && t.to.toLowerCase() === target &&
          BigInt(t.amount.toString()) === value).length, 1);
      }
    }
    attempts.push({name, status: r.status, hash: r.transactionHash, before, after, nonce: sequence,
      gas_used: BigInt(r.gasUsed), effective_gas_price: BigInt(r.effectiveGasPrice), fee_wei: fee});
  }
  try {
    const meta = p.v2 ?? p.stable;
    const oracle = prepare && ['evm:8453', 'evm:10'].includes(p.chain_key) ? await installOracle(rpc) : null;
    await restore(pool, meta.code_sha256);
    if (p.stable) {
      await restore(meta.implementation, meta.implementation_code_sha256);
      await restore(meta.factory, meta.factory_code_sha256);
    } else if (prepare) {
      await restore(meta.factory, meta.swap.factory_code_sha256);
    }
    await rpc('evm_setAccountBalance', from, '0x56bc75e2d63100000');
    await rpc('evm_setAccountCode', executor, '0x' + contracts.DirectV2Swap.evm.deployedBytecode.object);
    const tokenHashes = {};
    if (base) {
      for (const {address, code, storage} of base.accounts) {
        await rpc('evm_setAccountCode', address, code);
        for (const [key, value] of storage)
          await rpc('evm_setAccountStorageAt', address, word(key), word(value));
      }
    }
    for (const i of [0, 1]) {
      const address = p['token' + i];
      assert.equal((await call(pool, 'token' + i))[0].toLowerCase(), address);
      const raw = (p.stable ?? p.v2.swap)['raw_balance' + i];
      assert.equal(raw, p['reserve' + i]);
      if (base) {
        const account = base.accounts[i];
        assert.equal(address, account.address);
        tokenHashes[address] = digest(account.code);
        // Both pool balances are proven at H. Never replace them with the quote.
        assert.equal(await amount('latest', address, 'balanceOf', pool), BigInt(raw));
      } else {
        const code = '0x' + contracts.DirectLedger.evm.deployedBytecode.object;
        tokenHashes[address] = digest(code);
        await rpc('evm_setAccountCode', address, code);
        await seed(address, pool, raw);
      }
    }
    // The Base archive includes the recipient's existing USDC balance. Read
    // the initial ledger before funding the payer, then check the full delta.
    const holdings = walletFunding ? {recipient: 103n, heldIn: 107n, heldOut: 109n} : base ? {
      recipient: await amount('latest', buy, 'balanceOf', recipient),
      heldIn: await amount('latest', sell, 'balanceOf', executor),
      heldOut: await amount('latest', buy, 'balanceOf', executor),
    } : {recipient: 0n, heldIn: 0n, heldOut: 0n};
    if (walletFunding) {
      await seed(buy, recipient, holdings.recipient);
      await seed(sell, executor, holdings.heldIn);
      await seed(buy, executor, holdings.heldOut);
    }
    await seed(sell, from, payer);
    const preflight = expectedFunding => prepareSwap({...prepare, rpc, p, binding, reference, expectedFunding, dx, oracle, sell, preserve,
      capture: prepare.wallet ? value => { prepare.captured = value; } : undefined,
      tokenHashes});
    const unapproved = prepare ? await preflight({payer, allowance: 0n, blocker: 'EVM_APPROVAL_REQUIRED'}) : undefined;
    await settle('NO_ALLOWANCE', tx.data, false);
    let shortAllowance, shortBalance;
    if (walletFunding) {
      // Change actual approval through the token contract. Each observation
      // is short by one atom in only one field, with no RPC fault injection.
      await write(sell, 'approve', executor, dx - 1n);
      shortAllowance = await preflight({payer, allowance: dx - 1n, blocker: 'EVM_APPROVAL_REQUIRED'});
    }
    await write(sell, 'approve', executor, allowance);
    if (walletFunding) {
      await seed(sell, from, dx - 1n);
      shortBalance = await preflight({payer: dx - 1n, allowance, blocker: 'INSUFFICIENT_EVM_TOKEN_BALANCE'});
      await seed(sell, from, payer);
    }
    const {poolIn, poolOut, ...funded} = await state();
    assert.deepEqual(funded, {payer, allowance, ...holdings});
    assert.deepEqual((zero ? [poolIn, poolOut] : [poolOut, poolIn]).map(String), [p.reserve0, p.reserve1]);
    await settle('EXPIRED', encode(dx, dy, 0), false);
    await settle('POOL_BOUNDARY', exactIn ? encode(dx, dy + 1n, deadline) : encode(dx - 1n, dy, deadline), false);
    const ready = prepare ? await preflight({payer, allowance}) : undefined;
    await settle('BOUND_SWAP', tx.data, true, ready?.transaction);
    if (signed) assert.equal(signed.settled.execution_fee, String(attempts.at(-1).fee_wei));
    return {index, kind: row.request.kind, zero_for_one: zero, plan_hash: binding.plan_hash,
      signed, original_plan_hash: binding.original_plan_hash, original_binding_hash: binding.original_binding_hash,
      preflight: prepare ? {unapproved: unapproved.blocker, short_allowance: shortAllowance,
        short_balance: shortBalance, ...ready} : undefined,
      binding_hash: binding.binding_hash, calldata_sha256: digest(tx.data), amount_in: dx, amount_out: dy,
      input_budget: budget, unused_input_budget: unused, remaining_allowance: attempts.at(-1).after.allowance, attempts};
  } finally {
    await provider.disconnect();
  }
}

async function main([example, input, directory, output, binary, verifier]) {
  const funding = process.env.XONE_DIRECT_V2_FUNDING ?? 'budget';
  assert(['wallet', 'budget', 'preserve'].includes(funding), 'invalid XONE_DIRECT_V2_FUNDING');
  if (funding !== 'budget') assert(binary && verifier, 'wallet funding requires signed replay');
  const source = fs.readFileSync(path.join(root, 'dex-router/evm/DirectV2Swap.sol'), 'utf8');
  // Keep the executor's Solidity metadata identical across all funding modes.
  const contracts = compile(source + ledgerSource(false));
  const ledger = ledgerSource(funding === 'preserve');
  if (funding === 'preserve') {
    const alternate = compile(ledger).DirectLedger;
    assert.notEqual(alternate.evm.deployedBytecode.object, contracts.DirectLedger.evm.deployedBytecode.object);
    contracts.DirectLedger = alternate;
  }
  const executorHash = digest('0x' + contracts.DirectV2Swap.evm.deployedBytecode.object);
  const raw = fs.readFileSync(input), grid = JSON.parse(raw);
  const wallet = verifier ? ethers.Wallet.createRandom() : undefined;
  const override = wallet ? ['--replay-caller', wallet.address.toLowerCase()] : [];
  const bindings = JSON.parse(execFileSync(example, [input, directory, executor, executorHash, ...override], {encoding: 'utf8'}));
  assert.equal(bindings.length, 12);
  assert.equal(new Set(bindings.map(b => b.index)).size, 12);
  const pools = [];
  for (const id of ids) {
    const reportBytes = fs.readFileSync(path.join(directory, id, 'report.json'));
    const report = JSON.parse(reportBytes);
    assert.equal(report.id, id);
    const d = await prestate(id, report);
    // Construct the permission from the archived parser and proven runtime,
    // independently of the selected quote, derived pool and Rust binding.
    const archived = report.parser_baseline.body.pools;
    assert.equal(archived.length, 1);
    const poolId = archived[0].pool_id;
    const account = d.deployments.find(a => a.address.toLowerCase() === poolId);
    assert(account && account.code !== '0x');
    const prepare = binary ? {binary, input, executor, executorHash, wallet, verifier, funding,
      poolCodes: {[poolId]: digest(account.code)}} : null;
    const derived = grid.derived_snapshots.filter(item => item.archive_id === id);
    assert.equal(derived.length, 1);
    const {snapshot, original_snapshot_ref, pair_evidence, balance_evidence} = derived[0];
    assert.deepEqual(original_snapshot_ref, report.parser_baseline.body.reference);
    assert.deepEqual(snapshot.reference.block, original_snapshot_ref.block);
    assert.equal((pair_evidence ?? balance_evidence).report_sha256, sha(reportBytes));
    assert.equal(snapshot.pools.length, 1);
    const p = snapshot.pools[0];
    assert.equal(p.pool_id, poolId);
    assert.equal(p.chain_key, 'evm:' + d.chain_id);
    assert.equal(p.protocol, report.profile);
    assert.equal(p.token_behavior, 'standard');
    let base;
    if (id === 'base-aerodrome-v2') {
      assert.equal(d.expected_block_hash, '0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484');
      process.env.XONE_BASE_PRESTATE ??= path.join(root,
        'integration/test/source/deployment-catalog/evm-continuation-v2/anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json');
      const accounts = await verifiedTokenAccounts();
      base = {accounts, weth: accounts[0].address, usdc: accounts[1].address};
    }
    const rows = [];
    for (const binding of bindings) {
      const row = grid.rows[binding.index];
      if (row.archive_id !== id) continue;
      assert.equal(row.derived_snapshot, true);
      rows.push(await execute(contracts, d, p, snapshot.reference, row, binding, prepare && {...prepare}, base));
    }
    assert.equal(rows.length, 4, id);
    assert.equal(new Set(rows.map(r => r.kind + '/' + r.zero_for_one)).size, 4, id);
    pools.push({archive_id: id, archive_sha256: archiveSha256(id), report_sha256: sha(reportBytes),
      token_model: base ? 'ARCHIVED_BASE_WETH_USDC_CONTROLLED_FUNDING' : 'DIRECT_LEDGER',
      token_runtime_sha256: base && Object.fromEntries(base.accounts.map(a => [a.address, digest(a.code)])),
      block_hash: d.expected_block_hash, pool: p.pool_id, code_sha256: (p.stable ?? p.v2).code_sha256, rows});
  }
  const result = {scope: 'ISOLATED_GANACHE_ORIGINAL_PAIRS_ARCHIVED_BASE_TOKENS', public_submission: false, funding,
    signing: verifier ? {verifier_sha256: sha(fs.readFileSync(verifier)), temporary_caller: wallet.address.toLowerCase(),
      synthetic_jovian_deposit: true, raw_transaction_destination: 'IN_PROCESS_GANACHE_ONLY'} : undefined,
    preparation: binary ? {binary_sha256: sha(fs.readFileSync(binary)), synthetic_block_mapping: true,
      synthetic_genesis: true, op_fee_model: 'JOVIAN_IMPLEMENTATIONS_CONTROLLED_L1BLOCK',
      op_receipt_fees_verified: false, production_verified: false} : undefined,
    grid_sha256: sha(raw), executor_sha256: executorHash, source_sha256: sha(source), ledger_sha256: sha(ledger),
    ledger_runtime_sha256: digest('0x' + contracts.DirectLedger.evm.deployedBytecode.object), pools};
  fs.writeFileSync(output, JSON.stringify(result, (_, v) => typeof v === 'bigint' ? String(v) : v) + '\n', {flag: 'wx'});
  console.log(JSON.stringify({pools: pools.length, swaps: bindings.length, reverts: bindings.length * 3}));
}

main(process.argv.slice(2)).catch(err => {
  console.error(err.stack.slice(0, 1000));
  process.exitCode = 1;
});
