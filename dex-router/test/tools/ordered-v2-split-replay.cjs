// Offline differential replay with pinned original V2 artifacts and one atomic transaction.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const root = path.resolve(__dirname, '../..');
const hash = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
const src = fs.readFileSync(path.join(root, 'evm/OrderedV2Split.sol'), 'utf8');
function loadArtifacts(ref) {
  const pins = JSON.parse(fs.readFileSync(path.join(ref, 'source-pins.json'))).packages.flatMap(p => p.files);
  return name => {
    const file = `packages/${name}.json`, bytes = fs.readFileSync(path.join(ref, file));
    assert.equal(hash(bytes), pins.find(p => p.path === file).sha256);
    return JSON.parse(bytes);
  };
}

function isqrt(n) {
  if (n < 2n) return n;
  let current = 1n << BigInt(Math.ceil(n.toString(2).length / 2));
  for (;;) {
    const next = (current + n / current) / 2n;
    if (next >= current) return current;
    current = next;
  }
}

function curveSplitSeeds(pools, routes, amount, exactOut) {
  const curves = routes.map(route => {
    let a = 1n, b = 1n, c = 0n;
    const tokens = route.map(token => token.toLowerCase());
    for (let i = 1; i < tokens.length; i++) {
      const [from, to] = tokens.slice(i - 1, i + 1);
      const pool = pools.find(p => p.token0 === from && p.token1 === to || p.token1 === from && p.token0 === to);
      assert.ok(pool);
      const in0 = pool.token0 === from;
      const x = BigInt(in0 ? pool.reserve0 : pool.reserve1) * 1000n;
      const y = BigInt(in0 ? pool.reserve1 : pool.reserve0) * 997n;
      c = x * c + 997n * a;
      a *= y;
      b *= x;
    }
    return {a, b, c};
  });
  const [first, second] = curves;
  const best = first.a * second.b > second.a * first.b ? first : second;
  let low = 0n, high = 1n << 20n;
  const denominator = best.b * high;
  function weights(slope) {
    return curves.map(({a, b, c}) => {
      const root = isqrt(a * b * denominator / (best.a * slope));
      const x = root > b ? (root - b) / c : 0n;
      return exactOut ? a * x / (b + c * x) : x;
    });
  }
  while (high - low > 1n) {
    const mid = (low + high) / 2n;
    const [x, y] = weights(mid);
    if (x + y >= amount) low = mid;
    else high = mid;
  }
  return [low, high].filter(slope => slope > 0n).flatMap(slope => {
    const [x, y] = weights(slope);
    return x > 0n && y > 0n ? [amount * x / (x + y)] : [];
  });
}

// Use the same discrete candidates as the binding fixture. The original
// Router scores them and the mined executor transaction verifies the result.
async function bestSharedSplit(ethers, router, pools, routes, total, original, exactOut) {
  const amount = total.toBigInt();
  const parts = amount <= 128n ? amount : 32n;
  const candidates = new Set([original.toBigInt()]);
  if (amount > 128n) for (const seed of curveSplitSeeds(pools, routes, amount, exactOut)) candidates.add(seed);
  for (let i = 1n; i < parts; i++) candidates.add(amount * i / parts);
  let selected = original, best;
  for (const first of candidates) {
    if (first <= 0n || first >= amount) continue;
    const amounts = [first, amount - first];
    const quotes = await Promise.all(routes.map((route, i) => exactOut
      ? router.getAmountsIn(amounts[i], route)
      : router.getAmountsOut(amounts[i], route)));
    const [a, b] = quotes.map(values => exactOut ? values[0] : values.at(-1));
    if (a.isZero() || b.isZero()) continue;
    const score = a.add(b);
    if (best === undefined || (exactOut ? score.lt(best) : score.gt(best))) {
      best = score;
      selected = ethers.BigNumber.from(first);
    }
  }
  return selected;
}

// The DAG fixture has one split between two common edges. A branch-local
// gain may round away at the final shared edge. Score complete transfers
// through the original Router, including that edge in either direction.
async function bestDagSplit(ethers, router, pools, routes, common, total, original, exactOut) {
  const amount = total.toBigInt();
  const quote = async (quantity, path) => exactOut
    ? (await router.getAmountsIn(quantity, path))[0].toBigInt()
    : (await router.getAmountsOut(quantity, path)).at(-1).toBigInt();
  async function score(first) {
    const [a, b] = await Promise.all([
      quote(first, routes[0]), quote(amount - first, routes[1])
    ]);
    return quote(a + b, common);
  }
  const improves = (value, best) => exactOut ? value < best : value > best;
  let selected = original.toBigInt();
  let best = await score(selected);
  const seed = (await bestSharedSplit(ethers, router, pools, routes, total, original, exactOut)).toBigInt();
  if (seed !== selected) {
    const value = await score(seed);
    if (improves(value, best)) {
      best = value;
      selected = seed;
    }
  }

  // Within a fixed settlement the first share uniquely determines both
  // branches. A strict gain also changes the common edge's settled weight,
  // so proposals from a previous center no longer have the same weights.
  const visited = new Set([selected]);
  const steps = [];
  let remaining = 32;
  for (let round = 0; remaining > 0; round++) {
    const center = selected;
    let active = false;
    for (const side of [0, 1]) {
      const available = (side === 0 ? center : amount - center) - 1n;
      if (available === 0n) continue;
      const step = round === 0 ? 1n : (steps[side] ?? (available / 2n || 1n));
      const delta = step > available ? available : step;
      if (round > 0) {
        steps[side] = delta;
        active ||= delta > 1n;
      }
      const proposal = side === 0 ? center - delta : center + delta;
      if (visited.has(proposal)) continue;
      visited.add(proposal);
      const value = await score(proposal);
      if (improves(value, best)) {
        selected = proposal;
        best = value;
      }
      if (--remaining === 0) break;
    }
    if (selected !== center) visited.clear();
    if (round === 0) continue;
    if (!active && selected === center) break;
    const divisor = selected === center ? 4n : 2n;
    for (const side of [0, 1]) {
      if (steps[side] !== undefined) steps[side] = steps[side] / divisor || 1n;
    }
  }
  return ethers.BigNumber.from(selected);
}

async function replay({ethers, solc, ref, replayGrid}, transport, captureBank, wrapped, shared, sharedExactOut, compareShared, sharedPrefix, sharedDag, opRouteComparison, gridMode) {
  const original = loadArtifacts(ref);
  assert.equal(solc.version(), '0.8.26+commit.8a97fa7a.Emscripten.clang');
  const sources = {'OrderedV2Split.sol': {content: src}};
  const contract = sharedDag ? 'SharedV2Dag' : sharedPrefix ? 'SharedV2Prefix' : shared ? 'SharedV2Suffix' : 'OrderedV2Split';
  if (contract !== 'OrderedV2Split') {
    sources[`${contract}.sol`] = {content: fs.readFileSync(path.join(root, `evm/${contract}.sol`), 'utf8')};
  }
  const build = JSON.parse(solc.compile(JSON.stringify({language:'Solidity', sources,
    settings:{optimizer:{enabled:true,runs:200},viaIR:true,evmVersion:'shanghai',outputSelection:{'*':{'*':['abi','evm.bytecode.object']}}}})));
  assert.deepEqual((build.errors || []).filter(e => e.severity === 'error'), []);
  const provider = new ethers.providers.Web3Provider(transport);
  provider.pollingInterval = 15;
  const signer = provider.getSigner(0), caller = await signer.getAddress(), recipient = await provider.getSigner(1).getAddress();
  const deploy = async (art, ...args) => (await new ethers.ContractFactory(art.abi, art.evm.bytecode.object, signer).deploy(...args)).deployed();
  const factory = await deploy(original('core/build/UniswapV2Factory'), caller);
  const weth = await deploy(original('periphery/build/WETH9'));
  const router = await deploy(original('periphery/build/UniswapV2Router02'), factory.address, weth.address);
  const batch = await deploy(build.contracts[`${contract}.sol`][contract], router.address);
  const ordered = compareShared
    ? await deploy(build.contracts['OrderedV2Split.sol'].OrderedV2Split, router.address)
    : null;
  const token = original('periphery/build/ERC20'), pair = original('core/build/UniswapV2Pair');
  const unit = ethers.utils.parseEther, max = ethers.constants.MaxUint256;
  const mined = async tx => (await tx).wait();
  const tokens = [], pairs = [];
  if (wrapped) {
    await mined(weth.deposit({value: unit('20500')}));
    tokens.push(weth);
  }
  const tokenCount = sharedDag ? 5 : 4;
  for (let i=tokens.length; i<tokenCount; i++) tokens.push(await deploy(token, unit('10000000')));
  const pairsToDeploy = sharedDag ? [[0,1],[1,2],[2,3],[1,3],[3,4]] : [[0,1],[1,2],[0,2],[2,3]];
  for (const [i,j] of pairsToDeploy) {
    await mined(factory.createPair(tokens[i].address,tokens[j].address));
    const p = new ethers.Contract(await factory.getPair(tokens[i].address,tokens[j].address),pair.abi,signer);
    for (const t of [tokens[i],tokens[j]]) {
      const reserve = opRouteComparison && i === 0 && j === 2 && t === tokens[2] ? '9960' : '10000';
      await mined(t.transfer(p.address,unit(reserve)));
    }
    await mined(p.mint(caller)); pairs.push(p);
  }
  const [sell, buy] = sharedPrefix ? [tokens[3], tokens[0]] : [tokens[0], tokens.at(-1)];
  await mined(sell.approve(router.address,max));
  const approval=await mined(sell.approve(batch.address,max));
  if (gridMode) await mined(buy.approve(batch.address, max));
  if (gridMode === '--ordered-fee-grid') await mined(buy.approve(router.address, max));
  if (ordered) await mined(sell.approve(ordered.address, max));
  if (shared || sharedPrefix) {
    await mined(tokens[2].approve(router.address, max));
    await mined(tokens[2].transfer(batch.address, 23));
    await mined(sell.transfer(batch.address, 17));
  }
  if (sharedDag) {
    for (const [i, token] of tokens.entries()) {
      await mined(token.approve(router.address, max));
      await mined(token.transfer(batch.address, 17 + i));
    }
  }
  const state = async () => ({balances:await Promise.all([sell.balanceOf(caller),buy.balanceOf(recipient),
    sell.balanceOf(batch.address),sell.allowance(batch.address,router.address)].map(async n => String(await n))),
    reserves:await Promise.all(pairs.map(async p => (await p.getReserves()).slice(0,2).map(String)))});
  let snap = await provider.send('evm_snapshot',[]);
  async function restore() {
    assert.equal(await provider.send('evm_revert',[snap]),true); snap=await provider.send('evm_snapshot',[]);
  }
  const base=await provider.getBlock('latest'), deadline=base.timestamp+3600;
  const lower = a => a.toLowerCase();
  const runtime = async a => hash(Buffer.from((await provider.getCode(a,base.number)).slice(2),'hex'));
  const at = {blockTag:base.number};
  const factoryHash = await runtime(factory.address);
  const pools = await Promise.all(pairs.map(async p => {
    const [t0,t1,r,c0,c1] = await Promise.all([p.token0(at),p.token1(at),p.getReserves(at),p.price0CumulativeLast(at),p.price1CumulativeLast(at)]);
    const balance = async addr => String(await new ethers.Contract(addr,token.abi,provider).balanceOf(p.address,at));
    return {chain_key:'evm:1337',pool_id:lower(p.address),protocol:'uniswap-v2-complete',adapter_version:'uniswap-v2/core-1.0.1-full-swap-1',token0:lower(t0),token1:lower(t1),reserve0:String(r[0]),reserve1:String(r[1]),fee_numerator:3,fee_denominator:1000,token_behavior:'standard',v2:{factory:lower(factory.address),code_sha256:await runtime(p.address),swap:{raw_balance0:await balance(t0),raw_balance1:await balance(t1),block_timestamp_last:Number(r[2]),price0_cumulative_last:String(c0),price1_cumulative_last:String(c1),unlocked:BigInt(await provider.getStorageAt(p.address,12,base.number))===1n,factory_code_sha256:factoryHash,bank_block_number:base.number,bank_block_hash:base.hash,bank_unix_timestamp:base.timestamp}}};
  }));
  const binding = {pools,block:{chain_key:'evm:1337',number_or_slot:base.number,hash:base.hash,parent_hash:base.parentHash,timestamp_ms:base.timestamp*1000},
    executor:{target:lower(batch.address),code_sha256:await runtime(batch.address),router:{target:lower(router.address),code_sha256:await runtime(router.address),factory:lower(factory.address),factory_code_sha256:factoryHash,adapter_version:'uniswap-v2-router02/1.1.0-beta.0'}},
    caller:lower(caller),recipient:lower(recipient)};
  if (gridMode) {
    binding.tokens = tokens.map(t => lower(t.address));
    return replayGrid(gridMode, {
      binding, tokens, pairs, provider, signer, batch, router, restore,
      output: process.argv[2],
    });
  }
  binding.deadlineMs = deadline * 1000;
  binding.cases = [];
  if (ordered) binding.orderedExecutor = {...binding.executor,
    target:lower(ordered.address), code_sha256:await runtime(ordered.address)};
  const bank = captureBank ? await splitBank(ethers, provider,base,{
    caller,recipient,batch,router,factory,weth,tokens,pairs,shared:shared || sharedPrefix || sharedDag,ordered
  }) : null;
  if (opRouteComparison) {
    const amount = unit('0.01');
    const direct = [tokens[0].address, tokens[2].address];
    const twoHops = [tokens[0].address, tokens[1].address, tokens[2].address];
    const references = [];
    for (const exactOut of [false, true]) {
      for (const route of [direct, twoHops]) {
        await restore();
        const [input, output] = exactOut
          ? [(await router.getAmountsIn(amount, route, at))[0], amount]
          : [amount, (await router.getAmountsOut(amount, route, at)).at(-1)];
        const inputBefore = await tokens[0].balanceOf(caller, at);
        const outputBefore = await tokens[2].balanceOf(recipient, at);
        const fees = {gasLimit: 7_000_000, gasPrice: 2_000_000_000};
        const receipt = await mined(exactOut
          ? router.swapTokensForExactTokens(output, input, route, recipient, deadline, fees)
          : router.swapExactTokensForTokens(input, output, route, recipient, deadline, fees));
        assert.equal(inputBefore.sub(await tokens[0].balanceOf(caller)).toString(), input.toString());
        assert.equal((await tokens[2].balanceOf(recipient)).sub(outputBefore).toString(), output.toString());
        await bank.record(receipt);
        references.push({exactOut, path:route.map(lower), input:input.toString(), output:output.toString()});
      }
    }
    assert.ok(BigInt(references[1].output) > BigInt(references[0].output));
    assert.ok(BigInt(references[3].input) < BigInt(references[2].input));
    return {authority:'LOCAL_ORIGINAL_ROUTER_ROUTE_COMPARISON', binding, executionBank:bank.result,
      references, amount:amount.toString()};
  }
  if (sharedDag) {
    const address = i => tokens[i].address;
    const callerBalances = () => Promise.all(tokens.map(async token => String(await token.balanceOf(caller))));
    const executorBalances = () => Promise.all(tokens.map(async token => String(await token.balanceOf(batch.address))));
    const gas = {gasLimit: 3000000, maxFeePerGas: 2000000000, maxPriorityFeePerGas: 100000000};
    for (const exactOut of [false, true]) {
      const opening = await state();
      const callerOpening = await callerBalances();
      const executorOpening = await executorBalances();
      const requested = unit('180');
      const legs = [
        {amount: unit('110'), tokens: [0, 1, 2, 3, 4].map(address)},
        {amount: unit('70'), tokens: [0, 1, 3, 4].map(address)}
      ];
      const steps = [];
      async function swap(edge, amount, terminal = false) {
        const route = pairsToDeploy[edge].map(address);
        const to = terminal ? recipient : caller;
        const [input, output] = exactOut
          ? [(await router.getAmountsIn(amount, route))[0], amount]
          : [amount, (await router.getAmountsOut(amount, route))[1]];
        await mined(exactOut ? router.swapTokensForExactTokens(output, input, route, to, deadline, gas)
          : router.swapExactTokensForTokens(input, output, route, to, deadline, gas));
        steps.push({edge, route, input, output});
        return output;
      }
      const required = async (edge, output) => (await router.getAmountsIn(output, pairsToDeploy[edge].map(address)))[0];
      const longBranch = [1, 2, 3].map(address);
      const directBranch = [1, 3].map(address);
      const common = pairsToDeploy[exactOut ? 0 : 4].map(address);
      const bestSplit = amount => bestDagSplit(ethers, router, pools, [longBranch, directBranch], common,
        amount, amount.mul(legs[0].amount).div(requested), exactOut);
      if (exactOut) {
        const join = await required(4, requested);
        const long = await bestSplit(join);
        const direct = join.sub(long);
        const middle = await required(2, long);
        const fork = (await required(1, middle)).add(await required(3, direct));
        await swap(0, fork);
        await swap(1, middle);
        await swap(3, direct);
        await swap(2, long);
        await swap(4, requested, true);
      } else {
        const fork = await swap(0, requested);
        const long = await bestSplit(fork);
        const middle = await swap(1, long);
        const direct = await swap(3, fork.sub(long));
        const joined = (await swap(2, middle)).add(direct);
        await swap(4, joined, true);
      }
      const expected = await state();
      assert.deepEqual((await callerBalances()).slice(1), callerOpening.slice(1));
      const input = steps[0].input;
      const output = steps.at(-1).output;
      const cap = exactOut ? input.mul(10050).add(9999).div(10000) : input;
      await restore();
      const entries = steps.map(({route, input, output, edge}) => [...route, input, !exactOut && edge === 4 ? 0 : output]);
      const execute = (budget, limit, orderedSteps) =>
        batch.execute(exactOut, recipient, sell.address, buy.address, budget, limit, deadline, orderedSteps, gas);
      const receipt = await mined(execute(cap, output, entries));
      assert.deepEqual(await state(), expected);
      assert.deepEqual(await executorBalances(), executorOpening);
      const swaps = receipt.logs.filter(log => log.topics[0] === pairs[0].interface.getEventTopic('Swap'));
      assert.deepEqual(swaps.map(log => log.address), steps.map(({edge}) => pairs[edge].address));
      if (bank) await bank.record(receipt);
      binding.cases.push({exactOut, input: String(input), output: String(output), budget: String(cap), dag:true,
        legs: legs.map(leg => ({amount: String(leg.amount), tokens: leg.tokens.map(lower)})),
        poolOrder: swaps.map(log => lower(log.address)), gasUsed: String(receipt.gasUsed),
        data: (await provider.getTransaction(receipt.transactionHash)).data});
      await restore();
      for (const [budget, limit, orderedSteps] of [
        [input.sub(1), output, entries],
        [cap, output.add(1), entries],
        [cap, output, [entries[1], entries[0], ...entries.slice(2)]],
        [cap, output, [...entries, entries[4]]]
      ]) {
        const failure = await execute(budget, limit, orderedSteps);
        await assert.rejects(failure.wait(), error => error.receipt?.status === 0 && error.receipt.logs.length === 0);
        if (bank) await bank.record(await provider.getTransactionReceipt(failure.hash));
        assert.deepEqual(await state(), opening);
        assert.deepEqual(await executorBalances(), executorOpening);
        await restore();
      }
    }
    return {authority: 'LOCAL_ORIGINAL_ROUTER_DIFFERENTIAL', compiler: solc.version(), binding, executionBank: bank?.result};
  }
  if (sharedPrefix) {
    const fork = tokens[2];
    const prefix = [sell.address, fork.address];
    const balances = async () => Promise.all([
      fork.balanceOf(caller), fork.balanceOf(batch.address), fork.allowance(batch.address, router.address)
    ].map(async n => String(await n)));
    const gas = {gasLimit: 3000000};
    const swap = (exactOut, amount, route, to) => exactOut
      ? router.swapTokensForExactTokens(amount, max, route, to, deadline, gas)
      : router.swapExactTokensForTokens(amount, 0, route, to, deadline, gas);
    for (const exactOut of [false, true]) for (const reverse of [false, true]) {
      const paths = [[fork.address, tokens[1].address, buy.address], [fork.address, buy.address]];
      const amounts = [unit('110'), unit('70')];
      if (reverse) {
        paths.reverse();
        amounts.reverse();
      }
      const requested = unit('180');
      const before = await state();
      const forkBefore = await balances();
      assert.deepEqual(forkBefore.slice(1), ['23', '0']);
      let intermediate;
      let branches;
      if (exactOut) {
        const first = await bestSharedSplit(ethers, router, pools, paths, requested, amounts[0], exactOut);
        const targets = [first, requested.sub(first)];
        branches = await Promise.all(paths.map(async (route, i) => [
          (await router.getAmountsIn(targets[i], route))[0], targets[i], route
        ]));
        intermediate = branches[0][0].add(branches[1][0]);
      } else {
        intermediate = (await router.getAmountsOut(requested, prefix)).at(-1);
        const first = await bestSharedSplit(ethers, router, pools, paths, intermediate,
          intermediate.mul(amounts[0]).div(requested), exactOut);
        branches = [[first, 0, paths[0]], [intermediate.sub(first), 0, paths[1]]];
      }
      await mined(swap(exactOut, exactOut ? intermediate : requested, prefix, caller));
      for (const [input, output, route] of branches) {
        await mined(swap(exactOut, exactOut ? output : input, route, recipient));
      }
      const expected = await state();
      assert.deepEqual(await balances(), forkBefore);
      const input = ethers.BigNumber.from(before.balances[0]).sub(expected.balances[0]);
      const output = ethers.BigNumber.from(expected.balances[1]).sub(before.balances[1]);
      assert.equal(String(exactOut ? output : input), String(requested));
      await restore();

      const cap = exactOut ? input.mul(10050).add(9999).div(10000) : input;
      const fees = { ...gas, maxFeePerGas: 2000000000, maxPriorityFeePerGas: 100000000 };
      const execute = (budget, minimum, legs = branches) =>
        batch.execute(exactOut, recipient, budget, minimum, deadline, legs, prefix, fees);
      const receipt = await mined(execute(cap, output));
      assert.deepEqual(await state(), expected);
      assert.deepEqual(await balances(), forkBefore);
      const swaps = receipt.logs.filter(log => log.topics[0] === pairs[0].interface.getEventTopic('Swap'));
      const order = reverse ? [3, 2, 1, 0] : [3, 1, 0, 2];
      assert.deepEqual(swaps.map(log => log.address), order.map(i => pairs[i].address));
      if (bank) await bank.record(receipt);
      binding.cases.push({exactOut, reverse, input: String(input), output: String(output),
        budget: String(cap), intermediate: String(intermediate), prefix: prefix.map(lower),
        legs: paths.map((route, i) => ({amount: String(amounts[i]), tokens: [sell.address, ...route].map(lower)})),
        branches: branches.map(([n, out, route]) => ({input: String(n), output: String(out), tokens: route.map(lower)})),
        poolOrder: swaps.map(log => lower(log.address)), gasUsed: String(receipt.gasUsed),
        data: (await provider.getTransaction(receipt.transactionHash)).data});
      await restore();

      const incorrectBranches = [branches[0], [branches[1][0].add(1), ...branches[1].slice(1)]];
      // Preserve the prefix amount in ExactOut so the branch input check is exercised.
      if (exactOut) incorrectBranches[0] = [branches[0][0].sub(1), ...branches[0].slice(1)];
      for (const [budget, minimum, legs] of [
        [input.sub(1), output], [cap, output.add(1)], [cap, output, incorrectBranches]
      ]) {
        const failure = await execute(budget, minimum, legs);
        await assert.rejects(failure.wait(), e => e.receipt?.status === 0 && e.receipt.logs.length === 0);
        if (bank) await bank.record(await provider.getTransactionReceipt(failure.hash));
        assert.deepEqual(await state(), before);
        assert.deepEqual(await balances(), forkBefore);
        await restore();
      }
    }
    return {authority: 'LOCAL_ORIGINAL_ROUTER_DIFFERENTIAL', compiler: solc.version(), binding, executionBank: bank?.result};
  }
  if (shared) {
    const join = tokens[2];
    const suffix = [join.address, buy.address];
    const balances = async () => Promise.all([
      join.balanceOf(caller), join.balanceOf(batch.address), join.allowance(batch.address, router.address)
    ].map(async n => String(await n)));
    const originalSwap = (amount, route, to) => sharedExactOut
      ? router.swapTokensForExactTokens(amount, max, route, to, deadline, {gasLimit: 3000000})
      : router.swapExactTokensForTokens(amount, 0, route, to, deadline, {gasLimit: 3000000});
    for (const reverse of [false, true]) {
      const legs = [
        [unit('110'), tokens.slice(0, 3).map(t => t.address)],
        [unit('70'), [sell.address, join.address]]
      ];
      if (reverse) legs.reverse();
      const requested = unit('180');
      const branchTotal = sharedExactOut ? (await router.getAmountsIn(requested, suffix))[0] : requested;
      const first = await bestSharedSplit(ethers, router, pools, legs.map(([, route]) => route), branchTotal,
        branchTotal.mul(legs[0][0]).div(requested), sharedExactOut);
      const prefixes = [[first, legs[0][1]], [branchTotal.sub(first), legs[1][1]]];
      const before = await state();
      const joinBefore = await balances();
      for (const [amount, route] of prefixes) await mined(originalSwap(amount, route, caller));
      const joined = (await join.balanceOf(caller)).sub(joinBefore[0]);
      await mined(originalSwap(sharedExactOut ? requested : joined, suffix, recipient));
      const expected = await state();
      const output = ethers.BigNumber.from(expected.balances[1]).sub(before.balances[1]);
      assert.deepEqual(await balances(), joinBefore);
      const input = ethers.BigNumber.from(before.balances[0]).sub(expected.balances[0]);
      assert.equal(String(sharedExactOut ? output : input), String(requested));
      await restore();

      const method = sharedExactOut ? 'executeExactOut' : 'executeExactIn';
      const budget = sharedExactOut ? input.mul(10050).add(9999).div(10000) : input;
      const execute = (cap, limit, expiry = deadline) =>
        batch[method](recipient, cap, limit, expiry, prefixes, suffix,
          {gasLimit: 3000000, maxFeePerGas: 2000000000, maxPriorityFeePerGas: 100000000});
      const receipt = await mined(execute(budget, output));
      assert.deepEqual(await state(), expected);
      assert.deepEqual(await balances(), joinBefore);
      const swaps = receipt.logs.filter(l => l.topics[0] === pairs[0].interface.getEventTopic('Swap')).map(l => l.address);
      assert.deepEqual(swaps, (reverse ? [2, 0, 1, 3] : [0, 1, 2, 3]).map(i => pairs[i].address));
      if (bank) await bank.record(receipt);
      binding.cases.push({
        exactOut: sharedExactOut, reverse, input: String(input), output: String(output),
        budget: String(budget), joined: String(joined),
        legs: legs.map(([n, route]) => ({amount: String(n), tokens: [...route, buy.address].map(lower)})),
        poolOrder: swaps.map(lower), data: (await provider.getTransaction(receipt.transactionHash)).data,
        gasUsed: String(receipt.gasUsed)
      });
      await restore();
      const failures = [
        [budget, output.add(1), deadline],
        [input.sub(1), output, deadline],
        [budget, output, base.timestamp]
      ];
      if (!sharedExactOut) failures.push([input.add(1), output, deadline]);
      for (const [cap, minimum, expiry] of failures) {
        const failure = await execute(cap, minimum, expiry);
        await assert.rejects(failure.wait(), e => e.receipt?.status === 0 && e.receipt.logs.length === 0);
        assert.deepEqual(await state(), before);
        assert.deepEqual(await balances(), joinBefore);
        await restore();
      }
    }
    return {authority: 'LOCAL_ORIGINAL_ROUTER_DIFFERENTIAL', compiler: solc.version(), binding, executionBank: bank?.result};
  }
  const cases=[];
  for (const exactOut of [false,true]) for (const reverse of [false,true]) {
    const legs = [[unit('110'),[0,1,2,3]],[unit('70'),[0,2,3]]].map(([amount,ids]) => [amount,ids.map(i=>tokens[i].address)]);
    if (reverse) legs.reverse();
    const before = await state();
    const quote = async ([amount,route]) => exactOut ? (await router.getAmountsIn(amount,route))[0] : (await router.getAmountsOut(amount,route)).at(-1);
    const staleSecond = await quote(legs[1]);
    let orderedSecond;
    for (const [i,leg] of legs.entries()) {
      if (i===1) orderedSecond=await quote(leg);
      const [n,route]=leg;
      const gas = {gasLimit:3000000};
      await mined(exactOut ? router.swapTokensForExactTokens(n,max,route,recipient,deadline,gas) : router.swapExactTokensForTokens(n,0,route,recipient,deadline,gas));
    }
    assert.notEqual(String(orderedSecond),String(staleSecond));
    const expected=await state();
    const input=BigInt(before.balances[0])-BigInt(expected.balances[0]);
    const output=BigInt(expected.balances[1])-BigInt(before.balances[1]);
    assert.equal(exactOut?output:input,BigInt(unit('180')));
    await restore();
    const fees = captureBank ? {maxFeePerGas:2000000000,maxPriorityFeePerGas:100000000} : {};
    const execute = (cap,min) => batch.execute(exactOut,recipient,cap,min,deadline,legs,{gasLimit:3000000,...fees});
    const receipt=await mined(execute(exactOut?input+123n:input,output));
    assert.deepEqual(await state(), expected);
    const swaps=receipt.logs.filter(l=>l.topics[0]===pairs[0].interface.getEventTopic('Swap')).map(l=>l.address);
    const order = reverse ? [2,3,0,1,3] : [0,1,3,2,3];
    assert.deepEqual(swaps,order.map(i=>pairs[i].address));
    if (bank) await bank.record(receipt);
    const tx = await provider.getTransaction(receipt.transactionHash);
    binding.cases.push({exactOut,input:String(input),output:String(output),budget:String(exactOut?input+123n:input),
      legs:legs.map(([n,route])=>({amount:String(n),tokens:route.map(lower)})),poolOrder:swaps.map(lower),data:tx.data});
    assert.equal(expected.balances[2],'0'); assert.equal(expected.balances[3],'0');
    await restore();
    // Fail after at least one successful leg; no pair or token state may escape.
    const failure = await execute(exactOut?input-1n:input,exactOut?output:output+1n);
    await assert.rejects(failure.wait(), e => e.receipt?.status===0 && e.receipt.logs.length===0);
    if (bank) await bank.record(await provider.getTransactionReceipt(failure.hash));
    assert.deepEqual(await state(),before);
    cases.push({kind:exactOut?'EXACT_OUT':'EXACT_IN',reverse,input:String(input),output:String(output),
      tx:receipt.transactionHash,gasUsed:String(receipt.gasUsed),effectiveGasPrice:String(receipt.effectiveGasPrice),
      nativeExecutionFee:String(receipt.gasUsed.mul(receipt.effectiveGasPrice)),failedTx:failure.hash,
      sharedPool: pairs[3].address,staleSecond:String(staleSecond),orderedSecond:String(orderedSecond)});
    await restore();
  }
  if (wrapped) {
    for (const [name, allowance, direct] of [['wrapReplay', null], ['wrapApprovalReplay', 0], ['wrapResetApprovalReplay', 1], ['wrapRouterApprovalReplay', 0, true], ['wrapRouterResetReplay', 1, true]]) {
      const snapshot = await provider.send('evm_snapshot', []);
      bank.result[name] = await captureWrap(allowance, direct);
      assert.equal(await provider.send('evm_revert', [snapshot]), true);
    }
  } else if (bank) {
    const fees = {gasLimit:3000000,maxFeePerGas:2000000000,maxPriorityFeePerGas:100000000};
    // Both allowance policies start from the same pre-swap pool state.
    const baseSnapshot = await provider.send('evm_snapshot', []);
    async function approvalReplay(initialAllowance) {
      await mined(sell.approve(batch.address, initialAllowance, fees));
      const anchor = await provider.getBlock('latest');
      const sequential = await splitBank(ethers, provider, anchor, {caller, recipient, batch, router, factory, weth, tokens, pairs});
      const start = await provider.send('evm_snapshot', []);
      sequential.result.sequences = [];
      for (const index of [0, 2]) {
        const c = binding.cases[index];
        const input = ethers.BigNumber.from(c.input);
        assert.equal(String(await sell.allowance(caller, batch.address)), String(initialAllowance));
        let parent = anchor;
        async function record(tx) {
          const receipt = await mined(tx);
          assert.equal(receipt.status, 1);
          await sequential.record(receipt, parent);
          parent = await provider.getBlock(receipt.blockHash);
        }
        if (initialAllowance > 0) {
          assert.ok(input.gt(initialAllowance));
          await record(sell.approve(batch.address, 0, fees));
          assert.equal(String(await sell.allowance(caller, batch.address)), '0');
        }
        await record(sell.approve(batch.address, input, fees));
        assert.equal(String(await sell.allowance(caller, batch.address)), c.input);
        const legs = c.legs.map(l => [l.amount, l.tokens]);
        await record(batch.execute(c.exactOut, recipient, c.budget, c.output, deadline, legs, fees));
        assert.equal(String(await sell.allowance(caller, batch.address)), '0');
        sequential.result.sequences.push({caseIndex: index, runs: sequential.result.runs.splice(0)});
        if (index === 0) assert.equal(await provider.send('evm_revert', [start]), true);
      }
      return sequential.result;
    }
    bank.result.approvalReplay = await approvalReplay(0);
    assert.equal(await provider.send('evm_revert', [baseSnapshot]), true);
    bank.result.resetApprovalReplay = await approvalReplay(1);
  }
  async function captureWrap(initialAllowance, direct = false) {
    const spender = direct ? router.address : batch.address;
    // Leave a positive residual. Wrap only the shortfall to the bound swap input.
    const openingTokens = ethers.BigNumber.from(1);
    await mined(weth.transfer(recipient, (await weth.balanceOf(caller)).sub(openingTokens)));
    if (initialAllowance !== null) await mined(weth.approve(spender, initialAllowance));
    const anchor = await provider.getBlock('latest');
    const captured = await splitBank(ethers, provider, anchor, {caller,recipient,batch,router,factory,weth,tokens,pairs});
    const snapshot = await provider.send('evm_snapshot', []);
    const fees = {gasLimit: 3000000, maxFeePerGas: 2000000000, maxPriorityFeePerGas: 100000000};
    captured.result.sequences = [];
    for (const caseIndex of [0, 2]) {
      const c = binding.cases[caseIndex];
      const route = c.legs[0].tokens;
      const required = direct && c.exactOut ? (await router.getAmountsIn(c.output, route))[0] : ethers.BigNumber.from(c.input);
      const output = direct && !c.exactOut ? (await router.getAmountsOut(required, route)).at(-1) : ethers.BigNumber.from(c.output);
      const buyBefore = await buy.balanceOf(recipient);
      assert.equal(String(await weth.balanceOf(caller)), String(openingTokens));
      const principal = required.sub(openingTokens);
      const before = await provider.getBalance(caller);
      let parent = anchor;
      let totalFee = ethers.BigNumber.from(0);
      async function record(tx) {
        const receipt = await mined(tx);
        assert.equal(receipt.status, 1);
        await captured.record(receipt, parent);
        parent = await provider.getBlock(receipt.blockHash);
        totalFee = totalFee.add(receipt.gasUsed.mul(receipt.effectiveGasPrice));
      }
      await record(weth.deposit({...fees, value: principal}));
      assert.equal(String(await weth.balanceOf(caller)), String(required));
      if (initialAllowance !== null) {
        assert.equal(String(await weth.allowance(caller, spender)), String(initialAllowance));
        if (initialAllowance > 0) {
          await record(weth.approve(spender, 0, fees));
          assert.equal(String(await weth.allowance(caller, spender)), '0');
        }
        await record(weth.approve(spender, required, fees));
        assert.equal(String(await weth.allowance(caller, spender)), String(required));
      }
      if (direct) {
        await record(c.exactOut ? router.swapTokensForExactTokens(output, required.add(123), route, recipient, deadline, fees)
          : router.swapExactTokensForTokens(required, output, route, recipient, deadline, fees));
      } else await record(batch.execute(c.exactOut, recipient, c.budget, c.output, deadline,
        c.legs.map(l => [l.amount,l.tokens]), fees));
      if (initialAllowance !== null) assert.equal(String(await weth.allowance(caller, spender)), '0');
      assert.equal(String(await weth.balanceOf(caller)), '0');
      assert.equal(String(before.sub(await provider.getBalance(caller))), String(principal.add(totalFee)));
      assert.equal(String((await buy.balanceOf(recipient)).sub(buyBefore)), String(output));
      captured.result.sequences.push({caseIndex, ...(direct ? {routerInput:String(required), routerOutput:String(output)} : {}), principal: String(principal), openingTokens: String(openingTokens), runs: captured.result.runs.splice(0)});
      if (caseIndex === 0) assert.equal(await provider.send('evm_revert', [snapshot]), true);
    }
    return captured.result;
  }
  return {authority:'LOCAL_ORIGINAL_ROUTER_DIFFERENTIAL',bankHash:base.hash,sourceSha256:hash(src),compiler:solc.version(),
    runtimeSha256:hash(Buffer.from((await provider.getCode(batch.address)).slice(2),'hex')),priorApprovalGas:String(approval.gasUsed),
    normalQuoteConnected:false,completeNetCost:false,cases,binding,executionBank:bank?.result};
}

async function splitBank(ethers, provider,base,{caller,recipient,batch,router,factory,weth,tokens,pairs,shared,ordered}) {
  const lower = a => a.toLowerCase();
  const addr = v => lower(v.address ?? v);
  const word = n => ethers.utils.hexZeroPad(n === '0x' ? '0x00' : ethers.BigNumber.from(n).toHexString(),32);
  const mapping = (key,slot) => ethers.utils.keccak256(ethers.utils.defaultAbiCoder.encode(['address','bytes32'],[addr(key),word(slot)]));
  const slots = new Map([caller,recipient,batch,router,factory,weth,base.miner,...tokens,...pairs].map(x=>[addr(x),new Set()]));
  if (ordered) slots.set(addr(ordered), new Set());
  if (shared) slots.get(addr(batch)).add(word(0));
  for (const p of pairs) for(let i=0;i<=12;i++) slots.get(addr(p)).add(word(i));
  for (const t of tokens) {
    const rows=slots.get(addr(t));
    const isWrapped = addr(t) === addr(weth);
    const balanceSlot = isWrapped ? 3 : 1, allowanceSlot = isWrapped ? 4 : 2;
    for(const owner of slots.keys()) rows.add(mapping(owner,balanceSlot));
    // Direct and batch candidates execute against the same pre-transaction bank.
    for (const executor of [router, batch, ordered].filter(Boolean)) {
      rows.add(mapping(executor,mapping(caller,allowanceSlot)));
      if (executor !== router) rows.add(mapping(router,mapping(executor,allowanceSlot)));
    }
  }
  for(const t of tokens) for(const u of tokens) if(t!==u) slots.get(addr(factory)).add(mapping(u,mapping(t,2)));
  async function accounts(n) {
    return Promise.all([...slots].map(async ([address,keys])=>{
      const [balance,nonce,code]=await Promise.all([provider.getBalance(address,n),provider.getTransactionCount(address,n),provider.getCode(address,n)]);
      const storage=await Promise.all([...keys].sort().map(async slot=>({slot,value:word(await provider.getStorageAt(address,slot,n))})));
      assert.ok(!balance.isZero() || nonce>0 || code!=='0x','expected funded or deployed account: '+address);
      return {address,exists:true,balance:String(balance),nonce,code,storage};
    }));
  }
  const genesis=await provider.getBlock(0);
  const result={state_anchor:{chain_key:'evm:1337',block_number:base.number,block_hash:base.hash,parent_hash:base.parentHash,timestamp:base.timestamp,genesis_hash:genesis.hash,base_fee_per_gas:String(base.baseFeePerGas)},accounts:await accounts(base.number),runs:[]};
  async function record(receipt,parent=base) {
    const h=await provider.send('eth_getBlockByHash',[receipt.blockHash,false]);
    assert.equal(h.parentHash,parent.hash); assert.equal(Number(h.number),parent.number+1);
    assert.deepEqual(h.transactions,[receipt.transactionHash]);
    const tx=await provider.getTransaction(receipt.transactionHash);
    const post=await accounts(Number(h.number));
    result.runs.push({execution_environment:{chain_id:tx.chainId,fork:'shanghai',block_number:Number(h.number),block_hash:h.hash,parent_hash:h.parentHash,timestamp:Number(h.timestamp),coinbase:lower(h.miner),gas_limit:Number(h.gasLimit),base_fee:String(BigInt(h.baseFeePerGas)),prevrandao:h.mixHash},
      transaction_context:{nonce:tx.nonce,gas_limit:tx.gasLimit.toNumber(),gas_price:String(tx.maxFeePerGas ?? tx.gasPrice),
        max_priority_fee_per_gas:tx.maxPriorityFeePerGas == null ? null : String(tx.maxPriorityFeePerGas),chain_id:tx.chainId},
      from:lower(tx.from),to:lower(tx.to),data:tx.data,value:String(tx.value),status:receipt.status,gasUsed:String(receipt.gasUsed),effectiveGasPrice:String(receipt.effectiveGasPrice),
      logs:receipt.logs.map(l=>({address:lower(l.address),topics:l.topics,data:l.data})),post_accounts:post});
  }
  return {result,record};
}
async function main(runtime) {
  const {ethers, ganache} = runtime;
  const wrapped = process.argv[3] === '--wrap-bank';
  const compareSuffix = ['--compare-shared-exact-in', '--compare-shared-exact-out'].includes(process.argv[3]);
  const compareShared = compareSuffix || ['--compare-prefix', '--compare-dag'].includes(process.argv[3]);
  const sharedExactOut = ['--shared-suffix-exact-out-bank', '--compare-shared-exact-out'].includes(process.argv[3]);
  const shared = compareSuffix || sharedExactOut || ['--shared-suffix', '--shared-suffix-bank'].includes(process.argv[3]);
  const sharedPrefixBank = ['--shared-prefix-bank', '--compare-prefix'].includes(process.argv[3]);
  const sharedPrefix = sharedPrefixBank || process.argv[3] === '--shared-prefix';
  const sharedDag = ['--shared-dag-bank', '--compare-dag'].includes(process.argv[3]);
  const opRouteComparison = process.argv[3] === '--op-route-comparison-bank';
  const gridMode = ['--ordered-large-grid', '--ordered-fee-grid'].includes(process.argv[3]) && process.argv[3];
  if (gridMode && !runtime.replayGrid) throw new Error('Use the integration CLI for ordered grid modes');
  const wallet = opRouteComparison
    ? {accounts:[1,2].map(key => ({secretKey:`0x${key.toString(16).padStart(64,'0')}`,balance:ethers.utils.parseEther('1000').toHexString()}))}
    : wrapped ? {deterministic:true,defaultBalance:100000} : {deterministic:true};
  const transport=ganache.provider({logging:{quiet:true},wallet,chain:{hardfork:'shanghai',time:new Date('2026-11-17Z')},miner:{timestampIncrement:1}});
  try {
    const captureBank=wrapped || sharedExactOut || compareShared || sharedPrefixBank || sharedDag || opRouteComparison || process.argv[3]==='--bank' || process.argv[3]==='--shared-suffix-bank';
    const report=await replay(runtime, transport,captureBank,wrapped,shared,sharedExactOut,compareShared,sharedPrefix,sharedDag,opRouteComparison,gridMode);
    if (!gridMode && !wrapped && !shared && !sharedPrefix && !sharedDag && !opRouteComparison) assert.equal(hash(JSON.stringify(report.binding)),'544d55501ed280378a67b9ab45b77a4cef8e0cd1bafeee2ba48f1ffbd60732be','Mined binding corpus changed');
    report.passed = true;
    if (process.argv[2]) fs.writeFileSync(process.argv[2],JSON.stringify(report,null,2)+'\n',{flag:'wx'});
    console.log(JSON.stringify(process.argv[2]?{...report,binding:undefined,executionBank:undefined,candidates:undefined}:report));
  } catch (error) {
    console.error(error);
    process.exitCode = 1;
  } finally { await transport.disconnect(); }
}
module.exports = main;
if (require.main === module) {
  const deps = name => require(path.join(root, '.runtime/singleton-reference/node_modules', name));
  main({
    ethers: deps('ethers').ethers,
    ganache: deps('ganache'),
    solc: deps('solc'),
    ref: path.join(root, 'test/fixtures/evm-execution'),
  }).catch(e => { console.error(e); process.exitCode = 1; });
}
