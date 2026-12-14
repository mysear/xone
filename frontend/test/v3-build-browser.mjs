// Replay the recorded V3 local build API with the unmodified page. All network
// traffic is intercepted. The clock is confined to the recorded quote window.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile,writeFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {isDeepStrictEqual} from 'node:util';
import path from 'node:path';
import {encodeTransactionTemplate,parseQuoteResponse,v3ReceiptWire} from '../src/model.js';
import {hash} from './build-fixture.js';
import {replayNode} from './v3-witness-rpc.mjs';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const frontend=fileURLToPath(new URL('../',import.meta.url));
const origin='http://127.0.0.1:18489';
const dir=path.resolve(process.argv[2]);
const load=file=>readFile(path.join(dir,file),'utf8');
const options=await load('quote-options.json');
const {rows}=JSON.parse(await load('report.json'));
assert.equal(rows.length,4);
const {fixture}=JSON.parse(await load('bundle.json'));
const {utils,Wallet}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>utils.defaultAbiCoder.encode(['uint256'],[n]);
const output=values=>values.length===1?word(values[0]):utils.defaultAbiCoder.encode(['bytes[]'],[values.map(word)]);

// Use the original runtime bytes and independent ABI encoding. Block headers,
// account reads and the EIP-1898 wallet transport are controlled test data.
async function walletChecks(page,b){
  const button='#independentButton',status='#v3WalletStatus';
  assert.match(await page.textContent(button),/钱包节点只读复核/);
  await page.click(button);
  await page.waitForFunction(()=>document.querySelector('#v3WalletStatus').textContent.includes('未检测到钱包节点'));
  const {execution_environment:e,state_anchor:a,accounts}=fixture;
  const {transaction:t,transactionContext:c,approvalForMaximumInput:p}=b;
  const header=(h,baseFee)=>({number:quantity(h.block_number),hash:h.block_hash,
    parentHash:h.parent_hash,timestamp:quantity(h.timestamp),baseFeePerGas:quantity(baseFee),
    stateRoot:h.state_root??'0x'+'a'.repeat(64),gasLimit:quantity(e.gas_limit)});
  const tx={from:t.from,to:t.to,data:t.data,value:quantity(t.value),gas:quantity(c.gas_limit),
    gasPrice:quantity(c.gas_price),nonce:quantity(c.nonce),chainId:quantity(c.chain_id)};
  const amounts=b.legs.map(l=>BigInt(b.quoteKind==='EXACT_IN'?l.quoted_output:l.quoted_input));
  const changed=amounts.slice();
  changed[0]++;
  if(changed.length>1)changed[1]--; // Same total must not hide a per-leg mismatch.
  const data={
    genesis:{number:'0x0',hash:a.genesis_hash},anchor:header(a,a.base_fee_per_gas),head:header(e,e.base_fee),
    code:Object.fromEntries(accounts.map(account=>[account.address,account.code])),
    tx,token:p.token,owner:t.from,router:t.to,
    balanceOf:'0x70a08231'+word(t.from).slice(2),
    allowance:'0xdd62ed3e'+word(t.from).slice(2)+word(t.to).slice(2),
    enough:word(p.requiredInput),short:word(BigInt(p.requiredInput)-1n),
    native:quantity(BigInt(c.gas_limit)*BigInt(c.gas_price)+BigInt(b.costs.l1DataNative)),
    expired:quantity(Math.ceil(b.expiresAtMs/1000)),ok:output(amounts),wrong:output(changed)
  };
  await page.evaluate(d=>{
    const log=window.walletLog={bad:[],calls:[],pins:[],controls:[],codes:[],blocks:[]};
    const fail=method=>{log.bad.push(method);throw new Error('Unexpected wallet request');};
    window.ethereum={request:async({method,params=[]})=>{
      const fault=window.walletFault;
      const [arg,pin]=params;
      if(method==='eth_chainId')return fault==='chain'?'0x1':d.tx.chainId;
      if(method==='eth_getBlockByNumber'){
        log.blocks.push(arg);
        if(pin!==false)return fail(method);
        if(arg==='0x0')return d.genesis;
        if(arg===d.anchor.number)return fault==='anchor'?{...d.anchor,hash:d.genesis.hash}:d.anchor;
        if(arg===d.head.number && fault==='reorg')return {...d.head,hash:d.genesis.hash};
        if(arg==='latest'||arg===d.head.number)return fault==='expired'?{...d.head,timestamp:d.expired}:d.head;
        return fail(method);
      }
      if(!['eth_getCode','eth_getBalance','eth_getTransactionCount','eth_call'].includes(method))return fail(method);
      if(method==='eth_getTransactionCount'&&pin==='pending'&&arg===d.owner)
        return fault==='pending'?'0x0':d.tx.nonce;
      if(pin?.requireCanonical!==true)return fail(method);
      if(pin.blockHash!==d.head.hash){
        log.controls.push(method);
        if(fault==='ignore-'+method)return '0x0';
        throw Object.assign(new Error('unknown block'),{code:-32001});
      }
      log.pins.push(method);
      if(method==='eth_getCode'){
        log.codes.push(arg);
        if(!Object.hasOwn(d.code,arg))return fail(method);
        return fault==='code'&&arg===d.router?'0x00':d.code[arg];
      }
      if(method==='eth_getBalance'&&arg===d.owner)return fault==='native'?'0x0':d.native;
      if(method==='eth_getTransactionCount'&&arg===d.owner)return fault==='nonce'?'0x0':d.tx.nonce;
      if(method==='eth_call'&&arg.from===d.owner){
        if(arg.to===d.token&&arg.data===d.allowance)return fault==='allowance'?d.short:d.enough;
        if(arg.to===d.token&&arg.data===d.balanceOf)return fault==='balance'?d.short:d.enough;
        if(arg.to===d.router&&arg.data===d.tx.data){
          log.calls.push(arg);
          if(fault==='wrong')return d.wrong;
          if(fault==='trailing')return d.ok+'00';
          return d.ok;
        }
      }
      return fail(method);
    }};
  },data);
  const run=async fault=>{
    await page.evaluate(value=>{window.walletFault=value;},fault);
    await page.click(button);
    await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled);
    const text=await page.textContent(status);
    assert.match(text,fault?/钱包节点只读复核失败/:/钱包节点只读复核通过/,(fault||'valid')+' '+text);
    assert(await page.isEnabled('#downloadButton'));
    return text;
  };
  const text=await run(null);
  assert(text.includes(String(e.block_number))&&text.includes(e.block_hash));
  const log=await page.evaluate(()=>window.walletLog);
  assert.deepEqual(log.calls,[tx]);
  for(const addr of [t.from,t.to,b.executor.factory,...Object.keys(b.codeDependencies)])assert(log.codes.includes(addr));
  for(const tag of ['0x0',data.anchor.number,'latest',data.head.number])assert(log.blocks.includes(tag));
  const methods=['eth_getBalance','eth_getCode','eth_getTransactionCount','eth_call'];
  for(const method of methods)assert(log.pins.includes(method)&&log.controls.includes(method));
  const faults=['chain','anchor','expired','reorg','pending','nonce','code','native','allowance','balance',
    'wrong','trailing',...methods.map(method=>'ignore-'+method)];
  for(const fault of faults)await run(fault);
  assert.deepEqual(await page.evaluate(()=>window.walletLog.bad),[]);
  return {head:data.head.hash,readOnly:true,rejected:faults};
}

// Reconstruct the controlled VM's mined transaction in memory. Do not put
// signed bytes in the replay report, request history or assertion diagnostics.
async function signatureChecks(page,template,build,probe,archive){
  const {success}=JSON.parse(await load(build.prefix+'-receipts.json'));
  const tx=success.records.find(row=>row.method==='eth_getTransactionByHash').result;
  const wire=v3ReceiptWire(template,tx.v,tx.r,tx.s);
  const digest=utils.keccak256(wire);
  assert.equal(digest,build.signature.result.transactionHash);
  if(build.wallet.handoff){
    assert.equal(build.wallet.handoff.transactionHash,digest);
    for(const branch of ['success','reverted','multiSuccess','multiReverted'])
      assert.equal(build.wallet[branch].result.hash,digest);
  }
  const button='#v3SignedCheck',trust='#v3SignedTrust',input='#v3SignedWire';
  assert(await page.isVisible('#v3SignedPanel'));
  assert((await page.textContent('#v3SignedRouter')).includes(origin));
  const run=async(fault,badReply,count)=>{
    probe.badReply=badReply;
    await page.evaluate(({fault,wire})=>{
      window.walletFault=fault;
      const input=document.querySelector('#v3SignedWire');
      input.value=wire;
      input.dispatchEvent(new Event('input',{bubbles:true}));
    },{fault,wire});
    assert(await page.isDisabled(button));
    await page.check(trust);
    const calls=await page.evaluate(()=>window.walletLog.calls.length);
    await page.click(button);
    await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled &&
      /签名核验(通过|失败)/.test(document.querySelector('#v3WalletStatus').textContent));
    const status=await page.textContent('#v3WalletStatus');
    assert(!status.includes(wire));
    assert(!(await page.inputValue(input)));
    assert(!await page.isChecked(trust));
    assert(await page.isHidden('#v3BroadcastPanel'));
    assert(await page.isDisabled(button));
    assert.equal(probe.count,count);
    assert.equal(probe.invalid,false);
    const log=await page.evaluate(()=>window.walletLog);
    assert.deepEqual(log.bad,[]);
    assert.equal(log.calls.length,calls+1);
    if(fault||badReply)assert(status.includes('签名核验失败'));
    else assert(status.includes('签名核验通过')&&status.includes(digest));
  };
  await run('allowance',false,0);
  await run(null,true,1);
  await run(null,false,2);
  await archive(digest);
  const wallet=await signOnlyChecks(page,template,probe,wire,digest,archive);
  return {transactionHash:digest,trustRequired:true,preflightRejected:true,wrongHashRejected:true,cleared:true,wallet};
}

async function signOnlyChecks(page,template,probe,wire,digest,archive){
  const sign='#v3WalletSign',trust='#v3WalletTrust',download='#v3SignedDownload';
  const {transaction:t,transactionContext:c}=template;
  const tx={type:'0x0',from:t.from,to:t.to,data:t.data,value:'0x0',gas:quantity(c.gas_limit),
    gasPrice:quantity(c.gas_price),nonce:quantity(c.nonce),chainId:quantity(c.chain_id)};
  assert(await page.isDisabled(download));
  assert(await page.isDisabled(sign));
  assert(await page.isVisible('#v3SignTerms'));
  const other=new Wallet(utils.id('xone-v3-test-only-wrong-payer'));
  assert(other.address.toLowerCase()!==t.from);
  const wrongWire=await other.signTransaction({chainId:c.chain_id,nonce:c.nonce,gasLimit:c.gas_limit,
    gasPrice:BigInt(c.gas_price),to:t.to,data:t.data,value:0});
  await page.evaluate(({wire,digest,tx,wrongWire})=>{
    const previous=window.ethereum.request;
    const log=window.signLog={prompt:0,accounts:0,connects:0,invalid:false,sends:0};
    const handlers=new Map();
    window.ethereum={
      on(name,listener){
        if(!handlers.has(name))handlers.set(name,new Set());
        handlers.get(name).add(listener);
      },
      removeListener(name,listener){handlers.get(name)?.delete(listener);},
      request:async payload=>{
        const {method,params=[]}=payload;
        const fault=window.walletFault;
        if(method==='eth_requestAccounts'||method==='eth_accounts'){
          log.accounts++;
          if(method==='eth_requestAccounts')log.connects++;
          return [fault==='switched'?tx.to:tx.from];
        }
        if(method==='eth_sendRawTransaction'){
          log.sends++;
          const key='xone:direct-v2:broadcast:v1:evm:'+BigInt(tx.chainId)+':'+tx.from+':'+BigInt(tx.nonce);
          const saved=localStorage.getItem(key);
          const record=saved && JSON.parse(saved);
          if(!window.sendApproved || params.length!==1 || params[0]!==wire ||
              record?.transactionHash!==digest || record.status!=='UNKNOWN' ||
              JSON.stringify([localStorage,sessionStorage]).includes(wire.slice(2)))log.invalid=true;
          if(window.dropResponse)throw Error('Lost test acknowledgement');
          return digest;
        }
        if(method!=='eth_signTransaction')return previous(payload);
        log.prompt++;
        const [arg]=params;
        if(params.length!==1 || !arg || Object.keys(arg).length!==Object.keys(tx).length ||
          !Object.entries(tx).every(([k,v])=>arg[k]===v))log.invalid=true;
        if(fault==='unsupported')throw Object.assign(Error('unsupported'),{code:4200});
        if(fault==='switch')window.walletFault='switched';
        if(fault?.startsWith('after-'))window.walletFault=fault.slice(6);
        if(fault==='tamper')return wire+'00';
        if(fault==='wrong-payer')return wrongWire;
        return {raw:wire,hash:digest};
      }
    };
    window.changeV3Account=()=>{
      window.walletFault='switched';
      for(const handler of [...(handlers.get('accountsChanged')??[])])handler([tx.to]);
    };
  },{wire,digest,tx,wrongWire});
  let downloads=0;
  page.on('download',file=>{if(!file.suggestedFilename().endsWith('.json'))downloads++;});
  const run=async(fault,expectedPrompts,expectedRouter)=>{
    probe.badReply=fault==='router';
    const before=await page.evaluate(()=>[window.signLog.connects,window.walletLog.calls.length]);
    await page.evaluate(value=>{window.walletFault=value;},fault);
    assert(await page.isDisabled(sign));
    await page.check(trust);
    await page.click(sign);
    await page.waitForFunction(()=>!document.querySelector('#independentButton').disabled &&
      /签名核验(通过|失败)/.test(document.querySelector('#v3WalletStatus').textContent));
    const text=await page.textContent('#v3WalletStatus');
    assert(!text.includes(wire) && !text.includes(wrongWire));
    assert(text.includes(fault?'签名核验失败':'签名核验通过'));
    assert(!await page.isChecked(trust));
    assert(await page.isDisabled(sign));
    assert.equal(await page.isEnabled(download),!fault);
    assert.equal(await page.isVisible('#v3BroadcastPanel'),!fault);
    assert(await page.isDisabled('#v3Broadcast') && !await page.isChecked('#v3BroadcastConsent'));
    const log=await page.evaluate(()=>window.signLog);
    assert.equal(log.prompt,expectedPrompts);
    assert.equal(log.connects,before[0]+1);
    if(!fault || fault?.startsWith('after-'))
      assert.equal(await page.evaluate(()=>window.walletLog.calls.length),before[1]+2);
    assert.equal(log.invalid,false);
    assert.deepEqual(await page.evaluate(()=>window.walletLog.bad),[]);
    assert.equal(probe.count,expectedRouter);
    assert(!probe.invalid);
  };
  await page.evaluate(()=>document.querySelector('#v3WalletSign').click());
  assert.equal(await page.evaluate(()=>window.signLog.accounts),0);
  await run('allowance',0,2);
  await archive();
  await run('unsupported',1,2);
  await run('switch',2,2);
  await run('tamper',3,2);
  await run('wrong-payer',4,2);
  let prompts=4;
  for(const fault of ['balance','allowance','native','pending','wrong','reorg'])
    await run('after-'+fault,++prompts,2);
  await run('router',++prompts,3);
  await run(null,++prompts,4);
  assert.equal(downloads,0);
  const downloaded=page.waitForEvent('download');
  await page.click(download);
  const file=await downloaded;
  try{
    assert.equal(file.suggestedFilename(),'xone-v3-'+digest+'.txt');
    assert((await readFile(await file.path(),'utf8'))===wire);
  }finally{await file.delete();}
  assert(await page.isDisabled(download));
  await archive(digest);
  await run(null,++prompts,5);
  await page.evaluate(()=>window.changeV3Account());
  assert(await page.isDisabled(download));
  assert.equal(downloads,1);
  assert(await page.isHidden('#v3BroadcastPanel'));
  // A separate explicit approval must submit exactly the bytes reconstructed
  // from the Ganache transaction, without another wallet or Router signature.
  await run(null,++prompts,6);
  const drop=template.quoteKind==='EXACT_OUT',outcome=drop?'UNKNOWN':'SUBMITTED';
  await page.check('#v3BroadcastConsent');
  assert.equal(await page.evaluate(()=>window.signLog.sends),0);
  await page.evaluate(value=>{window.sendApproved=true;window.dropResponse=value;},drop);
  await page.locator('#v3Broadcast:enabled').evaluate(button=>{button.click();button.click();});
  await page.locator('#v3WalletStatus').filter({hasText:outcome}).waitFor();
  const text=await page.textContent('#v3WalletStatus'),log=await page.evaluate(()=>window.signLog);
  assert(text.includes(digest) && !text.includes(wire) && !log.invalid);
  assert.equal(log.sends,1);
  assert.equal(log.prompt,prompts);
  assert.equal(probe.count,6);
  assert.equal(downloads,1);
  assert(await page.isDisabled(download));
  assert(!(await page.evaluate(()=>JSON.stringify([localStorage,sessionStorage]))).includes(wire.slice(2)));
  return {signOnly:true,preflightRejected:true,unsupportedRejected:true,switchRejected:true,
    tamperRejected:true,wrongHashRejected:true,oneTimeDownload:true,accountInvalidated:true,
    isolatedSend:outcome,rawMatchesMined:true};
}

async function downloadReceipt(page,template,q,original,transactionHash){
  const downloaded=page.waitForEvent('download');
  await page.click('#v3SaveReceipt');
  const file=await downloaded;
  assert.equal(file.suggestedFilename(),'xone-v3-receipt-'+(transactionHash||template.buildHash)+'.json');
  const buffer=await readFile(await file.path());
  await file.delete();
  const digest=createHash('sha256').update(buffer).digest('hex');
  assert.equal(await page.textContent('#v3ReceiptDigest'),digest);
  const receipt=parseQuoteResponse(buffer.toString());
  if(original){
    const expected=parseQuoteResponse(original.file.buffer.toString());
    if(transactionHash)expected.transactionHash=transactionHash;
    // No field other than the verified hash may be added, including nested
    // raw bytes or signature components. Do not print the archive on failure.
    assert(isDeepStrictEqual(receipt,expected),'unexpected V3 receipt archive contents');
  }
  assert.deepEqual(receipt.template,template);
  assert.deepEqual(receipt.quote,q);
  if(!transactionHash)assert.deepEqual(Object.keys(receipt).sort(),['chain','quote','template']);
  assert.deepEqual(receipt.chain.pools.map(p=>p.poolId).sort(),
    [...new Set(template.legs.flatMap(l=>l.hops.map(h=>h.pool_id)))].sort());
  return {digest,file:{name:'receipt.json',mimeType:'application/json',buffer}};
}

// Replay the VM's mined responses after a page reload. The two branches
// share a transaction hash but have different block hashes and outcomes.
async function minedReceipt(page,review,sample,expected,fallback,enteredHash){
  const {hash,records}=sample;
  assert.equal(hash,expected.hash);
  const receipts=records.find(r=>r.method==='eth_getBlockReceipts').result;
  assert.equal(receipts.length,expected.transactionCount);
  assert.equal(receipts[Number(expected.transactionIndex)].transactionHash,hash);
  assert(Number(expected.transactionIndex)>0 && Number(expected.transactionIndex)<receipts.length-1);
  const code=Object.fromEntries(fixture.accounts.map(a=>[a.address,a.code]));
  await page.evaluate(({records,code,receipts,fallback})=>{
    const log=window.minedLog={unexpected:[],whole:0,individual:[]};
    const key=(method,params=[])=>JSON.stringify([method,params]);
    const responses=new Map(records.map(r=>[key(r.method,r.params),r.result]));
    const blocks=new Set(records.filter(r=>r.method==='eth_getBlockByNumber').map(r=>r.result.hash));
    window.ethereum={request:async({method,params=[]})=>{
      const pin=params.at(-1);
      if(pin?.requireCanonical===true && !blocks.has(pin.blockHash))
        throw Object.assign(Error('unknown block'),{code:-32000});
      if(method==='eth_getCode' && pin?.requireCanonical===true && Object.hasOwn(code,params[0]))
        return code[params[0]];
      const k=key(method,params);
      if(method==='eth_getBlockReceipts' && responses.has(k)){
        log.whole++;
        if(fallback)throw Object.assign(Error('Method not found'),{code:-32601});
      }
      if(method==='eth_getTransactionReceipt' && params.length===1){
        log.individual.push(params[0]);
        const receipt=receipts.find(r=>r.transactionHash===params[0]);
        if(fallback && receipt)return receipt;
      }
      if(responses.has(k))return responses.get(k);
      log.unexpected.push(method);
      throw Error('Unexpected wallet request');
    }};
  },{records,code,receipts,fallback});
  await page.fill('#v3TransactionHash',enteredHash);
  const text=await review();
  const log=await page.evaluate(()=>window.minedLog);
  assert.deepEqual(log.unexpected,[]);
  assert(log.whole>0);
  if(fallback)for(const r of receipts)assert(log.individual.includes(r.transactionHash));
  else assert(log.individual.every(h=>h===hash));
  for(const value of [hash,expected.status==='SUCCESS'?'执行成功':'交易已回滚',
    '区块 '+expected.blockNumber,expected.blockHash,
    '块内交易索引 '+expected.transactionIndex+'（从 0 开始，共 '+expected.transactionCount+' 笔）',
    '实付 '+expected.spent+'（','实收 '+expected.received+'（','未使用额度 '+expected.unusedInput+' ·',
    '回执 Gas 费 '+expected.feeWei+' wei','尚未确认最终性'])assert(text.includes(value),text);
  return {status:expected.status,blockHash:expected.blockHash,transactionIndex:expected.transactionIndex,
    transactionCount:expected.transactionCount,fallback};
}

async function witnessReceipt(page,review,samples,wallet){
  const url='https://witness.invalid/';
  const previous=wallet.multiSuccess.result;
  let primary=replayNode(samples.reverted,fixture);
  let peer=replayNode(samples.reverted,fixture);
  const headers={'access-control-allow-origin':origin,'access-control-allow-methods':'POST',
    'access-control-allow-headers':'content-type'};
  async function response(provider,payload){
    try{return {result:await provider.request(payload)};}
    catch(e){
      if(e.code!==-32000)throw e;
      return {error:{code:e.code,message:e.message}};
    }
  }
  await page.exposeFunction('primaryRpc',payload=>response(primary,payload));
  await page.evaluate(()=>{
    window.ethereum={request:async payload=>{
      const {result,error}=await window.primaryRpc(payload);
      if(error)throw Object.assign(new Error(error.message),error);
      return result;
    }};
  });
  let wrongId=false;
  await page.route(url,async route=>{
    const request=route.request();
    if(request.method()==='OPTIONS')return route.fulfill({status:204,headers});
    assert.equal(request.method(),'POST');
    const payload=request.postDataJSON();
    const reply=await response(peer,payload);
    const id=wrongId?'mismatched-id':payload.id;
    await route.fulfill({headers,json:{jsonrpc:'2.0',id,...reply}});
  });
  await page.check('#v3WitnessEnabled');
  for(const bad of ['http://witness.invalid/','https://user@witness.invalid/',url+'?query',url+'#fragment']){
    await page.fill('#v3WitnessUrl',bad);
    assert.match(await review(),/请填写/);
  }
  assert.equal(primary.calls.length+peer.calls.length,0);
  await page.fill('#v3WitnessUrl',url);
  await page.fill('#v3PreviousNumber',previous.blockNumber);
  await page.fill('#v3PreviousHash',previous.blockHash);
  const text=await review();
  assert.match(text,/所填原区块哈希与规范链不符，交易当前已收录/);
  assert.match(text,/双节点 finalized 标签已覆盖交易区块/);
  assert(text.includes(wallet.multiReverted.result.blockHash));
  assert.deepEqual(peer.unexpected,[]);
  peer=replayNode(samples.reverted,fixture,{lag:true});
  assert.match(await review(),/双节点 finalized 标签尚未覆盖交易区块/);
  assert.deepEqual(peer.unexpected,[]);
  assert.deepEqual(primary.unexpected,[]);
  const absent=(observation,advances,mutate)=>replayNode(samples.reverted,fixture,{pending:true,observation,advances,mutate});
  const advanced=(node,steps)=>{
    assert.deepEqual(node.unexpected,[]);
    const reads=node.calls.filter(([m])=>m==='eth_getBlockByNumber').map(([,n])=>n);
    assert.equal(reads.filter(n=>n==='latest').length,steps.length);
    for(let i=steps[0];i<=steps.at(-1);i++) assert(reads.includes(quantity(BigInt(node.parent.number)+BigInt(i))));
  };
  const singleHeads=[0,2],leftHeads=[0,2,4],rightHeads=[1,3,5];
  const states={
    UNKNOWN:'未查到该交易，无法确认是否已提交',
    SEEN_PENDING:'已查到匹配的待打包交易',
    NONCE_CONSUMED:'付款人的链上 nonce 已超过本笔 nonce。无法确认交易是否被替换或成交'
  };
  for(const [observation,expected] of Object.entries(states)){
    primary=absent(observation,singleHeads);
    peer=absent(observation,rightHeads);
    await page.uncheck('#v3WitnessEnabled');
    const single=await review();
    assert(single.includes('钱包节点暂无回执') && single.includes(expected) && single.includes('避免重复提交'),single);
    advanced(primary,singleHeads);
    assert.equal(peer.calls.length,0);
    primary=absent(observation,leftHeads);
    await page.check('#v3WitnessEnabled');
    const both=await review();
    assert.match(both,/所填原区块哈希与规范链不符，当前暂无回执/);
    assert(both.includes('双节点暂无回执') && both.includes(expected) && both.includes('避免重复提交'),both);
    assert(!both.includes('执行成功') && !both.includes('交易已回滚') && !both.includes('finalized'));
    advanced(primary,leftHeads);
    advanced(peer,rightHeads);
  }
  let broken=false;
  await page.uncheck('#v3WitnessEnabled');
  primary=absent('UNKNOWN',singleHeads,(method,arg,value)=>{
    if(method==='eth_getBlockByNumber' && arg===quantity(BigInt(primary.parent.number)+1n)){
      broken=true;
      return {...value,parentHash:'0x'+'ad'.repeat(32)};
    }
    return value;
  });
  assert.match(await review(),/^核账失败/);
  assert(broken);
  assert.deepEqual(primary.unexpected,[]);
  await page.check('#v3WitnessEnabled');
  primary=absent('NONCE_CONSUMED',leftHeads);
  peer=absent('UNKNOWN',rightHeads);
  assert.match(await review(),/双节点核账失败/);
  assert.deepEqual(peer.unexpected,[]);
  assert.deepEqual(primary.unexpected,[]);
  primary=replayNode(samples.reverted,fixture);
  peer=replayNode(samples.reverted,fixture);
  wrongId=true;
  assert.match(await review(),/双节点核账失败/);
  return {reIncluded:true,covered:true,lagged:true,invalidUrlsRejected:4,badIdRejected:true,
    pendingObservations:Object.keys(states),disagreementRejected:true,brokenLinkRejected:true,
    advancingHeads:{singleHeads,leftHeads,rightHeads}};
}

async function restoreReceipt(page,{file,digest},bound,template,build){
  await page.clock.setFixedTime(new Date(template.expiresAtMs+60000));
  await page.reload();
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  await page.uncheck('#autoQuote');
  const a=fixture.state_anchor;
  const hash='0x'+'c'.repeat(64);
  await page.evaluate(d=>{
    const log=window.receiptLog=[];
    window.ethereum={request:async({method,params=[]})=>{
      log.push(method);
      if(method==='eth_chainId')return d.id;
      if(method==='eth_getBlockByNumber'&&params[1]===false){
        if(params[0]==='0x0')return d.genesis;
        if(params[0]===d.anchor.number || params[0]==='latest')return d.anchor;
      }
      if(method==='eth_getTransactionByHash' && params[0]===d.hash)return null;
      if(method==='eth_getTransactionCount' && params[0]===d.owner && params[1]?.requireCanonical===true){
        if(params[1].blockHash!==d.anchor.hash)
          throw Object.assign(Error('unknown block'),{code:-32000});
        return d.nonce;
      }
      if(method==='eth_getTransactionReceipt' && params[0]===d.hash){
        if(window.holdReceipt)return new Promise(resolve=>{window.releaseReceipt=()=>resolve(null);});
        return null;
      }
      log.push('unexpected');
      throw new Error('Unexpected request');
    }};
  },{hash,id:quantity(template.transactionContext.chain_id),genesis:{number:'0x0',hash:a.genesis_hash},
    owner:template.transaction.from,nonce:quantity(template.transactionContext.nonce),
    anchor:{number:quantity(a.block_number),hash:a.block_hash,parentHash:a.parent_hash,transactions:[],
      timestamp:quantity(a.timestamp),stateRoot:a.state_root,baseFeePerGas:quantity(a.base_fee_per_gas)}});
  await page.click('#v3Receipt summary');
  await page.setInputFiles('#v3ReceiptFile',file);
  await page.fill('#v3ExpectedHash',digest.replace(/^./,c=>c==='a'?'b':'a'));
  await page.fill('#v3TransactionHash',hash);
  const review=async()=>{
    await page.click('#v3ReceiptCheck');
    await page.waitForFunction(()=>!document.querySelector('#v3ReceiptCheck').disabled);
    return page.textContent('#v3ReceiptStatus');
  };
  assert.match(await review(),/摘要不符/);
  assert.deepEqual(await page.evaluate(()=>window.receiptLog),[]);
  await page.fill('#v3ExpectedHash',digest);
  const altered=parseQuoteResponse(file.buffer.toString());
  altered.quote.validity.maxBlock=altered.quote.validity.maxBlock==null?1:null;
  await page.setInputFiles('#v3ReceiptFile',{...file,buffer:Buffer.from(encodeTransactionTemplate(altered))});
  assert.match(await review(),/摘要不符/);
  assert.deepEqual(await page.evaluate(()=>window.receiptLog),[]);
  await page.setInputFiles('#v3ReceiptFile',file);
  await page.fill('#v3TransactionHash','');
  assert.match(await review(),/交易哈希/);
  assert.deepEqual(await page.evaluate(()=>window.receiptLog),[]);
  await page.fill('#v3TransactionHash',hash);
  assert.match(await review(),/钱包节点暂无回执，未查到该交易，无法确认是否已提交。.*避免重复提交/);
  await page.evaluate(()=>{window.holdReceipt=true;});
  await page.click('#v3ReceiptCheck');
  await page.waitForFunction(()=>typeof window.releaseReceipt==='function');
  await page.fill('#v3TransactionHash','');
  await page.evaluate(()=>window.releaseReceipt());
  assert.equal(await page.textContent('#v3ReceiptStatus'),'');
  assert(await page.isEnabled('#v3ReceiptCheck'));
  assert(await page.isDisabled('#downloadButton'));
  const calls=await page.evaluate(()=>window.receiptLog);
  assert(!calls.includes('unexpected'));
  assert(calls.includes('eth_getTransactionReceipt'));
  assert(calls.includes('eth_getTransactionByHash') && calls.includes('eth_getTransactionCount'));
  const boundHash=build.signature.result.transactionHash;
  for(const transactionHash of [null,0,'','0x1234','0x'+'0'.repeat(64)]){
    const buffer=Buffer.from(encodeTransactionTemplate({...parseQuoteResponse(file.buffer.toString()),transactionHash}));
    await page.setInputFiles('#v3ReceiptFile',{...file,buffer});
    await page.fill('#v3ExpectedHash',createHash('sha256').update(buffer).digest('hex'));
    await page.fill('#v3TransactionHash',boundHash);
    assert.match(await review(),/交易哈希/);
  }
  await page.setInputFiles('#v3ReceiptFile',bound.file);
  await page.fill('#v3ExpectedHash',bound.digest);
  for(const wrong of [hash,'0x1234']){
    await page.fill('#v3TransactionHash',wrong);
    assert.match(await review(),/交易哈希/);
  }
  assert.deepEqual(await page.evaluate(()=>window.receiptLog),calls);
  await page.click('#v3BroadcastHistory button');
  assert.equal(await page.inputValue('#v3TransactionHash'),boundHash);
  assert.equal(await page.inputValue('#v3ExpectedHash'),bound.digest);
  assert.equal(await page.evaluate(()=>document.querySelector('#directV2BroadcastHistory').hidden &&
    document.querySelector('#router02BroadcastHistory').hidden),true);
  const samples=JSON.parse(await load(build.prefix+'-receipts.json'));
  const success=await minedReceipt(page,review,samples.success,build.wallet.multiSuccess.result,false,'');
  const reverted=await minedReceipt(page,review,samples.reverted,build.wallet.multiReverted.result,true,boundHash);
  await page.fill('#v3TransactionHash','');
  const witness=await witnessReceipt(page,review,samples,build.wallet);
  assert.notEqual(success.blockHash,reverted.blockHash);
  assert(await page.isDisabled('#downloadButton'));
  return {restoredAfterExpiry:true,mismatchRejected:true,maxBlockTamperRejected:true,pending:true,cancelled:true,
    boundHashRestored:true,invalidBindingRejected:true,conflictRejectedBeforeRpc:true,success,reverted,witness};
}

const results=[];
const browser=await chromium.launch({channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try{
  for(const row of rows){
    const {prefix,buildHash}=row.build;
    assert.match(prefix,/^(split-)?(ZERO_FOR_ONE|ONE_FOR_ZERO)-EXACT_(IN|OUT)$/);
    const quote=await load(prefix+'-quote.json'),build=await load(prefix+'-build.json');
    const q=parseQuoteResponse(quote),template=parseQuoteResponse(build),b=q.executionBinding;
    const bad=structuredClone(template);
    bad.routeLimits[0].maxInput='0';
    delete bad.buildHash;
    bad.buildHash=hash(bad);
    const altered=JSON.stringify(bad,(_,value)=>typeof value==='bigint'?JSON.rawJSON(value.toString()):value);
    const page=await browser.newPage({acceptDownloads:true,viewport:{width:row.mode==='EXACT_OUT'?390:1360,height:960}});
    page.setDefaultTimeout(10000);
    await page.clock.setFixedTime(new Date(q.validity.expiresAtMs-5000));
    const unexpected=[],requests=[],probe={count:0,invalid:false,badReply:false};
    let reply=build,metadata=options,pendingQuote;
    page.on('pageerror',error=>unexpected.push(error.message));
    await page.route('**/*',async route=>{
      const req=route.request(),url=new URL(req.url()),name=url.pathname;
      const json=body=>route.fulfill({contentType:'application/json',body});
      if(url.origin===origin && req.method()==='GET'){
        if(name==='/favicon.ico')return route.fulfill({status:204});
        if(name==='/src/v3-policy.js'){
          const source=await readFile(path.join(frontend,name),'utf8');
          const approved=[{chainKey:q.chainKey,target:template.executor.target,codeSha256:template.executor.code_sha256}];
          assert(source.includes('const approved=[];'));
          return route.fulfill({contentType:'application/javascript',
            body:source.replace('const approved=[];','const approved='+JSON.stringify(approved)+';')});
        }
        if(['/', '/src/app.js','/src/model.js','/src/wallet.js','/src/evm-wallet.js','/src/evm-signer.js','/src/keccak.js','/src/styles.css','/src/direct-v2-broadcast.js'].includes(name))
          return route.fulfill({path:path.join(frontend,name==='/'?'index.html':name)});
        if(name==='/v1/quote-options')return json(metadata);
      }
      if(url.origin===origin && req.method()==='POST'){
        if(name==='/v1/quotes'){
          requests.push(req.postDataJSON());
          if(pendingQuote) await pendingQuote;
          return json(quote);
        }
        if(name==='/v1/quotes/'+q.quoteId+'/build'){
          const body=req.postDataJSON();
          if(Object.hasOwn(body,'checkV3Signed')){
            const check=body.checkV3Signed,result=row.build.signature.result;
            probe.count++;
            if(Object.keys(body).length!==2 || body.checkV3LocalSimulation!==true ||
                Object.keys(check).length!==3 || check.buildHash!==buildHash ||
                check.transactionHash!==result.transactionHash ||
                utils.keccak256(check.signedTransaction)!==result.transactionHash) probe.invalid=true;
            return json(JSON.stringify(probe.badReply?{...result,transactionHash:'0x'+'ff'.repeat(32)}:result));
          }
          requests.push(body);
          return json(reply);
        }
      }
      unexpected.push(req.method()+' '+name);
      return route.abort();
    });
    await page.goto(origin+'/?api='+encodeURIComponent(origin));
    await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
    await page.uncheck('#autoRefresh');
    await page.uncheck('#autoQuote');
    await page.selectOption('#sellToken',b.sellToken);
    await page.selectOption('#buyToken',b.buyToken);
    await page.selectOption('#quoteKind',q.kind);
    await page.fill('#amount',q.kind==='EXACT_OUT'?q.buyAmount:q.sellAmount);
    if(q.kind==='EXACT_OUT') await page.fill('#maxSell',String(BigInt(q.buyAmount)*11n/10n));
    await page.fill('#caller',b.caller);
    await page.fill('#recipient',b.recipient);
    assert(!await page.isChecked('#v3LocalTemplate'));
    await page.check('#v3LocalTemplate');
    assert(await page.isHidden('#evmFeeOptions'));
    const prepare=async()=>{
      await page.click('#prepareButton');
      await page.waitForFunction(()=>!document.querySelector('#prepareButton').disabled);
      return page.textContent('#preparation');
    };
    const status=await prepare();
    assert.match(status,/V3 本地模拟通过/);
    assert.match(status,/未签名、未广播/);
    const wallet=await walletChecks(page,template);
    const receiptFile=await downloadReceipt(page,template,q);
    let bound;
    const archive=async transactionHash=>{
      const saved=await downloadReceipt(page,template,q,receiptFile,transactionHash);
      if(transactionHash)bound=saved;
    };
    const signature=await signatureChecks(page,template,row.build,probe,archive);
    const downloaded=page.waitForEvent('download');
    await page.click('#downloadButton');
    const file=await downloaded;
    assert.equal(file.suggestedFilename(),'xone-template-'+q.quoteId+'.json');
    assert.deepEqual(parseQuoteResponse(await readFile(await file.path(),'utf8')),template);
    await file.delete();
    assert.match(await prepare(),/V3 本地模拟通过/);
    await archive();
    reply=altered;
    assert.match(await prepare(),/交易模板与当前报价不一致/);
    assert(await page.isDisabled('#downloadButton'));
    assert.equal(requests.length,6);
    for(let i=0;i<6;i+=2){
      assert.equal(requests[i].mode,q.kind);
      assert.equal(requests[i].caller,b.caller);
      assert.equal(requests[i].recipient,b.recipient);
      assert.deepEqual(requests[i+1],{checkV3LocalSimulation:true});
    }
    // A metadata refresh may revoke execution while an indicative quote is
    // still pending, even when the pool snapshot and view ID are unchanged.
    const revoked=parseQuoteResponse(options);
    for(const pool of revoked.chains.find(c=>c.chainKey===q.chainKey).pools) delete pool.execution.v3LocalBuild;
    metadata=JSON.stringify(revoked,(_,v)=>typeof v==='bigint'?JSON.rawJSON(v.toString()):v);
    const gate=Promise.withResolvers();
    pendingQuote=gate.promise;
    const started=page.waitForRequest(origin+'/v1/quotes');
    await page.click('#prepareButton');
    const inFlight=await started;
    const aborted=page.waitForEvent('requestfailed',req=>req===inFlight);
    try{
      await page.click('#refreshButton');
      await aborted;
    }finally{gate.resolve();}
    await page.waitForSelector('#v3LocalTemplate',{state:'hidden'});
    assert(!await page.isChecked('#v3LocalTemplate'));
    assert(await page.isVisible('#evmFeeOptions'));
    assert(await page.isDisabled('#downloadButton'));
    assert(await page.isEnabled('#prepareButton'));
    const receipt=await restoreReceipt(page,receiptFile,bound,template,row.build);
    assert.equal(requests.length,7);
    assert.deepEqual(unexpected,[]);
    results.push({prefix,buildHash,downloadMatched:true,invalidated:true,revocationAborted:true,wallet,receipt,signature});
    await page.close();
  }
  const report={passed:true,intercepted:true,results};
  await writeFile(path.join(dir,'v3-browser.json'),JSON.stringify(report,null,2)+'\n');
  console.log(JSON.stringify(report));
}finally{await browser.close();}
