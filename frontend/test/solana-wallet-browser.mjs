// Start at a prepared quote in an intercepted page. The message is a legacy
// single-signer stand-in. No wallet key or signed wire is persisted.
import assert from 'node:assert/strict';
import {createHash,generateKeyPairSync,sign} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {hash} from './build-fixture.js';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18818';
const digest=bytes=>createHash('sha256').update(bytes).digest('hex');
function base58(bytes){
  const alphabet='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
  let n=BigInt('0x'+bytes.toString('hex')),result='';
  for(;n;n/=58n) result=alphabet[Number(n%58n)]+result;
  for(const byte of bytes){if(byte)break;result='1'+result;}
  return result;
}
const payer=generateKeyPairSync('ed25519'),other=generateKeyPairSync('ed25519');
const key=Buffer.from(payer.publicKey.export({format:'jwk'}).x,'base64url');
const caller=base58(key),chainKey='solana:localnet';
const program=Buffer.alloc(32,2),blockhash=Buffer.alloc(32,3);
const message=Buffer.concat([Buffer.from([1,0,1,2]),key,program,blockhash,Buffer.from([1,1,1,0,1,4])]);
const wire=signature=>Buffer.concat([Buffer.of(1),signature,message]).toString('base64');
const signature=sign(null,message,payer.privateKey);
const validWire=wire(signature),foreignSignature=sign(null,message,other.privateKey);
const edge={protocol:'raydium-cpmm-creator',pool_id:base58(program)};
const transit={address:base58(Buffer.alloc(32,6)),mint:base58(Buffer.alloc(32,7))};
const binding={caller,recipient:caller,sellToken:base58(Buffer.alloc(32,4)),buyToken:base58(Buffer.alloc(32,5))};
const ids={quoteId:hash('quote'),planHash:hash('plan'),quoteViewId:hash('view')};
const anchor={slot:5,parentSlot:3,blockhash:base58(blockhash),previousBlockhash:base58(program),timestampMs:1000};
const quote={...ids,chainKey,kind:'EXACT_IN',snapshotRef:{block:{number_or_slot:5,chain_key:chainKey,
  hash:anchor.blockhash,parent_hash:anchor.previousBlockhash,timestamp_ms:1000}},searchPolicyLimits:{},
  sellAmount:'4',buyAmount:'3',minBuyAmount:'2',
  routes:[{path:{edges:[edge]}}],executionBinding:binding,validity:{expiresAtMs:Date.now()+120000}};
const preparation={...ids,quoteKind:quote.kind,ready:true,snapshotRef:quote.snapshotRef,observedSlot:5,
  requiredInput:quote.sellAmount,quotedInput:quote.sellAmount,minBuyAmount:quote.minBuyAmount,
  operation:'SOLANA_CLASSIC_ATOMIC_ROUTE',routePathEnds:[2],routeAtaCreations:[],
  routeLegs:[{destinationTokenAccount:transit.address,buyToken:transit.mint},{buyToken:binding.buyToken}],
  lastValidBlockHeight:100,requiredSigners:[caller],recentBlockhash:base58(blockhash),feeLamports:'5000',
  instructions:[{programId:base58(program),accounts:[{pubkey:caller,isSigner:true,isWritable:true}],dataBase64:'BA=='}],
  finalizedBlocks:{relationship:'SAME_SLOT',quote:anchor,accounts:anchor},
  costs:{networkFeeNative:'5000',messageSha256:digest(message),accountObservedSlot:5},messageBase64:message.toString('base64'),
  unsignedTransaction:wire(Buffer.alloc(64))};
const preparationHash=preparation.preparationHash=hash(preparation);
const execution={actualInput:'4',actualOutput:'3',feeLamports:'5000',unitsConsumed:678,
  accountSource:'PREPARATION_RPC_CAPTURE',bankSha256:hash('bank'),runtimeManifestSha256:hash('runtime'),
  workerSha256:hash('worker'),postAccountsHash:hash([])};
const unsignedDigest=digest(Buffer.from(preparation.unsignedTransaction,'base64'));
const independent={...ids,...execution,preparationHash,success:true,signed:false,submitted:false,
  transactionSha256:unsignedDigest,costs:{transactionSha256:unsignedDigest},postAccounts:[]};
const evidenceHash=hash(independent);
const verified={preparationHash,evidenceHash,signed:true,submitted:false,signature:base58(signature),
  transactionSha256:digest(Buffer.from(validWire,'base64')),messageSha256:digest(message)};
const {signature:walletSignature,transactionSha256,messageSha256}=verified;
const signedEvidenceHash=hash({...independent,signed:true,walletSignature,transactionSha256,messageSha256,
  costs:{transactionSha256}});
independent.evidenceHash=evidenceHash;
const simulation={...execution,signedEvidenceHash,modelVersion:'xone-solana-signed-sbf/1',signature:walletSignature,
  transactionSha256,messageSha256,preparationHash,unsignedEvidenceHash:evidenceHash,
  signed:true,submitted:false,independentProductionVerification:false};
const feePreflight={chainKey,preparationHash,transactionSha256,feeMessageSha256:messageSha256,
  finalizedBlockReview:{primaryFingerprint:hash('primary'),witnessFingerprint:null,blocksHash:hash(preparation.finalizedBlocks),
    accountBlock:{slot:anchor.slot,blockhash:anchor.blockhash}},
  networkFeeNative:'5000',minimumSendContextSlot:5,modelVersion:'xone-solana-fee-preflight/1',
  signedSimulation:{...simulation,bindingHash:hash(simulation)}};
const receipt={...binding,chainKey,quoteId:quote.quoteId,preparationHash,evidenceHash,signature:verified.signature,
  transactionSha256:verified.transactionSha256,signed:true,sendAttempted:true,productionReady:false,feePreflight,
  createdAtMs:1,updatedAtMs:1,state:'FINALIZED',slot:6,confirmationStatus:'finalized',
  settlement:{verified:true,transactionSha256,minBuyAmount:'2',maxSellAmount:'4',actualInput:'4',actualOutput:'3',feeLamports:'5000',
    actualPersistentRentLamports:'0',intermediateAccounts:[{...transit,creditedTokenAmount:'1',rentDepositNative:'0'}]}};
const endpoint='/v1/quotes/'+ids.quoteId+'/preparations/'+preparationHash;
const storageKey='xone-last-transaction:'+origin;
function observation(mode){
  const altered=structuredClone(receipt);
  if(mode==='wrongIntent')altered.recipient=binding.buyToken;
  if(mode==='wrongBlocks')altered.feePreflight.finalizedBlockReview.blocksHash=hash('other');
  if(mode==='missingBlocks')delete altered.feePreflight.finalizedBlockReview;
  if(mode==='changedAnchor')altered.feePreflight.finalizedBlockReview.accountBlock.slot--;
  if(mode==='removedAnchor')delete altered.feePreflight.finalizedBlockReview.accountBlock;
  if(mode==='wrongSettlement')altered.settlement.actualOutput='17';
  if(mode==='wrongWire')altered.settlement.transactionSha256=hash('different transaction');
  if(mode==='wrongStatus')altered.confirmationStatus='confirmed';
  if(mode==='staleSlot')altered.slot=feePreflight.minimumSendContextSlot-1;
  if(mode==='overBudget')altered.settlement.actualInput='5';
  if(mode==='belowMinimum')altered.settlement.actualOutput='1';
  if(mode==='changedBudget')Object.assign(altered.settlement,{maxSellAmount:'5',actualInput:'5'});
  if(mode==='changedMinimum')Object.assign(altered.settlement,{minBuyAmount:'1',actualOutput:'1'});
  if(mode==='partialFill')altered.settlement.actualInput='3';
  if(mode==='wrongTransit')altered.settlement.intermediateAccounts[0].address=caller;
  if(mode==='missingTransit')delete altered.settlement.intermediateAccounts;
  if(mode==='wrongReplay'){
    const changed={...simulation,actualInput:'5'};
    altered.feePreflight.signedSimulation={...changed,bindingHash:hash(changed)};
  }
  return altered;
}
const browser=await chromium.launch({channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
let prompts=0,verifications=0,submissions=0,queries=0,unexpected=0,mode='normal';
try{
  const page=await browser.newPage({serviceWorkers:'block'});
  page.setDefaultTimeout(5000);
  page.on('pageerror',()=>unexpected++);
  await page.exposeFunction('testSign',encoded=>{
    prompts++;
    if(encoded!==preparation.unsignedTransaction){unexpected++;throw Error('Unexpected signing request');}
    return mode==='foreign'?wire(foreignSignature):validWire;
  });
  await page.addInitScript(({caller,key,chainKey})=>{
    const account={address:caller,publicKey:Uint8Array.from(key),chains:[chainKey],features:['solana:signTransaction']};
    const wallet={version:'1.0.0',name:'Controlled local wallet',accounts:[account],chains:[chainKey],features:{
      'standard:connect':{version:'1.0.0',connect:async()=>({accounts:wallet.accounts})},
      'solana:signTransaction':{version:'1.0.0',supportedTransactionVersions:['legacy'],signTransaction:async input=>{
        const result=await window.testSign(btoa(String.fromCharCode(...input.transaction)));
        if(window.holdPrompt)await new Promise(resolve=>{window.finishPrompt=resolve;});
        return [{signedTransaction:Uint8Array.from(atob(result),c=>c.charCodeAt(0))}];
      }}
    }};
    window.disconnect=()=>{wallet.accounts=[];};
    window.addEventListener('wallet-standard:app-ready',event=>{window.unregister=event.detail.register(wallet);});
  },{caller,key:[...key],chainKey});
  await page.route('**/*',async route=>{
    const req=route.request(),url=new URL(req.url()),path=url.pathname;
    const deny=()=>{unexpected++;return route.abort();};
    if(url.origin!==origin)return deny();
    if(req.method()==='GET'){
      if(path==='/v1/transactions/'+receipt.signature){
        queries++;
        if(mode==='journalLimit'||mode==='journalReadLimit')
          return route.fulfill({status:507,json:{error:'RECEIPT_JOURNAL_LIMIT'}});
        return route.fulfill({json:observation(mode)});
      }
      if(path==='/v1/quote-options'||path==='/alt/v1/quote-options')
        return route.fulfill({json:{chains:[],limits:{maxHops:4}}});
      if(path==='/favicon.ico')return route.fulfill({status:204});
      if(path!=='/'&&!/^\/src\/[\w-]+\.(js|css)$/.test(path))return deny();
      const file=path==='/'?'index.html':path.slice(1);
      let body=await readFile(new URL('../'+file,import.meta.url),'utf8');
      // Replace only startup metadata loading. Use the real preparation,
      // signature, action gating and receipt checks in every click handler.
      if(file==='src/app.js')body=body.replace(/loadOptions\(\);\s*$/,
        'window.fixture={state,walletState};if(location.hash==="#recover")loadOptions();');
      const contentType=file.endsWith('.js')?'application/javascript':file.endsWith('.css')?'text/css':'text/html';
      return route.fulfill({contentType:contentType+'; charset=utf-8',body});
    }
    if(req.method()!=='POST')return deny();
    const body=req.postDataJSON();
    if(path==='/v1/transactions/solana/tracked'){
      if(body.chainKey!==chainKey || body.activeOnly || body.limit!==5 || body.refresh)return deny();
      const rows=[2,3,4,5,6].map(n=>({receipt:{...receipt,signature:'1'.repeat(63)+n,feePreflight:null}}));
      const cursor=rows.at(-1).receipt.signature;
      if(!body.after)return route.fulfill({json:{chainKey,productionReady:false,items:rows,nextAfter:cursor}});
      if(body.after!==cursor)return deny();
      return route.fulfill({json:{chainKey,productionReady:false,items:[{receipt:observation(mode)}],nextAfter:null}});
    }
    if(body.signedTransaction!==validWire||body.evidenceHash!==evidenceHash)return deny();
    if(path===endpoint+'/verify-signature'&&body.confirm===undefined){
      verifications++;
      const reply={...verified};
      if(mode==='signature')reply.signature=base58(foreignSignature);
      if(mode==='transactionSha256'||mode==='messageSha256')reply[mode]=hash('wrong');
      return route.fulfill({json:reply});
    }
    if(path===endpoint+'/submit'&&body.confirm===true){
      submissions++;
      if(mode==='journalLimit')return route.fulfill({status:507,json:{error:'RECEIPT_JOURNAL_LIMIT'}});
      if(mode==='journalReadLimit')return route.fulfill({json:{
        ...receipt,state:'SUBMITTED',slot:null,confirmationStatus:null,settlement:null}});
      return route.fulfill({json:mode==='missingReplay'?{...receipt,feePreflight:null}:
        mode==='wrongReceipt'?{...receipt,transactionSha256:hash('wrong')}:receipt});
    }
    return deny();
  });
  const signButton=page.locator('#walletSign'),submit=page.locator('#walletSubmit');
  const consent=page.locator('#confirmSubmission');
  const recovered=page.locator('#receiptRecovery');
  const stored=()=>page.evaluate(key=>sessionStorage.getItem(key),storageKey);
  const replaceStored=value=>page.evaluate(([key,value])=>sessionStorage.setItem(key,value),[storageKey,value]);
  const waitForReceipt=text=>page.locator('#transactionReceipt').filter({hasText:text}).waitFor();
  const waitForRecovery=text=>recovered.filter({hasText:text}).waitFor();
  const actions=()=>[prompts,verifications,submissions];
  async function checkStorage(final){
    const value=await stored(),entry=JSON.parse(value);
    assert.deepEqual(Object.keys(entry).sort(),['accountHash','anchorHash','blocksHash','checksum','creationMask','exactIn','intentHash',
      'limitsHash','primaryFingerprint','reviewHash','signature','terminalHash','version','witnessHash']);
    assert.equal(entry.exactIn,true);
    assert.equal(entry.version,3);
    assert.equal(entry.blocksHash,hash([hash(preparation.finalizedBlocks),feePreflight.finalizedBlockReview.accountBlock]));
    const {timestampMs,...header}=anchor;
    assert.equal(entry.anchorHash,hash(header));
    assert(value.length<=1024);
    assert.equal(entry.reviewHash,final?hash(feePreflight.finalizedBlockReview):null);
    assert.equal(entry.signature,walletSignature);
    assert.equal(entry.creationMask,'0');
    assert.equal(!!entry.terminalHash,final);
    assert(await page.evaluate(secrets=>secrets.every(text=>
      !JSON.stringify(localStorage).includes(text)&&!JSON.stringify(sessionStorage).includes(text)),
      [validWire,preparation.unsignedTransaction,preparation.messageBase64,caller,ids.quoteId,transactionSha256,transit.address]));
    return value;
  }
  async function reload(fault){
    const before=actions(),count=queries;
    mode=fault;
    await page.evaluate(()=>history.replaceState(null,'','#recover'));
    await page.reload();
    await page.uncheck('#autoRefresh');
    await waitForReceipt(fault==='normal'?'已最终确认':'回执查询未完成');
    if(fault!=='normal')assert(!(await page.textContent('#transactionReceipt')).includes('已最终确认'));
    assert.equal(queries,count+1);
    assert.deepEqual(actions(),before);
    await blocked();
  }
  async function switchRouter(address){
    const input=page.locator('#apiBase');
    await input.fill(address);
    await input.dispatchEvent('change');
    await page.waitForFunction(address=>window.fixture.walletState.receiptBase===address,address);
  }
  let fixtureSeq=0;
  async function start(){
    fixtureSeq++;
    await page.goto(origin+'/?api='+encodeURIComponent(origin)+'&fixture='+fixtureSeq);
    await page.evaluate(({quote,preparation,independent,edge})=>{
      const {state}=window.fixture;
      document.querySelector('#autoRefresh').checked=false;
      document.querySelector('#chainKey').replaceChildren(new Option(quote.chainKey,quote.chainKey));
      document.querySelector('#caller').value=quote.executionBinding.caller;
      state.metadata.chains=[{chainKey:quote.chainKey,viewId:quote.quoteViewId,ready:true,
        pools:[{poolId:edge.pool_id,protocol:edge.protocol,execution:{walletSubmission:true}}]}];
      Object.assign(state,{quote,preparation,independent});
    },{quote,preparation,independent,edge});
    await page.click('#walletConnect');
    await page.waitForFunction(()=>!document.querySelector('#walletSign').disabled);
  }
  async function blocked(){
    assert(await submit.isDisabled()&&await consent.isDisabled()&&!await consent.isChecked());
    assert(await page.evaluate(()=>!window.fixture.walletState.signed));
  }
  async function requestSignature(fault){
    mode=fault;
    const before=prompts,count=verifications;
    await signButton.click();
    await page.waitForFunction(()=>!window.fixture.walletState.signing);
    assert.equal(prompts,before+1);
    assert.equal(verifications,count+(mode==='foreign'?0:1));
    if(mode!=='normal')return blocked();
    assert(await submit.isDisabled()&&!await consent.isDisabled()&&!await consent.isChecked());
    await consent.check();
    assert(await submit.isEnabled());
  }
  await start();
  await page.evaluate(()=>{window.fixture.state.independent.transactionSha256='0'.repeat(64);});
  await signButton.click();
  await page.waitForFunction(()=>!window.fixture.walletState.signing);
  await blocked();
  assert.equal(prompts,0);
  assert.equal(verifications,0);
  await start();
  for(const fault of ['foreign','signature','transactionSha256','messageSha256'])await requestSignature(fault);
  await requestSignature('normal');
  const prior=verifications;
  await page.evaluate(()=>{window.holdPrompt=true;});
  await signButton.click();
  await page.waitForFunction(()=>!!window.finishPrompt);
  await blocked();
  await page.evaluate(()=>{window.disconnect();window.finishPrompt();});
  await page.waitForFunction(()=>!window.fixture.walletState.signing);
  await blocked();
  assert.equal(verifications,prior);
  await start();
  await requestSignature('normal');
  await page.evaluate(()=>window.unregister());
  await blocked();
  await start();
  await requestSignature('normal');
  await page.evaluate(()=>{window.fixture.state.independent.evidenceHash='0'.repeat(64);});
  await submit.click();
  await blocked();
  assert.equal(submissions,0);
  await start();
  await requestSignature('normal');
  mode='wrongReceipt';
  await submit.click();
  await page.waitForFunction(()=>!window.fixture.walletState.submitting);
  await blocked();
  assert.equal(queries,0);
  assert.equal(submissions,1);
  assert(!await page.locator('#transactionReceipt').evaluate(el=>el.textContent.includes('已最终确认')));
  mode='wrongReplay';
  await page.click('#receiptRefresh');
  await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('回执查询未完成'));
  assert(!await page.locator('#transactionReceipt').evaluate(el=>el.textContent.includes('已最终确认')));
  mode='normal';
  await page.click('#receiptRefresh');
  await page.waitForFunction(()=>document.querySelector('#transactionReceipt').textContent.includes('已最终确认'));
  assert.equal(queries,2);
  assert.equal(submissions,1);
  await page.evaluate(()=>sessionStorage.clear());
  await start();
  await requestSignature('normal');
  mode='journalLimit';
  await submit.click();
  await page.waitForFunction(()=>!window.fixture.walletState.submitting);
  await blocked();
  assert(await signButton.isDisabled());
  assert(await page.isHidden('#retryNotice'));
  assert.equal(submissions,2);
  assert.equal(queries,2);
  const capacityMessage=await page.innerText('#transactionReceipt');
  assert.match(capacityMessage,/发送结果待查询.*回执日志容量受限.*勿重签或重发/);
  assert(capacityMessage.includes(walletSignature));
  assert.doesNotMatch(capacityMessage,/未广播|发送失败/);
  const capacityIntent=await checkStorage(false),afterLimit=actions();
  await page.click('#receiptRefresh');
  await waitForReceipt('回执查询未完成');
  assert.match(await page.innerText('#transactionReceipt'),/回执日志容量受限/);
  assert.equal(await stored(),capacityIntent);
  mode='normal';
  await page.click('#receiptRefresh');
  await waitForReceipt('已最终确认');
  await checkStorage(true);
  assert.deepEqual(actions(),afterLimit);
  await page.evaluate(()=>sessionStorage.clear());
  await start();
  await requestSignature('normal');
  mode='journalReadLimit';
  const beforeRead=queries;
  await submit.click();
  await page.waitForFunction(()=>!window.fixture.walletState.submitting);
  await blocked();
  assert(await signButton.isDisabled());
  assert.equal(submissions,3);
  assert.equal(queries,beforeRead+1);
  assert.match(await page.innerText('#transactionReceipt'),/回执查询未完成.*回执日志容量受限.*保留上次结果/);
  const afterReadLimit=actions();
  mode='normal';
  await page.click('#receiptRefresh');
  await waitForReceipt('已最终确认');
  await checkStorage(true);
  assert.deepEqual(actions(),afterReadLimit);
  await page.evaluate(()=>sessionStorage.clear());
  await start();
  await requestSignature('normal');
  mode='missingReplay';
  await submit.click();
  await page.waitForFunction(()=>!window.fixture.walletState.submitting);
  assert(await page.locator('#transactionReceipt').evaluate(el=>el.textContent.includes('发送结果待查询')));
  // The original simulated accounts and plan are gone on reload. The first
  // observed receipt cannot be allowed to establish its own expectations.
  const pending=await checkStorage(false);
  for(const fault of ['wrongWire','wrongStatus','staleSlot','overBudget','belowMinimum',
    'changedBudget','changedMinimum','partialFill',
    'wrongIntent','wrongReplay','wrongTransit','missingTransit','wrongBlocks','missingBlocks','changedAnchor','removedAnchor']){
    await reload(fault);
    assert.equal(await stored(),pending);
  }
  await reload('normal');
  await waitForRecovery('已核对本次签名意图');
  const pinned=await checkStorage(true);
  await reload('wrongSettlement');
  assert.equal(await stored(),pinned);
  const beforeSwitch=actions(),beforeSwitchReads=queries;
  await switchRouter(origin+'/alt');
  assert(await page.isDisabled('#receiptRefresh'));
  mode='wrongReplay';
  await switchRouter(origin);
  await waitForReceipt('回执查询未完成');
  assert.equal(queries,beforeSwitchReads+1);
  assert.equal(await stored(),pinned);
  assert.deepEqual(actions(),beforeSwitch);
  await page.evaluate(()=>sessionStorage.clear());
  await start();
  await requestSignature('normal');
  await submit.click();
  await page.waitForFunction(()=>!window.fixture.walletState.submitting);
  assert(await page.locator('#transactionReceipt').evaluate(el=>el.textContent.includes('已最终确认')));
  await blocked();
  assert(await page.locator('#transactionReceipt').evaluate(el=>el.textContent.includes('签名后本地 SBF 复算')));
  const beforeHistory=actions();
  await reload('wrongSettlement');
  // Select B on page one, then query A for the first time from page two.
  // Neither the selected row nor the previous page can provide A's intent.
  await page.click('#receiptHistory summary');
  await page.fill('#historyChain',chainKey);
  await page.check('#historyAll');
  await page.click('#historyLoad');
  const rows=page.locator('#historyItems .history-open');
  await rows.first().click();
  for(const fault of ['wrongTransit','wrongReplay','wrongIntent','wrongSettlement']){
    mode=fault;
    const received=page.waitForResponse(r=>r.url()===origin+'/v1/transactions/solana/tracked');
    await page.click('#historyNext');
    await received;
    await page.waitForFunction(()=>document.querySelector('#historyStatus').textContent.includes('查询失败') &&
      !document.querySelector('#historyNext').disabled);
    assert.equal(await rows.count(),5);
  }
  mode='normal';
  await page.click('#historyNext');
  await page.waitForFunction(()=>document.querySelectorAll('#historyItems .history-open').length===1);
  await rows.first().click();
  assert(await page.locator('#transactionReceipt').evaluate(el=>el.textContent.includes('签名后本地 SBF 复算')));
  assert.equal(submissions,5);
  assert.deepEqual(actions(),beforeHistory);
  // A damaged record must not silently fall back to signature-only recovery.
  const count=queries;
  await replaceStored(JSON.stringify({...JSON.parse(pinned),intentHash:hash('altered')}));
  await page.reload();
  await waitForRecovery('恢复记录损坏');
  assert(await page.isDisabled('#receiptRefresh'));
  assert(await page.isDisabled('#historyLoad'));
  assert.equal(queries,count);
  await replaceStored(walletSignature);
  await reload('normal');
  await waitForRecovery('仅保存了签名');
  assert(!(await recovered.textContent()).includes('已核对本次签名意图'));
  assert.deepEqual(actions(),beforeHistory);
  await page.evaluate(()=>sessionStorage.clear());
  await start();
  await requestSignature('normal');
  await page.evaluate(key=>{
    const write=Storage.prototype.setItem;
    Storage.prototype.setItem=function(name,value){
      if(name===key)throw new DOMException('Storage quota exceeded','QuotaExceededError');
      return write.call(this,name,value);
    };
  },storageKey);
  mode='missingReplay';
  await submit.click();
  await page.waitForFunction(()=>!window.fixture.walletState.submitting);
  await waitForRecovery('仅在本页保留');
  assert.equal(await stored(),null);
  const fallback=actions();
  mode='wrongIntent';
  await page.click('#receiptRefresh');
  await waitForReceipt('回执查询未完成');
  mode='normal';
  await page.click('#receiptRefresh');
  await waitForReceipt('已最终确认');
  assert.deepEqual(actions(),fallback);
  assert.equal(submissions,6);
  assert.equal(unexpected,0);
  console.log(JSON.stringify({passed:true,prompts,verifications,submissions,queries,intercepted:true,publicTransactionsSubmitted:false}));
}finally{
  await browser.close();
}
