// Fresh local Ganache deployments of the pinned SwapRouter, factory and V3
// pools. Each swap starts from the same captured H. No public RPC or user key.
'use strict';
const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const {once}=require('node:events');
const {spawn}=require('node:child_process');
const {setTimeout:delay}=require('node:timers/promises');
const {bank}=require('./arbitrum_v3.cjs');
const root=path.resolve(__dirname,'../../..');
const deps=path.join(root,'integration/.runtime/stable-reference/node_modules');
const {ethers}=require(path.join(deps,'ethers'));
const ganache=require(path.join(deps,'ganache'));
const {keccak256,toUtf8Bytes}=ethers.utils;
const read=file=>JSON.parse(fs.readFileSync(file));
const save=(dir,name,value)=>fs.writeFileSync(path.join(dir,name),JSON.stringify(value)+'\n',{flag:'wx'});
const coinbase='0x000000000000000000000000000000000000beef';
const quantity=n=>BigInt(n).toString();

async function prepare(dir,g,id,fork,options,previous){
  const provider=new ethers.providers.Web3Provider(g);
  const captured={};
  const write=(key,value)=>{captured[key]=value;};
  const setup=previous?await previous.recapture(write):
    await bank(provider,{checkBuild:true,split:false,beneficiary:coinbase,...options,write});
  const bundle=captured['bundle.json'],pools=captured['pools.json'];
  const {fixture,transaction_context:ctx}=bundle;
  const {state_anchor:h,execution_environment:e}=fixture;
  const rpc=(method,...params)=>g.request({method,params});
  const block=tag=>rpc('eth_getBlockByNumber',tag,false);
  const source=await block('latest'),genesis=await block('0x0');
  assert.equal(h.block_hash,source.hash);
  const chain='evm:'+id;
  Object.assign(h,{chain_key:chain,genesis_hash:genesis.hash,
    block_number:Number(source.number),base_fee_per_gas:quantity(source.baseFeePerGas)});
  // An empty alternate child provides the actual H+1 gas schedule. Its hash
  // identifies the simulation context only. Mined receipts bind their own hash.
  const before=await rpc('evm_snapshot');
  await rpc('evm_mine');
  const next=await block('latest');
  assert(await rpc('evm_revert',before));
  assert.equal(next.parentHash,h.block_hash);
  assert.equal(next.miner,coinbase);
  Object.assign(e,{chain_id:id,fork,block_number:Number(next.number),block_hash:next.hash,
    parent_hash:next.parentHash,timestamp:Number(next.timestamp),coinbase,
    gas_limit:Number(next.gasLimit),base_fee:quantity(next.baseFeePerGas),prevrandao:next.mixHash});
  if(fork==='cancun'){
    // Both controlled ledgers supply an explicit Cancun context. The
    // Shanghai VM has no beacon roots contract, so no system write is assumed.
    e.excess_blob_gas=0;
    const domain=id===1?'controlled-ethereum-v3':'controlled-31337-v3';
    e.parent_beacon_block_root=keccak256(toUtf8Bytes(domain+'/'+h.block_hash));
    const address='0x000f3df6d732807ef1319fb7b8bb8522d0beac02';
    assert.equal(await provider.getCode(address),'0x');
    fixture.accounts.push({address,exists:false,nonce:0,balance:'0',code:'0x',storage:[]});
  }
  Object.assign(ctx,{chain_id:id,gas_price:'2000000000'});
  if(options.dynamicFee)ctx.max_priority_fee_per_gas='1000000000';
  for(const pool of pools) pool.chain_key=chain;
  const config=read(path.join(root,'dex-router/config/config-test.yaml'));
  config.chains=[{...config.chains[0],key:chain,genesis_hash:genesis.hash,rpc_urls:['http://127.0.0.1:1']}];
  config.api.quote_timeout_ms=60000;
  Object.assign(config.routing,{quote_ttl_ms:60000,max_splits:1,max_state_age_ms:300000});
  Object.assign(config.simulation,{backend:'revm-fixture',state_file:path.join(dir,'bundle.json'),
    rpc_url:'',allowed_targets:[bundle.v3_executor.target],max_state_bytes:8388608,max_state_reads:8192,
    max_instructions:2000000,max_memory_bytes:67108864,timeout_ms:30000,concurrency:1,max_gas:15000000});
  save(dir,'pools.json',pools);
  save(dir,'bundle.json',bundle);
  save(dir,'config-test.yaml',config);
  return {setup,pool:pools.find(p=>p.fee_numerator===3000),env:e};
}

async function run(dir,binary,id,fork,options={}){
  const {seedAllowance}=options;
  const proved=id===1 || id===31337;
  fs.mkdirSync(dir);
  const {parseQuoteResponse,v3BuildMatches}=await import('../../../frontend/src/model.js');
  const {checkPortableV3Wallet,checkUnapprovedV3Quote,mineV3Grant,settleGrantedV3}=
    await import('../../../frontend/test/portable-v3-wallet.mjs');
  const g=ganache.provider({chain:{chainId:id,hardfork:'shanghai'},
    miner:{coinbase,blockGasLimit:30000000,timestampIncrement:0},
    wallet:{deterministic:true},logging:{quiet:true}});
  const rpc=(method,...params)=>g.request({method,params});
  const rows=[],repriced=[];
  async function receiptGas(hash,blockHash,feeWei){
    const receipt=await rpc('eth_getTransactionReceipt',hash);
    assert.equal(receipt.status,'0x1');
    assert.equal(receipt.blockHash,blockHash);
    const gasUsed=quantity(receipt.gasUsed),effectiveGasPrice=quantity(receipt.effectiveGasPrice);
    assert.equal(String(BigInt(gasUsed)*BigInt(effectiveGasPrice)),feeWei);
    return {gasUsed,effectiveGasPrice};
  }
  const workers=new Set();
  async function stop(child){
    if(child.pid && child.exitCode===null && child.signalCode===null){
      const exited=once(child,'exit');
      child.kill();
      await exited;
    }
    workers.delete(child);
  }
  async function openApi(dir,pool){
    const child=spawn(binary,[dir,'3000'],{stdio:'inherit'});
    workers.add(child);
    await once(child,'spawn');
    const ready=path.join(dir,'ready.json');
    for(let n=0;!fs.existsSync(ready);n++){
      assert(n<600 && child.exitCode===null && child.signalCode===null,'loopback API not ready');
      await delay(100);
    }
    const {url,simulator}=read(ready);
    assert.match(url,/^http:\/\/127\.0\.0\.1:\d+$/);
    async function http(endpoint,body,expected=200){
      const res=await fetch(url+endpoint,{method:body?'POST':'GET',redirect:'error',signal:AbortSignal.timeout(65000),
        headers:{'content-type':'application/json'},body:body?JSON.stringify(body):undefined});
      const raw=await res.text();
      if(body?.checkV3Signed) assert(!raw.toLowerCase().includes(body.checkV3Signed.signedTransaction.slice(2)));
      const value=parseQuoteResponse(raw);
      if(res.status!==expected)console.error('V3 HTTP',id,endpoint.split('/').at(-1),res.status,
        /^[A-Z_]{1,80}$/.test(value.error)?value.error:'INVALID_STATUS');
      assert.equal(res.status,expected);
      return value;
    }
    const chain=(await http('/v1/quote-options')).chains.find(c=>c.chainKey===pool.chain_key);
    assert(chain?.ready);
    save(dir,'chain.json',chain);
    return {chain,http,simulator,child};
  }
  try{
    const initial=await prepare(dir,g,id,fork,options);
    const {setup,pool}=initial;
    assert.equal(BigInt(await rpc('eth_chainId')),BigInt(id));
    assert.equal(pool.chain_key,'evm:'+id);
    const {from:caller,recipient,tokens}=setup;
    const original=await openApi(dir,pool);
    for(const reverse of [false,true])for(const mode of ['EXACT_IN','EXACT_OUT']){
      const snapshot=await rpc('evm_snapshot');
      const [sell,buy]=reverse?[tokens[1],tokens[0]]:tokens;
      const sellToken=sell.address.toLowerCase(),buyToken=buy.address.toLowerCase();
      const request={chainKey:pool.chain_key,mode,caller,recipient,sellToken,buyToken,verification:'FAST',slippageBps:50,
        ...(mode==='EXACT_OUT'?{buyAmount:'1000000',maxSellAmount:'1100000'}:{sellAmount:'1000000'})};
      let {chain,http,simulator}=original;
      let {env}=initial;
      let quote=await http('/v1/quotes',request);
      assert.deepEqual(quote.executionBinding.touchedPoolIds,[pool.pool_id]);
      const endpoint=()=>'/v1/quotes/'+quote.quoteId+'/build';
      let evidence,grantedApi;
      async function approveAndRequote(observedAllowance,nextDir){
        const spender=setup.router.address.toLowerCase();
        const allowance=async()=>String(await sell.allowance(caller,spender));
        assert.equal(await allowance(),observedAllowance);
        const approval=await checkUnapprovedV3Quote({g,quote,chain,spender,observedAllowance});
        assert.equal(approval.chainKey,pool.chain_key);
        assert.equal(BigInt(approval.transaction.chainId),BigInt(id));
        assert.equal(approval.action,observedAllowance==='0'?'APPROVE':'RESET');
        const failed=await http(endpoint(),{checkV3LocalSimulation:true},422);
        assert.equal(failed.error,'SIMULATION_FAILED');
        assert(!failed.transaction && !failed.buildHash);
        assert.equal(await allowance(),observedAllowance);
        const block=quote.snapshotRef.block;
        const anchor={quoteId:quote.quoteId,blockHash:block.hash,blockNumber:String(block.number_or_slot)};
        const grant=await mineV3Grant({g,approval,quote,chain});
        assert.equal(BigInt(grant.blockNumber),BigInt(anchor.blockNumber)+1n);
        const {parentHash}=await rpc('eth_getBlockByHash',grant.blockHash,false);
        assert.equal(parentHash,anchor.blockHash);
        assert.equal(await allowance(),approval.amount);
        const gas=await receiptGas(grant.hash,grant.blockHash,grant.feeWei);

        // Each worker sees one snapshot. Read the new nonce, allowance and
        // gas schedule after each mined call before obtaining the next quote.
        if(grantedApi)await stop(grantedApi.child);
        const fresh=await prepare(nextDir,g,id,fork,options,setup);
        assert.equal(fresh.pool.pool_id,pool.pool_id);
        env=fresh.env;
        grantedApi=await openApi(nextDir,fresh.pool);
        ({chain,http,simulator}=grantedApi);
        const next=await http('/v1/quotes',request);
        assert.notEqual(next.quoteId,quote.quoteId);
        assert.equal(next.snapshotRef.block.hash,grant.blockHash);
        assert.equal(String(next.snapshotRef.block.number_or_slot),grant.blockNumber);
        assert.deepEqual(next.executionBinding.touchedPoolIds,[pool.pool_id]);
        for(const key of ['caller','recipient','sellToken','buyToken'])
          assert.equal(next.executionBinding[key],request[key]);
        for(const key of ['kind','consumedIn','grossBuyAmount','maxSellAmount','minBuyAmount'])
          assert.equal(next[key],quote[key]);
        quote=next;
        return {approval,buildError:failed.error,anchor,grant:{...grant,parentHash,...gas,status:'SUCCESS'}};
      }
      if(seedAllowance!==undefined){
        const nextDir=path.join(dir,mode+'-'+sellToken);
        fs.mkdirSync(nextDir);
        evidence={mode,sellToken,buyToken,publicTransactionsSubmitted:false};
        if(seedAllowance!=='0'){
          const resetDir=path.join(nextDir,'reset');
          fs.mkdirSync(resetDir);
          evidence.reset=await approveAndRequote(seedAllowance,resetDir);
          assert.equal(evidence.reset.approval.amount,'0');
        }
        Object.assign(evidence,await approveAndRequote('0',nextDir));
        if(evidence.reset){
          assert.equal(BigInt(evidence.grant.nonce),BigInt(evidence.reset.grant.nonce)+1n);
          assert.equal(evidence.approval.requiredInput,evidence.reset.approval.requiredInput);
          assert.notEqual(evidence.approval.preparationHash,evidence.reset.approval.preparationHash);
          assert.notEqual(quote.quoteId,evidence.reset.anchor.quoteId);
        }
      }
      const build=await http(endpoint(),{checkV3LocalSimulation:true});
      assert.equal(build.transactionContext.chain_id,id);
      assert.equal(build.simulatorVersion,simulator);
      assert(await v3BuildMatches(build,quote,caller,chain));
      if(evidence){
        assert.equal(BigInt(build.transactionContext.nonce),BigInt(evidence.grant.nonce)+1n);
        assert.equal(build.transaction.to,evidence.approval.spender);
        assert.equal(build.approvalForMaximumInput.requiredInput,evidence.approval.amount);
        assert.equal(build.approvalForMaximumInput.observedAllowance,evidence.approval.amount);
      }
      const {buildHash,bindingHash}=build;
      const balances=async()=>Promise.all([sell.balanceOf(caller),buy.balanceOf(recipient),
        sell.allowance(caller,build.transaction.to),rpc('eth_getBalance',caller,'latest')])
        .then(v=>v.map(n=>BigInt(n.toString())));
      const branches=[];
      let verified,transactionHash;
      async function mine(signedTransaction,failed=false){
        const digest=keccak256(signedTransaction);
        if(!verified){
          transactionHash=digest;
          verified=await http(endpoint(),{checkV3LocalSimulation:true,
            checkV3Signed:{buildHash,transactionHash,signedTransaction}});
          assert.deepEqual(verified,{quoteId:quote.quoteId,buildHash,transactionHash,caller,
            signatureVerified:true,submitted:false,ready:false,productionReady:false});
        }
        assert.equal(digest,transactionHash);
        const before=await balances();
        assert.equal(await rpc('eth_sendRawTransaction',signedTransaction),transactionHash);
        const receipt=await rpc('eth_getTransactionReceipt',transactionHash);
        assert.equal(receipt.status,failed?'0x0':'0x1');
        const after=await balances();
        const fee=BigInt(receipt.gasUsed)*BigInt(receipt.effectiveGasPrice);
        assert.equal(before[3]-after[3],fee);
        const spent=before[0]-after[0],received=after[1]-before[1];
        assert.equal(spent,failed?0n:BigInt(quote.consumedIn));
        assert.equal(received,failed?0n:BigInt(quote.grossBuyAmount));
        assert.equal(before[2]-after[2],spent);
        if(!failed){
          const actual=await rpc('eth_getBlockByNumber',receipt.blockNumber,false);
          assert.equal(actual.parentHash,env.parent_hash);
          assert.equal(quantity(actual.baseFeePerGas),env.base_fee);
          assert.equal(Number(actual.timestamp),env.timestamp);
          assert.equal(fee,BigInt(build.fees.evmFeeWei));
        }
        branches.push({failed,blockHash:receipt.blockHash,feeWei:String(fee),gasUsed:receipt.gasUsed,
          before:before.map(String),after:after.map(String)});
        return transactionHash;
      }
      const input={g,build,quote,chain,mine,balances};
      const {success,reverted,replacements}=evidence?{success:await settleGrantedV3(input)}:await checkPortableV3Wallet(input);
      if(!evidence && proved){
        assert.equal(replacements.length,2);
        for(const row of replacements){
          assert.equal(row.type,options.dynamicFee?'0x2':'0x0');
          assert.equal(row.transactionHash,transactionHash);
          repriced.push(row);
        }
      }
      assert.equal(branches.length,evidence?1:2);
      for(const result of evidence?[success]:[success,reverted]){
        const branch=branches.find(b=>b.failed===(result===reverted));
        assert.equal(result.hash,transactionHash);
        if(proved){
          assert.equal(result.allowanceBefore,branch.before[2]);
          assert.equal(result.allowanceAfter,branch.after[2]);
        }
        if(proved && branch.failed){
          // Keep the original VM identity separate from the test header
          // used to replay a canonical zero-status receipt.
          assert.equal(result.canonicalReceiptReplay,true);
          assert.equal(result.ganacheBlockHash,branch.blockHash);
          assert.notEqual(result.blockHash,branch.blockHash);
          branch.canonicalReceiptReplay=true;
          branch.replayBlockHash=result.blockHash;
        }else assert.equal(result.blockHash,branch.blockHash);
        assert.equal(result.feeWei,branch.feeWei);
      }
      assert.equal(success.status,'SUCCESS');
      assert.equal(success.spent,quote.consumedIn);
      assert.equal(success.received,quote.grossBuyAmount);
      assert.equal(BigInt(success.unusedInput),BigInt(build.approvalForMaximumInput.requiredInput)-BigInt(success.spent));
      if(evidence){
        const {hash,blockHash,feeWei,status,spent,received,unusedInput,allowanceAfter}=success;
        const block=await rpc('eth_getBlockByHash',blockHash,false);
        assert.equal(block.parentHash,evidence.grant.blockHash);
        assert.equal(BigInt(block.number),BigInt(evidence.grant.blockNumber)+1n);
        assert.equal(allowanceAfter,unusedInput);
        assert.notEqual(hash,evidence.grant.hash);
        assert.equal(verified.signatureVerified,true);
        rows.push({...evidence,swap:{parentHash:block.parentHash,quoteId:quote.quoteId,quoteBlockHash:quote.snapshotRef.block.hash,
          quoteBlockNumber:String(quote.snapshotRef.block.number_or_slot),hash,blockHash,blockNumber:quantity(block.number),
          feeWei,...await receiptGas(hash,blockHash,feeWei),nonce:String(build.transactionContext.nonce),
          status,spent,received,unusedInput,allowanceAfter}});
        await stop(grantedApi.child);
      }else{
        assert.equal(reverted.status,'REVERTED');
        rows.push({chain:pool.chain_key,mode,sellToken,buyToken,quoteId:quote.quoteId,planHash:quote.planHash,
          bindingHash,buildHash,transactionHash,paid:success.spent,received:success.received,
          feeWei:success.feeWei,unusedInput:success.unusedInput,request,quote,build,verified,success,reverted,branches});
      }
      assert(await rpc('evm_revert',snapshot));
    }
    if(repriced.length){
      assert.equal(repriced.length,8);
      save(dir,'replacements.json',repriced);
      console.log('V3 fee replacements verified',repriced[0].type,repriced.length);
    }
    return rows;
  }finally{
    await Promise.all([...workers].map(stop));
    await g.disconnect();
  }
}

async function checkGrants(out,binary,id,ethereumPair){
  for(const seedAllowance of ['0','1']){
    const name=(ethereumPair?'usdc-':'')+(seedAllowance==='0'?'no-allowance':'reset-allowance');
    const dir=path.join(out,name);
    const grants=await run(dir,binary,id,'cancun',{seedAllowance,ethereumPair});
    assert.equal(new Set(grants.map(r=>r.mode+'/'+r.sellToken)).size,4);
    save(dir,'grants.json',grants);
    console.log('V3',name,'grant receipt, fresh quote and mined swap verified',grants.length);
  }
}

async function main(){
  const local=process.argv[4]==='--local-31337';
  assert.equal(process.argv.length,local?5:4);
  const [out,binary]=process.argv.slice(2,4).map(p=>path.resolve(p));
  fs.mkdirSync(out);
  const rows=[];
  if(local){
    // Keep this ledger and its reports independent of the six-chain handoff.
    await checkGrants(out,binary,31337,false);
    for(const dynamicFee of [false,true]){
      const dir=path.join(out,dynamicFee?'31337-type2':'31337');
      rows.push(...await run(dir,binary,31337,'cancun',{dynamicFee}));
    }
  }else{
    const fixtures=process.env.XONE_V3_APPROVAL_FIXTURES;
    if(fixtures){
      fs.mkdirSync(fixtures,{recursive:true});
      for(const ethereumPair of [false,true])await checkGrants(fixtures,binary,1,ethereumPair);
    }
    for(const [id,fork] of [[1,'cancun'],[137,'polygon-v3-local'],[43114,'avalanche-v3-local']]){
      rows.push(...await run(path.join(out,String(id)),binary,id,fork));
      console.log('V3 controlled chain completed',id);
    }
    await run(path.join(out,'ethereum-type2'),binary,1,'cancun',{dynamicFee:true});
  }
  assert.equal(new Set(rows.map(r=>r.transactionHash)).size,local?8:12);
  const {encodeTransactionTemplate}=await import('../../../frontend/src/model.js');
  fs.writeFileSync(path.join(out,'report.json'),encodeTransactionTemplate({
    scope:'CONTROLLED_V3_LOCAL_REPLAY_AND_GANACHE_MINING',publicTransactionsSubmitted:false,rows})+'\n',{flag:'wx'});
}
main().catch(error=>{
  // Signed envelopes can occur in provider diagnostics, never log them.
  const frames=String(error?.stack).match(/(?:portable_v3\.cjs|portable-v3-wallet\.mjs|arbitrum_v3\.cjs|evm-wallet\.js|model\.js):\d+:\d+/g);
  console.error('V3 portable replay failed',frames?.slice(0,9));
  process.exitCode=1;
});
