// All HTTP responses come from the local fixture export. Only the isolated
// test provider obtains the signature, never a server or real wallet.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createRequire} from 'node:module';
import {mkdir,readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {isDeepStrictEqual} from 'node:util';
import {baseTokens,directV2Cases,directV2Codes} from './direct-v2-codes.js';
import {ledger,receiptFees,repricedLedger} from './direct-v2-ledger.js';
import {fundingBlock} from './direct-v2-proof.js';
import {encodeTransactionTemplate, parseQuoteResponse, quoteRequest} from '../src/model.js';

const require=createRequire(import.meta.url);
const {chromium}=require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const {ethers}=require('../../integration/.runtime/stable-reference/node_modules/ethers');
const dir=process.env.XONE_DIRECT_V2_FIXTURE_DIR;
assert(dir, 'Set XONE_DIRECT_V2_FIXTURE_DIR to the local test wallet export');
const wallet=new ethers.Wallet(ethers.utils.id('xone-direct-v2-local-fixture-only'));
const other=ethers.Wallet.createRandom();
const origin='http://127.0.0.1:8080';
const oracle='0x420000000000000000000000000000000000000f';
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>'0x'+BigInt(n).toString(16).padStart(64,'0');
const abi=new ethers.utils.Interface([
  'function getL1Fee(bytes)', 'function getL1FeeUpperBound(uint256)', 'function getOperatorFee(uint256)'
]);

function providerFor(ready,chain,q,blocked){
  const {transaction:tx,fundingObservation:f,opFees,poolId}=ready;
  const pool=chain.pools.find(p=>p.poolId===poolId);
  const meta=pool.execution.directV2Router;
  const code={...directV2Codes(chain),[tx.from]:'0x'};
  const base=chain.chainKey==='evm:8453';
  const original=fundingBlock(ready,q,chain,{code,blocked}),block=original.header;
  const changed=base && fundingBlock(ready,q,chain,{code,parent:block,seconds:1,
    pointerValue:BigInt(baseTokens.implementation)+1n});
  const displaced=fundingBlock(ready,q,chain,{code,parent:block,seconds:1,
    ...(base && f.sell_token===baseTokens.usdc?{amount:BigInt(f.token_balance)|(1n<<255n)}:{allowance:0n})});
  const calls=new Map([
    ['0x70a08231'+word(tx.from).slice(2),word(f.token_balance)],
    ['0xdd62ed3e'+word(tx.from).slice(2)+word(tx.to).slice(2),word(f.allowance)]
  ]);
  const fees=opFees && new Map([
    [abi.encodeFunctionData('getL1Fee',[ready.unsignedTransaction]),word(opFees.l1_data_fee)],
    [abi.encodeFunctionData('getL1FeeUpperBound',[(ready.unsignedTransaction.length-2)/2]),word(opFees.l1_fee_upper_bound)],
    [abi.encodeFunctionData('getOperatorFee',[tx.gas]),word(opFees.operator_fee)]
  ]);
  const state={mode:'valid',methods:[],failed:false,signs:0,simulations:0,sends:0};
  async function respond(method,params){
    const arg=params[0],pin=params.at(-1);
    const moved=state.signs>state.beforeSign &&
      (state.mode==='upgrade'?changed:state.mode==='fundingChanged'?displaced:null);
    state.methods.push(method);
    if(method==='eth_chainId') return tx.chainId;
    if(method==='eth_getTransactionByHash'||method==='eth_getTransactionReceipt'){
      assert(arg===state.hash);
      return null;
    }
    if(method==='eth_accounts'||method==='eth_requestAccounts') return [tx.from];
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0') return {number:arg,hash:meta.genesisHash};
      if(moved && (arg==='latest'||arg===moved.header.number))return moved.header;
      assert(arg==='latest'||arg===block.number);
      return block;
    }
    if(method==='eth_signTransaction'){
      assert(isDeepStrictEqual(arg,tx));
      state.signs++;
      const signer=state.mode==='wrongSigner'?other:wallet;
      const unsigned=ethers.utils.parseTransaction(ready.unsignedTransaction);
      const raw=await signer.signTransaction({type:2,chainId:unsigned.chainId,nonce:unsigned.nonce,
        gasLimit:unsigned.gasLimit,maxFeePerGas:unsigned.maxFeePerGas,maxPriorityFeePerGas:unsigned.maxPriorityFeePerGas,
        to:unsigned.to,value:unsigned.value,data:unsigned.data,accessList:unsigned.accessList});
      if(state.mode==='cancel') await new Promise(resolve=>{state.release=resolve;});
      return raw;
    }
    if(method==='eth_sendRawTransaction'){
      assert(state.broadcast && ++state.sends===1 && params.length===1);
      // Same deterministic signer and exact bytes as the download-only path.
      assert(ethers.utils.keccak256(arg)===state.hash);
      return state.broadcast==='wrongHash'?word(123):state.hash;
    }
    if(method==='eth_getTransactionCount' && pin==='pending'){
      assert(arg===tx.from);
      return state.mode==='nonce' && state.signs>state.beforeSign ? quantity(BigInt(tx.nonce)+1n):tx.nonce;
    }
    assert(['eth_getCode','eth_getBalance','eth_getTransactionCount','eth_call','eth_getProof'].includes(method));
    assert(pin.requireCanonical===true);
    const advanced=moved && pin.blockHash===moved.header.hash;
    if(!advanced && pin.blockHash!==block.hash){
      if(state.mode==='ignoredProxy' && method==='eth_getProof' && arg===baseTokens.usdc){
        state.injected=true;
        return original.proof(arg,params[1]);
      }
      return null;
    }
    if(method==='eth_getProof'){
      if(state.mode==='missingLogic' && arg===baseTokens.implementation){
        state.injected=true;
        return {};
      }
      if(advanced && (state.mode==='upgrade'?arg===baseTokens.usdc:arg===f.sell_token && params[1].length===2))
        state.injected=true;
      return (advanced?moved:original).proof(arg,params[1]);
    }
    if(method==='eth_getCode') {
      assert(Object.hasOwn(code,arg));
      return code[arg];
    }
    if(method==='eth_getBalance') return quantity(f.native_balance);
    if(method==='eth_getTransactionCount') return tx.nonce;
    if(arg.to===poolId && arg.data==='0xc45a0155') return word(meta.factory);
    if(arg.to===f.sell_token && calls.has(arg.data)){
      if(state.mode==='approval' && arg.data.startsWith('0xdd62ed3e')) return word(0);
      return calls.get(arg.data);
    }
    if(arg.to===oracle && fees?.has(arg.data)) return fees.get(arg.data);
    assert(isDeepStrictEqual(arg,tx));
    state.simulations++;
    return '0x';
  }
  state.respond=async ({method,params})=>{
    if(state.mined){
      try{return await state.mined.provider.request({method,params});}
      catch(error){
        if(error.code===-32000) return null;
        state.failed=true;
        throw new Error('Unexpected wallet receipt request');
      }
    }
    try{return await respond(method,params);}
    catch{state.failed=true;throw new Error('Unexpected wallet request');}
  };
  return state;
}

async function exercise(browser,name){
  const {options,fields,q,fees,ready,blocked,now}=parseQuoteResponse(await readFile(join(dir,name+'.json'),'utf8'));
  assert(fields.caller===wallet.address.toLowerCase(),'Re-export with XONE_DIRECT_V2_TEST_CALLER set to the fixture wallet');
  const [chain,direction,mode]=name.split('-');
  const base=chain==='8453';
  assert(q.chainKey==='evm:'+chain && q.kind===mode && fields.kind===mode);
  const pool=options.chains[0].pools[0];
  assert(fields.sellToken===(direction==='forward'?pool.token0:pool.token1));
  assert(fields.buyToken===(direction==='forward'?pool.token1:pool.token0));
  for(const key of ['quoteId','planHash','executionBindingHash']) assert(q[key] && q[key]===ready[key]);
  const page=await browser.newPage({locale:'zh-CN',acceptDownloads:true});
  const mock=providerFor(ready,options.chains[0],q,blocked);
  let answer=ready,downloads=0,unexpected=false;
  page.setDefaultTimeout(9000);
  page.on('pageerror',()=>{unexpected=true;});
  page.on('download',()=>{downloads++;});
  await page.clock.setFixedTime(new Date(now));
  await page.exposeFunction('walletRPC',mock.respond);
  await page.addInitScript(()=>{
    const listeners=new Map();
    let wire;
    window.ethereum={
      on(event,fn){
        if(!listeners.has(event)) listeners.set(event,new Set());
        listeners.get(event).add(fn);
      },
      removeListener(event,fn){listeners.get(event)?.delete(fn);},
      emit(event,value){listeners.get(event)?.forEach(fn=>fn(value));},
      async request(req){
        if(req.method==='eth_sendRawTransaction'){
          const persisted=Object.entries(localStorage).filter(([k])=>k.startsWith('xone:direct-v2:broadcast:v1:'));
          if(!wire || wire!==req.params[0] || persisted.length!==1 ||
              !persisted[0][1].includes(window.expectedHash) || persisted[0][1].includes(wire.slice(2)))
            throw new Error('Missing durable intent');
        }
        const value=await window.walletRPC(req);
        if(req.method==='eth_signTransaction') wire=value;
        if(req.method==='eth_sendRawTransaction' && window.dropResponse)
          throw new Error('Simulated transport loss');
        if(value===null && req.params.at(-1)?.requireCanonical)
          throw Object.assign(new Error('unknown block'),{code:-32000});
        return value;
      }
    };
  });
  const preparePath='/v1/quotes/'+encodeURIComponent(q.quoteId)+'/prepare-direct-v2';
  const json=value=>({contentType:'application/json',body:encodeTransactionTemplate(value)});
  await page.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url()),path=url.pathname;
    if(sensitive([req.url(),req.headers(),req.postData()])){
      unexpected=true;
      return route.abort();
    }
    if(url.origin===origin && req.method()==='GET'){
      if(path==='/src/direct-v2-policy.js' && mock.broadcast){
        const source=await readFile(new URL('..'+path,import.meta.url),'utf8');
        const {target,code_sha256}=pool.execution.directV2Router.executor;
        const approved=[{chainKey:q.chainKey,target,codeSha256:code_sha256}];
        return route.fulfill({contentType:'application/javascript',
          body:source.replace('const approved=[];', 'const approved='+JSON.stringify(approved)+';')});
      }
      if(path==='/'||/^\/src\/[\w-]+\.(?:js|css)$/.test(path))
        return route.fulfill({path:fileURLToPath(new URL('..'+(path==='/'?'/index.html':path),import.meta.url))});
      if(path==='/favicon.ico') return route.fulfill({status:204});
      if(path==='/v1/quote-options') return route.fulfill(json(options));
    }
    if(url.origin===origin && req.method()==='POST' && (path==='/v1/quotes'||path===preparePath)){
      const quote=path==='/v1/quotes';
      if(isDeepStrictEqual(req.postDataJSON(),quote?quoteRequest(fields).body:fees))
        return route.fulfill(json(quote?q:answer));
    }
    unexpected=true;
    return route.abort();
  });
  function sensitive(value){
    return Boolean(mock.signatureR && JSON.stringify(value).includes(mock.signatureR));
  }
  const status=text=>page.locator('#directV2WalletStatus').filter({hasText:text}).waitFor();
  async function review(){
    mock.mode='valid';
    const start=mock.methods.length,simulations=mock.simulations;
    await page.click('#directV2WalletCheck');
    await status('复查通过');
    assert(mock.simulations>simulations);
    assert.equal(mock.methods.slice(start).filter(m=>m==='eth_getProof').length,base?8:4);
    assert(!mock.methods.slice(start).some(m=>['eth_accounts','eth_requestAccounts','eth_signTransaction'].includes(m)));
    assert(await page.isDisabled('#directV2Sign'));
  }
  async function sign(mode){
    mock.mode=mode;
    mock.beforeSign=mock.signs;
    await page.check('#directV2Consent');
    await page.click('#directV2Sign');
  }
  async function prepare(){
    await page.uncheck('#autoQuote');
    await page.uncheck('#autoRefresh');
    for(const id of ['chainKey','sellToken','buyToken']) await page.selectOption('#'+id,fields[id]);
    await page.selectOption('#quoteKind',fields.kind);
    await page.selectOption('#quoteVerification',fields.verification);
    await page.fill('#maxHops','1');
    await page.fill('#amount',fields.sellAmount??fields.buyAmount);
    if(fields.maxSellAmount) await page.fill('#maxSell',fields.maxSellAmount);
    for(const id of ['caller','recipient']) await page.fill('#'+id,fields[id]);
    await page.fill('#evmFeeBudget',fees.max_network_fee);
    await page.click('#prepareButton');
    await page.locator('#directV2WalletCheck:enabled').waitFor();
  }
  try{
    await page.goto(origin+'/');
    await prepare();
    assert.equal(mock.methods.length,0);
    await review();
    assert(await page.isHidden('#directV2BroadcastPanel'));
    await page.evaluate(()=>window.ethereum.emit('chainChanged','0x1'));
    assert(await page.isHidden('#directV2SignPanel'));
    await review();
    await sign('wrongSigner');
    await status('未通过');
    assert.equal(mock.signs,1);
    await review();
    await sign('nonce');
    await status('未通过');
    assert.equal(mock.signs,2);
    await review();
    await sign('approval');
    await status('未通过');
    assert.equal(mock.signs,2);
    await review();
    await sign('cancel');
    for(let i=0;!mock.release && i<200;i++) await new Promise(resolve=>setTimeout(resolve,25));
    assert(mock.release);
    await page.click('#directV2Cancel');
    mock.release();
    await status('已取消');
    assert.equal(mock.signs,3);
    if(base){
      for(const fault of ['missingLogic','ignoredProxy','upgrade']){
        await review();
        mock.injected=false;
        await sign(fault);
        await status('未通过');
        assert(mock.injected);
        assert.equal(mock.signs,fault==='upgrade'?4:3);
        assert.equal(downloads,0);
      }
    }
    // A newly mined revocation (or USDC blacklist bit) contradicts the
    // wallet's funding calls. Never release a signature in either case.
    await review();
    mock.injected=false;
    await sign('fundingChanged');
    await status('未通过');
    assert(mock.injected);
    assert.equal(mock.signs,base?5:4);
    assert.equal(downloads,0);
    assert(await page.isHidden('#directV2Archive'));
    await review();
    assert.equal(downloads,0);
    const [file]=await Promise.all([page.waitForEvent('download'),sign('valid')]);
    let buffer,digest,signed,charges,repriced;
    try{
      const raw=await readFile(await file.path(),'utf8');
      const hash=ethers.utils.keccak256(raw);
      mock.hash=hash;
      const decoded=ethers.utils.parseTransaction(raw);
      mock.signatureR=decoded.r.slice(2);
      charges=ready.opFees?receiptFees(raw):null;
      if(charges)repriced=receiptFees(raw,200000);
      signed={...ready.transaction,hash,v:quantity(decoded.v),r:decoded.r,s:decoded.s,input:decoded.data};
      assert(decoded.from.toLowerCase()===fields.caller && decoded.hash===hash);
      assert(decoded.data===ready.transaction.data && decoded.to.toLowerCase()===ready.transaction.to);
      assert(file.suggestedFilename()==='xone-direct-v2-'+hash+'.txt');
      assert(!(await page.textContent('body')).includes(raw));
      await status('签名核验通过');
      const [archive]=await Promise.all([page.waitForEvent('download'),page.click('#directV2ReviewDownload')]);
      try{
        buffer=await readFile(await archive.path());
        digest=createHash('sha256').update(buffer).digest('hex');
        assert((await page.textContent('#directV2ReviewDigest')).trim()===digest);
        assert(!buffer.includes(raw.slice(2)) && !buffer.includes(decoded.r.slice(2)));
        assert(parseQuoteResponse(buffer.toString()).transactionHash===hash);
      }finally{await archive.delete();}
    }finally{await file.delete();}
    assert.equal(mock.signs,base?6:5);
    answer=blocked;
    await page.click('#prepareButton');
    await page.locator('#preparation').filter({hasText:'EVM_APPROVAL_REQUIRED'}).waitFor();
    assert(await page.isHidden('#directV2WalletReview'));
    assert.equal(downloads,2);
    mock.mode='historical review';
    await page.reload();
    await page.click('#directV2Receipt > summary');
    const calls=mock.methods.length;
    await page.setInputFiles('#directV2ReceiptFile',{name:'review.json',mimeType:'application/json',buffer});
    await page.fill('#directV2ReceiptHash',mock.hash);
    await page.fill('#directV2ExpectedHash','1'.repeat(64));
    await page.click('#directV2ReceiptCheck');
    const receipt=page.locator('#directV2ReceiptStatus');
    await receipt.filter({hasText:'核账未通过'}).waitFor();
    assert.equal(mock.methods.length,calls);
    await page.fill('#directV2ExpectedHash',digest);
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'PENDING'}).waitFor();
    assert((await receipt.textContent()).includes('未查到该交易'));
    assert(mock.methods.slice(calls).includes('eth_getTransactionReceipt'));
    assert(!mock.methods.slice(calls).some(m=>['eth_accounts','eth_requestAccounts','eth_signTransaction'].includes(m)));
    mock.mode='dual receipt';
    const code={...directV2Codes(options.chains[0]),[fields.caller]:'0x'};
    const proofContracts=[fields.sellToken,fields.buyToken,...(base?[baseTokens.implementation]:[])];
    const make=(revert=false,payerCharges=charges,logicCode)=>ledger(ethers.utils,{ready,fields,options},signed,code,charges,
      {side:true,revert,payerCharges,flagged:base,logicCode});
    mock.mined=make();
    let peer=make();
    const url='https://direct-v2-witness.invalid/rpc';
    const headers={'access-control-allow-origin':origin,'access-control-allow-methods':'POST',
      'access-control-allow-headers':'content-type'};
    await page.route(url,async route=>{
      const req=route.request();
      if(req.method()==='OPTIONS') return route.fulfill({status:204,headers});
      try{
        assert(req.method()==='POST' && !req.headers().referer && !req.headers().cookie && !req.headers().authorization);
        const payload=req.postDataJSON();
        assert(payload.jsonrpc==='2.0');
        const json={jsonrpc:'2.0',id:payload.id};
        try{json.result=await peer.provider.request(payload);}
        catch(error){
          if(error.code!==-32000) throw error;
          json.error={code:-32000,message:'unknown block'};
        }
        return route.fulfill({headers,json});
      }catch{
        unexpected=true;
        return route.abort();
      }
    });
    await page.check('#directV2WitnessEnabled');
    assert.equal(await receipt.textContent(),'');
    await page.fill('#directV2WitnessUrl',url);
    await page.fill('#directV2PreviousNumber',String(BigInt(peer.block.number)));
    await page.fill('#directV2PreviousHash',word(102));
    async function settlement(revert){
      const status=revert?'REVERTED':'SUCCESS',spent=revert?'0':ready.requiredInput;
      const received=revert?'0':ready.grossBuyAmount,unused=revert?ready.inputBudget:ready.unusedInputBudget;
      const l1FeeWei=String(BigInt(charges?.l1Fee??0)),operatorFeeWei=String(BigInt(charges?.operatorFee??0));
      await page.click('#directV2ReceiptCheck');
      await receipt.filter({hasText:status}).filter({hasText:'双节点 finalized 标签已覆盖交易区块'}).waitFor();
      const summary=await receipt.textContent();
      for(const expected of [mock.hash,'所填原区块哈希与规范链不符','未独立验证最终性','实付 '+spent+'（',
        '实收 '+received+'（','未使用额度 '+unused+' ·','网络费合计 '+peer.total+' wei',
        'L1 数据费 '+l1FeeWei+' wei','运营费 '+operatorFeeWei+' wei',
        '交易根 '+peer.block.transactionsRoot,'收据根 '+peer.block.receiptsRoot,
        '父块状态根 '+peer.parent.stateRoot,'收录块状态根 '+peer.block.stateRoot,
        '付款人原生余额与 nonce、代币余额及授权已验证']) assert(summary.includes(expected));
      if(!ready.opFees && !revert) assert(summary.includes('BSC Pancake 手续费留在池内'));
      if(ready.opFees){
        assert(summary.includes('L1 属性交易 '+peer.deposit.hash));
        assert(summary.includes('来源哈希 '+peer.deposit.sourceHash));
      }else assert(!summary.includes('L1 属性交易'));
      for(const view of [mock.mined,peer]){
        assert.deepEqual([...view.proofReads].sort(),[view.parent.hash,view.block.hash].sort());
        assert.equal(view.methods.filter(m=>m==='eth_getProof').length,base?16:12);
        assert.deepEqual(view.tokenReads.slice().sort(),proofContracts.flatMap(token=>
          [[token,view.parent.hash],[token,view.block.hash]]).sort());
        assert(view.methods.includes('eth_getBlockReceipts'));
        assert(view.methods.includes('eth_getBlockByHash'));
        assert(view.methods.filter(m=>m==='eth_getTransactionReceipt').length>=2);
        assert.equal(view.methods.includes('eth_getTransactionByBlockHashAndIndex'),Boolean(ready.opFees));
      }
      const {hash:blockHash,transactionsRoot,receiptsRoot}=peer.block;
      return {status,spent,received,unused,feeWei:String(peer.total),l1FeeWei,operatorFeeWei,
        blockHash,transactionsRoot,receiptsRoot,parentStateRoot:peer.parent.stateRoot,stateRoot:peer.block.stateRoot};
    }
    const success=await settlement(false);
    assert((await receipt.textContent()).includes('检查点即收录块'));
    if(name===directV2Cases[0]){
      mock.mode='trusted checkpoint';
      const advanced=()=>ledger(ethers.utils,{ready,fields,options},signed,code,charges,
        {side:true,descendants:2,finalizedDepth:2});
      mock.mined=advanced();
      peer=advanced();
      const checkpoint=peer.children[0];
      const callsBefore=[mock.mined.methods.length,peer.methods.length];
      await page.fill('#directV2TrustedNumber',String(BigInt(checkpoint.number)));
      assert.equal(await receipt.textContent(),'');
      await page.click('#directV2ReceiptCheck');
      await receipt.filter({hasText:'请成对填写可信检查点'}).waitFor();
      assert.deepEqual([mock.mined.methods.length,peer.methods.length],callsBefore);
      await page.fill('#directV2TrustedHash',checkpoint.hash);
      assert.equal(await receipt.textContent(),'');
      await page.click('#directV2ReceiptCheck');
      await receipt.filter({hasText:'已匹配外部可信检查点'}).waitFor();
      const matched=await receipt.textContent();
      for(const expected of [checkpoint.hash,'1 个连续父块链接','未独立验证最终性','SUCCESS'])
        assert(matched.includes(expected),expected);
      await page.fill('#directV2TrustedHash',word(999));
      assert.equal(await receipt.textContent(),'');
      await page.click('#directV2ReceiptCheck');
      await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
      assert(!(await receipt.textContent()).includes('SUCCESS'));
      await page.fill('#directV2TrustedHash','');
      await page.fill('#directV2TrustedNumber','');
      assert.equal(await receipt.textContent(),'');
      mock.mined=make();
      peer=make();
    }
    mock.mode='agreed forged side transaction';
    for(const view of [mock.mined,peer])view.full.transactions.at(-1).nonce='0x2';
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
    mock.mode='agreed shifted payer balances';
    mock.mined=make();
    peer=make();
    for(const view of [mock.mined,peer]){
      view.before.balance++;
      view.after.balance++;
    }
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
    assert(!(await receipt.textContent()).includes('代币余额及授权已验证'));
    mock.mode='agreed shifted allowances';
    mock.mined=make();
    peer=make();
    for(const view of [mock.mined,peer]){
      view.before.allowance++;
      view.after.allowance++;
    }
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
    assert(!(await receipt.textContent()).includes('代币余额及授权已验证'));
    mock.mined=make();
    peer=make();
    peer.after.buy++;
    peer.before.buy++;
    mock.mode='witness disagreement';
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
    mock.mode='dual reverted receipt';
    mock.mined=make(true);
    peer=make(true);
    const reverted=await settlement(true);
    assert.equal(success.transactionsRoot,reverted.transactionsRoot);
    assert.notEqual(success.receiptsRoot,reverted.receiptsRoot);
    assert.notEqual(success.blockHash,reverted.blockHash);
    mock.mode='reverted swap with wrong token proof key';
    peer.tokens.after.buy.storageProof[0].key=word(77);
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
    assert(!(await receipt.textContent()).includes('REVERTED'));
    peer=make(true);
    mock.mode='reverted swap with displaced payer proof';
    peer.proofs.after.accountProof=peer.proofs.before.accountProof;
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
    assert(!(await receipt.textContent()).includes('REVERTED'));
    if(base){
      mock.mode='agreed replacement USDC implementation';
      mock.mined=make(true,charges,'0x6001');
      peer=make(true,charges,'0x6001');
      await page.click('#directV2ReceiptCheck');
      await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
      assert(!(await receipt.textContent()).includes('代币余额及授权已验证'));
    }
    if(charges){
      mock.mode='agreed forged L1 price, fee and payer balance';
      mock.mined=make(true,repriced);
      peer=make(true,repriced);
      for(const view of [mock.mined,peer])Object.assign(view.receipt,repriced);
      await page.click('#directV2ReceiptCheck');
      await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
    }
    const adjusted=await repricedLedger(ethers.utils,wallet,{ready,fields,options},signed,code);
    for(const revert of [false,true]){
      mock.mode='dual repriced swap '+(revert?'reverted':'successful');
      mock.mined=adjusted({revert,finalizedDepth:1});
      peer=adjusted({revert,lag:revert});
      if(revert){
        await page.fill('#directV2ReplacementNumber',String(BigInt(peer.block.number)));
        await page.fill('#directV2ReplacementHash',peer.block.hash);
      }
      await page.click('#directV2ReceiptCheck');
      const status='替换交易 '+(revert?'REVERTED':'SUCCESS');
      await receipt.filter({hasText:'PENDING'}).filter({hasText:status}).waitFor();
      const summary=await receipt.textContent();
      const checkpoint=revert?peer.anchor:peer.block;
      assert(summary.includes(revert?'替换交易 NOT_COVERED':'替换交易 COVERED'),summary);
      assert(summary.includes('检查点 '+BigInt(checkpoint.number)+' · '+checkpoint.hash),summary);
      assert(!summary.includes('双节点 finalized 标签已覆盖交易区块'),summary);
      for(const expected of [mock.hash,peer.tx.hash,peer.block.hash,'未独立验证最终性',
        '实耗 '+(revert?'0':ready.requiredInput),'实收 '+(revert?'0':ready.grossBuyAmount),
        '收录块末剩余授权 '+peer.after.allowance,'池外转出手续费 '+peer.after.fee,
        '替换交易执行费 '+BigInt(peer.tx.gasPrice)*BigInt(peer.receipt.gasUsed)+' wei',
        'L1 数据费 '+BigInt(peer.receipt.l1Fee??0)+' wei','运营费 '+BigInt(peer.receipt.operatorFee??0)+' wei',
        '网络费合计 '+peer.total+' wei','原网络费上限 '+ready.maxNetworkFee+' wei','实际网络费超出原网络费上限'])
        assert(summary.includes(expected),expected);
    }
    await page.fill('#directV2ReplacementNumber','');
    await page.fill('#directV2ReplacementHash','');
    mock.mode='dual alternate transaction';
    const consumed=()=>ledger(ethers.utils,{ready,fields,options},signed,code,charges,
      {pending:'NONCE_CONSUMED',descendants:1});
    mock.mined=consumed();
    peer=consumed();
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'PENDING'}).filter({hasText:peer.tx.hash}).waitFor();
    const pending=await receipt.textContent();
    for(const expected of [mock.hash,'同一付款人和 nonce',peer.block.hash,'未独立验证最终性','避免重复提交'])
      assert(pending.includes(expected),expected);
    assert(!pending.includes('SUCCESS') && !pending.includes('REVERTED'));
    mock.mode='alternate transaction proof disagreement';
    peer.proofs.after.nonce=ready.transaction.nonce;
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'双节点核账未通过'}).waitFor();
    assert(!(await receipt.textContent()).includes(peer.tx.hash));
    await page.uncheck('#directV2WitnessEnabled');
    assert.equal(await receipt.textContent(),'');
    assert.equal(downloads,2);
    assert(!mock.methods.includes('eth_sendRawTransaction'));

    // Activate only this deployment in the intercepted test module. No
    // browser setting or RPC response enables broadcasting in production.
    answer=ready;
    mock.mined=null;
    mock.broadcast=direction==='forward'?'ack':mode==='EXACT_IN'?'lost':'wrongHash';
    const expected=mock.broadcast==='ack'?'SUBMITTED':'UNKNOWN';
    const signatures=mock.signs;
    async function broadcast(){
      await page.reload();
      await prepare();
      await review();
      mock.mode='broadcast '+mock.broadcast;
      await page.locator('#directV2BroadcastPanel').waitFor();
      assert(!await page.isChecked('#directV2BroadcastConsent'));
      assert(await page.isDisabled('#directV2Broadcast'));
      await page.check('#directV2Consent');
      assert(await page.isDisabled('#directV2Broadcast'));
      await page.uncheck('#directV2Consent');
      await page.check('#directV2BroadcastConsent');
      assert(await page.isDisabled('#directV2Sign'));
      await page.evaluate(({hash,drop})=>{
        window.expectedHash=hash;
        window.dropResponse=drop;
      },{hash:mock.hash,drop:mock.broadcast==='lost'});
      await page.locator('#directV2Broadcast:enabled').evaluate(button=>{
        button.click();
        button.click();
      });
    }
    await broadcast();
    await status(expected);
    assert((await page.textContent('#directV2WalletStatus')).includes(mock.hash));
    const saved=await page.evaluate(()=>[Object.entries(localStorage),Object.entries(sessionStorage)]);
    assert(!sensitive(saved) && !sensitive(await page.textContent('body')));
    const key='xone:direct-v2:broadcast:v1:'+q.chainKey+':'+fields.caller+':'+BigInt(ready.transaction.nonce);
    const persisted=parseQuoteResponse(saved[0].find(([k])=>k===key)[1]);
    assert(persisted.transactionHash===mock.hash && persisted.status===expected && persisted.digest===digest);
    assert.equal(mock.sends,1);
    assert.equal(mock.signs,signatures+1);
    await broadcast();
    await status('广播未确认');
    assert.equal(mock.sends,1);
    assert.equal(mock.signs,signatures+1);
    mock.mode='restored '+mock.broadcast;
    await page.reload();
    await page.click('#directV2Receipt > summary');
    await page.click('#directV2BroadcastHistory button');
    mock.mode='selected '+mock.broadcast;
    assert(await page.inputValue('#directV2ReceiptHash')===mock.hash);
    assert(await page.inputValue('#directV2ExpectedHash')===digest);
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'PENDING'}).waitFor();
    mock.mode='settling '+mock.broadcast;
    mock.mined=make();
    await page.click('#directV2ReceiptCheck');
    await receipt.filter({hasText:'SUCCESS'}).filter({hasText:mock.hash}).waitFor();
    assert((await receipt.textContent()).includes('实收 '+ready.grossBuyAmount));
    assert.equal(mock.sends,1);
    assert.equal(mock.signs,signatures+1);
    assert.equal(downloads,2);
    assert(!mock.failed && !unexpected);
    console.log(name,'verified read-only review, signing, blocker, export, digest, reload, dual success/revert, alternate nonce, reorg, disagreement and simulated send',mock.broadcast);
    return {chainKey:q.chainKey,direction,mode,quoteId:q.quoteId,planHash:q.planHash,
      executionBindingHash:q.executionBindingHash,preparationHash:ready.preparationHash,
      transactionHash:mock.hash,reviewSha256:digest,success,reverted};
  }catch{
    // Never include a raw provider response, download contents or diagnostics.
    throw new Error(name+' wallet test failed at '+mock.mode+' after '+mock.signs+' signature requests; last method '+mock.methods.at(-1));
  }finally{
    mock.release?.();
    await page.close();
  }
}

const browser=await chromium.launch({headless:true, channel:process.env.XONE_CHROME_CHANNEL || 'chrome'});
try{
  const cases=[];
  for(let i=0;i<directV2Cases.length;i+=3)
    cases.push(...await Promise.all(directV2Cases.slice(i,i+3).map(name=>exercise(browser,name))));
  assert.equal(cases.length,12);
  for(const key of ['quoteId','preparationHash','transactionHash'])
    assert.equal(new Set(cases.map(c=>c[key])).size,12,key);
  const output=process.env.XONE_BROWSER_OUTPUT;
  if(output){
    await mkdir(output,{recursive:true});
    await writeFile(join(output,'direct-v2-handoff.json'),JSON.stringify({
      source:'local-http-fixtures',wallet:'local-test',witnesses:'simulated',broadcast:false,cases
    },null,2)+'\n');
  }
}finally{await browser.close();}
