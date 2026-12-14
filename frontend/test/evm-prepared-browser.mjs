import {createServer} from 'node:http';
import {readFile,writeFile,mkdir,rm,copyFile,chmod,mkdtemp} from 'node:fs/promises';
import {createWriteStream} from 'node:fs';
import {spawn} from 'node:child_process';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {tmpdir} from 'node:os';
import {createHash} from 'node:crypto';
import path from 'node:path';
import assert from 'node:assert/strict';
import {hash} from './build-fixture.js';
import {parseQuoteResponse} from '../src/model.js';
import {checkRouter02Signing} from './router02-sign-browser.mjs';
const require=createRequire(import.meta.url),{chromium}=require(process.env.PLAYWRIGHT_MODULE||'playwright');
const root=path.resolve(path.dirname(fileURLToPath(import.meta.url)),'../..');
const localSettlement=process.argv[2]==='--local-settlement';
assert(process.argv.length===(localSettlement?3:2),'Expected no arguments or --local-settlement');
const caseId=process.env.XONE_EVM_PATH_CASE;
let pathCase;
if(caseId!==undefined){
 assert.match(caseId,/^EXACT_(IN|OUT)-[23]-(true|false)$/);
 const corpus=JSON.parse(await readFile(path.join(root,'dex-router/test/contracts/v2-path-execution.json'),'utf8'));
 pathCase=corpus.cases.find(c=>c.id===caseId);
 assert(pathCase && pathCase.expected.status===1);
}
const output=process.env.XONE_EVM_PREPARED_BROWSER_OUTPUT||path.join(root,'integration/artifacts/local/evm-prepared-browser',caseId??'');
await mkdir(output,{recursive:true});
const allowed={'/':'index.html','/src/app.js':'src/app.js','/src/model.js':'src/model.js','/src/wallet.js':'src/wallet.js','/src/styles.css':'src/styles.css'};
allowed['/src/evm-wallet.js']='src/evm-wallet.js';
allowed['/src/router02-receipt.js']='src/router02-receipt.js';
allowed['/src/router02-policy.js']='src/router02-policy.js';
allowed['/src/direct-v2-broadcast.js']='src/direct-v2-broadcast.js';
allowed['/src/keccak.js']='src/keccak.js';
allowed['/src/evm-signer.js']='src/evm-signer.js';
for(const name of ['evm-block-transactions','evm-block-roots','evm-block-worker','evm-account-proof','direct-v2-replacement']){
 allowed['/src/'+name+'.js']='src/'+name+'.js';
}
const server=createServer(async(req,res)=>{try{const file=allowed[new URL(req.url,'http://local').pathname];if(!file){res.writeHead(404);return res.end();}res.setHeader('Content-Type',file.endsWith('.js')?'application/javascript':file.endsWith('.css')?'text/css':'text/html');res.end(await readFile(path.join(root,'frontend',file)));}catch{res.writeHead(500);res.end();}});
await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));const origin=`http://127.0.0.1:${server.address().port}`;
const target=process.env.CARGO_TARGET_DIR||path.join(root,'integration/.runtime/design-review-target');
const temp=await mkdtemp(path.join(tmpdir(),'xone-prepared-browser-'));
// The harness startup file includes the loopback API token. Never retain it in reports.
const infoFile=path.join(temp,'info.json');
const source=path.join(target,'debug/examples/evm_dynamic_fee_harness'),binary=path.join(temp,'harness');
await copyFile(source,binary);await chmod(binary,0o700);
const sha=bytes=>createHash('sha256').update(bytes).digest('hex');
assert.equal(sha(await readFile(source)),sha(await readFile(binary)));
const child=spawn(binary,[infoFile,origin],{cwd:root,env:{...process.env,XONE_EVM_PREPARED_HTTP:'bank'},stdio:['ignore','pipe','pipe']});
const log=createWriteStream(path.join(output,'harness.log'));child.stdout.pipe(log);child.stderr.pipe(log);
const report={passed:false,checks:[],rejected:{},scope:'RETAINED_ORIGINAL_BANK_RPC_PREPARED_ACTUAL_BROWSER_WORKER',publicTransactionsSubmitted:false,production_ready:false};let browser,page;
const diagnostics=[];
const encode=value=>JSON.stringify(value,(_,v)=>typeof v==='bigint'?JSON.rawJSON(v.toString()):v);
const increment=value=>String(BigInt(value)+1n);
function recommit(e){
 const prepared=e.preparedExecution;
 prepared.simulation=structuredClone(e.outcome);
 delete prepared.commitment_hash;
 prepared.commitment_hash=hash(prepared);
}
async function checkMutations(kind,response,evidence){
 const {commitment_hash,...payload}=evidence.preparedExecution;
 assert.equal(hash(payload),commitment_hash);
 assert.deepEqual(payload.simulation,evidence.outcome);
 const digest='00'.repeat(32);
 const envelope={
  commitment:e=>e.preparedExecution.commitment_hash=digest,
  binding:e=>e.bindingHash=digest,
  snapshot:e=>e.snapshotRef.block.hash='0x'+digest,
  calldata:e=>e.transaction.data='0x',
  executor:e=>e.executor.target='0x'+'00'.repeat(20),
  nonce:e=>e.transactionContext.nonce++,
  fee:e=>e.fees.evmFeeWei=increment(e.fees.evmFeeWei),
  allowance:e=>e.costs.callerApproval.observedAllowance='0',
  approval_status:e=>e.costs.callerApproval.status='UNKNOWN',
  approval_charge:e=>e.costs.approvalNative='1',
  approval_limit:e=>e.costs.callerApproval.requiredInput=increment(e.costs.callerApproval.requiredInput),
  verified:e=>e.verification.verified=true,
  production:e=>e.productionReady=true,
  independent:e=>e.independentExecutionVerified=true,
  divergent_receipt:e=>e.outcome.receipt_hash=digest
 };
 // An attacker can update both copies and the public digest. The browser must
 // still reject a receipt inconsistent with the prepared transaction.
 const committed={
  wire:e=>e.preparedExecution.unsigned_transaction_hash=digest,
  outer:e=>e.preparedExecution.exact_out_preparation_hash=digest,
  simulator:e=>e.outcome.simulator_version='other',
  status:e=>e.outcome.execution.status='REVERT',
  result:e=>e.outcome.execution.output='0x' + digest,
  gas:e=>e.outcome.execution.gas_used++,
  sender_nonce:e=>e.outcome.execution.sender_nonce_after++,
  debit:e=>e.outcome.balances.caller_sell_after=increment(e.outcome.balances.caller_sell_after),
  credit:e=>e.outcome.balances.recipient_buy_after=increment(e.outcome.balances.recipient_buy_after),
  native:e=>e.outcome.native_fees.caller_after=increment(e.outcome.native_fees.caller_after),
  execution_fee:e=>e.outcome.native_fees.execution_fee=increment(e.outcome.native_fees.execution_fee),
  refund:e=>e.outcome.refund='1',
  budget:e=>e.outcome.unused_input_budget=increment(e.outcome.unused_input_budget??'0'),
  allowance_call:e=>e.outcome.observations.find(o=>o.phase==='caller_allowance_before').calldata='0x'
 };
 const success=await page.textContent('#preparation');
 assert.equal(success.match(/本地EVM独立执行通过/g)?.length,1);
 assert(!success.includes('独立模拟失败'));
 await checkReplays(kind,response,evidence,envelope,committed,success);
}
async function checkReplays(kind,response,evidence,envelope,committed,expected){
 const rejected=report.rejected[kind]=[];
 const url=response.url();
 const headers={'access-control-allow-origin':origin,'content-type':'application/json'};
 let body,loading;
 const intercept=async route=>{
  if(route.request().method()!=='POST') return route.continue();
  loading=await page.textContent('#preparation');
  await route.fulfill({headers,body});
 };
 await page.route(url,intercept);
 async function replay(value,name){
  body=encode(value);
  loading=null;
  const pending=page.waitForResponse(r=>r.url()===url && r.request().method()==='POST');
  await page.click('#independentButton');
  assert(await (await pending).text()===body,name);
  assert.equal(loading,'正在模拟交易…',name);
  await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
  return page.textContent('#preparation');
 }
 try{
  for(const [name,change] of Object.entries({...envelope,...committed})){
   const changed=structuredClone(evidence);
   change(changed);
   if(Object.hasOwn(committed,name)) recommit(changed);
   assert(encode(changed)!==encode(evidence),name);
   assert.equal(await replay(changed,name),'独立模拟失败：独立模拟证据与当前EVM交易不一致',kind+' '+name);
   rejected.push(name);
  }
  assert.equal(await replay(evidence,'restored'),expected);
  report.checks.push(`${kind}_valid_retry_replaces_previous_failure`);
 }finally{await page.unroute(url,intercept);}
}
// Recover each amount from the archived swap's reserve changes. This is
// independent of both the new quote and the local worker's ABI response.
function pathAmounts(c,q,p){
 const route=q.routes[0],{tokens,edges}=route.path??route;
 assert.equal(q.routes.length,1);
 assert.deepEqual(tokens,c.path);
 assert.equal(edges.length,tokens.length-1);
 assert.equal(p.transaction.from,c.transaction.from);
 assert.equal(p.transaction.to,c.transaction.to);
 assert.equal(q.executionBinding.recipient,c.recipient);
 assert.equal(q.snapshotRef.block.hash,c.fixture.state_anchor.block_hash);
 assert.equal(BigInt(p.transaction.nonce),BigInt(c.transaction_context.nonce));
 const amounts=[c.amount_in];
 for(const [i,edge] of edges.entries()){
  const before=c.pools.find(pool=>pool.pool_id===edge.pool_id);
  const after=c.expected.post_pools.find(pool=>pool.pool_id===edge.pool_id);
  const a=edge.zero_for_one?0:1,b=1-a;
  assert.equal(before['token'+a],tokens[i]);
  assert.equal(before['token'+b],tokens[i+1]);
  assert.equal(BigInt(after['reserve'+a])-BigInt(before['reserve'+a]),BigInt(amounts[i]));
  const sent=BigInt(before['reserve'+b])-BigInt(after['reserve'+b]);
  assert(sent>0n);
  amounts.push(String(sent));
 }
 assert.equal(amounts.at(-1),c.amount_out);
 assert.equal(q.consumedIn,c.expected.actual_input);
 assert.equal(q.grossBuyAmount,c.expected.actual_output);
 if(c.kind==='EXACT_OUT')assert.deepEqual(route.amounts,amounts);
 report.pathCase={id:c.id,kind:c.kind,tokens,pools:edges.map(edge=>edge.pool_id),amounts,
  syntheticHeader:true,reference:'RETAINED_SWAP_RESERVE_DELTAS'};
 return amounts;
}

// Preserve the preparation anchor and use a reconstructed Ganache state
// for the latest reads. Check the VM call against the worker and archive.
async function checkRouterWallet(kind,q,p,e){
 const button='#router02WalletCheck',status='#router02WalletStatus';
 const {actual_input_consumed:spent,actual_buy_amount:received,execution}=e.outcome;
 const word=n=>BigInt(n).toString(16).padStart(64,'0');
 const amounts=pathCase?pathAmounts(pathCase,q,p):[spent,received];
 const expected='0x'+[32,amounts.length,...amounts].map(word).join('');
 assert.equal(execution.output,expected);
 const getter=pathCase && kind==='EXACT_IN'?
  '0xd06ca61f'+[spent,64,pathCase.path.length,...pathCase.path].map(word).join(''):null;
 const intermediates=amounts.slice(1,-1).map((_,i)=>{
  const changed=amounts.slice();
  changed[i+1]=increment(changed[i+1]);
  return '0x'+[32,changed.length,...changed].map(word).join('');
 });
 const {router02PreflightState}=await import('./router02-settle-vm.mjs');
 const {head,values:vmReads,nonce,addresses,output:vmOutput,amounts:quoted}=await router02PreflightState(q,p,getter);
 assert.equal(vmOutput,execution.output);
 if(getter)assert.equal(quoted,expected);
 const pair=(q.routes[0].path??q.routes[0]).edges.at(-1).pool_id;
 assert(await page.isVisible(button));
 await page.evaluate(({rows,tx,executor,token,limit,head,nonce,pair,vmOutput,getter,expected,intermediates})=>{
  const key=value=>JSON.stringify(value,(_,x)=>x && typeof x==='object' && !Array.isArray(x)
   ?Object.fromEntries(Object.keys(x).sort().map(k=>[k,x[k]])):x);
  const values=new Map(rows.map(r=>[key([r.method,r.params]),r.result]));
  const codeTargets=new Map([[tx.from,'callerCode'],[tx.to,'routerCode'],[executor.factory,'factoryCode'],[token,'tokenCode']]);
  const flip=value=>value.slice(0,-1)+(parseInt(value.at(-1),16)^1).toString(16);
  const belowLimit='0x'+(BigInt(limit)-1n).toString(16).padStart(64,'0');
  window.routerWalletRun=mode=>{
   const log=window.routerWalletLog={unexpected:[],changes:[],controls:[],reads:[],proofs:[]};
   function change(label,value,bad){
    log.reads.push(label);
    if(label!==mode)return value;
    log.changes.push(label);
    return bad;
   }
   function unexpected(method){
    log.unexpected.push(method);
    throw Error('Unexpected RPC');
   }
   const listeners=new Map();
   window.routerWalletChange=()=>listeners.get('chainChanged')?.('0x1');
   window.ethereum={on:(event,fn)=>listeners.set(event,fn),
    removeListener(event,fn){if(listeners.get(event)===fn)listeners.delete(event);},
    request:async({method,params=[]})=>{
    const [arg]=params,pin=params.at(-1);
    if(method==='eth_chainId')return change('chain',values.get(key([method,params])),'0x1');
    if(method==='eth_getBlockByNumber'){
     const header=arg==='latest'||arg===head.number?head:values.get(key([method,[arg,false]]));
     if(!header || pin!==false)return unexpected(method);
     if(arg===head.number)return change('rereadRoot',head,{...head,receiptsRoot:flip(head.receiptsRoot)});
     const label=arg==='0x0'?'genesis':arg==='latest'?'head':'anchor';
     return change(label,header,{...header,hash:'0x'+'ab'.repeat(32)});
    }
    if(method==='eth_getTransactionCount' && pin==='pending' && arg===tx.from){
     const label=log.reads.includes('pending')?'latePending':'pending';
     return change(label,nonce,'0x0');
    }
    if(!['eth_getBalance','eth_getTransactionCount','eth_getCode','eth_call','eth_getProof'].includes(method) ||
       pin?.requireCanonical!==true || !pin.blockHash)return unexpected(method);
    if(pin.blockHash!==head.hash){
     log.controls.push(method);
     if(mode==='ignorePin' && method==='eth_call')return change('ignorePin',null,'0x');
     if(mode==='ignoreProofPin' && method==='eth_getProof')return change('ignoreProofPin',null,{});
     throw Object.assign(Error('unknown block'),{code:-32000});
    }
    if(method==='eth_call' && arg.data===tx.data){
     if(key(arg)!==key(tx))return unexpected('type2Transaction');
     const wrong=vmOutput.slice(0,-64)+(BigInt('0x'+vmOutput.slice(-64))+1n).toString(16).padStart(64,'0');
     const checked=intermediates.reduce((value,bad,i)=>change('intermediate'+i,value,bad),vmOutput);
     return change('returnAmount',change('trailingData',checked,vmOutput+'00'),wrong);
    }
    if(getter && method==='eth_call' && arg.data===getter){
     if(key(arg)!==key({from:tx.from,to:tx.to,data:getter}))return unexpected('getAmountsOut');
     return change('getterMismatch',expected,intermediates[0]);
    }
    const value=values.get(key([method,params]));
    if(method==='eth_getProof'){
     if(!value)return unexpected(method);
     log.proofs.push(arg);
     const bad=structuredClone(value);
     if(arg===tx.from){
      bad.accountProof[0]=flip(bad.accountProof[0]);
      return change('payerProof',value,bad);
     }
     if(arg===pair){
      bad.codeHash=flip(bad.codeHash);
      return change('pairProof',value,bad);
     }
     if(arg===token){
      const badBalance=structuredClone(value);
      badBalance.storageProof[0].key=flip(badBalance.storageProof[0].key);
      bad.storageProof[1].value='0x0';
      return change('allowanceProof',change('balanceProof',value,badBalance),bad);
     }
     return value;
    }
    if(typeof value!=='string')return unexpected(method);
    if(method==='eth_getCode')return change(codeTargets.get(arg)??'otherCode',value,'0x6000');
    if(method==='eth_getBalance')return change('nativeBalance',value,'0x0');
    if(method==='eth_getTransactionCount')return change('confirmedNonce',value,'0x0');
    if(arg.data.startsWith('0x70a08231'))return change('tokenBalance',value,belowLimit);
    if(arg.data.startsWith('0xdd62ed3e'))return change('allowance',value,belowLimit);
    if(arg.data==='0xc45a0155')return change('factoryAddress',value,'0x'+'00'.repeat(32));
    return unexpected(method);
   }};
  };
 },{rows:[...p.rpcObservations,...vmReads],tx:p.transaction,executor:p.binding.executor,token:p.fundingObservation.sell_token,
   limit:p.inputLimit,head,nonce,pair,vmOutput,getter,expected,intermediates});
 const rejected=['chain','genesis','anchor','head','callerCode','factoryCode','routerCode','tokenCode',
  'factoryAddress','nativeBalance','confirmedNonce','pending','latePending','tokenBalance','allowance',
  'returnAmount','trailingData','ignorePin','ignoreProofPin','payerProof','pairProof','balanceProof','allowanceProof','rereadRoot'];
 rejected.push(...intermediates.map((_,i)=>'intermediate'+i));
 if(getter)rejected.push('getterMismatch');
 for(const mode of [null,...rejected,null]){
  await page.evaluate(m=>window.routerWalletRun(m),mode);
  await page.click(button);
  await page.waitForFunction(()=>!document.querySelector('#router02WalletCheck').disabled);
  const text=await page.textContent(status),log=await page.evaluate(()=>window.routerWalletLog);
  assert.deepEqual(log.unexpected,[],kind+' '+mode+' '+log.unexpected.join(','));
  if(mode){
   assert(log.changes.includes(mode),kind+' '+mode+' was not exercised');
   assert.match(text,/钱包节点只读复核失败/,kind+' '+mode);
  }else{
   assert.match(text,/钱包节点只读复核通过/);
   for(const value of [head.hash,'区块 '+BigInt(head.number),'模拟返回输入 '+spent,'模拟返回输出 '+received,
                       '未核对交易后余额','未签名、未广播'])
    assert(text.includes(value),text);
   for(const read of rejected.filter(label=>!label.startsWith('ignore')))assert(log.reads.includes(read),read);
   assert.deepEqual(log.proofs.sort(),[...addresses].sort());
   assert.deepEqual(new Set(log.controls),new Set(['eth_getBalance','eth_getCode','eth_getTransactionCount','eth_call','eth_getProof']));
  }
 }
 await page.evaluate(()=>window.routerWalletChange());
 assert.match(await page.textContent(status),/钱包状态已变化/);
 assert(await page.isDisabled('#walletSign') && await page.isDisabled('#walletSubmit'));
 report.rejected[kind+'_wallet']=rejected;
 report.checks.push(kind+'_router02_pinned_wallet_matches_worker_and_rejects_conflicts');
 assert.equal(e.apiPreparationHash,p.preparationHash);
 assert.equal(e.quoteId,q.quoteId);
 assert.equal(e.preparedExecution.unsigned_transaction_hash,sha(Buffer.from(p.unsignedTransaction.slice(2),'hex')));
 const signed=await checkRouter02Signing(page,q,p,Boolean(pathCase),localSettlement);
 report.rejected[kind+'_sign']=signed.rejected;
 (report.signatures??={})[kind]=signed.result;
 report.checks.push(kind+'_router02_sign_only_verified_and_downloaded_once');
 if(localSettlement && pathCase){
  assert.equal(signed.result.isolatedSend,kind==='EXACT_IN'?'SUBMITTED':'UNKNOWN');
  report.checks.push(kind+'_verified_bytes_submitted_once_and_recovered_after_reload');
 }
 if(localSettlement){
  const {transactionHash,preparationHash}=signed.result;
  const vm=signed.settlement;
  assert.match(signed.result.packageSha256,/^[0-9a-f]{64}$/);
  assert.equal(preparationHash,p.preparationHash);
  assert.equal(vm.chainId,31337);
  assert.equal(vm.transactionHash,transactionHash);
  const branches=[vm.success,vm.reverted,vm.multiSuccess,vm.multiReverted];
  assert.equal(new Set(branches.map(branch=>branch.blockHash)).size,branches.length);
  for(const [i,branch] of branches.entries()){
   const expired=i%2===1,multi=i>=2;
   assert.equal(branch.transactionHash,transactionHash);
   assert(branch.rejected.includes('forgedPayer'));
   assert.equal(branch.transactionIndex,multi?'1':'0');
   assert.equal(branch.transactionCount,multi?3:1);
   assert.equal(branch.nonceBefore,String(BigInt(p.transaction.nonce)));
   assert.equal(branch.nonceAfter,String(BigInt(p.transaction.nonce)+1n));
   assert.equal(branch.duplicateBlocked,true);
   assert(BigInt(branch.feeWei)>0n && BigInt(branch.feeWei)<=BigInt(p.maxNetworkFee));
   assert.equal(branch.feeWei,String(BigInt(branch.gasUsed)*BigInt(branch.effectiveGasPrice)));
   assert.equal(branch.unusedInput,String(BigInt(p.inputLimit)-BigInt(branch.spent)));
   const limited=multi && kind==='EXACT_OUT';
   const approved=limited?BigInt(p.inputLimit):(1n<<256n)-1n;
   assert.equal(branch.allowanceSource,limited?'LOCAL_INPUT_LIMIT_SLOT_INJECTION':'ORIGINAL_MAX');
   assert.equal(branch.allowanceBefore,String(approved));
   assert.equal(branch.allowanceAfter,String(limited?approved-BigInt(branch.spent):approved));
   assert.equal(branch.expired,expired);
   assert.equal(branch.vmReceiptsRoot!==branch.receiptsRoot,expired);
   assert.equal(branch.status,expired?'REVERTED':'SUCCESS');
   assert.equal(branch.spent,expired?'0':spent);
   assert.equal(branch.received,expired?'0':received);
   assert.deepEqual(branch.amounts,expired?[]:amounts);
   if(multi){
    assert.equal(branch.browserReview.status,branch.status);
    assert.equal(branch.browserReview.vmBlockHash,branch.blockHash);
    assert.notEqual(branch.browserReview.blockHash,branch.blockHash);
    for(const root of ['transactionsRoot','receiptsRoot']){
     assert.match(branch[root],/^0x[0-9a-f]{64}$/);
     assert.equal(branch.browserReview[root],branch[root]);
    }
    assert.equal(branch.browserReview.packageSha256,signed.result.packageSha256);
    assert.equal(branch.browserReview.syntheticHeight,true);
    assert.deepEqual(branch.browserReview.observations,['UNKNOWN','SEEN_PENDING','NONCE_CONSUMED']);
    assert.deepEqual(branch.browserReview.rejected,['digest','hash','preparation','balance','nonceProof','replacementWire','payerPath','routerCode','stalePair',
     'balanceKey','balanceValue','balancePath','allowanceKey','allowanceValue','allowancePath','ignoredProofPin','reorg',
     'rereadRoot','parentHeader','transactionsRoot','receiptsRoot','targetBloom']);
    const witness=branch.browserReview.witness;
    for(const key of ['syntheticFinalized','covered','lagged','reIncluded','disappeared'])assert.equal(witness[key],true);
    assert.deepEqual(witness.observations,branch.browserReview.observations);
    assert.deepEqual(witness.rejected,['url','badLink','finalizedConflict','shiftedBalances','shiftedToken','shiftedAllowance','missingTokenProof','neighborWire','replacementReceipt','pendingDisagreement']);
    assert.equal(branch.giftIn,7);
    assert.equal(branch.giftOut,11);
    assert.equal(branch.funding,'LOCAL_DONOR_BALANCE_SLOT_INJECTION');
    assert.equal(branch.globalLogIndexSource,'eth_getLogs');
    assert.equal(BigInt(branch.sellBefore)-BigInt(branch.sellAfter),BigInt(branch.spent)-7n);
    assert.equal(BigInt(branch.buyAfter)-BigInt(branch.buyBefore),BigInt(branch.received)+11n);
    // All path fixtures start with a zero recipient balance. Its parent
    // proof must establish absence; the gift creates a leaf even on revert.
    if(pathCase)assert.equal(branch.buyBefore,'0');
    for(const name of ['giftAmount0','giftAmount2','ignoreGifts','reorderedReceipts','targetRowFee'])
     assert(branch.rejected.includes(name));
   }
  }
  // Single-hop signing follows the low-gas recovery. Retain the actual
  // worker result for that preparation, not just the initial simulation.
  const evidenceFile=kind+'-settlement-worker.json';
  await writeFile(path.join(output,evidenceFile),encode(e)+'\n');
  diagnostics.push(evidenceFile);
  (report.localSettlements??={})[kind]={preparationHash,evidenceFile,...vm};
  report.checks.push(kind+'_browser_download_executed_in_isolated_success_and_revert_snapshots');
  report.checks.push(kind+'_same_block_transfers_excluded_from_success_and_revert_amounts');
  report.checks.push(kind+'_downloaded_package_reimported_after_reload_with_readonly_wallet_receipts');
 }
}
async function simulateWithGas(kind,gas){
 await page.fill('#evmGasLimit',String(gas));
 assert(await page.isDisabled('#independentButton') && await page.isDisabled('#downloadButton'));
 const post=suffix=>page.waitForResponse(r=>r.url().endsWith(suffix)&&r.request().method()==='POST');
 const funded=post('/v1/quotes'),prepared=post('/prepare-evm');
 await page.click('#prepareButton');
 const read=async pending=>{
  const response=await pending;
  assert.equal(response.status(),200);
  return parseQuoteResponse(await response.text());
 };
 const q=await read(funded),p=await read(prepared);
 assert.equal(q.kind,kind);
 assert.equal(p.quoteId,q.quoteId);
 assert.equal(p.ready,true);
 assert.equal(BigInt(p.feeContext.gas_limit),BigInt(gas));
 await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
 const simulated=post('/simulate-evm');
 await page.click('#independentButton');
 const e=await read(simulated);
 assert.equal(e.quoteId,q.quoteId);
 assert.equal(e.apiPreparationHash,p.preparationHash);
 assert.equal(e.preparedExecution.unsigned_transaction_hash,sha(Buffer.from(p.unsignedTransaction.slice(2),'hex')));
 await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
 return {q,p,e,response:await simulated,display:await page.textContent('#preparation')};
}
async function checkLowGas(kind,gas,status){
 const {q,p,e,response,display}=await simulateWithGas(kind,gas);
 const {execution:tx,native_fees:native,balances}=e.outcome;
 const {commitment_hash,...payload}=e.preparedExecution;
 assert.equal(hash(payload),commitment_hash);
 assert.deepEqual(payload.simulation,e.outcome);
 assert.equal(e.verification.success,false);
 assert.equal(tx.status,status);
 assert.equal(e.outcome.matches_plan,false);
 assert.equal(e.outcome.actual_input_consumed,'0');
 assert.equal(e.outcome.actual_buy_amount,'0');
 assert.equal(balances.caller_sell_before,balances.caller_sell_after);
 assert.equal(balances.recipient_buy_before,balances.recipient_buy_after);
 assert.equal(e.outcome.unused_input_budget,kind==='EXACT_OUT'?p.inputLimit:undefined);
 const fee=BigInt(tx.gas_used)*BigInt(e.fees.gasPriceWei);
 const net=BigInt(native.caller_before)-BigInt(native.caller_after);
 assert(fee>0n && fee===net);
 assert.equal(e.fees.evmFeeWei,String(fee));
 const reason=status==='REVERT'?'交易回滚（REVERT）':'执行中止（HALT）';
 const budget=kind==='EXACT_OUT'?' · 未用输入预算 '+p.inputLimit:'';
 assert.equal(display,'本地 EVM 模拟未通过 · '+reason+' · 实际输入 0 / 到账 0（最小单位）'+budget+
  ' · Gas '+tx.gas_used+' · 执行费 '+fee+' wei · 付款人原生币净支出 '+net+' wei · 仅为本地模拟，未广播');
 assert(await page.isDisabled('#walletSign') && await page.isDisabled('#walletSubmit'));
 const key=kind+'-'+status,file=key+'.json';
 // Omit the RPC transcript. Keep the unsigned bytes, amounts and worker receipt for independent checks.
 const {rpcObservations,...publicPreparation}=p;
 await writeFile(path.join(output,file),encode({quote:q,prepared:publicPreparation,evidence:e,display})+'\n');
 diagnostics.push(file);
 await checkReplays(key,response,e,{
  fee:x=>x.fees.evmFeeWei=increment(x.fees.evmFeeWei),
  success:x=>x.verification.success=true
 },{
  credit:x=>x.outcome.actual_buy_amount='1',
  debit:x=>x.outcome.balances.caller_sell_after='0',
  budget:x=>x.outcome.unused_input_budget=increment(x.outcome.unused_input_budget??'0')
 },display);
 report.checks.push(key+'_preserves_fee_and_zero_token_transfers');
}
report.harnessSha256=sha(await readFile(binary));
if(pathCase) report.scope='RETAINED_ROUTER02_PATH_SYNTHETIC_HEADER_PREPARED_BROWSER_WORKER';
try{
 let info;for(let i=0;i<300;i++){try{info=JSON.parse(await readFile(infoFile,'utf8'));break;}catch{}if(child.exitCode!==null)throw Error(`harness exited ${child.exitCode}`);await new Promise(resolve=>setTimeout(resolve,100));}assert(info,'harness startup timeout');
 if(pathCase){
  assert.deepEqual(info.pathCase,{id:caseId,kind:pathCase.kind,path:pathCase.path,syntheticHeader:true});
  assert.equal(info.request.sellAmount,pathCase.amount_in);
  assert.equal(info.exactOutRequest.buyAmount,pathCase.amount_out);
 }
 browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});report.browserVersion=browser.version();
 const context=await browser.newContext({viewport:{width:1360,height:1100},locale:'zh-CN'});
 page=await context.newPage();
 await page.goto(`${origin}/?api=${encodeURIComponent(info.api)}`);await page.uncheck('#autoQuote');await page.uncheck('#autoRefresh');await page.fill('#apiToken',info.token);await page.locator('#apiToken').dispatchEvent('change');
 await page.waitForFunction(()=>Array.from(document.querySelector('#chainKey').options).some(o=>o.value==='evm:31337'));
 await page.selectOption('#chainKey','evm:31337');await page.selectOption('#sellToken',info.request.sellToken);await page.selectOption('#buyToken',info.request.buyToken);await page.fill('#caller',info.request.caller);await page.fill('#recipient',info.request.recipient);
 await page.fill('#maxHops',String(pathCase?pathCase.path.length-1:1));
 const gas=String(pathCase?.transaction_context.gas_limit??500000),price=pathCase?.transaction_context.gas_price??'2000000000';
 await page.fill('#evmGasLimit',gas);await page.fill('#evmMaxFee',price);await page.fill('#evmPriorityFee','1');await page.fill('#evmFeeBudget',String(BigInt(gas)*BigInt(price)));
 let exactIn;let currentPreparation;
 const kinds=pathCase?[pathCase.kind]:['EXACT_IN','EXACT_OUT'];
 for(const kind of kinds){
  await page.selectOption('#quoteKind',kind);if(kind==='EXACT_IN')await page.fill('#amount',info.request.sellAmount);else{await page.fill('#amount',pathCase?info.exactOutRequest.buyAmount:exactIn.grossBuyAmount);await page.fill('#maxSell',info.exactOutRequest.maxSellAmount);}
  const endpoint=kind==='EXACT_IN'?'/v1/quote':'/v1/quote-exact-out';
  const isQuote=r=>r.url()===info.api+endpoint&&r.request().method()==='POST';
  const quoted=page.waitForResponse(isQuote);
  await page.click('#calculateButton');
  const qr=await quoted, estimate=await qr.json();
  assert.equal(qr.status(),200,JSON.stringify(estimate));
  assert.equal(estimate.estimateOnly,true);
  if(kind==='EXACT_IN')exactIn=estimate;
  await page.waitForFunction(()=>!document.querySelector('#prepareButton').disabled);
  const funded=page.waitForResponse(r=>r.url()===info.api+'/v1/quotes'&&r.request().method()==='POST');
  const prepared=page.waitForResponse(r=>r.url().endsWith('/prepare-evm')&&r.request().method()==='POST');
  await page.click('#prepareButton');
  const bound=await funded, q=await bound.json();
  assert.equal(bound.status(),200,JSON.stringify(q));
  assert.equal(bound.request().postDataJSON().mode,kind);
  assert.equal(q.kind,kind);
  const pr=await prepared;const p=await pr.json();assert.equal(pr.status(),200,JSON.stringify(p));assert.equal(p.ready,true);
  await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);report.checks.push(`${kind}_runtime_bank_enables_prepared_independent_action`);
  assert(await page.isDisabled('#router02SignTrust') && await page.isDisabled('#router02Sign'));
  const simulated=page.waitForResponse(r=>r.url().endsWith('/simulate-evm')&&r.request().method()==='POST');await page.click('#independentButton');const sr=await simulated;const raw=await sr.text();assert.equal(sr.status(),200,raw);const evidence=parseQuoteResponse(raw);
  assert.equal(evidence.apiPreparationHash,p.preparationHash);assert.equal(evidence.planHash,q.planHash);assert.equal(evidence.quoteViewId,q.quoteViewId);
  assert.equal(evidence.preparedExecution.unsigned_transaction_hash,sha(Buffer.from(p.unsignedTransaction.slice(2),'hex')));
  assert.equal(evidence.outcome.actual_buy_amount,q.grossBuyAmount);assert.equal(evidence.outcome.actual_input_consumed,q.consumedIn);assert.equal(evidence.verified,false);
  assert.equal(p.requiredInput,q.consumedIn);
  assert.equal(p.callerApproval.requiredInput,q.maxSellAmount??q.sellAmount);
  assert.equal(p.inputLimit,p.callerApproval.requiredInput);
  assert.deepEqual(evidence.costs.callerApproval,{...p.callerApproval,authority:'PROVIDED_LOCAL_STATE'});
  assert.equal(evidence.costs.approvalNative,'0');
  if(kind==='EXACT_OUT'){
   assert(BigInt(p.inputLimit)>BigInt(q.consumedIn));
   assert.equal(evidence.outcome.unused_input_budget,String(BigInt(p.inputLimit)-BigInt(q.consumedIn)));
  }
  await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('本地EVM独立执行通过'));report.checks.push(`${kind}_actual_wire_hash_balances_fees_and_browser_digest_agree`);
  assert(await page.locator('#walletSign').isDisabled());assert(await page.locator('#walletSubmit').isDisabled());assert(await page.locator('.wallet-panel').isHidden());report.checks.push(`${kind}_wallet_and_production_boundary_stays_closed`);
  await writeFile(path.join(output,`${kind}-evidence.json`),raw+'\n');await page.screenshot({path:path.join(output,`${kind}-desktop.png`),fullPage:true});
  if(pathCase){
   await checkRouterWallet(kind,q,p,evidence);
   report.checks.push(kind+'_worker_amounts_match_retained_reserve_changes_at_every_hop');
   currentPreparation=p;
   continue;
  }
  await checkMutations(kind,sr,evidence);
  report.checks.push(`${kind}_contradictory_execution_and_recommitted_receipts_rejected`);
  await checkLowGas(kind,50000,'REVERT');
  // Leave only a small amount over the intrinsic calldata cost so the
  // caller exhausts gas before a nested token transfer can revert.
  await checkLowGas(kind,23200,'HALT');
  const restored=await simulateWithGas(kind,500000);
  currentPreparation=restored.p;
  assert.equal(restored.e.verification.success,true);
  assert(restored.display.includes('本地EVM独立执行通过') && !restored.display.includes('模拟未通过'));
  await checkRouterWallet(kind,restored.q,restored.p,restored.e);
  report.checks.push(kind+'_normal_gas_recovers_after_failed_execution');
 }
 if(!pathCase)report.checks.push('changed_unsigned_wire_digest_is_rejected_by_browser');
 // Re-prepare after editing fees; the old UI result and transaction cannot survive the change.
 await page.fill('#evmPriorityFee','2');assert(await page.locator('#downloadButton').isDisabled());assert(await page.locator('#independentButton').isDisabled());report.checks.push('changed_fee_context_clears_old_wire_and_independent_evidence');
 assert(await page.isHidden('#router02WalletReview'));
 assert.equal(await page.textContent('#router02WalletStatus'),'');
 const prepAgain=page.waitForResponse(r=>r.url().endsWith('/prepare-evm'));await page.click('#prepareButton');const next=await (await prepAgain).json();assert.notEqual(next.preparationHash,currentPreparation.preparationHash);
 await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
 const last=page.waitForResponse(r=>r.url().endsWith('/simulate-evm'));await page.click('#independentButton');assert.equal((await last).status(),200);await page.waitForFunction(()=>document.querySelector('#preparation').textContent.includes('本地EVM独立执行通过'));
 await page.setViewportSize({width:390,height:844});await page.screenshot({path:path.join(output,'mobile-complete.png'),fullPage:true});
 assert(await page.locator('#evmFeeOptions').isVisible());report.checks.push('mobile_layout_keeps_fee_and_result_details_visible');
 report.artifacts={};
 for(const file of [...kinds.flatMap(kind=>[kind+'-evidence.json',kind+'-desktop.png']),'mobile-complete.png',...diagnostics])report.artifacts[file]=sha(await readFile(path.join(output,file)));
 report.passed=true;
}catch(error){report.error=String(error.stack||error);if(page)await page.screenshot({path:path.join(output,'failure.png'),fullPage:true}).catch(()=>{});throw error;}
finally{await writeFile(path.join(output,'report.json'),JSON.stringify(report,null,2)+'\n');await browser?.close();child.kill('SIGTERM');server.close();log.end();await rm(temp,{recursive:true,force:true});}
console.log(JSON.stringify({passed:true,checks:report.checks.length,publicTransactionsSubmitted:false}));
