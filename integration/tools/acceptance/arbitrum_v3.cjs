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
const dir = require.main===module ? path.resolve(process.argv[2]) : null;
const binary = require.main===module ? path.resolve(process.argv[3]) : null;
const contentionTest=process.argv[4]==='--busy';
const reprice=process.argv[4]==='--refresh-reprice';
const reorg=process.argv[4]==='--reorg';
const reorgState=process.argv[4]==='--reorg-state';
const reorgStateSelftest=process.env.XONE_ARB_REORG_STATE_SELFTEST;
const refreshTest=process.argv[4]==='--refresh'||reprice||reorg||reorgState;
const controlled=contentionTest||refreshTest;
const liveBuild=['--live-build','--live-build-split'].includes(process.argv[4]);
const checkBuild=liveBuild||['--build','--build-split'].includes(process.argv[4]);
const split = ['--split','--build-split','--live-build-split'].includes(process.argv[4])||contentionTest;
if(require.main===module) assert(process.argv.length===4 || ((split||checkBuild||refreshTest) && process.argv.length===(controlled?6:5)),'unexpected arguments');
const busyPlans=6;
const refreshPlans=3;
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
const Q96 = 1n << 96n;
const ceilDiv = (n,d) => (n+d-1n)/d;
function oracleV3Swap(amount, reverse, exactOut, fee, liquidity) {
  const retained=1_000_000n-BigInt(fee), scaled=liquidity*Q96;
  let next;
  if(exactOut) next=reverse ? ceilDiv(scaled*Q96,scaled-amount*Q96) : Q96-ceilDiv(amount*Q96,liquidity);
  else { const paid=amount*retained/1_000_000n;
    next=reverse ? Q96+paid*Q96/liquidity : ceilDiv(scaled*Q96,scaled+paid*Q96); }
  const delta=reverse?next-Q96:Q96-next;
  assert(delta>0n && delta*100n<Q96,'oracle swap left fixture range');
  if(exactOut) { const paid=reverse?ceilDiv(liquidity*delta,Q96):ceilDiv(scaled*delta,Q96*next);
    return {input:ceilDiv(paid*1_000_000n,retained),output:amount}; }
  return {input:amount,output:reverse?scaled*delta/(Q96*next):liquidity*delta/Q96};
}

// Use the captured contracts with controlled funding and newly deployed pools.
// The two WETH transactions occupy the original mock token deployment nonces,
// so the factory and router retain their deterministic test addresses.
async function installEthereumPair(provider,signer,from,funder,erc20,mined){
  const {evidence,proxy,implementation}=await import('../../../frontend/test/router-usdc-archive.mjs');
  const weth=evidence.deployments.find(d=>d.address==='0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2');
  assert.equal(keccak256(weth.code),'0xd0a06b12ac47863b5c7be4185c2deaad1c61557033f56c7d4ea74429cbb25e23');
  for(const {address,code} of [proxy,implementation,weth]){
    await provider.send('evm_setAccountCode',[address,code]);
    assert.equal(await provider.getCode(address),code);
  }
  for(const {key,value} of proxy.proof.storageProof)
    await provider.send('evm_setAccountStorageAt',[proxy.address,key,word(value)]);
  const tokens=[proxy,weth].map(d=>new ethers.Contract(d.address,erc20,signer));
  const liquidity=1000000000000000n,payer=1000000000n;
  for(const [owner,n] of [[funder,liquidity],[from,payer]])
    await provider.send('evm_setAccountStorageAt',[proxy.address,mapping(owner,9),word(n)]);
  await mined(signer.sendTransaction({to:weth.address,data:'0xd0e30db0',value:liquidity+payer}));
  await mined(tokens[1].transfer(funder,liquidity));
  for(const token of tokens){
    assert.equal(String(await token.balanceOf(from)),String(payer));
    assert.equal(String(await token.balanceOf(funder)),String(liquidity));
  }
  return {tokens,implementation:implementation.address,proxySlots:proxy.proof.storageProof.map(s=>s.key)};
}

async function bank(provider,{checkBuild:withEvents=checkBuild,split:useSplit=split,write=save,beneficiary=sequencer,
  seedAllowance,ethereumPair=false}={}) {
  const approvalFlow=seedAllowance!==undefined;
  if(approvalFlow)assert(withEvents && ['0','1'].includes(seedAllowance));
  if(ethereumPair)assert(approvalFlow && (await provider.getNetwork()).chainId===1);
  const pins = require('../reference/v3-exact-out/source-pins.json');
  const core = 'v3-staker/node_modules/@uniswap/v3-core';
  const factoryArtifact = artifact(core,'UniswapV3Factory',pins.uniswap.factory_artifact_sha256);
  const poolArtifact = artifact(core,'UniswapV3Pool',pins.uniswap.pool_artifact_sha256);
  const routerArtifact = artifact('v3-periphery','SwapRouter',
    'c3eb42a951dbe00277660ba47304ed41cf1bde67e98b8a952f7f22c917d6fb02');
  const helpers = fs.readFileSync(path.join(__dirname,'../reference/v3-exact-out/Reference.sol'),'utf8');
  // Preserve the original bytecode and gas baselines outside receipt tests.
  const tokenBase=withEvents?`contract ApprovedToken {
 mapping(address=>uint256) public balanceOf;
 event Transfer(address indexed from,address indexed to,uint256 amount);
 function mint(address to,uint256 n)external {
   require(balanceOf[to]+n>=balanceOf[to]);balanceOf[to]+=n;emit Transfer(address(0),to,n);
 }
 function transfer(address to,uint256 n)external returns(bool){
   require(balanceOf[msg.sender]>=n && balanceOf[to]+n>=balanceOf[to]);
   balanceOf[msg.sender]-=n;balanceOf[to]+=n;emit Transfer(msg.sender,to,n);return true;
 }`:'contract ApprovedToken is ReferenceToken {';
  const source = helpers + `
${tokenBase}
 mapping(address=>mapping(address=>uint256)) public allowance;${approvalFlow?'\n event Approval(address indexed owner,address indexed spender,uint256 value);':''}
 function approve(address to,uint256 n) external returns(bool){allowance[msg.sender][to]=n;${approvalFlow?'emit Approval(msg.sender,to,n);':''}return true;}
 function transferFrom(address from,address to,uint256 n) external returns(bool){
   require(allowance[from][msg.sender]>=n && balanceOf[from]>=n && balanceOf[to]+n>=balanceOf[to]);
   allowance[from][msg.sender]-=n;balanceOf[from]-=n;balanceOf[to]+=n;${withEvents?'emit Transfer(from,to,n);':''}return true;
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
  const archive=ethereumPair?await installEthereumPair(provider,signer,from,addr(caller),ApprovedToken.abi,mined):null;
  const tokens = archive?.tokens??[await deploy(ApprovedToken),await deploy(ApprovedToken)].sort((a,b)=>addr(a).localeCompare(addr(b)));
  const [sell,buy] = tokens.map(addr);
  const factory = await deploy(factoryArtifact);
  const router = await deploy(routerArtifact,addr(factory),archive?buy:weth);
  const pools = new Map();
  if(!archive)for (const t of tokens) await mined(t.mint(addr(caller),'1000000000000000'));
  for (const fee of [500,3000]) {
    await mined(factory.createPool(sell,buy,fee,{gasLimit:16000000}));
    const pool = new ethers.Contract(await factory.getPool(sell,buy,fee),poolArtifact.abi,signer);
    assert.equal(await pool.fee(),fee);
    await mined(pool.initialize((1n<<96n).toString()));
    await mined(caller.register(addr(pool)));
    await mined(caller.mintPosition(addr(pool),-600,600,useSplit?'1000000000':'1000000000000',{gasLimit:12000000}));
    pools.set(fee,pool);
  }
  assert.notEqual(addr(pools.get(500)),addr(pools.get(3000)));
  for (const token of tokens) {
    if(!archive)await mined(token.mint(from,'1000000000'));
    if(seedAllowance!=='0')await mined(token.approve(addr(router),seedAllowance??'1000000000'));
  }

  const deployed={from,recipient,tokens,router,sell,buy,pools,factory,beneficiary,archive,caller};
  const recapture=async (output,height)=>({...await captureBank(provider,deployed,output,height),
    from,recipient,tokens,router,sell,buy,pools,caller,recapture});
  if(reorgState) {
    const trader=provider.getSigner(5), who=await trader.getAddress();
    await mined(tokens[0].mint(who,'2000000000'));
    await mined(tokens[0].connect(trader).approve(addr(router),'2000000000'));
  }
  if(reorg||reorgState) {
    deployed.fork=await provider.send('evm_snapshot',[]);
    await provider.send('evm_mine',[]);
  }
  return {...await recapture(write),fork:deployed.fork};
}

// Re-read the deployed ledger after an approval rather than altering a saved
// allowance or nonce. All values belong to one canonical Ganache block.
async function captureBank(provider,{from,recipient,router,sell,buy,pools,factory,beneficiary,archive},write,height=528150485){
  const state = await provider.send('eth_getBlockByNumber',['latest',false]);
  const blockTag=state.number;
  const h = {chain_key:chain,genesis_hash:genesis,block_number:height,block_hash:state.hash,
    parent_hash:state.parentHash,timestamp:Number(state.timestamp),state_root:state.stateRoot,
    base_fee_per_gas:String(sourceFee)};
  const accounts = [];
  async function capture(address, slots=[]) {
    const code = await provider.getCode(address,blockTag);
    const balance = await provider.getBalance(address,blockTag);
    const nonce = await provider.getTransactionCount(address,blockTag);
    const storage = [];
    for (const slot of slots) {
      const raw = await provider.getStorageAt(address,word(slot),blockTag);
      storage.push({slot:word(slot),value:raw==='0x'?word(0):hexZeroPad(raw,32)});
    }
    accounts.push({address,exists:code!=='0x'||nonce>0||!balance.isZero(),
      balance:balance.toString(),nonce,code,storage});
    return sha256(code).slice(2);
  }
  for (const a of [from,recipient,beneficiary]) await capture(a);
  if(archive)await capture(archive.implementation);
  const tokenHashes = {};
  for (const token of [sell,buy]) {
    const balanceSlot=archive?(token===sell?9:3):0;
    tokenHashes[token] = await capture(token,[
      ...(archive && token===sell?archive.proxySlots:[]),
      ...[from,recipient,...Array.from(pools.values(),addr),addr(router)].map(a=>mapping(a,balanceSlot)),
      mapping(addr(router),mapping(from,balanceSlot+1))
    ]);
  }
  const routerHash = await capture(addr(router),[0]);
  const factoryHash = await capture(addr(factory));
  const projections = [];
  for (const [fee,pool] of pools) {
    // Both fee tiers place the initialized boundaries in bitmap words -1 and 0.
    const spacing = await pool.tickSpacing({blockTag});
    assert.equal(spacing,fee===500?10:60);
    const poolHash = await capture(addr(pool),[0,1,2,3,4,8,mapping(-1,6,'int16'),mapping(0,6,'int16')]);
    const ticks = [], tick_words = [], growth = [];
    for (const tick of [-600,600]) {
      const row = await pool.ticks(tick,{blockTag});
      ticks.push({tick,liquidity_gross:String(row.liquidityGross),liquidity_net:String(row.liquidityNet)});
      growth.push({tick,fee_growth_outside0_x128:String(row.feeGrowthOutside0X128),
        fee_growth_outside1_x128:String(row.feeGrowthOutside1X128)});
    }
    for (const word_pos of [-1,0]) tick_words.push({word_pos,bitmap:String(await pool.tickBitmap(word_pos,{blockTag}))});
    const slot = await pool.slot0({blockTag});
    const fees = await pool.protocolFees({blockTag});
    projections.push({chain_key:chain,pool_id:addr(pool),protocol:'uniswap-v3',token0:sell,token1:buy,
      reserve0:'0',reserve1:'0',fee_numerator:fee,fee_denominator:1000000,adapter_version:'uniswap-v3/core-1',
      token_behavior:'standard',v3:{sqrt_price_x96:String(slot.sqrtPriceX96),tick:Number(slot.tick),
        liquidity:String(await pool.liquidity({blockTag})),tick_spacing:spacing,factory:addr(factory),
        factory_code_sha256:factoryHash,code_sha256:poolHash,max_steps:512,tick_words,ticks,
        swap_fees:{fee_growth_global0_x128:String(await pool.feeGrowthGlobal0X128({blockTag})),
          fee_growth_global1_x128:String(await pool.feeGrowthGlobal1X128({blockTag})),
          protocol_fees0:String(fees[0]),protocol_fees1:String(fees[1]),ticks:growth}}});
  }
  assert.equal((await provider.send('eth_getBlockByNumber',['latest',false])).hash,state.hash);
  write('pool.json',projections.find(p=>p.fee_numerator===3000));
  write('pools.json',projections);
  const context={chain_id:42161,nonce:accounts.find(account=>account.address===from).nonce,
    gas_price:'20000000',gas_limit:1500000};
  write('bundle.json',{schema_version:1,v3_executor:{target:addr(router),code_sha256:routerHash,
    factory:addr(factory),factory_code_sha256:factoryHash,token_code_sha256:tokenHashes},
    fixture:{schema_version:1,state_anchor:h,accounts,block_hashes:[],execution_environment:{
      chain_id:42161,fork:'arbitrum-one-v3-local',block_number:h.block_number+1,
      block_hash:keccak256(state.hash),parent_hash:state.hash,timestamp:h.timestamp,coinbase:sequencer,
      gas_limit:30000000,base_fee:'20000000',
      prevrandao:'0x000000000002917e0000000001948375000000000000003d0001000000000000'}},
    transaction_context:context});
  return {h,context};
}

const {checkRanking,checkSplitRanking,checkOrderedComparison}=require('./arbitrum_v3_oracle.cjs');
const {once}=require('node:events');

function decodeSwap({name,args:[params]}) {
  assert(['exactInput','exactOutput'].includes(name));
  const exactOut=name==='exactOutput';
  const packed=params.path;
  assert.equal(ethers.utils.hexDataLength(packed),43,'expected one V3 hop');
  const first=packed.slice(0,42), last='0x'+packed.slice(48);
  const fee=Number('0x'+packed.slice(42,48));
  assert([500,3000].includes(fee));
  return {fee,exactOut,sell:exactOut?last:first,buy:exactOut?first:last,
    recipient:params.recipient.toLowerCase(),amount:String(exactOut?params.amountOut:params.amountIn)};
}

function decodePlan(router,data) {
  const tx=router.interface.parseTransaction({data});
  if(tx.name!=='multicall') return [decodeSwap(tx)];
  assert(split);
  assert.equal(tx.args[0].length,2);
  const legs=tx.args[0].map(data=>decodeSwap(router.interface.parseTransaction({data})));
  assert.notEqual(legs[0].fee,legs[1].fee);
  return legs;
}

async function control(ready,action) {
  const response=await fetch(ready.url+'/test/'+action,{
    method:'POST',redirect:'error',signal:AbortSignal.timeout(10000)
  });
  assert.equal(response.status,204,action+' '+await response.text());
}

function feeServer({h:parent,from,router,context}, scenario) {
  const iface = new ethers.utils.Interface(['function gasEstimateL1Component(address,bool,bytes) view returns(uint64,uint256,uint256)']);
  async function respond(req,res) {
    let raw='';
    for await (const data of req) raw+=data;
    const {id,method,params}=JSON.parse(raw);
    const child=scenario.child;
    const h=child && ((method==='eth_getBlockByNumber' && params[0]===hex(child.block_number) && (!(reorg||reorgState)||scenario.committed))
      || (method==='eth_call' && params[1]?.blockHash===child.block_hash)) ? child : parent;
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
      const legs=decodePlan(router,calldata);
      let gas=posterGas;
      if(scenario.expensive || (reprice && h===child)) {
        if(split && legs.length===2) gas=1200000n;
        if(!split && legs[0].fee===500) gas=250000n;
      }
      scenario.calls.set(calldata,{legs,gas:String(gas)});
      if(refreshTest) {
        // Count RPCs, not unique calldata. Both heights can price the same plan.
        scenario.trace.push({blockHash:h.block_hash,fee:legs[0].fee,calldataHash:keccak256(calldata),
          ...(reprice?{posterGas:String(gas)}:{})});
        if(scenario.refresh && scenario.trace.length===2) {
          assert.equal(h,parent);
          await control(scenario.refresh,(reorg||reorgState)?'begin':'refresh');
          scenario.refresh=null;
        }
      }
      // The current worker still owns the sole permit until we return the fee.
      // Queue a competing permit holder before the next candidate can start.
      if(scenario.arm && scenario.calls.size===3) {
        await control(scenario.arm,'arm');
        scenario.arm=null;
      }
      result=iface.encodeFunctionResult('gasEstimateL1Component',[gas,sourceFee,10n**9n]);
    }
    res.setHeader('content-type','application/json');
    res.end(JSON.stringify({jsonrpc:'2.0',id,result}));
  }
  return http.createServer((req,res)=>{
    respond(req,res).catch(error=>{
      scenario.feeError??=error;
      if(!res.headersSent) res.statusCode=500;
      if(!res.writableEnded) res.end();
    });
  });
}

// Replay every candidate independently, always restoring the same initial bank.
async function executeCandidate(provider,setup,tokens,candidate,legs) {
  const {from,recipient,router,context,pools}=setup;
  const {transaction,outcome,costs}=candidate;
  assert.equal(transaction.from,from);
  assert.equal(transaction.to,addr(router));
  assert.equal(transaction.value,'0');
  const snap=await provider.send('evm_snapshot',[]);
  const balances=async()=>[await tokens[0].balanceOf(from),await tokens[1].balanceOf(recipient)];
  try {
    const before=await balances();
    const tx=await provider.getSigner(0).sendTransaction({to:addr(router),data:transaction.data,gasLimit:context.gas_limit});
    const receipt=await tx.wait();
    assert.equal(receipt.status,1);
    const iface=pools.get(500).interface;
    const swaps=receipt.logs.filter(log=>log.topics[0]===iface.getEventTopic('Swap'));
    assert.deepEqual(swaps.map(log=>log.address.toLowerCase()),legs.map(l=>addr(pools.get(l.fee))));
    const executed=swaps.map((log,index)=>{
      const {fee,amount,exactOut}=legs[index];
      const {amount0,amount1,recipient:to}=iface.parseLog(log).args;
      assert.equal(to.toLowerCase(),recipient);
      const [deltaIn,deltaOut]=addr(tokens[0])===setup.sell?[amount0,amount1]:[amount1,amount0];
      assert(deltaIn.gt(0)&&deltaOut.lt(0));
      const input=deltaIn.toString(),output=deltaOut.mul(-1).toString();
      assert.equal(exactOut?output:input,amount);
      return {fee,amount,input,output};
    });
    const after=await balances();
    const input=before[0].sub(after[0]).toString(),output=after[1].sub(before[1]).toString();
    const gasUnits=receipt.gasUsed.toString();
    const debit=String(BigInt(context.gas_price)*BigInt(gasUnits));
    assert.equal(executed.reduce((n,l)=>n+BigInt(l.input),0n),BigInt(input));
    assert.equal(executed.reduce((n,l)=>n+BigInt(l.output),0n),BigInt(output));
    assert.equal(input,outcome.actual_input_consumed);
    assert.equal(output,outcome.actual_buy_amount);
    assert.equal(gasUnits,costs.gasUnits);
    assert.equal(debit,costs.payerNetNativeDebit);
    const single=legs.length===1?{fee:legs[0].fee,pool:addr(pools.get(legs[0].fee))}:{};
    return {...single,legs:executed,input,output,gasUnits,debit,ganacheReceipt:receipt.transactionHash};
  } finally {
    assert(await provider.send('evm_revert',[snap]));
  }
}

async function executeIndependentV3Grid(provider,setup,h=setup.h,initialPrice=true) {
  const rows=[];
  const signer=provider.getSigner(0);
  for(const reverse of [false,true]) for(const exactOut of [false,true]) {
    const amount=85000n;
    for(const fee of [500,3000]) {
      const sell=reverse?setup.buy:setup.sell, buy=reverse?setup.sell:setup.buy;
      const path=ethers.utils.solidityPack(['address','uint24','address'],
        exactOut?[buy,fee,sell]:[sell,fee,buy]);
      const deadline=Math.floor(Date.now()/1000)+600;
      const args=exactOut?[path,setup.recipient,deadline,amount.toString(),BigInt(amount*11n/10n).toString()]
        :[path,setup.recipient,deadline,amount.toString(),'0'];
      const data=setup.router.interface.encodeFunctionData(exactOut?'exactOutput':'exactInput',[args]);
      const snap=await provider.send('evm_snapshot',[]);
      try {
        const sellToken=setup.tokens.find(t=>addr(t)===sell), buyToken=setup.tokens.find(t=>addr(t)===buy);
        const beforeSell=await sellToken.balanceOf(setup.from), beforeBuy=await buyToken.balanceOf(setup.recipient);
        const receipt=await (await signer.sendTransaction({to:addr(setup.router),data,gasLimit:setup.context.gas_limit})).wait();
        const input=beforeSell.sub(await sellToken.balanceOf(setup.from)).toString();
        const output=(await buyToken.balanceOf(setup.recipient)).sub(beforeBuy).toString();
        const pool=setup.pools.get(fee);
        const liquidity=BigInt((await pool.liquidity()).toString());
        assert.equal(exactOut?output:input,String(amount));
        if(initialPrice) {
          const expected=oracleV3Swap(amount,reverse,exactOut,fee,liquidity);
          assert.equal(input,String(expected.input));
          assert.equal(output,String(expected.output));
        }
        rows.push({reverse,exactOut,fee,input,output,gasUnits:receipt.gasUsed.toString(),
          debit:String(BigInt(setup.context.gas_price)*BigInt(receipt.gasUsed))});
      } finally {
        assert(await provider.send('evm_revert',[snap]));
      }
      const head=await provider.send('eth_getBlockByNumber',['latest',false]);
      assert.equal(head.hash,h.block_hash,'nested replay changed the branch');
    }
  }
  return rows;
}

async function captureQuote(setup, scenario, ready, exactOut, reverse, contention) {
  const {parseQuoteResponse}=await import('../../../frontend/src/model.js');
  const {from,recipient}=setup;
  const tokens=reverse?[...setup.tokens].reverse():setup.tokens;
  const [sell,buy]=tokens.map(addr);
  const mode=exactOut?'EXACT_OUT':'EXACT_IN';
  const direction=reverse?'ONE_FOR_ZERO':'ZERO_FOR_ONE';
  const {single,calls}=scenario;
  const amount=split?'3000000':single?'1000000':'85000';
  const prefix=(single?'':(contention??scenario.name)+'-')+direction+'-'+mode;
  calls.clear();
  async function post(endpoint, body, reject=false) {
    const r=await fetch(ready.url+endpoint,{method:'POST',redirect:'error',headers:{'content-type':'application/json'},
      body:JSON.stringify(body),signal:AbortSignal.timeout(65000)});
    const raw=await r.text();
    if(scenario.feeError) throw scenario.feeError;
    if((reorg||reorgState) && ['inflight','blocked'].includes(contention)) {
      const failure=JSON.parse(raw);
      if(contention==='inflight') {
        assert.equal(r.status,409,raw.slice(0,600));
        assert.deepEqual(failure,{error:'QUOTE_STATE_CHANGED'});
      } else {
        assert.equal(r.status,503,raw.slice(0,600));
        const h=setup.h;
        assert.deepEqual(failure,{error:'CHAIN_NOT_READY',chainKey:chain,stateWatermark:{
          numberOrSlot:String(h.block_number),blockHash:h.block_hash,timestampMs:String(h.timestamp*1000),
          journalSeq:'1',canonicalEpoch:'1',onlineGeneration:'1'}});
      }
      save(prefix+'-error.json',failure);
      return {status:r.status,error:failure.error};
    }
    assert.equal(r.status,reject?422:200,endpoint+' '+raw.slice(0,600));
    if(reject) {
      const {error}=JSON.parse(raw);
      assert.equal(error,'INDEPENDENT_SIMULATION_UNAVAILABLE');
      return error;
    }
    const name=endpoint==='/v1/quotes'?'quote':endpoint.endsWith('/build')?'build':'execution';
    fs.writeFileSync(path.join(dir,prefix+'-'+name+'.json'),raw+'\n',{flag:'wx'});
    return parseQuoteResponse(raw);
  }
  const req={chainKey:chain,mode,caller:from,recipient,sellToken:sell,buyToken:buy,verification:'FAST',slippageBps:50,
    ...(exactOut?{buyAmount:amount,maxSellAmount:String(BigInt(amount)*11n/10n)}:{sellAmount:amount})};
  if(contention==='busy') scenario.arm=ready;
  const startedAtMs=Date.now();
  const q=await post('/v1/quotes',req);
  // Only the original quote may establish coverage, never the follow-up simulation.
  const inquiries=new Map(calls);
  return {q,req,inquiries,post,tokens,mode,direction,prefix,reverse,exactOut,amount,contention,startedAtMs};
}

async function checkComparisonView(q,req,comparison) {
  const {orderedSingleRouteRows,executionBindingMatches}=await import('../../../frontend/src/model.js');
  const fields={...req,kind:req.mode};
  const steps=q.executionBinding.steps;
  const view={chainKey:req.chainKey,viewId:q.quoteViewId,
    pools:steps.map(s=>({...s,available:true})),
    protocolViews:steps.map(s=>({...s,viewId:s.protocolViewId,ready:true}))};
  assert(await executionBindingMatches(fields,q,view),'frontend rejected the execution binding');
  const rows=await orderedSingleRouteRows(fields,q);
  if(!comparison) {
    assert.deepEqual(rows,[]);
    return;
  }
  assert.equal(rows.length,2);
  assert(rows[0][1].includes(comparison.singleObjectiveAtoms));
  assert(rows[0][1].includes('L1 数据费估计'));
  const change=req.mode==='EXACT_OUT'?'少付':'多收';
  assert(rows[1][1].includes(change+' '+comparison.improvementAtoms+'（最小单位）'));
  const mutations={
    missing:x=>delete x.quality.orderedSingleRouteComparison,
    gain:x=>x.quality.orderedSingleRouteComparison.improvementAtoms='0',
    plan:x=>x.quality.orderedSingleRouteComparison.singlePlan.allocation.routes[0].amount_in='1',
    singleFee:x=>x.quality.costRanking.candidateExecutions[comparison.singlePlanHash].costs.l1DataNative='0',
    selectedFee:x=>x.quality.costRanking.selectedExecution.costs.l1DataNative='0',
    seal:x=>x.costs.sourceEvidence.orderedSingleRouteComparisonHash='0'.repeat(64),
  };
  for(const [name,change] of Object.entries(mutations)) {
    const altered=structuredClone(q);
    change(altered);
    assert.equal(await executionBindingMatches(fields,altered,view),false,name);
  }
  return {...comparison,frontendMutationsRejected:Object.keys(mutations)};
}

// Ganache signs with its own disposable accounts. No keys leave the VM, and
// only the public verification result is retained by the replay.
async function verifyV3Signature(provider,ready,endpoint,build,otherAccount){
  const {transaction:t,transactionContext:c,buildHash,quoteId}=build;
  const tx={from:t.from,to:t.to,data:t.data,value:'0x0',chainId:hex(c.chain_id),
    nonce:hex(c.nonce),gas:hex(c.gas_limit),gasPrice:hex(c.gas_price)};
  const sign=async patch=>{
    const signedTransaction=await provider.send('eth_signTransaction',[{...tx,...patch}]);
    return {buildHash,signedTransaction,transactionHash:keccak256(signedTransaction)};
  };
  const valid=await sign({});
  const submit=async (checkV3Signed,options,status,label)=>{
    const response=await fetch(ready.url+endpoint,{method:'POST',redirect:'error',
      headers:{'content-type':'application/json'},signal:AbortSignal.timeout(65000),
      body:JSON.stringify({checkV3LocalSimulation:true,checkV3Signed,...options})});
    const raw=await response.text();
    assert(!raw.toLowerCase().includes(valid.signedTransaction.slice(2)));
    if(checkV3Signed) assert(!raw.toLowerCase().includes(checkV3Signed.signedTransaction.slice(2)));
    assert.equal(response.status,status,label);
    const result=JSON.parse(raw);
    if(status!==200)assert(result.error===(status===400?'INVALID_BUILD_REQUEST':'V3_SIGNED_MISMATCH'),label);
    return result;
  };
  const result=await submit(valid,{},200,'V3 signature check');
  assert.deepEqual(result,{quoteId,buildHash,transactionHash:valid.transactionHash,caller:t.from,
    signatureVerified:true,submitted:false,ready:false,productionReady:false});
  const invalid={
    wrongCaller:await sign({from:otherAccount}),
    wrongNonce:await sign({nonce:hex(c.nonce+1)}),
    wrongFee:await sign({gasPrice:hex(BigInt(c.gas_price)+1n)}),
    changedCall:await sign({data:t.data+'00'}),
    wrongHash:{...valid,transactionHash:'0x'+'11'.repeat(32)},
    wrongBuild:{...valid,buildHash:'1'.repeat(64)}
  };
  for(const [key,body] of Object.entries(invalid))await submit(body,{},422,key);
  await submit(valid,{checkV3LocalSimulation:false},400,'without simulation');
  await submit(valid,{checkBaseFunding:true},400,'conflicting adapter');
  await submit(null,{},400,'null');
  assert.equal(await provider.getTransactionCount(t.from),c.nonce);
  assert((await provider.send('eth_getTransactionByHash',[valid.transactionHash]))===null);
  return {result,rejected:[...Object.keys(invalid),'withoutSimulation','conflict','null']};
}

async function verifyBuild(provider,setup,ready,record,sim,winner) {
  const {v3BuildAvailable,v3BuildMatches}=await import('../../../frontend/src/model.js');
  const {hash}=await import('../../../frontend/test/build-fixture.js');
  const {q,req,post,exactOut,prefix}=record;
  const {from,recipient,router}=setup;
  const endpoint='/v1/quotes/'+q.quoteId+'/build';
  const request={checkV3LocalSimulation:true};
  const conflicts=['checkEvmSimulation','checkBaseFunding','checkLfjSimulation','sharedDagCandidateHash'];
  for(const key of conflicts){
    const r=await fetch(ready.url+endpoint,{method:'POST',redirect:'error',headers:{'content-type':'application/json'},
      body:JSON.stringify({...request,[key]:key.endsWith('Hash')?'a'.repeat(64):true}),signal:AbortSignal.timeout(5000)});
    assert.equal(r.status,400,key);
    assert.equal((await r.json()).error,'INVALID_BUILD_REQUEST',key);
  }
  const build=await post(endpoint,request);
  const {buildHash,...payload}=build;
  assert.equal(buildHash,hash(payload));
  assert.equal(build.simulationEvidenceHash,hash(sim));
  assert.equal(build.executionScope,'SELECTED_QUOTE');
  assert.equal(build.transactionCommitment,hash([sim.transaction,sim.transactionContext]));
  for(const key of ['transaction','transactionContext','executor','bindingHash','fees','costs','bundleHash','routeLimits'])
    assert.deepEqual(build[key],sim[key],key);
  for(const key of ['planHash','quoteViewId','quoteId','snapshotRef','executionBindingHash'])
    assert.deepEqual(build[key],q[key],key);
  for(const key of ['signed','submitted','ready','verified','productionReady','independentExecutionVerified'])
    assert.equal(build[key],false,key);
  assert.equal(build.requiresSignature,true);
  assert.equal(build.quoteKind,q.kind);
  assert.equal(build.expiresAtMs,q.validity.expiresAtMs);
  assert.equal(build.costsHash,q.executionBinding.costsHash);
  assert.equal(build.executionAdapterVersion,'uniswap-v3-swap-router/2');
  assert.equal(build.simulatorVersion,ready.simulator);
  const limit=exactOut?q.maxSellAmount:q.sellAmount;
  const approval=build.approvalForMaximumInput;
  assert.equal(approval.requiredInput,limit);
  assert.equal(approval.observedAllowance,'1000000000');
  assert.equal(approval.status,'SUFFICIENT');
  assert.equal(approval.spender,addr(router));
  assert.equal(approval.owner,from);
  assert.equal(approval.token,req.sellToken);
  assert.equal(build.legs.length,winner.legs.length);
  // Encode from Ganache's observed per-leg amounts and the quote, independently
  // of both the build response and the browser's own ABI implementation.
  const basis=BigInt(exactOut?q.consumedIn:q.grossBuyAmount);
  const slack=exactOut?BigInt(limit)-basis:basis-BigInt(q.minBuyAmount);
  let sum=0n,used=0n;
  const calls=winner.legs.map(({input,output,fee},i)=>{
    sum+=BigInt(exactOut?input:output);
    const share=slack*sum/basis-used;
    used+=share;
    const maxInput=String(BigInt(input)+(exactOut?share:0n));
    const minOutput=String(BigInt(output)-(exactOut?0n:share));
    assert.deepEqual(build.routeLimits[i],{maxInput,minOutput});
    const leg=build.legs[i];
    assert.equal(leg.quoted_input,input);
    assert.equal(leg.quoted_output,output);
    assert.equal(leg.input_limit,maxInput);
    assert.equal(leg.min_output,minOutput);
    assert.equal(leg.hops[0].pool_id,addr(setup.pools.get(fee)));
    const path=ethers.utils.solidityPack(['address','uint24','address'],
      exactOut?[req.buyToken,fee,req.sellToken]:[req.sellToken,fee,req.buyToken]);
    const expiry=Math.floor(q.validity.expiresAtMs/1000);
    const args=[path,recipient,expiry,...(exactOut?[minOutput,maxInput]:[maxInput,minOutput])];
    return router.interface.encodeFunctionData(exactOut?'exactOutput':'exactInput',[args]);
  });
  assert.equal(used,slack);
  assert.equal(build.transaction.data,calls.length===1?calls[0]:router.interface.encodeFunctionData('multicall',[calls]));
  const view=ready.view;
  assert(v3BuildAvailable(q,view));
  for(const leg of build.legs)for(const hop of leg.hops)
    assert.equal(view.pools.find(p=>p.poolId===hop.pool_id).execution.v3SignedCheck,true);
  const signature=await verifyV3Signature(provider,ready,endpoint,build,recipient);
  assert(await v3BuildMatches(build,q,from,view),'frontend rejected '+prefix);
  assert.equal(await v3BuildMatches(build,q,recipient,view),false);
  const mutations={
    buildHash:b=>b.buildHash='0'.repeat(64),
    binding:b=>b.executionBindingHash='f'.repeat(64),
    simulation:b=>b.simulationEvidenceHash='invalid',
    calldata:b=>b.transaction.data='0x',
    nonce:b=>b.transactionContext.nonce++,
    target:b=>b.executor.target=recipient,
    limits:b=>b.routeLimits[0].maxInput='0',
    debit:b=>b.legs[0].quoted_input='0',
    allowance:b=>b.approvalForMaximumInput.requiredInput='0',
    fee:b=>b.fees.evmFeeWei='0',
    authority:b=>b.authority='PUBLIC_VERIFIED',
    ...Object.fromEntries(['signed','submitted','ready','verified','productionReady','independentExecutionVerified']
      .map(field=>[field,b=>b[field]=true]))
  };
  for (const [name,mutate] of Object.entries(mutations)) {
    const changed=structuredClone(build);
    delete changed.buildHash;
    mutate(changed);
    if(name==='calldata') changed.transactionCommitment=hash([changed.transaction,changed.transactionContext]);
    if(name!=='buildHash') changed.buildHash=hash(changed);
    assert.equal(await v3BuildMatches(changed,q,from,view),false,name);
  }
  const {reviewV3InVm}=await import('../../../frontend/test/v3-wallet-vm.mjs');
  const wallet=await reviewV3InVm(provider,build,q,view,record.tokens,
    samples=>save(prefix+'-receipts.json',samples),liveBuild?{dir,prefix,url:ready.url,req:record.req}:undefined);
  const returns=build.legs.map(leg=>abi.encode(['uint256'],[exactOut?leg.quoted_input:leg.quoted_output]));
  assert.equal(wallet.output,returns.length===1?returns[0]:abi.encode(['bytes[]'],[returns]));
  assert.equal(signature.result.transactionHash,wallet.success.result.hash);
  if(liveBuild){
    // The independent reference signature and the browser export must identify
    // the same transaction on all four mutually exclusive snapshot branches.
    const {handoff}=wallet;
    assert.equal(handoff.signatures,1);
    assert.equal(handoff.accountRequests,1);
    assert.equal(handoff.downloads,1);
    assert(handoff.downloadMatched===true && handoff.unsubmittedBeforeHandoff===true);
    assert.equal(handoff.transactionHash,signature.result.transactionHash);
    for(const name of ['success','reverted','multiSuccess','multiReverted']){
      const {result,rawSubmission}=wallet[name];
      assert.equal(rawSubmission.transactionHash,handoff.transactionHash);
      assert.equal(result.hash,handoff.transactionHash);
      assert.equal(rawSubmission.nonceBefore,String(build.transactionContext.nonce));
      assert.equal(rawSubmission.nonceAfter,String(BigInt(build.transactionContext.nonce)+1n));
      assert.equal(rawSubmission.duplicateBlocked,true);
      const reverted=name==='reverted'||name==='multiReverted';
      assert.equal(result.status,reverted?'REVERTED':'SUCCESS');
      assert.equal(result.spent,reverted?'0':q.consumedIn);
      assert.equal(result.received,reverted?'0':q.grossBuyAmount);
    }
  }
  return {prefix,buildHash,conflicts,mutationsRejected:Object.keys(mutations),callerMismatchRejected:true,wallet,signature};
}

async function replay(provider,setup,scenario,ready,record) {
  const {quoteFeesMatch,arbitrumCommitmentMatches,quoteBudgetText}=await import('../../../frontend/src/model.js');
  const {q,req,inquiries,post,tokens,mode,direction,prefix,reverse,exactOut,amount,contention,startedAtMs}=record;
  const {router,recipient}=setup;
  const {sellToken:sell,buyToken:buy}=req;
  const {single,expensive,budget}=scenario;
  const cost=q.quality.costRanking;
  const budgetText=quoteBudgetText(q.quality);
  const busy=contention==='busy';
  const priced=inquiries.size;
  if(contention) {
    assert.equal(budgetText,(busy?'成本模拟资源繁忙':'成本模拟次数上限')+' / 成本计价中断');
    assert.equal(priced,busy?3:busyPlans);
  }
  // Finishing exactly at the cap does not itself prove a candidate was skipped.
  const truncated=cost.unavailableReasons.MAX_SIMULATION_PLANS>0;
  assert.equal(q.quality.budgetReasons.includes('SIMULATION_LIMIT'),truncated);
  assert.equal(budgetText.includes('成本模拟次数上限'),truncated);
  assert.equal(cost.simulationBudgetExhausted,truncated||busy);
  if(truncated) {
    assert.equal(q.quality.budgetExhausted,true);
    assert.equal(cost.simulationAttempts,cost.maxSimulationPlans);
  }
  if(split) {
    assert.equal(q.quality.allocationSearch.configuredMaxSplits,2);
    assert.equal(q.quality.allocationSearch.splitParts,4);
    assert.equal(cost.maxSimulationPlans,contention?busyPlans:budget?1:16);
    assert.equal(cost.simulationAttempts,priced+Number(busy));
    assert.match(q.quality.optimalityClaim,/^ARBITRUM_ESTIMATED_FEE_OBJECTIVE_WITHIN_EVALUATED_/);
    if(budget) {
      assert.equal(inquiries.size,1);
      assert(truncated);
    } else {
      assert([...inquiries.values()].some(i=>i.legs.length===2),'split was never priced');
      assert([...inquiries.values()].some(i=>i.legs.length===1 && i.legs[0].fee===500),'missing baseline');
    }
  } else {
    const expected=single?[3000]:[500,3000];
    assert.deepEqual([...inquiries.values()].map(i=>i.legs[0].fee).sort((a,b)=>a-b),expected,prefix+' fee inquiries');
  }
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
  assert.equal(exactOut?q.grossBuyAmount:q.consumedIn,amount);
  const selected=decodePlan(router,sim.transaction.data);
  const fee=selected.length===1?selected[0].fee:undefined;
  if(split) {
    assert.equal(selected.length,expensive||budget?1:2);
    if(expensive||budget) assert.equal(fee,500);
  } else assert.equal(fee,single||expensive?3000:500);
  assert.deepEqual(q.routes.map(r=>(r.path??r).edges.map(e=>e.pool_id)),selected.map(l=>[addr(setup.pools.get(l.fee))]));
  assert(inquiries.has(sim.transaction.data));
  assert.equal(sim.transaction.to,addr(router));
  assert.equal(sim.costs.l1DataNative,String(sourceFee*posterGas));
  assert.equal(q.quality.costRanking.costAdjustmentApplied,true);
  const total=BigInt(sim.costs.payerNetNativeDebit)+sourceFee*posterGas;
  assert.equal(q.costs.estimatedPayerNetNativeDebit,String(total));
  const divisor=10n**10n;
  assert.equal(q.feeAdjustedAmount.feeAtoms,String((total+divisor-1n)/divisor));

  const {candidateExecutions,selectedPlanHash}=q.quality.costRanking;
  assert.equal(candidateExecutions[selectedPlanHash].transaction.data,sim.transaction.data);
  assert.equal(Object.keys(candidateExecutions).length,inquiries.size);
  const baseline=new Map(),candidates=[];
  for(const [planHash,candidate] of Object.entries(candidateExecutions)) {
    const data=candidate.transaction.data;
    const inquiry=inquiries.get(data);
    assert(inquiry,'missing quote-time inquiry');
    inquiries.delete(data);
    const {legs,gas}=inquiry;
    assert.equal(legs.reduce((n,l)=>n+BigInt(l.amount),0n),BigInt(amount));
    for(const leg of legs) {
      assert(BigInt(leg.amount)>0n);
      assert.deepEqual(leg,{fee:leg.fee,exactOut,sell,buy,recipient,amount:leg.amount});
    }
    const costs=candidate.costs;
    assert.deepEqual(costs.arbitrumFeeEstimate.anchor,setup.h);
    assert.equal(costs.arbitrumFeeEstimate.gasEstimateForL1,gas);
    assert.equal(costs.l1DataNative,String(sourceFee*BigInt(gas)));
    const receipt=await executeCandidate(provider,setup,tokens,candidate,legs);
    if(!split) baseline.set(receipt.fee,receipt.debit);
    candidates.push({...receipt,planHash,posterGas:gas,calldataHash:keccak256(data)});
  }
  assert.equal(inquiries.size,0);
  const winner=candidates.find(c=>c.planHash===selectedPlanHash);
  assert.equal(winner.input,q.consumedIn);
  assert.equal(winner.output,q.grossBuyAmount);
  const ranking=split?checkSplitRanking({q,sim,req,reverse,sourceFee,candidates,expensive,budget,
    ...(contention?{contention,maxPlans:busyPlans}:{})})
    :single?undefined:checkRanking({q,sim,req,reverse,fee,expensive,sourceFee,baseline});
  const comparison=checkOrderedComparison(q,req,candidates,ranking?.scores);
  const orderedComparison=await checkComparisonView(q,req,comparison);
  return {scenario:contention??scenario.name,mode,direction,verifiedQuoteError,verifiedSimulationError,frontendFeesMatched:true,
    orderedComparison,build:checkBuild?await verifyBuild(provider,setup,ready,record,sim,winner):undefined,
    ...(contention?{requestHash:q.requestHash,quoteId:q.quoteId,priced,startedAtMs,
      expiresAtMs:q.validity.expiresAtMs,unavailableReasons:cost.unavailableReasons}:{}),
    input:q.consumedIn,output:q.grossBuyAmount,feeAtoms:q.feeAdjustedAmount.feeAtoms,budgetText,
    attempts:cost.simulationAttempts,budgetReasons:q.quality.budgetReasons,selectedPlanHash,
    posterWei:sim.costs.l1DataNative,ganacheReceipt:winner.ganacheReceipt,fee,candidates,ranking};
}

async function quotePair(setup,scenario,ready,exactOut,reverse) {
  const first=await captureQuote(setup,scenario,ready,exactOut,reverse,contentionTest?'busy':undefined);
  if(!contentionTest) return [first];
  assert.equal(scenario.arm,null,'did not queue the competing worker');
  await control(ready,'held');
  await control(ready,'release');
  // Reissue before simulating either quote. The original must still be valid
  // when the retry starts, and neither a new snapshot nor a restart may help.
  assert(Date.now()<first.q.validity.expiresAtMs,'busy quote expired before retry');
  const next=await captureQuote(setup,scenario,ready,exactOut,reverse,'recovered');
  assert(next.startedAtMs<first.q.validity.expiresAtMs);
  assert.deepEqual(next.req,first.req);
  assert.match(first.q.requestHash,/^[0-9a-f]{64}$/);
  assert.equal(next.q.requestHash,first.q.requestHash);
  assert.equal(next.q.quoteViewId,first.q.quoteViewId);
  assert.notEqual(next.q.quoteId,first.q.quoteId);
  assert(next.inquiries.size>first.inquiries.size,'no fresh pricing after releasing admission');
  return [first,next];
}

async function checkRepricedRefresh(provider,setup,refreshed,fresh,cached) {
  assert.deepEqual(refreshed.trace.map(t=>t.posterGas),['321','321','250000']);
  assert.equal(refreshed.trace[2].fee,500);
  assert.notEqual(refreshed.q.planHash,fresh.q.planHash);
  assert.equal(cached.q.planHash,fresh.q.planHash);
  assert.deepEqual(cached.q.feeAdjustedAmount,fresh.q.feeAdjustedAmount);
  assert.deepEqual(cached.q.costs,fresh.q.costs);
  assert.deepEqual(cached.q.routes,fresh.q.routes);
  for(const record of [refreshed,fresh]) {
    const {q,req,reverse,exactOut,amount,tokens,inquiries}=record;
    const {selectedExecution,candidateExecutions}=q.quality.costRanking;
    const baseline=new Map();
    for(const candidate of Object.values(candidateExecutions)) {
      const {legs,gas}=inquiries.get(candidate.transaction.data);
      const fee=legs[0].fee;
      assert.deepEqual(legs,[{fee,exactOut,amount,sell:req.sellToken,buy:req.buyToken,recipient:req.recipient}]);
      assert.equal(gas,fee===500?'250000':'321');
      const {costs}=candidate;
      assert.equal(costs.arbitrumFeeEstimate.baseFee,String(sourceFee));
      assert.equal(costs.arbitrumFeeEstimate.gasEstimateForL1,gas);
      const receipt=await executeCandidate(provider,setup,tokens,candidate,legs);
      const posterWei=sourceFee*BigInt(gas);
      const total=BigInt(receipt.debit)+posterWei;
      assert.equal(costs.l1DataNative,String(posterWei));
      assert.equal(costs.estimatedPayerNetNativeDebit,String(total));
      baseline.set(fee,receipt.debit);
      if(candidate===candidateExecutions[q.planHash]) {
        record.fee=fee;
        assert.equal(fee,record===refreshed?500:3000);
        assert.deepEqual(q.routes.map(r=>(r.path??r).edges.map(e=>e.pool_id)),[[receipt.pool]]);
        assert.deepEqual(q.costs.arbitrumFeeEstimate,costs.arbitrumFeeEstimate);
        assert.equal(q.costs.estimatedPayerNetNativeDebit,String(total));
        const atoms=(total+10n**10n-1n)/(10n**10n);
        const gross=BigInt(exactOut?receipt.input:receipt.output);
        assert.equal(q.feeAdjustedAmount.baseAtoms,String(gross));
        assert.equal(q.feeAdjustedAmount.feeAtoms,String(atoms));
        assert.equal(q.feeAdjustedAmount.signedAmountAtoms,String(exactOut?gross+atoms:gross-atoms));
      }
    }
    if(record===fresh) record.ranking=checkRanking({q,sim:selectedExecution,req,reverse,
      fee:record.fee,expensive:true,sourceFee,baseline});
  }
  assert.equal(refreshed.q.feeAdjustedAmount.baseAtoms,fresh.ranking.candidates[0].gross);
  cached.fee=fresh.fee;
}

async function refreshQuotes(provider,setup,scenario,ready,exactOut,reverse) {
  let oldBranch,pricedFees=[500,3000];
  const netBest=rows=>rows.reduce((a,b)=>(exactOut?BigInt(a.net)<BigInt(b.net):BigInt(a.net)>BigInt(b.net))?a:b);
  const branchCandidates=(rows,pools)=>{
    const selected=rows.filter(r=>r.reverse===reverse&&r.exactOut===exactOut);
    assert.equal(selected.length,2);
    return selected.map(row=>{
      const gross=BigInt(exactOut?row.input:row.output),feeAtoms=ceilDiv(BigInt(row.debit)+sourceFee*posterGas,10n**10n);
      return {fee:row.fee,pool:pools.find(p=>p.fee_numerator===row.fee).pool_id,gross:String(gross),feeAtoms:String(feeAtoms),
        net:String(exactOut?gross+feeAtoms:gross-feeAtoms),input:row.input,output:row.output,gasUnits:row.gasUnits};
    });
  };
  // Two ordinary candidates per view. The second parent inquiry advances
  // the replica before the worker returns, leaving one of three attempts.
  scenario.refresh=ready;
  const child=scenario.child;
  const workerHash=scenario.workerHash;
  const quote=async phase=>{
    scenario.trace=[];
    const record=await captureQuote(setup,scenario,ready,exactOut,reverse,phase);
    const {q}=record;
    if(reorgState && phase==='fresh') {
      const parentPools=JSON.parse(fs.readFileSync(path.join(dir,'pools.json')));
      const childPools=JSON.parse(fs.readFileSync(path.join(dir,'next','pools.json')));
      assert.notDeepEqual(parentPools,childPools);
      const selected=q.routes.flatMap(r=>(r.path??r).edges??[]).map(e=>e.pool_id);
      assert(selected.length>0,'state-changing reorg must select a pool');
      record.stateBranches={...oldBranch,parentBlock:setup.h.block_hash,childBlock:child.block_hash,
        parentPools,childPools,selectedPools:selected,netAmount:q.feeAdjustedAmount.signedAmountAtoms};
      record.stateBranches.grossBuyAmount=q.grossBuyAmount;
      record.stateBranches.consumedIn=q.consumedIn;
    }
    const ranking=q.quality.costRanking;
    if(reorgState && phase==='fresh') {
      const replayed=[];
      for(const c of Object.values(ranking.candidateExecutions)) {
        const legs=record.inquiries.get(c.transaction.data)?.legs;
        assert(legs?.length===1,'reorg-state expects single-pool candidates');
        const replay=await executeCandidate(provider,setup,record.tokens,c,legs);
        const fee=legs[0].fee;
        const expectedNative=BigInt(replay.debit)+sourceFee*posterGas;
        assert.equal(c.costs.estimatedPayerNetNativeDebit,String(expectedNative));
        const feeAtoms=ceilDiv(BigInt(c.costs.estimatedPayerNetNativeDebit),10n**10n);
        const gross=exactOut?BigInt(replay.input):BigInt(replay.output);
        replayed.push({fee,pool:addr(setup.pools.get(fee)),gross:String(gross),
          feeAtoms:String(feeAtoms),net:String(exactOut?BigInt(replay.input)+feeAtoms:gross-feeAtoms)});
      }
      const old=record.stateBranches.oldCandidates;
      const current=reorgStateSelftest==='stale'?old.map(c=>({...c})):branchCandidates(scenario.newIndependent,record.stateBranches.childPools);
      record.stateBranches.candidates=current;
      const newWinner=netBest(current);
      // Every priced production candidate equals the independent child-branch execution.
      for(const c of replayed) {
        const own=current.find(x=>x.fee===c.fee);
        assert.deepEqual([c.pool,c.gross,c.feeAtoms,c.net],[own.pool,own.gross,own.feeAtoms,own.net],'production candidate differs from the child branch');
      }
      // A skipped candidate must be disclosed and lose even with a zero fee.
      const skipped=current.filter(c=>!replayed.some(x=>x.fee===c.fee));
      assert.equal(ranking.optimizer.zero_fee_dominated_candidates??0,skipped.length);
      for(const c of skipped) assert(exactOut?BigInt(c.gross)>=BigInt(newWinner.net):BigInt(c.gross)<=BigInt(newWinner.net),'skipped candidate could win');
      record.stateBranches.skipped=skipped.map(c=>c.fee);
      const moved=['gross','net'].map(k=>[current.find(c=>c.fee===500)[k],old.find(c=>c.fee===500)[k]]);
      for(const [a,b] of moved) assert.notEqual(a,b,'500 pool amount must change after swap');
      assert.deepEqual([...new Set(record.stateBranches.selectedPools)],[newWinner.pool],'production selected pool is not the independent net optimum');
      assert.equal(exactOut?q.consumedIn:q.grossBuyAmount,newWinner.gross);
      assert.equal(q.feeAdjustedAmount.signedAmountAtoms,newWinner.net);
      const oldWinner=old.find(c=>c.fee===record.stateBranches.oldSelected);
      assert.notDeepEqual([oldWinner.pool,oldWinner.gross,oldWinner.net],[newWinner.pool,newWinner.gross,newWinner.net],'new quote must differ from the old branch');
      record.stateBranches.oldSelectedPool=oldWinner.pool;
      record.stateBranches.newSelectedPool=newWinner.pool;
      pricedFees=replayed.map(c=>c.fee).sort((a,b)=>a-b);
    }
    assert.equal(q.snapshotRef.block.hash,child.block_hash);
    assert.equal(q.snapshotRef.block.number_or_slot,child.block_number);
    assert.equal(q.snapshotRef.block.parent_hash,child.parent_hash);
    assert.equal(q.snapshotRef.journal_seq,(reorg||reorgState)?3:2);
    assert.equal(q.snapshotRef.online_generation,(reorg||reorgState)?1:2);
    assert.equal(q.snapshotRef.canonical_epoch,(reorg||reorgState)?2:1);
    assert.equal(q.searchPolicyLimits.evmCandidateCostMaxPlans,refreshPlans);
    assert.equal(ranking.maxSimulationPlans,refreshPlans);
    assert.equal(ranking.costAdjustmentApplied,true);
    assert.equal(ranking.simulationAttempts,phase==='refresh'?1:pricedFees.length);
    assert.equal(ranking.simulationRetryable,phase==='refresh');
    assert.equal(ranking.simulationBudgetExhausted,phase==='refresh');
    assert.equal(q.quality.budgetReasons.includes('SIMULATION_LIMIT'),phase==='refresh');
    assert.deepEqual(ranking.unavailableReasons,phase==='refresh'?{MAX_SIMULATION_PLANS:1}:{});
    const attempts=ranking.requestAttempts;
    if(phase==='refresh') {
      assert.equal(scenario.refresh,null);
      assert.deepEqual(attempts,{previousSimulationPlans:2,simulationPlans:3,
        previousOpTemplates:0,opTemplates:0,reused:false});
      assert.deepEqual(scenario.trace.slice(0,2).map(t=>t.blockHash),[setup.h.block_hash,setup.h.block_hash]);
      assert.deepEqual(scenario.trace.slice(0,2).map(t=>t.fee).sort((a,b)=>a-b),[500,3000]);
    } else assert.equal(attempts,undefined);
    const trace=scenario.trace.slice(phase==='refresh'?2:0);
    assert(trace.every(t=>t.blockHash===child.block_hash));
    const candidates=Object.values(ranking.candidateExecutions);
    assert.equal(candidates.length,ranking.simulationAttempts);
    for(const c of candidates) {
      assert.equal(c.workerHash,workerHash);
      assert.equal(c.outcome.simulator_version,ready.simulator);
      assert.deepEqual(c.costs.arbitrumFeeEstimate.anchor,child);
    }
    if(phase==='cached') assert.equal(trace.length,0);
    else assert.deepEqual(trace.map(t=>t.calldataHash).sort(),
      candidates.map(c=>keccak256(c.transaction.data)).sort());
    assert.deepEqual(ranking.selectedExecution,ranking.candidateExecutions[q.planHash]);
    assert.equal(ranking.selectedExecution.outcome.actual_buy_amount,q.grossBuyAmount);
    assert.equal(ranking.selectedExecution.outcome.actual_input_consumed,q.consumedIn);
    return {...record,trace:scenario.trace};
  };
  if(reorg||reorgState) {
    scenario.committed=false;
    scenario.trace=[];
    const inflight=await captureQuote(setup,scenario,ready,exactOut,reverse,'inflight');
    if(reorgState) {
      const parentPools=JSON.parse(fs.readFileSync(path.join(dir,'pools.json')));
      const oldCandidates=branchCandidates(scenario.oldIndependent,parentPools);
      const oldSelected=netBest(oldCandidates).fee;
      oldBranch={oldCandidates,oldSelected};
    }
    assert.equal(scenario.refresh,null);
    assert.deepEqual(scenario.trace.map(t=>t.blockHash),[setup.h.block_hash,setup.h.block_hash]);
    assert.deepEqual(scenario.trace.map(t=>t.fee).sort((a,b)=>a-b),[500,3000]);
    const trace=scenario.trace;
    scenario.trace=[];
    const blocked=await captureQuote(setup,scenario,ready,exactOut,reverse,'blocked');
    assert.deepEqual(blocked.req,inflight.req);
    assert.deepEqual(scenario.trace,[]);
    await control(ready,'commit');
    scenario.committed=true;
    const fresh=await quote('fresh');
    const cached=await quote('cached');
    for(const r of [fresh,cached]) {
      assert.deepEqual(r.req,inflight.req);
      assert.equal(r.q.requestHash,fresh.q.requestHash);
      assert.equal(r.q.quoteViewId,fresh.q.quoteViewId);
      assert(r.startedAtMs<fresh.q.validity.expiresAtMs);
    }
    assert.deepEqual(fresh.trace.map(t=>t.fee).sort((a,b)=>a-b),pricedFees);
    assert.equal(cached.q.quoteId,fresh.q.quoteId);
    assert.deepEqual(cached.q.quality.costRanking,fresh.q.quality.costRanking);
    assert.deepEqual(cached.q.routes,fresh.q.routes);
    assert.deepEqual(cached.q.feeAdjustedAmount,fresh.q.feeAdjustedAmount);
    return [{...inflight,trace},{...blocked,trace:[]},fresh,cached].map(({q,direction,mode,prefix,trace,stateBranches},index)=>({
      direction,mode,prefix,trace,workerHash,status:q.status??200,error:q.error,
      quoteId:q.quoteId,planHash:q.planHash,snapshotRef:q.snapshotRef,
      ...(index===2&&stateBranches?{stateBranches}: {})}));
  }
  const refreshed=await quote('refresh');
  const fresh=await quote('fresh');
  const cached=await quote('cached');
  for(const r of [fresh,cached]) {
    assert.deepEqual(r.req,refreshed.req);
    assert.equal(r.q.requestHash,refreshed.q.requestHash);
    assert.equal(r.q.quoteViewId,refreshed.q.quoteViewId);
    assert(r.startedAtMs<refreshed.q.validity.expiresAtMs);
  }
  assert.notEqual(fresh.q.quoteId,refreshed.q.quoteId);
  assert.equal(cached.q.quoteId,fresh.q.quoteId);
  assert.deepEqual(cached.q.quality.costRanking,fresh.q.quality.costRanking);
  // Keep independent contract replay outside the timed three-request sequence.
  if(reprice) await checkRepricedRefresh(provider,setup,refreshed,fresh,cached);
  return [refreshed,fresh,cached].map(({q,direction,mode,prefix,trace,fee,ranking,stateBranches})=>({
    direction,mode,prefix,trace,workerHash,quoteId:q.quoteId,planHash:q.planHash,fee,ranking,
    attempts:q.quality.costRanking.simulationAttempts,requestAttempts:q.quality.costRanking.requestAttempts,
    ...(stateBranches?{stateBranches}: {})}));
}

function configure({h,sell,buy,router},rpc,folder,write) {
  const config=JSON.parse(fs.readFileSync(path.join(root,'dex-router/config/config-test.yaml')));
  config.chains=[{...config.chains[0],key:chain,genesis_hash:genesis,rpc_urls:[rpc]}];
  config.api.quote_timeout_ms=60000;
  const fixtureLifetimeMs=split?600000:300000;
  Object.assign(config.routing,{quote_ttl_ms:60000,max_splits:1,max_state_age_ms:fixtureLifetimeMs});
  if(split) Object.assign(config.routing,{max_splits:2,split_parts:4});
  const prices=JSON.parse(execFileSync('python3.11',['-c',`
from native_valuation_vectors import policy,sign
import json,sys
h,tokens,lifetime=json.load(sys.stdin)
a={k:h[k] for k in ('chain_key','genesis_hash','block_number','block_hash','parent_hash')}
a['timestamp_ms']=h['timestamp']*1000
p=[policy(h['chain_key'],h['genesis_hash'],t) for t in tokens]
for i in p: i.update(max_age_ms=lifetime,max_validity_ms=lifetime)
print(json.dumps([p,[sign(i,a,1,10**10,until=a['timestamp_ms']+lifetime) for i in p]]))
`],{cwd:__dirname,input:JSON.stringify([h,[sell,buy],fixtureLifetimeMs])}));
  write('prices.json',{schema_version:1,prices:prices[1]});
  Object.assign(config.simulation,{backend:'revm-fixture',state_file:path.join(folder,'bundle.json'),
    allowed_targets:[addr(router)],max_state_bytes:8388608,max_state_reads:8192,
    max_instructions:2000000,max_memory_bytes:67108864,timeout_ms:30000,concurrency:1,
    candidate_cost_max_plans:refreshTest?refreshPlans:contentionTest?busyPlans:split?16:4,arbitrum_fee_rpc_url:rpc,
    native_valuation:{observations_file:path.join(folder,'prices.json'),policies:prices[0]}});
  write('config-test.yaml',config);
  return config;
}

async function main(){
  fs.mkdirSync(dir);
  const g=ganache.provider({chain:{chainId:42161,hardfork:'shanghai'},
    miner:{blockGasLimit:30000000,timestampIncrement:0},wallet:{deterministic:true},logging:{quiet:true}});
  const provider=new ethers.providers.Web3Provider(g);
  let node;
  try {
    const setup=await bank(provider);
    const scenario={calls:new Map()};
    if(reorgState) scenario.oldIndependent=await executeIndependentV3Grid(provider,setup);
    node=feeServer(setup,scenario);
    await new Promise(resolve=>node.listen(0,'127.0.0.1',resolve));
    const rpc='http://127.0.0.1:'+node.address().port;
    const config=configure(setup,rpc,dir,save);
    if(refreshTest) {
      fs.mkdirSync(path.join(dir,'next'));
      const write=(name,data)=>save(path.join('next',name),data);
      if(reorg||reorgState) assert(await provider.send('evm_revert',[setup.fork]));
      if(reorgState) {
        // The swap is sent by the funded fixture contract. It is distinct
        // from the quote caller and recipient, so their nonce and allowance
        // remain part of the captured state on both branches.
        const trader=provider.getSigner(5), who=await trader.getAddress();
        await (await setup.router.connect(trader).exactInput([ethers.utils.solidityPack(['address','uint24','address'],[setup.sell,500,setup.buy]),
          who,Math.floor(Date.now()/1000)+600,'2000000000','0'],{gasLimit:1000000})).wait();
      }
      if(!reorgState) await provider.send('evm_mine',reorg?[setup.h.timestamp+1]:[]);
      const next=await setup.recapture(write,setup.h.block_number+((reorg||reorgState)?0:1));
      assert.equal(next.h.parent_hash,(reorg||reorgState)?setup.h.parent_hash:setup.h.block_hash);
      assert.notEqual(next.h.block_hash,setup.h.block_hash);
      if(reorgState) {
        const before=JSON.parse(fs.readFileSync(path.join(dir,'pools.json')));
        const after=JSON.parse(fs.readFileSync(path.join(dir,'next','pools.json')));
        const oldById=new Map(before.map(p=>[p.pool_id,p]));
        const newById=new Map(after.map(p=>[p.pool_id,p]));
        assert.deepEqual([...oldById.keys()].sort(),[...newById.keys()].sort());
        assert.deepEqual(before.map(p=>p.fee_numerator).sort((a,b)=>a-b),after.map(p=>p.fee_numerator).sort((a,b)=>a-b));
        const changed=before.filter(pool=>JSON.stringify(pool)!==JSON.stringify(newById.get(pool.pool_id)));
        assert.equal(changed.length,1,'reorg-state must change exactly one pool');
        assert.equal(changed[0].fee_numerator,500);
      }
      scenario.child=next.h;
      if(reorgState) scenario.newIndependent=await executeIndependentV3Grid(provider,setup,next.h,false);
      scenario.workerHash=require('node:crypto').createHash('sha256').update(fs.readFileSync(binary)).digest('hex');
      configure(next,rpc,path.join(dir,'next'),write);
    }
    const rows=[];
    const scenarios=checkBuild?[split?'split':'single']:contentionTest?['expensive']:split?['split','expensive','budget']:['single','equal','expensive'];
    const modes=[false,true].flatMap(reverse=>[false,true].map(exactOut=>({reverse,exactOut})));
    const runs=refreshTest?modes.map((mode,i)=>({name:'refresh-'+i,modes:[mode]})):scenarios.map(name=>({name,modes}));
    for(const {name,modes:cases} of runs) {
      // Restart the API between fee schedules to avoid cross-schedule cache hits.
      Object.assign(scenario,{name,single:name==='single',expensive:name==='expensive',budget:name==='budget'});
      if(scenario.budget) {
        fs.renameSync(path.join(dir,'config-test.yaml'),path.join(dir,'full-config-test.yaml'));
        config.simulation.candidate_cost_max_plans=1;
        save('config-test.yaml',config);
      }
      const child=controlled
        ?spawn(path.resolve(process.argv[5]),['--ignored','--exact','local_simulation::arbitrum_busy::serve','--nocapture'],
          {stdio:'inherit',env:{...process.env,XONE_ARB_BUSY_DIR:dir,XONE_ARB_BUSY_WORKER:binary,
            XONE_ARB_REORG_STATE:reorgState?'1':'0'}})
        :spawn(binary,scenario.single?[dir,'3000']:[dir],{stdio:'inherit'});
      await once(child,'spawn');
      try {
        const file=path.join(dir,'ready.json');
        for(let i=0;!fs.existsSync(file);i++){
          if(scenario.feeError) throw scenario.feeError;
          assert(child.exitCode===null && child.signalCode===null && i<1200,'local API did not start');
          await delay(100);
        }
        const ready=JSON.parse(fs.readFileSync(file));
        assert.match(ready.url,/^http:\/\/127\.0\.0\.1:\d+$/);
        fs.renameSync(file,path.join(dir,name+'-ready.json'));
        if(checkBuild){
          const options=await fetch(ready.url+'/v1/quote-options',{redirect:'error',signal:AbortSignal.timeout(5000)});
          assert.equal(options.status,200);
          const raw=await options.text();
          fs.writeFileSync(path.join(dir,'quote-options.json'),raw+'\n',{flag:'wx'});
          const {parseQuoteResponse}=await import('../../../frontend/src/model.js');
          ready.view=parseQuoteResponse(raw).chains.find(c=>c.chainKey===chain);
          assert(ready.view?.ready);
        }
        for(const {reverse,exactOut} of cases) {
          if(refreshTest) {
            rows.push(...await refreshQuotes(provider,setup,scenario,ready,exactOut,reverse));
          } else {
            const records=await quotePair(setup,scenario,ready,exactOut,reverse);
            for(const record of records) rows.push(await replay(provider,setup,scenario,ready,record));
          }
        }
        if(controlled) {
          const [exit]=await Promise.all([
            once(child,'exit',{signal:AbortSignal.timeout(15000)}), control(ready,'shutdown')
          ]);
          assert.deepEqual(exit,[0,null]);
        }
      } finally {
        if(child.exitCode===null && child.signalCode===null) {
          const exited=once(child,'exit');
          child.kill();
          await exited;
        }
      }
      if(scenario.feeError) throw scenario.feeError;
    }
    const result={scope:'CONTROLLED_V3_LOCAL_SHANGHAI_SUBSET_WITH_MOCK_POSTER_FEES',
      publicTransactionsSubmitted:false,nitroVerified:false,rows,
      ...(reorgState?{reorgState:{mode:'state-changing-same-height',parentBlock:setup.h.block_hash,
        childBlock:scenario.child?.block_hash,pools:{parent:JSON.parse(fs.readFileSync(path.join(dir,'pools.json'))),
          child:JSON.parse(fs.readFileSync(path.join(dir,'next','pools.json')))}}}: {})};
    if(reorgState) {
      const freshRows=rows.filter(r=>r.stateBranches);
      assert.equal(freshRows.length,4,'reorg-state requires four state branch records');
      assert(freshRows.some(r=>{
        const selectedFee=r.stateBranches.selectedPools.includes(addr(setup.pools.get(500)))?500:3000;
        return selectedFee!==r.stateBranches.oldSelected;
      }), 'reorg-state must change the selected pool in at least one group');
      assert(freshRows.every(r=>r.stateBranches.parentBlock!==r.stateBranches.childBlock),
        'reorg-state must record both branch hashes for every group');
    }
    if(liveBuild){
      assert.equal(rows.length,4);
      result.liveHandoff={router:'LOCAL_QUOTE_API',wallet:'IN_PROCESS_GANACHE',
        browserExports:rows.length,rawSubmissionsInSeparateSnapshots:rows.length*4};
    }
    save('report.json',result);
    console.log(JSON.stringify(result));
  } finally {
    if(node?.listening) await new Promise(resolve=>node.close(resolve));
    await g.disconnect();
  }
}
module.exports={bank};
if(require.main===module) main().catch(e=>{
  // Provider errors may include the signed transaction in their arguments.
  if(liveBuild){
    const frames=String(e?.stack).match(/(?:arbitrum_v3\.cjs|v3-(?:live-wallet|wallet-vm)\.mjs):\d+:\d+/g);
    console.error('V3 local browser handoff failed',frames?.slice(0,8)??[]);
  }else console.error(e);
  process.exitCode=1;
});
