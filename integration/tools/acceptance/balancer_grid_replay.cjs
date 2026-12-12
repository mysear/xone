'use strict';

// Replay exported HTTP winners, including targets absent from the golden grids.
// The Solidity harnesses exercise GIVEN_OUT and balance accounting, not ERC20 settlement.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const {digest} = require('./ordered_large_grid.cjs');
const {ethers} = require('../../.runtime/stable-reference/node_modules/ethers');
const ganache = require('../../.runtime/stable-reference/node_modules/ganache');
const solc = require('../../.runtime/stable-reference/node_modules/solc07');
const root = path.resolve(__dirname, '../../..');
const read = file => fs.readFileSync(path.join(root, file));
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const ref = 'integration/tools/reference/';

// Match each golden generator's pinned import graph and wrapper, without
// invoking the generators (which also replace the original fixture files).
function compile(name, {revision, inputs}) {
  for (const [file, hash] of Object.entries(inputs)) assert.equal(sha(read(file)), hash, file);
  const sources = {};
  function load(manifest, base, stable = false) {
    assert.ok(inputs[manifest]);
    for (const f of JSON.parse(read(manifest)).files) {
      if (stable && !f.local.startsWith('balancer')) continue;
      const file = stable ? f.local : f.path;
      const content = read(base + file);
      assert.equal(sha(content), f.sha256, file);
      const key = stable ? file.replace(/^balancer(-imports)?\//, '') : file;
      sources[key] = {content:content.toString()};
    }
  }
  if (name === 'weighted' || name === 'stable') {
    load(ref + 'weighted-model/source-metadata.json', 'integration/.runtime/weighted-reference/sources/');
    if (name === 'stable') load(ref + 'stable-models/source-metadata.json',
      'integration/.runtime/stable-reference/sources/', true);
  } else {
    load(ref + 'balancer-multi/' + revision + '.json', ref + 'balancer-multi/sources/' + revision + '/');
  }
  const wrapper = name === 'composable' ? 'Output.sol' : 'Harness.sol';
  const harness = ref + name + '-exact-out/' + (name === 'managed-snapshot' ? 'OutputVault.sol' : wrapper);
  assert.ok(inputs[harness]);
  sources[wrapper] = {content:read(harness).toString()};
  const settings = {optimizer:{enabled:true, runs:200}, outputSelection:{'*':{'*':['abi','evm.bytecode.object']}}};
  const result = JSON.parse(solc.compile(JSON.stringify({language:'Solidity', sources, settings}), {
    import:file => ({contents:sources[file.replace(/^@balancer-labs\/v2-/, 'pkg/')].content}),
  }));
  assert.deepEqual((result.errors || []).filter(e => e.severity === 'error'), []);
  return result.contracts;
}

const balances = p => p.multi_asset ? p.multi_asset.assets.map(a => a.balance) : [p.reserve0,p.reserve1];
const scales = p => p.multi_asset ? p.multi_asset.assets.map(a => a.scaling) : [p.stable.rate0,p.stable.rate1];

async function oracle(name, contracts, provider, grids) {
  const signer = provider.getSigner(), owner = await signer.getAddress();
  async function deploy(contract, args = [], file = 'Harness.sol') {
    const {abi, evm} = contracts[file][contract];
    const c = await new ethers.ContractFactory(abi, evm.bytecode.object, signer)
      .deploy(...args, {gasLimit:55000000});
    await c.deployed();
    return c;
  }
  if (name === 'stable') {
    const c = await deploy('StableOutputRef');
    return () => (p, out) => c.quote(balances(p), p.stable.amplification, scales(p), String(p.fee_numerator), out, true);
  }
  if (name === 'composable') {
    const c = await deploy('OutputRef', [], 'Output.sol');
    return ({i,j,bpt}) => (p, out) =>
      c.quote([balances(p), p.multi_asset.amplification, scales(p), String(p.fee_numerator), out, i, j, bpt]);
  }
  const managed = name === 'managed-snapshot';
  const vault = await deploy(managed ? 'MultiVaultRef' : 'OutputVaultRef');
  // Pool constructors require sorted addresses. Assign decimals by position
  // in the sorted deployment, not by the creation order.
  const factors = scales(grids[0].pools[0]);
  const nonce = await signer.getTransactionCount();
  const addresses = factors.map((_, k) => ethers.utils.getContractAddress({from:owner, nonce:nonce+k}));
  const tokens = [...addresses].sort((a,b) => a.toLowerCase().localeCompare(b.toLowerCase()));
  for (const address of addresses) {
    const factor = factors[tokens.indexOf(address)];
    const decimals = 37 - factor.length;
    assert.equal(String(10n ** BigInt(36 - decimals)), factor);
    const token = await deploy(managed ? 'MultiTokenRef' : 'OutputTokenRef', [decimals]);
    assert.equal(token.address, address);
  }
  const managers = tokens.map(() => ethers.constants.AddressZero);
  if (!managed) return async ({i,j,pools}) => {
    const c = await deploy('WeightedPool', [vault.address,'Output','OUT',tokens,
      pools[0].multi_asset.weights,managers,String(pools[0].fee_numerator),0,0,owner],
      'pkg/pool-weighted/contracts/WeightedPool.sol');
    return (p, out) => vault.callStatic.quote(c.address, balances(p), tokens, out, i, j);
  };

  // Same schedule as managed-snapshot-exact-out-golden.cjs. Re-observe
  // compressed weights and fees on chain at each archived timestamp.
  const third = 10n ** 18n / 3n;
  const params = ['Managed','OUT',tokens,[third,third,third+1n].map(String),managers,
    '1000000000000000',true,true,'0','0','0',vault.address];
  const c = await deploy('ManagedPool', [params,vault.address,owner,100000,100000],
    'pkg/pool-weighted/contracts/smart/ManagedPool.sol');
  const id = await c.getPoolId();
  const start = (await provider.getBlock('latest')).timestamp + 100;
  const opts = {gasLimit:10000000};
  await (await c.updateWeightsGradually(start,start+1000,
    ['980000000000000000','10000000000000000','10000000000000000'],opts)).wait();
  await (await c.updateSwapFeeGradually(start,start+1000,'1000000000000000','100000000000000000',opts)).wait();
  return async ({i,j,pools,block}) => {
    // The pinned Ganache miner adds one second when mining the observation block.
    await provider.send('evm_setTime', [block.timestamp_ms - 1000]);
    await provider.send('evm_mine', []);
    assert.equal((await provider.getBlock('latest')).timestamp * 1000, block.timestamp_ms);
    assert.deepEqual((await c.getNormalizedWeights()).map(String), pools[0].multi_asset.weights);
    assert.equal(String(await c.getSwapFeePercentage()), String(pools[0].fee_numerator));
    return (p, out) => vault.callStatic.quote(c.address, id, balances(p), tokens, out, i, j, {gasLimit:30000000});
  };
}

async function replay(grid, q, callback) {
  const {pools,i,j,target,block} = grid;
  assert.equal(q.kind, 'EXACT_OUT');
  assert.equal(q.buyAmount, target);
  assert.equal(q.grossBuyAmount, target);
  if (block) assert.deepEqual(q.snapshotRef.block, {chain_key:pools[0].chain_key,
    number_or_slot:block.number, hash:block.hash, parent_hash:block.parent_hash, timestamp_ms:block.timestamp_ms});
  const used = new Set(), legs = [];
  let sold = 0n, bought = 0n, outside = false;
  for (const route of q.routes) {
    assert.equal(route.edges.length, 1);
    const edge = route.edges[0], p = pools.find(pool => pool.pool_id === edge.pool_id);
    assert.ok(p && !used.has(p.pool_id));
    used.add(p.pool_id);
    assert.equal(edge.protocol, p.protocol);
    assert.equal(p.fee_numerator, pools[0].fee_numerator);
    assert.deepEqual(scales(p), scales(pools[0]));
    assert.deepEqual(p.multi_asset?.weights, pools[0].multi_asset?.weights);
    const tokens = p.multi_asset ? p.multi_asset.assets.map(a => a.token) : [p.token0,p.token1];
    assert.deepEqual(route.tokens, [tokens[i], tokens[j]]);
    assert.equal(edge.to, tokens[j]);
    assert.equal(edge.from_token, p.multi_asset ? tokens[i] : undefined);
    assert.equal(edge.zero_for_one, i === 0 && j === 1);
    const out = BigInt(route.amount_out);
    assert.ok(out > 0n);
    const result = await callback(p, route.amount_out);
    const input = String(result[0]);
    assert.equal(input, route.amount_in);
    assert.deepEqual(route.amounts, [input,route.amount_out]);
    const next = balances(p).map(BigInt);
    next[i] += BigInt(input);
    next[j] -= out;
    assert.deepEqual(result[1].map(String), next.map(String));
    legs.push({poolId:p.pool_id, input, output:route.amount_out, nextBalances:next.map(String)});
    sold += BigInt(input);
    bought += out;
    outside ||= (out * 4n) % BigInt(target) !== 0n;
  }
  assert.equal(String(bought), target);
  for (const key of ['requiredSellAmount','consumedIn','maxSellAmount']) assert.equal(q[key], String(sold));
  const best = grid.rows.map(row => BigInt(row.requiredInput)).reduce((a,b) => a < b ? a : b);
  assert.equal(String(best), grid.bestRequiredInput);
  assert.equal(q.quality.allocationSearch.selectedOutsideGrid === true, outside);
  assert.ok(outside ? sold < best : sold === best);
  return {gridHash:digest(grid), quoteId:q.quoteId, legs, target, outside, required:String(sold),
    gridBest:String(best), saved:String(best-sold)};
}

async function main(directory, output) {
  assert.ok(directory && output && !fs.existsSync(output), 'Expected export directory and new report path');
  assert.ok(solc.version().startsWith('0.7.6+commit.7338295f'));
  const reports = [];
  for (const name of ['stable','weighted','composable','managed-snapshot']) {
    const source = read('dex-router/test/contracts/' + name + '-exact-out.json');
    const {reference, grids} = JSON.parse(source);
    const compiled = compile(name, reference);
    const engine = ganache.provider({logging:{quiet:true}, wallet:{deterministic:true},
      chain:{chainId:31337, hardfork:'shanghai', time:new Date('2026-11-15T00:00:00Z'),
        allowUnlimitedContractSize:name === 'managed-snapshot'},
      miner:{timestampIncrement:1, blockGasLimit:60000000}});
    try {
      const provider = new ethers.providers.Web3Provider(engine);
      provider.pollingInterval = 10;
      const prepare = await oracle(name, compiled, provider, grids);
      for (const grid of grids) {
        const bytes = fs.readFileSync(path.join(directory, digest(grid) + '.json'));
        const result = await replay(grid, JSON.parse(bytes), await prepare(grid));
        reports.push({name, revision:reference.revision, sourceSha256:sha(source), quoteSha256:sha(bytes), ...result});
      }
    } finally {
      await engine.disconnect();
    }
  }
  assert.equal(reports.length, 11);
  const summary = {passed:true, scope:'LOCAL_BALANCER_GIVEN_OUT', solc:solc.version(), grids:reports.length,
    legs:reports.reduce((n,r) => n + r.legs.length, 0), outside:reports.filter(r => r.outside).length};
  fs.writeFileSync(output, JSON.stringify({...summary,reports},null,2) + '\n', {flag:'wx'});
  console.log(JSON.stringify(summary));
}

main(...process.argv.slice(2)).catch(error => {console.error(error); process.exitCode = 1;});
