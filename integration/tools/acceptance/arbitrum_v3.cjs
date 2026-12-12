// Controlled original-contract replay. Ganache hosts only local contract state.
// Arbitrum heights, mixHash and fee inputs model the archived 528150485/6 pair.
// No public node, production state proof, Nitro execution or real transaction.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {spawn, execFileSync} = require('node:child_process');
const http = require('node:http');
const {setTimeout: delay} = require('node:timers/promises');
const root = path.resolve(__dirname, '../../..');
const stable = path.join(root, 'integration/.runtime/stable-reference/node_modules');
const sdk = path.join(root, 'integration/.runtime/v3-sdk-oracle/node_modules/@uniswap');
const {ethers} = require(path.join(stable, 'ethers'));
const ganache = require(path.join(stable, 'ganache'));
const solc = require(path.join(stable, 'solc07'));
const {defaultAbiCoder: abi, keccak256, sha256, hexZeroPad} = ethers.utils;
const dir = path.resolve(process.argv[2]);
const binary = path.resolve(process.argv[3]);
const save = (name, data) => fs.writeFileSync(path.join(dir, name), JSON.stringify(data)+'\n', {flag:'wx'});
const artifact = (pkg, name, digest) => {
  const raw = fs.readFileSync(path.join(sdk,pkg,'artifacts/contracts',name+'.sol',name+'.json'));
  assert.equal(sha256(raw).slice(2),digest);
  return JSON.parse(raw);
};
const addr = c => c.address.toLowerCase();
const word = n => hexZeroPad(ethers.BigNumber.from(n).toHexString(),32);
const hex = n => '0x'+BigInt(n).toString(16);
const mapping = (key, slot, type='address') => keccak256(abi.encode([type,'uint256'],[key,slot]));
const genesis = '0x7ee576b35482195fc49205cec9af72ce14f003b9ae69f6ba0faef4514be8b442';
const chain = 'evm:42161';
const sequencer = '0xa4b000000000000000000073657175656e636572';
const sourceFee = BigInt('0x1314470');
const posterGas = 321n;

async function bank(provider) {
  const pins = require('../reference/v3-exact-out/source-pins.json');
  const core = 'v3-staker/node_modules/@uniswap/v3-core';
  const factoryArtifact = artifact(core,'UniswapV3Factory',pins.uniswap.factory_artifact_sha256);
  const poolArtifact = artifact(core,'UniswapV3Pool',pins.uniswap.pool_artifact_sha256);
  const routerArtifact = artifact('v3-periphery','SwapRouter',
    'c3eb42a951dbe00277660ba47304ed41cf1bde67e98b8a952f7f22c917d6fb02');
  const helpers = fs.readFileSync(path.join(__dirname,'../reference/v3-exact-out/Reference.sol'),'utf8');
  const source = helpers + `
contract ApprovedToken is ReferenceToken {
 mapping(address=>mapping(address=>uint256)) public allowance;
 function approve(address to,uint256 n) external returns(bool){allowance[msg.sender][to]=n;return true;}
 function transferFrom(address from,address to,uint256 n) external returns(bool){
   require(allowance[from][msg.sender]>=n && balanceOf[from]>=n && balanceOf[to]+n>=balanceOf[to]);
   allowance[from][msg.sender]-=n;balanceOf[from]-=n;balanceOf[to]+=n;return true;
 }
}`;
  const compiled = JSON.parse(solc.compile(JSON.stringify({language:'Solidity',
    sources:{'Reference.sol':{content:source}},settings:{optimizer:{enabled:true,runs:200},
    outputSelection:{'*':{'*':['abi','evm.bytecode.object']}}}})));
  assert(compiled.contracts,JSON.stringify(compiled.errors));
  const {ReferenceCaller,ApprovedToken} = compiled.contracts['Reference.sol'];
  const signer = provider.getSigner(0);
  const [from,recipient,weth] = (await provider.listAccounts()).map(a=>a.toLowerCase());
  async function deploy(a,...args) {
    const c = await new ethers.ContractFactory(a.abi,a.bytecode || a.evm.bytecode.object,signer)
      .deploy(...args,{gasLimit:20000000});
    return c.deployed();
  }
  const mined = async tx => assert.equal((await (await tx).wait()).status,1);
  const caller = await deploy(ReferenceCaller);
  const tokens = [await deploy(ApprovedToken),await deploy(ApprovedToken)].sort((a,b)=>addr(a).localeCompare(addr(b)));
  const [sell,buy] = tokens.map(addr);
  const factory = await deploy(factoryArtifact);
  const router = await deploy(routerArtifact,addr(factory),weth);
  await mined(factory.createPool(sell,buy,3000,{gasLimit:16000000}));
  const pool = new ethers.Contract(await factory.getPool(sell,buy,3000),poolArtifact.abi,signer);
  await mined(pool.initialize((1n<<96n).toString()));
  await mined(caller.register(addr(pool)));
  for (const t of tokens) await mined(t.mint(addr(caller),'1000000000000000'));
  await mined(caller.mintPosition(addr(pool),-600,600,'1000000000000',{gasLimit:12000000}));
  for (const token of tokens) {
    await mined(token.mint(from,'1000000000'));
    await mined(token.approve(addr(router),'1000000000'));
  }

  const state = await provider.send('eth_getBlockByNumber',['latest',false]);
  const h = {chain_key:chain,genesis_hash:genesis,block_number:528150485,block_hash:state.hash,
    parent_hash:state.parentHash,timestamp:Number(state.timestamp),state_root:state.stateRoot,
    base_fee_per_gas:String(sourceFee)};
  const accounts = [];
  async function capture(address, slots=[]) {
    const code = await provider.getCode(address);
    const balance = await provider.getBalance(address);
    const nonce = await provider.getTransactionCount(address);
    const storage = [];
    for (const slot of slots) {
      const raw = await provider.getStorageAt(address,word(slot));
      storage.push({slot:word(slot),value:raw==='0x'?word(0):hexZeroPad(raw,32)});
    }
    accounts.push({address,exists:code!=='0x'||nonce>0||!balance.isZero(),
      balance:balance.toString(),nonce,code,storage});
    return sha256(code).slice(2);
  }
  for (const a of [from,recipient,sequencer]) await capture(a);
  const tokenHashes = {};
  for (const token of [sell,buy]) {
    tokenHashes[token] = await capture(token,[
      ...[from,recipient,addr(pool),addr(router)].map(a=>mapping(a,0)),
      mapping(addr(router),mapping(from,1))
    ]);
  }
  const routerHash = await capture(addr(router),[0]);
  const factoryHash = await capture(addr(factory));
  const poolHash = await capture(addr(pool),[0,1,2,3,4,8,mapping(-1,6,'int16'),mapping(0,6,'int16')]);
  const ticks = [], tick_words = [], growth = [];
  for (const tick of [-600,600]) {
    const row = await pool.ticks(tick);
    ticks.push({tick,liquidity_gross:String(row.liquidityGross),liquidity_net:String(row.liquidityNet)});
    growth.push({tick,fee_growth_outside0_x128:String(row.feeGrowthOutside0X128),
      fee_growth_outside1_x128:String(row.feeGrowthOutside1X128)});
  }
  for (const word_pos of [-1,0]) tick_words.push({word_pos,bitmap:String(await pool.tickBitmap(word_pos))});
  const slot = await pool.slot0();
  const fees = await pool.protocolFees();
  const projection = {chain_key:chain,pool_id:addr(pool),protocol:'uniswap-v3',token0:sell,token1:buy,
    reserve0:'0',reserve1:'0',fee_numerator:3000,fee_denominator:1000000,adapter_version:'uniswap-v3/core-1',
    token_behavior:'standard',v3:{sqrt_price_x96:String(slot.sqrtPriceX96),tick:Number(slot.tick),
      liquidity:String(await pool.liquidity()),tick_spacing:60,factory:addr(factory),
      factory_code_sha256:factoryHash,code_sha256:poolHash,max_steps:512,tick_words,ticks,
      swap_fees:{fee_growth_global0_x128:String(await pool.feeGrowthGlobal0X128()),
        fee_growth_global1_x128:String(await pool.feeGrowthGlobal1X128()),
        protocol_fees0:String(fees[0]),protocol_fees1:String(fees[1]),ticks:growth}}};
  save('pool.json',projection);
  const context={chain_id:42161,nonce:await provider.getTransactionCount(from),
    gas_price:'20000000',gas_limit:1500000};
  save('bundle.json',{schema_version:1,v3_executor:{target:addr(router),code_sha256:routerHash,
    factory:addr(factory),factory_code_sha256:factoryHash,token_code_sha256:tokenHashes},
    fixture:{schema_version:1,state_anchor:h,accounts,block_hashes:[],execution_environment:{
      chain_id:42161,fork:'arbitrum-one-v3-local',block_number:h.block_number+1,
      block_hash:keccak256(state.hash),parent_hash:state.hash,timestamp:h.timestamp,coinbase:sequencer,
      gas_limit:30000000,base_fee:'20000000',
      prevrandao:'0x000000000002917e0000000001948375000000000000003d0001000000000000'}},
    transaction_context:context});
  return {h,from,recipient,tokens,router,sell,buy,context};
}

function feeServer({h,from,router,context}, calls) {
  const iface = new ethers.utils.Interface(['function gasEstimateL1Component(address,bool,bytes) view returns(uint64,uint256,uint256)']);
  return http.createServer(async(req,res)=>{
    let raw='';
    for await (const data of req) raw+=data;
    const {id,method,params}=JSON.parse(raw);
    let result;
    if(method==='eth_chainId') result='0xa4b1';
    else if(method==='eth_getBlockByNumber'){
      assert.deepEqual(params,[hex(h.block_number),false]);
      result={hash:h.block_hash,parentHash:h.parent_hash,number:hex(h.block_number),
        timestamp:hex(h.timestamp),baseFeePerGas:hex(sourceFee),stateRoot:h.state_root};
    } else {
      assert.equal(method,'eth_call');
      assert.deepEqual(params[1],{blockHash:h.block_hash,requireCanonical:true});
      assert.equal(params[0].from,from);
      assert.equal(params[0].to,'0x00000000000000000000000000000000000000c8');
      assert.equal(params[0].nonce,hex(context.nonce));
      assert.equal(params[0].gasPrice,hex(context.gas_price));
      assert.equal(params[0].gas,hex(context.gas_limit));
      assert.equal(params[0].value,'0x0');
      const [to,creation,calldata]=iface.decodeFunctionData('gasEstimateL1Component',params[0].data);
      assert.equal(to.toLowerCase(),addr(router));
      assert.equal(creation,false);
      calls.add(calldata);
      result=iface.encodeFunctionResult('gasEstimateL1Component',[posterGas,sourceFee,10n**9n]);
    }
    res.setHeader('content-type','application/json');
    res.end(JSON.stringify({jsonrpc:'2.0',id,result}));
  });
}

async function replay(provider, setup, calls, ready, exactOut, reverse) {
  const {parseQuoteResponse,quoteFeesMatch,arbitrumCommitmentMatches}=await import('../../../frontend/src/model.js');
  const {from,recipient,router}=setup;
  const tokens=reverse?[...setup.tokens].reverse():setup.tokens;
  const [sell,buy]=tokens.map(addr);
  const mode=exactOut?'EXACT_OUT':'EXACT_IN';
  const direction=reverse?'ONE_FOR_ZERO':'ZERO_FOR_ONE';
  const prefix=direction+'-'+mode;
  async function post(endpoint, body, reject=false) {
    const r=await fetch(ready.url+endpoint,{method:'POST',headers:{'content-type':'application/json'},
      body:JSON.stringify(body),signal:AbortSignal.timeout(65000)});
    const raw=await r.text();
    assert.equal(r.status,reject?422:200,endpoint+' '+raw.slice(0,600));
    if(reject) {
      const {error}=JSON.parse(raw);
      assert.equal(error,'INDEPENDENT_SIMULATION_UNAVAILABLE');
      return error;
    }
    const name=endpoint==='/v1/quotes'?'quote':'execution';
    fs.writeFileSync(path.join(dir,prefix+'-'+name+'.json'),raw+'\n',{flag:'wx'});
    return parseQuoteResponse(raw);
  }
  const req={chainKey:chain,mode,caller:from,recipient,sellToken:sell,buyToken:buy,verification:'FAST',slippageBps:50,
    ...(exactOut?{buyAmount:'1000000',maxSellAmount:'1100000'}:{sellAmount:'1000000'})};
  const q=await post('/v1/quotes',req);
  const endpoint='/v1/quotes/'+q.quoteId+'/simulate';
  const sim=await post(endpoint,{});
  const verifiedQuoteError=await post('/v1/quotes',{...req,verification:'VERIFIED'},true);
  const verifiedSimulationError=await post(endpoint,{checkEvmSimulation:true},true);
  assert(quoteFeesMatch({...req,kind:mode},q),'frontend quote fee mismatch');
  assert(await arbitrumCommitmentMatches(q),'frontend Arbitrum commitment mismatch');
  assert.deepEqual(q.costs.arbitrumFeeEstimate,sim.costs.arbitrumFeeEstimate);
  const proof=q.costs.arbitrumFeeEstimate;
  assert.deepEqual(proof.anchor,setup.h);
  assert.equal(proof.baseFee,String(sourceFee));
  assert.equal(proof.gasEstimateForL1,String(posterGas));
  assert.equal(proof.l1BaseFeeEstimate,String(10n**9n));
  assert.equal(sim.outcome.simulator_version,ready.simulator);
  assert.equal(sim.verification.success,true);
  assert.equal(sim.verified,false);
  assert.equal(sim.costs.executionModel,'ARBITRUM_ONE_V3_LOCAL_EVM_ESTIMATE');
  assert.equal(sim.outcome.actual_input_consumed,q.consumedIn);
  assert.equal(sim.outcome.actual_buy_amount,q.grossBuyAmount);
  assert.equal(exactOut?q.grossBuyAmount:q.consumedIn,'1000000');
  assert(calls.has(sim.transaction.data));
  assert.equal(sim.transaction.to,addr(router));
  assert.equal(sim.costs.l1DataNative,String(sourceFee*posterGas));
  assert.equal(q.quality.costRanking.costAdjustmentApplied,true);
  const total=BigInt(sim.costs.payerNetNativeDebit)+sourceFee*posterGas;
  assert.equal(q.costs.estimatedPayerNetNativeDebit,String(total));
  const divisor=10n**10n;
  assert.equal(q.feeAdjustedAmount.feeAtoms,String((total+divisor-1n)/divisor));

  // Execute the exact calldata independently in the in-memory chain and
  // compare real token deltas, then restore the original bank for the next mode.
  const snap=await provider.send('evm_snapshot',[]);
  const balances=async()=>[await tokens[0].balanceOf(from),await tokens[1].balanceOf(recipient)];
  const before=await balances();
  const tx=await provider.getSigner(0).sendTransaction({to:addr(router),data:sim.transaction.data,gasLimit:1500000});
  const receipt=await tx.wait();
  assert.equal(receipt.status,1);
  const after=await balances();
  assert.equal(before[0].sub(after[0]).toString(),q.consumedIn);
  assert.equal(after[1].sub(before[1]).toString(),q.grossBuyAmount);
  assert(await provider.send('evm_revert',[snap]));
  return {mode,direction,verifiedQuoteError,verifiedSimulationError,frontendFeesMatched:true,
    input:q.consumedIn,output:q.grossBuyAmount,feeAtoms:q.feeAdjustedAmount.feeAtoms,
    posterWei:sim.costs.l1DataNative,ganacheReceipt:receipt.transactionHash};
}

async function main(){
  fs.mkdirSync(dir);
  const g=ganache.provider({chain:{chainId:42161,hardfork:'shanghai'},
    miner:{blockGasLimit:30000000,timestampIncrement:0},wallet:{deterministic:true},logging:{quiet:true}});
  const provider=new ethers.providers.Web3Provider(g);
  let node,child;
  try {
    const setup=await bank(provider);
    const {h,sell,buy,router}=setup;
    const calls=new Set();
    node=feeServer(setup,calls);
    await new Promise(resolve=>node.listen(0,'127.0.0.1',resolve));
    const rpc='http://127.0.0.1:'+node.address().port;
    const config=JSON.parse(fs.readFileSync(path.join(root,'dex-router/config/config-test.yaml')));
    config.chains=[{...config.chains[0],key:chain,genesis_hash:genesis,rpc_urls:[rpc]}];
    config.api.quote_timeout_ms=60000;
    Object.assign(config.routing,{quote_ttl_ms:60000,max_splits:1});
    const prices=JSON.parse(execFileSync('python3.11',['-c',`
from native_valuation_vectors import policy,sign
import json,sys
h,tokens=json.load(sys.stdin)
a={k:h[k] for k in ('chain_key','genesis_hash','block_number','block_hash','parent_hash')}
a['timestamp_ms']=h['timestamp']*1000
p=[policy(h['chain_key'],h['genesis_hash'],t) for t in tokens]
print(json.dumps([p,[sign(i,a,1,10**10) for i in p]]))
`],{cwd:__dirname,input:JSON.stringify([h,[sell,buy]])}));
    save('prices.json',{schema_version:1,prices:prices[1]});
    Object.assign(config.simulation,{backend:'revm-fixture',state_file:path.join(dir,'bundle.json'),
      allowed_targets:[addr(router)],max_state_bytes:8388608,max_state_reads:8192,
      max_instructions:2000000,max_memory_bytes:67108864,timeout_ms:30000,concurrency:1,
      candidate_cost_max_plans:4,arbitrum_fee_rpc_url:rpc,
      native_valuation:{observations_file:path.join(dir,'prices.json'),policies:prices[0]}});
    save('config-test.yaml',config);
    child=spawn(binary,[dir],{stdio:'inherit'});
    const file=path.join(dir,'ready.json');
    for(let i=0;!fs.existsSync(file);i++){
      assert(child.exitCode===null && i<1200,'local API did not start');
      await delay(100);
    }
    const ready=JSON.parse(fs.readFileSync(file));
    const rows=[];
    for(const reverse of [false,true]) {
      for(const exactOut of [false,true]) rows.push(await replay(provider,setup,calls,ready,exactOut,reverse));
    }
    assert.equal(calls.size,4);
    const result={scope:'CONTROLLED_V3_LOCAL_SHANGHAI_SUBSET_WITH_MOCK_POSTER_FEES',
      publicTransactionsSubmitted:false,nitroVerified:false,rows};
    save('report.json',result);
    console.log(JSON.stringify(result));
  } finally {
    child?.kill();
    node?.close();
    await g.disconnect();
  }
}
main().catch(e=>{console.error(e);process.exitCode=1;});
