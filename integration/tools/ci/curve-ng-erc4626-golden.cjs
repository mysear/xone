'use strict';

const fs = require('fs');
const path = require('path');
const crypto = require('crypto');
const {execFileSync} = require('child_process');
const root = path.resolve(__dirname, '../../..');
const reference = path.join(root, 'integration/tools/reference/curve-ng-state');
const models = path.join(reference, '../curve-models');
const modules = path.join(root, 'integration/.runtime/stable-reference/node_modules');
const {ethers} = require(path.join(modules, 'ethers'));
const ganache = require(path.join(modules, 'ganache'));
const solc = require(path.join(modules, 'solc'));
const sha256 = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
const unit = 10n ** 18n;

async function generate(provider, localSigner) {
  const pin = JSON.parse(fs.readFileSync(path.join(models, 'sources.json')))
    .find(entry => entry.local === 'ng/CurveStableSwapNG.vy');
  const source = path.join(models, pin.local);
  if (sha256(fs.readFileSync(source)) !== pin.sha256) throw Error('Curve NG source hash mismatch');
  const vyper = path.join(models, '.runtime/vyper-0.3.10-py313/bin/vyper');
  const compiler = execFileSync(vyper, ['--version'], {encoding: 'utf8'}).trim();
  if (!/^0\.3\.10(?:\+|$)/.test(compiler)) throw Error('Expected Vyper 0.3.10');
  const compile = (file, formats) =>
    execFileSync(vyper, ['-f', formats, file], {
      encoding: 'utf8', maxBuffer: 2 ** 23, env: {...process.env, PYTHONWARNINGS: 'ignore::DeprecationWarning'},
    }).trim().split('\n');
  const [poolBytecode, poolABI, layout] = compile(source, 'bytecode,abi,layout');
  const [mathBytecode, mathABI] = compile(path.join(reference, 'original-helpers.vy'), 'bytecode,abi');
  const storage = JSON.parse(layout).storage_layout;

  const mock = `
    pragma solidity 0.8.19;
    contract Token {
      uint8 public immutable decimals;
      mapping(address => uint256) public balanceOf;
      ${localSigner ? `
      mapping(address => mapping(address => uint256)) public allowance;
      function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
      }` : ''}
      constructor(uint8 precision) { decimals = precision; }
      function set(address account, uint256 value) external { balanceOf[account] = value; }
      function transfer(address to, uint256 amount) external returns (bool) {
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
      }
      function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        ${localSigner ? 'allowance[from][msg.sender] -= amount;' : ''}
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
      }
    }
    contract Shares is Token {
      address public immutable asset;
      uint256 public assetsPerShare = 1000000;
      constructor(address underlying) Token(18) { asset = underlying; }
      function setAssetsPerShare(uint256 value) external { assetsPerShare = value; }
      function convertToAssets(uint256 shares) external view returns (uint256) {
        return shares * assetsPerShare / 1e18;
      }
    }
  `;
  const sources = {'Tokens.sol': {content: mock}};
  if (localSigner) {
    sources['CurveNGSingleSwap.sol'] = {
      content: fs.readFileSync(path.join(root, 'dex-router/evm/CurveNGSingleSwap.sol'), 'utf8'),
    };
  }
  const compilation = JSON.parse(solc.compile(JSON.stringify({
    language: 'Solidity',
    sources,
    settings: {outputSelection: {'*': {'*': ['abi', 'evm.bytecode.object']}}},
  })));
  const errors = (compilation.errors ?? []).filter(entry => entry.severity === 'error');
  if (errors.length) throw Error(errors.map(entry => entry.formattedMessage).join('\n'));
  const {Token, Shares} = compilation.contracts['Tokens.sol'];
  const signer = provider.getSigner(0);
  const owner = await signer.getAddress();
  const recipient = localSigner ? await provider.getSigner(1).getAddress() : owner;
  async function deploy(abi, bytecode, args) {
    const contract = await new ethers.ContractFactory(abi, bytecode, signer).deploy(...args);
    return contract.deployed();
  }
  const standard = await deploy(Token.abi, Token.evm.bytecode.object, [18]);
  const underlying = await deploy(Token.abi, Token.evm.bytecode.object, [6]);
  const shares = await deploy(Shares.abi, Shares.evm.bytecode.object, [underlying.address]);
  const tokens = [standard, underlying, shares];
  const coinAddresses = tokens.map(token => token.address);
  const multipliers = [unit, 10n ** 30n, unit];
  const amp = '10000', fee = '4000000', offpeg = '20000000000';
  const pool = await deploy(JSON.parse(poolABI), poolBytecode, [
    'ERC4626 reference', 'RATE', 100, fee, offpeg, 866, coinAddresses, multipliers.map(String),
    [0, 0, 3], Array(3).fill('0x00000000'), Array(3).fill(ethers.constants.AddressZero),
  ]);
  let executor;
  if (localSigner) {
    const artifact = compilation.contracts['CurveNGSingleSwap.sol'].CurveNGSingleSwap;
    executor = await deploy(artifact.abi, artifact.evm.bytecode.object, [pool.address]);
    if (await executor.pool() !== pool.address) throw Error('Curve NG executor targets a different pool');
  }
  const math = await deploy(JSON.parse(mathABI), mathBytecode, [tokens.length]);
  const word = value => ethers.utils.hexZeroPad(ethers.BigNumber.from(String(value)).toHexString(), 32);
  const slot = (key, index) => storage[key].slot + (index === undefined ? 0 : index + 1);
  const write = (key, value, index) =>
    provider.send('evm_setAccountStorageAt', [pool.address, word(slot(key, index)), word(value)]);
  const read = async (key, index) => {
    const value = await provider.getStorageAt(pool.address, slot(key, index));
    return value === '0x' ? '0' : BigInt(value).toString();
  };
  const balances = multipliers.map(rate => 1_000_000n * unit * unit / rate);
  for (const [index, token] of tokens.entries()) {
    await write('stored_balances', balances[index], index);
    await (await token.set(pool.address, String(balances[index]))).wait();
    await (await token.set(owner, String(balances[index]))).wait();
  }
  async function state(timestamp) {
    return {
      stored_balances: await Promise.all(tokens.map((_, index) => read('stored_balances', index))),
      admin_balances: await Promise.all(tokens.map(async (_, index) => String(await pool.admin_balances(index)))),
      last_prices_packed: await Promise.all([0, 1].map(index => read('last_prices_packed', index))),
      last_d_packed: await read('last_D_packed'),
      ma_last_time: String(await pool.ma_last_time()),
      ma_exp_time: String(await pool.ma_exp_time()),
      d_ma_time: String(await pool.D_ma_time()),
      timestamp,
    };
  }
  const steps = [];
  const localExecutions = [];
  const exchange = 'exchange(int128,int128,uint256,uint256,address)';
  async function submitSignedExchange(args, expectedStatus, gasLimit) {
    const data = executor.interface.encodeFunctionData('execute', args);
    const tx = await localSigner.populateTransaction({to: executor.address, data, type: 2, gasLimit});
    const wire = await localSigner.signTransaction(tx);
    const signed = ethers.utils.parseTransaction(wire);
    if (signed.chainId !== 31337 || signed.from !== owner || signed.to !== executor.address ||
        signed.data !== data || signed.nonce !== await provider.getTransactionCount(owner)) {
      throw Error('Curve NG signed transaction does not bind local chain, sender and call');
    }
    const nativeBefore = await provider.getBalance(owner);
    const hash = await provider.send('eth_sendRawTransaction', [wire]);
    const receipt = await provider.getTransactionReceipt(hash);
    if (!receipt || receipt.status !== expectedStatus || hash !== ethers.utils.keccak256(wire) ||
        receipt.transactionHash !== hash || receipt.from !== owner || receipt.to !== executor.address ||
        (expectedStatus === 0 && receipt.logs.length !== 0)) {
      throw Error('Curve NG signed transaction receipt differs');
    }
    const gasPaid = receipt.gasUsed.mul(receipt.effectiveGasPrice);
    if (!nativeBefore.sub(await provider.getBalance(owner)).eq(gasPaid)) {
      throw Error('Curve NG signed transaction gas charge differs');
    }
    localExecutions.push({
      transaction_hash: receipt.transactionHash,
      nonce: signed.nonce,
      status: receipt.status,
      gas_used: receipt.gasUsed.toString(),
      effective_gas_price: receipt.effectiveGasPrice.toString(),
      gas_paid: gasPaid.toString(),
    });
    return receipt;
  }
  for (const [step, elapsed] of [0, 0, 1, 866, 866, 90000, 90001, 90001].entries()) {
    const i = step % tokens.length, j = (i + 1) % tokens.length;
    const timestamp = 1767225600 + elapsed;
    await (await shares.setAssetsPerShare(1_000_000 + step * 75_431)).wait();
    await provider.send('evm_setTime', [timestamp * 1000]);
    await provider.send('evm_mine', []);
    const block = await provider.getBlock('latest');
    const rates = (await pool.stored_rates({blockTag: block.number})).map(String);
    const convertedAssets = String(await shares.convertToAssets(String(unit), {blockTag: block.number}));
    const before = await state(timestamp);
    const input = String(1000n * unit * unit / multipliers[i]);
    const effective = (await pool.get_balances()).map(String);
    const xp = effective.map((balance, index) => String(BigInt(balance) * BigInt(rates[index]) / unit));
    const invariant = String(await math.get_D(xp, amp));
    const sellerBefore = await tokens[i].balanceOf(owner);
    const buyerBefore = await tokens[j].balanceOf(recipient);
    async function rejectExchange(minimum, allowance, deadline) {
      await submitSignedExchange([i, j, input, minimum, recipient, deadline], 0, 1_000_000);
      if (!(await tokens[i].allowance(owner, executor.address)).eq(allowance) ||
          !(await tokens[i].allowance(executor.address, pool.address)).isZero() ||
          !(await tokens[i].balanceOf(executor.address)).isZero() ||
          !(await tokens[i].balanceOf(owner)).eq(sellerBefore) ||
          !(await tokens[j].balanceOf(recipient)).eq(buyerBefore) ||
          JSON.stringify(await state(timestamp)) !== JSON.stringify(before) ||
          JSON.stringify((await pool.get_balances()).map(String)) !== JSON.stringify(effective)) {
        throw Error('Reverted Curve NG exchange changed balances, allowance or pool state');
      }
    }
    const deadline = timestamp + 60;
    if (localSigner) {
      if (step === 0) await rejectExchange(1, 0, deadline);
      await (await tokens[i].approve(executor.address, input)).wait();
    }
    const output = localSigner
      ? String(await executor.callStatic.execute(i, j, input, 1, recipient, deadline))
      : String(await pool.callStatic[exchange](i, j, input, 0, recipient));
    let receipt;
    if (localSigner) {
      if (step === 0) {
        await rejectExchange(String(BigInt(output) + 1n), input, deadline);
        await rejectExchange(output, input, timestamp - 1);
      }
      receipt = await submitSignedExchange([i, j, input, output, recipient, deadline], 1);
      if (!(await tokens[i].allowance(owner, executor.address)).isZero() ||
          !(await tokens[i].allowance(executor.address, pool.address)).isZero() ||
          !(await tokens[i].balanceOf(executor.address)).isZero()) {
        throw Error('Curve NG exchange did not consume its exact allowance');
      }
    } else {
      receipt = await (await pool[exchange](i, j, input, 0, recipient)).wait();
    }
    const mined = await provider.getBlock(receipt.blockNumber);
    const received = (await tokens[j].balanceOf(recipient)).sub(buyerBefore).toString();
    const sent = sellerBefore.sub(await tokens[i].balanceOf(owner)).toString();
    if (received !== output || sent !== input || mined.timestamp !== timestamp || block.timestamp !== timestamp) {
      throw Error('Curve NG exchange amount or block mismatch');
    }
    steps.push({
      snapshot: {number: block.number, hash: block.hash, timestamp},
      execution: {transaction_hash: receipt.transactionHash, block_number: mined.number, block_hash: mined.hash},
      balances: effective, rates, amp, fee, admin_fee: '5000000000', offpeg_fee_multiplier: offpeg,
      input, index_in: i, index_out: j, original_invariant: invariant, converted_assets: convertedAssets,
      state: before, token_deltas: {sent, received},
      expected: {next_balances: (await pool.get_balances()).map(String), next_state: await state(timestamp)},
    });
  }
  return {
    schema_version: 1, source_pin: pin, compiler,
    pool: {coins: coinAddresses, rate_multipliers: multipliers.map(String), scale_factor: ['0', '0', '1000000000000']},
    steps,
    ...(localSigner ? {local_execution: {
      chain_id: 31337, executor: executor.address, sender: owner, recipient, transactions: localExecutions,
    }} : {}),
  };
}

async function main() {
  const signedReport = process.env.XONE_CURVE_NG_SIGNED_LOCAL_REPORT;
  const golden = path.join(root, 'dex-router/test/contracts/curve-ng-erc4626-state.json');
  const output = signedReport ? path.resolve(signedReport) : golden;
  if (signedReport && output === golden) throw Error('Use a separate output for local signed execution');
  const backend = ganache.provider({
    logging: {quiet: true},
    chain: {hardfork: 'shanghai', time: new Date('2026-01-01T00:00:00Z'),
      ...(signedReport ? {chainId: 31337} : {})},
    miner: {timestampIncrement: 0},
    wallet: {deterministic: true},
  });
  try {
    const provider = new ethers.providers.Web3Provider(backend);
    const localSigner = signedReport
      ? new ethers.Wallet(Object.values(backend.getInitialAccounts())[0].secretKey, provider)
      : null;
    const fixture = await generate(provider, localSigner);
    const temporary = output + '.tmp-' + process.pid;
    fs.writeFileSync(temporary, JSON.stringify(fixture, null, 2) + '\n');
    fs.renameSync(temporary, output);
    console.log('Original Curve NG ERC4626 swaps:', fixture.steps.length);
  } finally {
    await backend.disconnect();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
