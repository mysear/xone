#!/usr/bin/env node
'use strict';

// The HTTP preparation harness sends disposable signed envelopes over stdin.
// Only an in-process VM sees them. Never print provider or decoder errors.
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const root = path.resolve(__dirname, '../../..');
const runtime = require('node:module').createRequire(path.join(root, 'integration/.runtime/stable-reference/package.json'));
const {ethers} = runtime('ethers');
const ganache = runtime('ganache');
const {poolImage} = require('./pancake_prepared_pool.cjs');
const {word, address, codeHash} = require('./grid_v3.cjs');
const {mineOrders} = require('./lfj_receipts.cjs');
const {hexValue, id, parseTransaction, serializeTransaction, solidityKeccak256} = ethers.utils;
const router = '0x1b81d678ffb9c0263b24a97847620c99d213eb14';
const factory = '0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865';
const slot = (key, pos) => solidityKeccak256(['uint256','uint256'], [key, pos]);
const reserve = 1n << 128n;
let stage = 'input';

function ledger() {
  const pin = JSON.parse(fs.readFileSync(path.join(root, 'integration/config/r01-evm-helper-compiler.json')));
  const file = path.join(root, pin.blob.path);
  assert.equal(crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex'), pin.blob.sha256);
  const compiler = runtime('solc/wrapper')(require(file));
  const content = `// SPDX-License-Identifier: MIT
pragma solidity 0.8.19;
contract Ledger {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    event Transfer(address indexed from, address indexed to, uint256 amount);
    function transfer(address to, uint256 amount) external returns (bool) {
        return move(msg.sender, to, amount);
    }
    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        allowance[from][msg.sender] -= amount;
        return move(from, to, amount);
    }
    function move(address from, address to, uint256 amount) private returns (bool) {
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        emit Transfer(from, to, amount);
        return true;
    }
}`;
  const output = JSON.parse(compiler.compile(JSON.stringify({
    language:'Solidity', sources:{'Ledger.sol':{content}},
    settings:{evmVersion:'paris', optimizer:{enabled:true,runs:200},
      outputSelection:{'*':{'*':['evm.deployedBytecode.object']}}},
  })));
  assert(!output.errors?.some(e => e.severity === 'error'));
  return '0x' + output.contracts['Ledger.sol'].Ledger.evm.deployedBytecode.object;
}

function deployed(name) {
  return fs.readFileSync(path.join(root, 'dex-router/test/fixtures/evm/pancake-v3', name + '.hex'), 'utf8').trim();
}

// Replace the synthetic block selector with the local head. Match every
// successful state observation, including factory discovery and router return.
async function compareReads(rpc, p, local) {
  let swaps = 0;
  const anchor = {blockHash:p.snapshotRef.block.hash, requireCanonical:true};
  for (const {method, params, result} of p.rpcObservations) {
    if (result.rpcError || method === 'eth_getBlockByNumber' || method === 'eth_chainId') continue;
    assert(['eth_call','eth_getCode','eth_getStorageAt','eth_getBalance','eth_getTransactionCount'].includes(method));
    const args = params.slice(0,-1);
    const pending = params.at(-1) === 'pending';
    if (pending) assert.equal(method, 'eth_getTransactionCount');
    else assert.deepEqual(params.at(-1), anchor);
    stage = 'prepared read ' + method.slice(4);
    if (method === 'eth_call' && args[0].data === p.transaction.data) {
      assert.equal(args[0].to, router);
      assert.equal(args[0].from, p.transaction.from);
      swaps++;
    }
    const actual = await rpc(method, ...args, pending ? 'pending' : local.number);
    assert.equal(method === 'eth_getStorageAt' && actual === '0x' ? word(0) : actual, result);
  }
  assert.equal(swaps, 1);
}

function checkLogs(logs, pool, sell, buy, owner, recipient, dx, dy) {
  assert.equal(logs.length, 3);
  for (const [log, token, from, to, amount] of [
    [logs[0], buy, pool.pool_id, recipient, dy], [logs[1], sell, owner, pool.pool_id, dx],
  ]) {
    assert.equal(log.address, token);
    assert.deepEqual(log.topics, [id('Transfer(address,address,uint256)'), word(from), word(to)]);
    assert.equal(log.data, word(amount));
  }
  const swap = logs[2];
  assert.equal(swap.address, pool.pool_id);
  assert.deepEqual(swap.topics, [
    id('Swap(address,address,int256,int256,uint160,uint128,int24,uint128,uint128)'), word(router), word(recipient),
  ]);
  const [a,b] = ethers.utils.defaultAbiCoder.decode(['int256','int256'], swap.data);
  assert.deepEqual([BigInt(a),BigInt(b)], sell === pool.token0 ? [dx,-dy] : [-dy,dx]);
}

// Access-list hints reveal keys only, never their values. Use the actual
// swap trace plus the isolated Ledger layout for the seven read-only calls.
function discoveryHints(accessed, sell, buy, owner, recipient, pair) {
  const trace = new Map();
  for (const [target,key] of accessed.values()) {
    if (!trace.has(target)) trace.set(target, []);
    trace.get(target).push(key);
  }
  const swap = [...trace].map(([address,storageKeys]) => ({address,storageKeys}));
  const calls = [{to:router, accessList:swap}];
  const add = (to, sig, args, key) => calls.push({
    to, data:id(sig).slice(0,10)+args.map(a=>word(BigInt(a)).slice(2)).join(''),
    accessList:[{address:to,storageKeys:[key]}]
  });
  for (const [token,who] of [[sell,owner],[buy,recipient],[sell,pair],[buy,pair],[sell,router],[buy,router]]) {
    add(token, 'balanceOf(address)', [who], slot(who,0));
  }
  add(sell, 'allowance(address,address)', [owner,router], slot(router,slot(owner,1)));
  return calls;
}

// Replay the mined transaction with a second engine. The trace selects keys
// only. Every value, including explicit zeros, comes from its local parent.
// The local parent is projected onto the synthetic preparation anchor H.
async function fixtureState({rpc, read, parent, block, p, contracts, pool, image, owner, recipient, accessed}) {
  const height = parent.number;
  assert.equal((await rpc('eth_getBlockByNumber',height,false)).hash, block.parentHash);
  const keys = new Map([...contracts.keys()].map(addr => [addr,new Set()]));
  for (const [target,key] of accessed.values()) keys.get(target).add(key);
  for (const key of Object.keys(image.storage)) keys.get(pool.pool_id).add(key);
  keys.get(router).add(word(0));
  for (const [a,b] of [[pool.token0,pool.token1],[pool.token1,pool.token0]]) {
    keys.get(factory).add(slot(pool.fee_numerator, slot(b, slot(a, 2))));
    for (const account of [owner,recipient,pool.pool_id,router]) keys.get(a).add(slot(account,0));
    keys.get(a).add(slot(router,slot(owner,1)));
  }
  const accounts = [];
  for (const addr of new Set([...contracts.keys(),owner,recipient,block.miner])) {
    const code = await rpc('eth_getCode',addr,height);
    assert.equal(code, contracts.get(addr) ?? '0x');
    const nonce = Number(await rpc('eth_getTransactionCount',addr,height));
    assert(Number.isSafeInteger(nonce));
    const balance = BigInt(await rpc('eth_getBalance',addr,height)).toString();
    const storage = [];
    for (const key of [...(keys.get(addr) ?? [])].sort()) {
      const value = word(await read(addr,key,height));
      if (addr === pool.pool_id && Object.hasOwn(image.storage,key)) assert.equal(value,image.storage[key]);
      storage.push({slot:key,value});
    }
    // In this isolated VM only contracts and the funded caller were installed.
    const exists = code !== '0x' || nonce !== 0 || balance !== '0';
    accounts.push({address:addr,exists,balance,nonce,code,storage});
  }
  const header = tag => p.rpcObservations.find(r => r.method === 'eth_getBlockByNumber' && r.params[0] === tag).result;
  const h = p.snapshotRef.block.number_or_slot;
  const anchor = header(hexValue(h));
  assert.equal(anchor.hash,p.snapshotRef.block.hash);
  assert.equal(anchor.baseFeePerGas,parent.baseFeePerGas);
  return {
    schema_version:1,
    state_anchor:{chain_key:'evm:56',block_number:h,block_hash:anchor.hash,parent_hash:anchor.parentHash,
      timestamp:Number(anchor.timestamp),genesis_hash:header('0x0').hash,state_root:anchor.stateRoot,
      base_fee_per_gas:BigInt(anchor.baseFeePerGas).toString()},
    execution_environment:{chain_id:56,fork:'shanghai',block_number:h+1,block_hash:block.hash,parent_hash:anchor.hash,
      timestamp:Number(block.timestamp),coinbase:block.miner,gas_limit:Number(block.gasLimit),
      base_fee:BigInt(block.baseFeePerGas).toString(),prevrandao:block.mixHash},
    accounts,block_hashes:[{number:h,hash:anchor.hash}]
  };
}

// Independently commit Ganache tries to the controlled quote and child heights.
// No Parlia signature or consensus validity is implied by this test header.
function projectedHeader(parent, anchor, millis = 0) {
  const {RLP, keccak256, hexlify} = ethers.utils;
  const header = {
    parentHash:anchor.parent_hash, sha3Uncles:parent.sha3Uncles, miner:parent.miner,
    stateRoot:parent.stateRoot, transactionsRoot:parent.transactionsRoot,
    receiptsRoot:parent.receiptsRoot, logsBloom:parent.logsBloom, difficulty:'0x2',
    number:hexValue(anchor.block_number), gasLimit:parent.gasLimit, gasUsed:parent.gasUsed,
    timestamp:hexValue(anchor.timestamp), extraData:'0x'+'ab'.repeat(97),
    mixHash:word(millis), nonce:parent.nonce, baseFeePerGas:parent.baseFeePerGas
  };
  const quantity = v => BigInt(v) === 0n ? '0x' : hexlify(BigInt(v));
  header.hash = keccak256(RLP.encode([
    header.parentHash,header.sha3Uncles,header.miner,header.stateRoot,header.transactionsRoot,
    header.receiptsRoot,header.logsBloom,quantity(header.difficulty),quantity(header.number),
    quantity(header.gasLimit),quantity(header.gasUsed),quantity(header.timestamp),
    header.extraData,header.mixHash,header.nonce,quantity(header.baseFeePerGas)
  ]));
  return header;
}

async function run({pool, timestamp, cases, wallet = false, proofs = false}) {
  stage = 'image';
  const image = poolImage(pool, timestamp);
  const token = ledger();
  if (cases === undefined) return {poolCode:image.code, token0Code:token, token1Code:token};
  assert.equal(cases.length, 4);
  const {preflight} = wallet ? await import('../../../frontend/test/pancake-wallet-vm.mjs') : {};
  const approvals = {signed:0, rejected:0};
  const pair = pool.pool_id;
  const raw = ganache.provider({wallet:{totalAccounts:0}, logging:{quiet:true},
    chain:{chainId:56, networkId:56, hardfork:'shanghai', time:new Date(timestamp * 1000)},
    miner:{timestampIncrement:0}});
  const rpc = (method, ...params) => raw.request({method, params});
  const set = (target, key, n) => rpc('evm_setAccountStorageAt', target, word(key), word(n));
  const read = async (target, key, height = 'latest') => {
    const result = await rpc('eth_getStorageAt', target, word(key), height);
    return result === '0x' ? 0n : BigInt(result);
  };
  const paths = new Set();
  const results = [];
  try {
    stage = 'install';
    assert.equal(await rpc('eth_chainId'), '0x38');
    const contracts = new Map([[router,deployed('router')], [factory,deployed('factory')],
      [pair,image.code], [pool.token0,token], [pool.token1,token]]);
    assert.equal(contracts.size, 5);
    assert.equal(codeHash(image.code), pool.v3.code_sha256);
    for (const [target, code] of contracts) await rpc('evm_setAccountCode', target, code);
    for (const [key, value] of Object.entries(image.storage)) if (BigInt(value)) await set(pair, key, value);
    // Factory.getPool is mapping(token0 => token1 => fee => address) in slot 2.
    for (const [a,b] of [[pool.token0,pool.token1],[pool.token1,pool.token0]]) {
      await set(factory, slot(pool.fee_numerator, slot(b, slot(a, 2))), pair);
      await set(a, slot(pair, 0), reserve);
    }
    // Match the SwapRouter constructor's DEFAULT_AMOUNT_IN_CACHED sentinel.
    const sentinel = (1n << 256n) - 1n;
    await set(router, 0, sentinel);
    await rpc('evm_mine', {blocks:160});
    const writes = new Map(), accessed = new Map();
    raw.on('ganache:vm:tx:step', ({data}) => {
      if (data.opcode.name !== 'SSTORE' && data.opcode.name !== 'SLOAD') return;
      const target = address(data.address), key = word(data.stack.at(-1));
      accessed.set(target + key, [target, key]);
      if (data.opcode.name === 'SSTORE') writes.set(target + key, [target, key]);
    });
    for (const row of cases) {
      const {quote:q, prepared:p, signedTransaction, transactionHash, recipient} = row;
      let wire = wallet ? undefined : signedTransaction;
      stage = 'envelope';
      const tx = parseTransaction(signedTransaction);
      const owner = tx.from.toLowerCase();
      const {type, chainId, nonce, to, value, data, accessList, gasLimit, maxFeePerGas, maxPriorityFeePerGas} = tx;
      assert.equal(tx.hash, transactionHash);
      assert.equal(type, 2);
      assert.equal(chainId, 56);
      assert.equal(to.toLowerCase(), router);
      assert(value.isZero());
      assert.deepEqual(accessList, []);
      assert.equal(serializeTransaction({type,chainId,nonce,to,value,data,accessList,gasLimit,maxFeePerGas,maxPriorityFeePerGas}),
        p.unsignedTransaction);
      assert.deepEqual(p.transaction, {type:'0x2', chainId:'0x38', from:owner, to:router, data, accessList,
        nonce:hexValue(nonce), value:'0x0', gas:hexValue(gasLimit), maxFeePerGas:hexValue(maxFeePerGas),
        maxPriorityFeePerGas:hexValue(maxPriorityFeePerGas)});
      const {binding:b, fundingObservation:f} = p;
      const {sell_token:sell, buy_token:buy} = b.context;
      assert.equal(b.context.caller, owner);
      assert.equal(b.context.recipient, recipient);
      assert.equal(b.transaction.data, data);
      assert.equal(p.quoteId, q.quoteId);
      assert.equal(q.snapshotRef.block.timestamp_ms, timestamp * 1000);
      assert.equal(b.executor.code_sha256, codeHash(contracts.get(router)));
      assert.equal(b.executor.factory_code_sha256, codeHash(contracts.get(factory)));
      assert.deepEqual(new Set([sell,buy]), new Set([pool.token0,pool.token1]));
      for (const addr of [sell,buy]) assert.equal(b.token_code_sha256[addr], codeHash(token));
      assert.equal(new Set([...contracts.keys(), owner, recipient]).size, 7);
      const exactOut = q.kind === 'EXACT_OUT';
      assert.equal(q.kind, exactOut ? 'EXACT_OUT' : 'EXACT_IN');
      paths.add(q.kind + sell);
      const dx = BigInt(q.consumedIn), dy = BigInt(q.grossBuyAmount);
      const budget = BigInt(p.inputLimit), native = BigInt(f.native_balance);
      assert(dx > 0n && dx <= budget && dy >= BigInt(q.minBuyAmount));
      assert.equal(budget, BigInt(exactOut ? q.maxSellAmount : q.sellAmount));
      assert.equal(BigInt(f.allowance), budget);
      assert.equal(BigInt(f.token_balance), budget);
      assert.equal(BigInt(f.pending_nonce), BigInt(nonce));
      const allowanceSlot = slot(router, slot(owner, 1));
      const balance = (addr, who) => read(addr, slot(who, 0));
      async function balances() {
        return {nonce:BigInt(await rpc('eth_getTransactionCount', owner, 'latest')),
          native:BigInt(await rpc('eth_getBalance', owner, 'latest')),
          sell:await balance(sell,owner), buy:await balance(buy,recipient),
          allowance:await read(sell,allowanceSlot), poolSell:await balance(sell,pair), poolBuy:await balance(buy,pair),
          routerSell:await balance(sell,router), routerBuy:await balance(buy,router), cached:await read(router,0)};
      }
      for (const success of [true,false]) {
        stage = 'funding';
        const checkpoint = await rpc('evm_snapshot');
        const approval = success ? budget : dx - 1n;
        await rpc('evm_setAccountNonce', owner, hexValue(nonce));
        await rpc('evm_setAccountBalance', owner, hexValue(native));
        await set(sell, slot(owner,0), budget);
        await set(sell, allowanceSlot, approval);
        const parent = await rpc('eth_getBlockByNumber', 'latest', false);
        assert.equal(BigInt(parent.baseFeePerGas), BigInt(f.base_fee_per_gas));
        if (success) {
          await compareReads(rpc, p, parent);
          assert.equal(await rpc('eth_call', p.transaction, parent.number), word(exactOut ? dx : dy));
        } else {
          stage = 'short allowance';
          const reason = '0x08c379a0' + ethers.utils.defaultAbiCoder.encode(['string'], ['STF']).slice(2);
          await assert.rejects(rpc('eth_call', p.transaction, parent.number), {data:reason});
        }
        if (wallet) {
          stage = success ? 'wallet preflight' : 'wallet short allowance';
          const response = await preflight({row:structuredClone(row), rpc, parent:structuredClone(parent), success});
          if (success) {
            assert(response.transactionHash === transactionHash && response.signedTransaction === signedTransaction);
            assert.equal(response.rejected, exactOut ? 6 : 4);
            wire = response.signedTransaction;
            approvals.signed++;
            approvals.rejected += response.rejected;
          } else {
            // Reuse only the previous successful signature to exercise the
            // independent revert path after the wallet refused to sign.
            assert(response === undefined && wire === signedTransaction);
            approvals.rejected++;
          }
          assert.equal((await rpc('eth_getBlockByNumber', 'latest', false)).hash, parent.hash);
        }
        stage = 'mining';
        writes.clear();
        accessed.clear();
        const c = {balances, signedTransaction:wire, hash:transactionHash};
        const {block, rows:[{transaction, receipt, before, after}]} = await mineOrders(
          rpc, new Map([[transactionHash, {c, success}]]), timestamp);
        stage = 'settlement';
        assert.equal(block.parentHash, parent.hash);
        assert.equal(receipt.transactionHash, transactionHash);
        assert.equal(receipt.from, owner);
        assert.equal(receipt.to, router);
        const gas = BigInt(receipt.gasUsed), price = BigInt(receipt.effectiveGasPrice);
        assert(gas > 0n && gas < BigInt(gasLimit));
        const bid = BigInt(block.baseFeePerGas) + BigInt(maxPriorityFeePerGas);
        assert.equal(price, bid < BigInt(maxFeePerGas) ? bid : BigInt(maxFeePerGas));
        const fee = gas * price;
        assert(fee <= BigInt(p.maxNetworkFee));
        assert.deepEqual(before, {nonce:BigInt(nonce), native, allowance:approval, sell:budget, buy:0n,
          poolSell:reserve, poolBuy:reserve, routerSell:0n, routerBuy:0n, cached:sentinel});
        const expected = {...before, native:native-fee, nonce:before.nonce+1n};
        assert([...writes.values()].some(([target]) => target === pair));
        if (success) {
          checkLogs(receipt.logs, pool, sell, buy, owner, recipient, dx, dy);
          Object.assign(expected, {sell:budget-dx, buy:dy, allowance:approval-dx, poolSell:reserve+dx, poolBuy:reserve-dy});
        } else {
          for (const [target,key] of writes.values()) {
            assert.equal(await read(target,key), await read(target,key,parent.number));
          }
        }
        assert.deepEqual(after, expected);
        if (success) {
          stage = 'fixture prestate';
          const fixture = await fixtureState({rpc, read, parent, block, p, contracts, pool, image, owner, recipient, accessed});
          // Keep actual trie proofs separate from the synthetic preparation
          // anchor. The HTTP test prepares the same quote again at this root.
          const source = proofs ? {stateRoot:parent.stateRoot, accounts:{}} : undefined;
          if (source) {
            source.discovery = discoveryHints(accessed, sell, buy, owner, recipient, pair);
            stage = 'projected source header';
            source.header = projectedHeader(parent, fixture.state_anchor);
            const env = {...fixture.execution_environment, parent_hash:source.header.hash};
            source.child = projectedHeader(block, env, 250);
            source.orphan = projectedHeader(block, {...env, parent_hash:parent.hash}, 250);
            source.replacement = projectedHeader(block, env, 251);
            stage = 'parent account proofs';
            for (const {address,storage} of fixture.accounts) {
              const slots = storage.map(s => s.slot);
              const proof = await rpc('eth_getProof',address,slots,parent.number);
              assert.equal(proof.address,address);
              assert.deepEqual(proof.storageProof.map(s => s.key),slots);
              source.accounts[address] = proof;
            }
          }
          results.push({transactionHash, kind:q.kind, zeroForOne:sell===pool.token0, fixture, source,
            gasUsed:String(gas), fee:String(fee), spent:String(before.sell-after.sell),
            received:String(after.buy-before.buy), remaining:String(after.sell)});
        } else {
          Object.assign(results.at(-1), {revertGasUsed:String(gas), revertFee:String(fee)});
        }
        // mineOrders already stripped the signature components. Keep the
        // canonical block and receipt together before reverting this branch.
        const code = {};
        for (const [addr, expectedCode] of contracts) {
          code[addr] = await rpc('eth_getCode', addr, block.number);
          assert.equal(code[addr], expectedCode);
        }
        // Only expose settlement fields. The router cache is an internal VM invariant.
        const snapshot = state => Object.fromEntries(
          ['nonce','native','sell','buy','allowance','poolSell','poolBuy','routerSell','routerBuy']
            .map(key => [key, String(state[key])]));
        results.at(-1)[success ? 'mined' : 'reverted'] = {
          transaction, receipt, block, code, before:snapshot(before), after:snapshot(after)
        };
        await rpc('miner_start');
        assert(await rpc('evm_revert', checkpoint));
      }
    }
    assert.equal(paths.size, 4);
    const runtimeSha256 = Object.fromEntries([...contracts].map(([addr,code]) => [addr,codeHash(code)]));
    return {passed:true, success:4, reverted:4, results, runtimeSha256, wallet:wallet ? approvals : undefined};
  } finally {
    await raw.disconnect();
  }
}

async function main() {
  const {parseQuoteResponse} = await import('../../../frontend/src/model.js');
  const input = parseQuoteResponse(fs.readFileSync(0, 'utf8'));
  process.stdout.write(JSON.stringify(await run(input)));
}

main().catch(error => {
  const locations = String(error.stack).match(/(?:pancake_prepared_vm\.cjs|pancake-wallet-vm\.mjs):\d+:\d+/g) || [];
  console.error('Pancake VM failed at ' + stage, locations.slice(0, 4).join(' '));
  process.exitCode = 1;
});
