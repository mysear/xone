// Only intercepted Router responses and an in-process read-only wallet are used.
import assert from 'node:assert/strict';
import {mkdir,readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {encodeTransactionTemplate,parseQuoteResponse} from '../src/model.js';
import {directV2Cases,directV2Codes} from './direct-v2-codes.js';
import {fundingBlock} from './direct-v2-proof.js';
import {withAllowance} from './direct-v2-funding.js';
import {routerApprovalState} from './router02-approval-state.mjs';
import {evmHeaderHash} from '../src/evm-block-roots.js';

const require=createRequire(import.meta.url);
const {chromium}=require(process.env.PLAYWRIGHT_MODULE||'playwright');
const {utils}=require('../../integration/.runtime/stable-reference/node_modules/ethers');
const tokenAbi=new utils.Interface(['function approve(address,uint256) returns (bool)',
  'function balanceOf(address) view returns (uint256)','function allowance(address,address) view returns (uint256)']);
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>utils.defaultAbiCoder.encode(['uint256'],[n]);
const read=async path=>parseQuoteResponse(await readFile(path,'utf8'));
const origin='http://127.0.0.1:18483';

async function directCase(name,zero=false){
  const {options,fields:request,q:quote,fees,ready,blocked,now}=await read(join(process.env.XONE_DIRECT_V2_FIXTURE_DIR,name+'.json'));
  const chain=options.chains[0];
  // Keep the Rust shortfall unchanged for RESET. The separate zero case
  // reconstructs both API commitments and the actual approval storage proof.
  const prepared=zero?withAllowance(blocked,chain,blocked.allowancePolicy.mode,'0')[0]:blocked;
  const code={...directV2Codes(chain),[request.caller]:'0x'};
  const trie=fundingBlock(ready,quote,chain,{code,blocked:prepared,allowance:prepared.fundingObservation.allowance});
  return {chain,quote,request,fees,prepared,now,trie,code};
}

function mockWallet({chain,quote,request,prepared:p,trie,code,routerState}){
  const rows=p.rpcObservations?.filter(r=>!r.result?.rpcError);
  const recorded=tag=>rows.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]===tag).result;
  const genesis=trie?{hash:chain.pools[0].execution.directV2Router.genesisHash,number:'0x0'}:recorded('0x0');
  const anchor=trie?.header??recorded(quantity(quote.snapshotRef.block.number_or_slot));
  const {caller:owner,sellToken:token}=request;
  const spender=(p.executor??p.binding.executor).target;
  const f=p.fundingObservation,chainId=quantity(chain.chainKey.slice(4));
  const required=trie?quote.consumedIn:p.inputLimit;
  const amount=f.allowance==='0'?required:'0';
  const state={reads:0,controls:0,calls:0,changed:false,unexpected:[],anchor,head:routerState?.head??anchor,priorReads:0,
    proofs:new Map(),corruptions:0};
  const balance=tokenAbi.encodeFunctionData('balanceOf',[owner]);
  const allowance=tokenAbi.encodeFunctionData('allowance',[owner,spender]);
  const approve=tokenAbi.encodeFunctionData('approve',[spender,amount]);
  state.expected={chainId,from:owner,to:token,value:'0x0',data:approve};
  state.respond=({method,params=[]})=>{
    state.reads++;
    const arg=params[0],tag=params.at(-1);
    if(method==='eth_chainId')return chainId;
    if(method==='eth_requestAccounts'||method==='eth_accounts')return [owner];
    if(method==='eth_getBlockByNumber' && tag===false){
      if(arg==='0x0')return genesis;
      if(arg===anchor.number)return anchor;
      if(arg==='latest'||arg===state.head.number)return state.head;
      if(state.prior && arg===state.prior.number){
        state.priorReads++;
        return state.prior;
      }
    }
    if(method==='eth_getTransactionCount' && arg===owner && tag==='pending')return quantity(f.pending_nonce);
    const known=tag?.blockHash===anchor.hash||tag?.blockHash===state.head.hash;
    if(tag?.requireCanonical===true && !known){
      state.controls++;
      return null;
    }
    if(tag?.requireCanonical===true && known){
      if(method==='eth_getTransactionCount' && arg===owner)return quantity(f.pending_nonce);
      if(method==='eth_getBalance' && arg===owner)return quantity(f.native_balance);
      if(method==='eth_getCode'){
        const runtime=code?.[arg]??rows?.find(r=>r.method===method && r.params[0]===arg)?.result;
        if(runtime)return runtime;
      }
      if(method==='eth_getProof' && trie)return trie.proof(arg,params[1]);
      if(method==='eth_getProof' && routerState){
        const quoted=tag.blockHash===anchor.hash;
        const source=quoted?routerState.anchor:routerState.head;
        assert.equal(source.stateRoot,(quoted?anchor:state.head).stateRoot);
        const proof=routerState.proof(source,arg,params[1]);
        if(!state.proofs.has(tag.blockHash))state.proofs.set(tag.blockHash,new Set());
        state.proofs.get(tag.blockHash).add(arg);
        if(quoted && state.fault==='anchorProof' && arg===owner){
          proof.accountProof[0]='0x80';
          state.corruptions++;
        }
        if(!quoted && state.fault==='factoryProof' && arg===p.binding.executor.factory){
          proof.codeHash='0x'+'ff'.repeat(32);
          state.corruptions++;
        }
        if(!quoted && state.fault==='allowanceProof' && arg===token){
          assert.equal(proof.storageProof.length,2);
          proof.storageProof[1].value='0x1';
          state.corruptions++;
        }
        return proof;
      }
      if(routerState && method==='eth_call' && arg.from===owner && arg.to===spender && arg.data==='0xc45a0155')
        return rows.find(r=>r.method===method && r.params[0].to===spender && r.params[0].data===arg.data).result;
      if(method==='eth_call' && arg.from===owner && arg.to===token){
        if(arg.data===balance)return word(f.token_balance);
        if(arg.data===allowance)return word(state.changed?required:f.allowance);
        if(arg.data===approve && arg.value==='0x0'){
          state.calls++;
          return word(1);
        }
      }
    }
    state.unexpected.push(method);
    throw Error('Unexpected wallet method');
  };
  return state;
}

// Keep the wallet state root unchanged while changing the observed chain.
function sibling(head){
  const header={...head,extraData:head.extraData==='0xef'?'0xfe':'0xef'};
  header.hash=evmHeaderHash('0x7a69',header);
  return header;
}

function child(parent){
  const header={...parent,parentHash:parent.hash,
    timestamp:quantity(BigInt(parent.timestamp)+1n),number:quantity(BigInt(parent.number)+1n)};
  header.hash=evmHeaderHash('0x7a69',header);
  return header;
}

async function exercise(browser,fixture,scenario='download'){
  const {quote:q,prepared:p,request:r,chain,fees,trie}=fixture;
  const wallet=mockWallet(fixture);
  const moves=['advance','sibling','rollback','fork','displaced'].includes(scenario);
  const corrupt=scenario.endsWith('Proof');
  const page=await browser.newPage({acceptDownloads:true,locale:'zh-CN',serviceWorkers:'block'});
  let requests=0,downloads=0,saved;
  page.on('pageerror',()=>wallet.unexpected.push('pageerror'));
  page.on('download',()=>downloads++);
  page.setDefaultTimeout(7000);
  await page.clock.setFixedTime(new Date(fixture.now??q.validity.expiresAtMs-2500));
  await page.exposeFunction('walletRPC',wallet.respond);
  await page.addInitScript(()=>{
    const events=new Map();
    window.ethereum={
      on(name,fn){if(!events.has(name))events.set(name,new Set());events.get(name).add(fn);},
      removeListener(name,fn){events.get(name)?.delete(fn);},
      emit(name){events.get(name)?.forEach(fn=>fn([]));},
      async request(req){
        const value=await window.walletRPC(req);
        if(value===null)throw Object.assign(Error('unknown block'),{code:-32000});
        return value;
      }
    };
  });
  await page.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url()),path=url.pathname;
    const reply=value=>route.fulfill({contentType:'application/json',body:encodeTransactionTemplate(value)});
    if(url.origin===origin && req.method()==='GET'){
      if(path==='/favicon.ico')return route.fulfill({status:204});
      if(path==='/'||/^\/src\/[\w-]+\.(?:js|css)$/.test(path))
        return route.fulfill({path:fileURLToPath(new URL('..'+(path==='/'?'/index.html':path),import.meta.url))});
      if(path==='/v1/quote-options')return reply({chains:[chain],limits:{maxHops:1}});
    }
    if(url.origin===origin && req.method()==='POST'){
      requests++;
      if(path==='/v1/quotes')return reply(q);
      if(path==='/v1/quotes/'+q.quoteId+(trie?'/prepare-direct-v2':'/prepare-evm')){
        assert.deepEqual(req.postDataJSON(),fees);
        return reply(p);
      }
    }
    wallet.unexpected.push('HTTP');
    return route.abort();
  });
  const consent=page.locator('#evmApprovalConsent'),download=page.locator('#evmApprovalDownload');
  try{
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoQuote');
    await page.uncheck('#autoRefresh');
    for(const id of ['chainKey','sellToken','buyToken'])await page.selectOption('#'+id,r[id]);
    await page.selectOption('#quoteKind',q.kind);
    await page.fill('#amount',r.sellAmount??r.buyAmount);
    if(q.kind==='EXACT_OUT')await page.fill('#maxSell',r.maxSellAmount);
    for(const id of ['caller','recipient'])await page.fill('#'+id,r[id]);
    for(const [id,key] of Object.entries({evmGasLimit:'gas_limit',evmFeeBudget:'max_network_fee',
      evmMaxFee:'max_fee_per_gas',evmPriorityFee:'max_priority_fee_per_gas'}))await page.fill('#'+id,fees[key]);
    await page.click('#prepareButton');
    await page.locator('#evmApprovalCheck:enabled').waitFor();
    assert.equal(wallet.reads,0);
    assert(await page.isDisabled('#downloadButton') && await consent.isDisabled() && await download.isDisabled());
    await page.click('#evmApprovalCheck');
    await page.locator('#evmApprovalConsent:enabled').waitFor();
    assert(wallet.controls>0 && wallet.calls===1 && await download.isDisabled());
    if(fixture.routerState){
      const {executor}=p.binding;
      const expected=new Set([r.caller,r.sellToken,r.buyToken,executor.target,executor.factory,...q.executionBinding.touchedPoolIds]);
      for(const block of [wallet.anchor,wallet.head])assert.deepEqual(wallet.proofs.get(block.hash),expected);
    }
    await consent.check();
    assert(await download.isEnabled());
    if(['advance','fork','displaced'].includes(scenario)){
      const other=sibling(wallet.head);
      // Exercise both the new child's parent and the independent canonical
      // lookup of the height approved by the user before downloading.
      wallet.prior=scenario==='advance'?wallet.head:other;
      wallet.head=child(scenario==='fork'?other:wallet.head);
    }
    if(scenario==='sibling')wallet.head=sibling(wallet.head);
    if(scenario==='rollback')wallet.head=wallet.anchor;
    if(scenario==='account'){
      await page.evaluate(()=>window.ethereum.emit('accountsChanged'));
    }else if(scenario==='expiry'){
      // Expire at click dispatch, after Playwright's actionability checks
      // but before the download handler. A timer cannot interleave here.
      await download.evaluate((button,expired)=>{
        button.addEventListener('click',()=>{Date.now=()=>expired;},{capture:true,once:true});
      },q.validity.expiresAtMs+1000);
      await download.click();
      assert.equal(wallet.calls,1,'Expired approval must not simulate again');
    }else if(corrupt || ['changed','sibling','rollback','fork','displaced'].includes(scenario)){
      wallet.changed=scenario==='changed';
      if(corrupt)wallet.fault=scenario;
      await download.click();
    }else{
      const pending=page.waitForEvent('download');
      await download.click();
      const file=await pending;
      saved=await read(await file.path());
      assert.equal(file.suggestedFilename(),'xone-approval-'+q.quoteId+'.json');
      assert.deepEqual(saved.transaction,wallet.expected);
      assert(saved.signed===false && saved.submitted===false && wallet.calls===2);
      const [spender,amount]=tokenAbi.decodeFunctionData('approve',saved.transaction.data);
      assert.equal(spender.toLowerCase(),p.callerApproval.spender);
      assert.equal(amount.toString(),saved.amount);
      assert.equal(saved.action,amount.isZero()?'RESET':'APPROVE');
      assert.equal(saved.preparationHash,p.preparationHash);
      assert.equal(saved.quoteId,q.quoteId);
      assert.equal(saved.blockHash,wallet.head.hash);
      assert.equal(saved.blockNumber,String(BigInt(wallet.head.number)));
      assert.equal(saved.quoteBlockHash,wallet.anchor.hash);
      assert((await page.locator('#preparation').textContent()).includes('重新取价'));
    }
    await page.locator('#evmApprovalPanel').waitFor({state:'hidden'});
    assert(await download.isDisabled() && await page.isDisabled('#downloadButton'));
    if(moves)assert.equal(wallet.calls,2,'Both approval calls must simulate successfully');
    if(corrupt){
      assert.equal(wallet.corruptions,1);
      assert.equal(wallet.calls,1,'Reject corrupted proof before simulating the second approval');
    }
    if(scenario==='advance'||scenario==='displaced')assert.equal(wallet.priorReads,1);
    assert.equal(downloads,['download','advance'].includes(scenario)?1:0);
    assert.deepEqual(wallet.unexpected,[]);
    assert.equal(requests,2);
    return saved;
  }catch(error){
    console.error(p.executionAdapterVersion,q.chainKey,q.kind,scenario,{requests,downloads,reads:wallet.reads,
      calls:wallet.calls,unexpected:wallet.unexpected},(await page.locator('#preparation').textContent()).slice(0,100));
    throw error;
  }finally{await page.close();}
}

const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try{
  const router=await read(process.env.XONE_API_EVM_PREPARATION_DIR?
    join(process.env.XONE_API_EVM_PREPARATION_DIR,'blocked.json'):new URL('./evm-preparation/blocked.json',import.meta.url));
  router.routerState=routerApprovalState(router.quote,router.prepared,router.chain);
  for(const mode of ['download','account','changed','expiry','advance','sibling','rollback','fork','displaced',
    'anchorProof','factoryProof','allowanceProof'])
    await exercise(browser,router,mode);
  for(const kind of ['in','out'])for(const direction of ['forward','reverse'])
    await exercise(browser,await read(join(process.env.XONE_PANCAKE_PREP_DIR,'pancake-'+kind+'-'+direction+'-allowance.json')));
  const direct=[];
  for(const name of directV2Cases)for(const zero of [false,true])
    direct.push(await exercise(browser,await directCase(name,zero)));
  const output=process.env.XONE_BROWSER_OUTPUT;
  if(output){
    await mkdir(output,{recursive:true});
    await writeFile(join(output,'approvals.json'),encodeTransactionTemplate(direct),{flag:'wx'});
  }
  console.log('ERC20 approval browser passed 30 unsigned calls and 10 invalidation scenarios.');
}finally{await browser.close();}
