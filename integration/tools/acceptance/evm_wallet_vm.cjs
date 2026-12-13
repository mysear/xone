'use strict';

const assert = require('node:assert/strict');
const path = require('node:path');
const {ethers} = require(path.resolve(__dirname, '../../.runtime/stable-reference/node_modules/ethers'));
const {parseTransaction, serializeTransaction, hexValue, sha256, defaultAbiCoder} = ethers.utils;

function walletTemplate(build, signedTransaction) {
  const signed = parseTransaction(signedTransaction);
  const {type, chainId, nonce, to, data, value, gasLimit, maxFeePerGas, maxPriorityFeePerGas, accessList} = signed;
  assert.equal(type, 2);
  assert(chainId === 8453 || chainId === 43114);
  assert.deepEqual(accessList, []);
  assert(value.isZero());
  const from = signed.from.toLowerCase();
  const template = {chain_key:'evm:' + chainId, from, to:to.toLowerCase(), data, value:'0'};
  assert.deepEqual(build.transaction, template);
  assert.deepEqual(build.binding.transaction, template);
  const estimate = chainId === 8453 ? build.opFees.estimate : build.lfjFees;
  assert.equal(serializeTransaction({type, chainId, nonce, to, data, value, gasLimit,
    maxFeePerGas, maxPriorityFeePerGas, accessList}), estimate.unsignedTransaction);
  for (const key of ['nonce', 'gasLimit', 'maxFeePerGas', 'maxPriorityFeePerGas']) {
    assert.equal(signed[key].toString(), estimate[key]);
  }
  return {type:hexValue(type), chainId:hexValue(chainId), from, to:template.to, data, value:hexValue(value),
    accessList, nonce:hexValue(nonce), gas:hexValue(gasLimit), maxFeePerGas:hexValue(maxFeePerGas),
    maxPriorityFeePerGas:hexValue(maxPriorityFeePerGas)};
}

async function checkWalletVm(rpc, build, signedTransaction, expected) {
  let stage = 'template';
  try {
    const {verifyEvmWalletState} = await import('../../../frontend/src/evm-wallet.js');
    assert(['success', 'allowance', 'balance'].includes(expected));
    const tx = walletTemplate(build, signedTransaction);
    stage = 'head';
    assert.equal(await rpc('eth_chainId'), tx.chainId);
    const latest = () => rpc('eth_getBlockByNumber', 'latest', false);
    const {hash, number} = await latest();
    const control = '0x' + (BigInt(hash) ^ 1n).toString(16).padStart(64, '0');
    const args = new Map([['eth_getCode', tx.to], ['eth_getTransactionCount', tx.from],
      ['eth_getBalance', tx.from], ['eth_call', tx]]);
    const controls = new Set(), replies = new Map(), requests = [];
    let reverted = false;

    // Ganache takes a height here. Resolve the wallet's EIP-1898 selector against
    // the actual VM chain first, including every negative control.
    async function read({method, params}) {
      assert(args.has(method));
      assert.equal(params.length, 2);
      const [arg, selector] = params;
      assert.deepEqual(arg, args.get(method));
      if (selector === 'pending') {
        assert.equal(method, 'eth_getTransactionCount');
        const nonce = await rpc(method, arg, selector);
        replies.set('pending', nonce);
        return nonce;
      }
      const unknown = selector.blockHash === control;
      assert.deepEqual(selector, {blockHash:unknown ? control : hash, requireCanonical:true});
      const block = await rpc('eth_getBlockByHash', selector.blockHash, false);
      if (unknown) {
        assert.equal(block, null);
        controls.add(method);
        throw Object.assign(new Error('unknown block'), {code:-32000});
      }
      assert.equal(block.hash, hash);
      assert.equal(block.number, number);
      try {
        const result = await rpc(method, arg, block.number);
        replies.set(method, result);
        return result;
      } catch (error) {
        if (method === 'eth_call' && error.code === -32000 && /\brevert\b/i.test(error.message) &&
            typeof error.data === 'string' && /^0x([\da-f]{2})*$/i.test(error.data)) reverted = true;
        throw error;
      }
    }
    const provider = {request(payload) {
      const pending = read(payload);
      requests.push(pending);
      return pending;
    }};
    stage = 'wallet reads';
    let result, failure;
    try {
      result = await verifyEvmWalletState(provider, build, structuredClone(tx), {hash, number}, () => {});
    } catch (error) {
      failure = error;
    }
    // A revert may reject the wallet's Promise.all before its sibling reads finish.
    await Promise.allSettled(requests);
    assert.equal(requests.length, 9);
    assert.equal(controls.size, args.size);
    assert.equal((await latest()).hash, hash);
    stage = 'nonce and executor';
    assert.equal(replies.get('pending'), tx.nonce);
    assert.equal(replies.get('eth_getTransactionCount'), tx.nonce);
    assert.equal(sha256(replies.get('eth_getCode')).slice(2), build.binding.executor.code_sha256);
    stage = 'native balance';
    const base = tx.chainId === '0x2105';
    let needed = BigInt(tx.gas) * BigInt(tx.maxFeePerGas);
    if (base) needed += BigInt(build.opFees.estimate.l1DataFee) + BigInt(build.opFees.estimate.operatorFee);
    assert.equal(BigInt(replies.get('eth_getBalance')) < needed, expected === 'balance');
    stage = 'execution';
    assert.equal(reverted, expected === 'allowance');
    if (reverted) {
      // Each harness separately verifies the actual short allowance in VM storage.
      assert(failure instanceof Error && failure.code === undefined);
      assert.equal(failure.message, '无法读取钱包账户或网络，请重新连接。');
    } else {
      const sim = base ? build.baseSimulation : build.lfjSimulation;
      const amounts = [sim.spent, sim.received];
      if (build.executionAdapterVersion === 'xone-lfj-v3/1') amounts.push(sim.intermediateSurplus);
      assert.equal(replies.get('eth_call'), defaultAbiCoder.encode(amounts.map(() => 'uint256'), amounts));
      stage = 'wallet verdict';
      if (expected === 'balance') assert.equal(failure?.code, 'INSUFFICIENT_NATIVE_BALANCE');
      else assert.deepEqual(result, {blockHash:hash, blockNumber:String(BigInt(number))});
    }
    console.error('Wallet VM passed', build.transaction.chain_key, expected);
  } catch {
    // Decoder and assertion diagnostics can expose the complete signed transaction.
    throw new Error('Wallet VM failed at ' + stage);
  }
}

module.exports = {checkWalletVm};
