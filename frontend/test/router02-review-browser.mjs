import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {shanghaiHash} from './ganache-receipts.mjs';
import {encodeTransactionTemplate,parseQuoteResponse} from '../src/model.js';

const {utils}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const sha=buffer=>createHash('sha256').update(buffer).digest('hex');
const quantity=n=>'0x'+BigInt(n).toString(16);
const flip=s=>s.slice(0,-1)+(parseInt(s.at(-1),16)^1).toString(16);
const pendingMessages={
  UNKNOWN:'未查到该交易，无法确认是否已提交',
  SEEN_PENDING:'已查到匹配的待打包交易',
  NONCE_CONSUMED:'已核验同一付款人和 nonce 的另一笔签名交易'
};

function checkPending(text,mode,source,view){
  assert(text.includes('PENDING') && !text.includes('finalized'));
  if(mode==='NONCE_CONSUMED'){
    const {block,tx}=view;
    assert(text.includes(source+'暂无原交易回执。'+pendingMessages[mode]+' '+tx.hash));
    assert(text.includes('区块 '+BigInt(block.number)+' · '+block.hash));
    assert(text.includes('不能据此认定原交易成交'));
    assert.doesNotMatch(text,/替换交易 (SUCCESS|REVERTED)/);
  }else assert(text.includes(source+'暂无回执，'+pendingMessages[mode]));
  assert(text.includes('避免重复提交'));
}

export async function downloadReview(page,p,q,hash,wire){
  const [download]=await Promise.all([page.waitForEvent('download'),page.click('#router02ReceiptDownload')]);
  try{
    const name=download.suggestedFilename(),buffer=await readFile(await download.path());
    assert.equal(name,'xone-router02-receipt-'+hash+'.json');
    const digest=sha(buffer);
    assert.equal(await page.textContent('#router02ReceiptDigest'),digest);
    const raw=buffer.toString();
    assert(!raw.includes(wire.slice(2)) && !raw.includes('"signedTransaction"'));
    const pack=parseQuoteResponse(raw);
    assert.equal(pack.transactionHash,hash);
    assert.equal(pack.preparation.preparationHash,p.preparationHash);
    assert.equal(pack.quote.quoteId,q.quoteId);
    return {file:{name,buffer,mimeType:'application/json'},digest};
  }finally{await download.delete();}
}

// Keep both canonical roots when moving the Shanghai state past the quote.
function continuation(q,state,corrupt){
  const height=BigInt(q.snapshotRef.block.number_or_slot);
  const parent={...state.parent,number:quantity(height+1n),parentHash:q.snapshotRef.block.hash};
  parent.hash=shanghaiHash(parent);
  const block={...state.block,number:quantity(height+2n),parentHash:parent.hash,receiptsRoot:state.receiptsRoot};
  // Commit the wrong root in a *valid* header, consistently across all RPCs.
  if(corrupt)block[corrupt]=flip(block[corrupt]);
  block.hash=shanghaiHash(block);
  const link=item=>({...item,blockHash:block.hash,blockNumber:block.number});
  const rows=state.rows.map(row=>({...link(row),logs:row.logs.map(link)}));
  const fullBlock={...block,transactions:state.fullBlock.transactions.map(link)};
  const heights=new Map([[parent.hash,state.parent.number],[block.hash,state.block.number]]);
  return {parent,block,rows,fullBlock,tx:link(state.tx),heights};
}

const allowanceText=state=>'卖币授权（最小单位） · 父块末 '+state.allowanceBefore+' · 收录块末 '+state.allowanceAfter;

function walletView(p,q,state,shifted){
  const {rpc}=state;
  // Both fixture families use the same ERC20 runtime. Independently derive
  // balanceOf's physical keys from the donor funding layout in the VM.
  const {sellToken,buyToken,recipient}=q.executionBinding;
  const slot=(owner,base=1)=>utils.keccak256(utils.defaultAbiCoder.encode(['address','uint256'],[owner,base]));
  const approvalKey=slot(p.transaction.to,slot(p.transaction.from,2));
  const approvalCall='0xdd62ed3e'+utils.defaultAbiCoder.encode(['address','address'],
    [p.transaction.from,p.transaction.to]).slice(2);
  const keys=new Map([[sellToken,[slot(p.transaction.from),approvalKey]],[buyToken,[slot(recipient)]]]);
  const valid=continuation(q,state);
  const other=continuation(q,state.replacement);
  assert.equal(other.parent.hash,valid.parent.hash);
  assert.notEqual(other.tx.hash,valid.tx.hash);
  // Synthetic empty successors allow the witness to check a nonzero path.
  const successor=(b,delta=1n)=>{
    const empty=utils.keccak256('0x80');
    const next={...b,number:quantity(BigInt(b.number)+1n),parentHash:b.hash,
      timestamp:quantity(BigInt(b.timestamp)+delta),gasUsed:'0x0',logsBloom:'0x'+'00'.repeat(256),
      transactions:[],transactionsRoot:empty,receiptsRoot:empty};
    return {...next,hash:shanghaiHash(next)};
  };
  const middle=successor(valid.block),end=successor(middle);
  const variants=new Map(['transactionsRoot','receiptsRoot'].map(key=>[key,continuation(q,state,key)]));
  const height=BigInt(q.snapshotRef.block.number_or_slot);
  const headers=new Map(p.rpcObservations.filter(r=>r.method==='eth_getBlockByNumber')
    .map(r=>[r.params[0],r.result]));
  assert.equal(headers.get(quantity(height)).hash,q.snapshotRef.block.hash);
  const mined=quantity(height+2n),prev=quantity(height+1n);
  headers.set(prev,valid.parent);
  const counts=new Map(),pinned=new Set(),changes=new Set(),proofs=new Set();
  function checkProofs(){
    const addresses=new Set([p.transaction.from,p.transaction.to,p.binding.executor.factory]);
    for(const row of p.rpcObservations)if(row.method==='eth_getCode')addresses.add(row.params[0]);
    assert(addresses.has(q.executionBinding.sellToken) && addresses.has(q.executionBinding.buyToken));
    assert(p.binding.touched_pool_ids.every(address=>addresses.has(address)));
    const expected=new Set();
    for(const hash of valid.heights.keys())for(const address of addresses)expected.add(hash+address);
    assert.deepEqual(proofs,expected);
  }
  const request=async({method,params=[]},mode)=>{
    const replaced=['NONCE_CONSUMED','nonceProof','replacementWire','replacementReceipt'].includes(mode);
    const {parent,block,rows:receipts,fullBlock,tx,heights}=replaced?other:variants.get(mode)??valid;
    headers.set(mined,block);
    const [arg]=params,pin=params.at(-1);
    const pending=replaced || Object.hasOwn(pendingMessages,mode);
    counts.set(method,(counts.get(method)??0)+1);
    if(method==='eth_chainId')return quantity(31337);
    if(method==='eth_getBlockByNumber'){
      if(['extended','badLink'].includes(mode)){
        if(['latest','finalized',end.number].includes(arg))return end;
        if(arg===middle.number){
          changes.add(mode);
          return mode==='badLink'?{...middle,stateRoot:flip(middle.stateRoot)}:middle;
        }
      }
      if(arg==='latest' && pin===false)return headers.get(pending && !replaced?prev:mined);
      if(arg==='finalized' && pin===false){
        assert(!pending);
        changes.add('finalized');
        if(mode==='conflict')return {...headers.get(mined),gasUsed:quantity(BigInt(block.gasUsed)+1n)};
        return headers.get(mode==='lag'?prev:mined);
      }
      assert(pin===false && headers.has(arg));
      const header=headers.get(arg);
      if(mode==='parentHeader' && arg===prev){
        changes.add(mode);
        return {...header,stateRoot:flip(header.stateRoot)};
      }
      if(['reorg','rereadRoot'].includes(mode) && arg===mined){
        if(changes.has(mode+'First')){
          changes.add(mode);
          const key=mode==='reorg'?'hash':'receiptsRoot';
          return {...header,[key]:flip(header[key])};
        }
        changes.add(mode+'First');
      }
      return header;
    }
    if(method==='eth_getBlockByHash'){
      assert.equal(arg,block.hash);
      assert.equal(pin,true);
      if(mode==='replacementWire'){
        changes.add(mode);
        return {...fullBlock,transactions:[{...tx,value:'0x1'}]};
      }
      if(variants.has(mode))changes.add(mode);
      if(mode==='neighborWire'){
        changes.add(mode);
        const copy=structuredClone(fullBlock);
        const gift=copy.transactions[0];
        assert.notEqual(gift.hash,tx.hash);
        gift.input=flip(gift.input);
        return copy;
      }
      return fullBlock;
    }
    if(method==='eth_getTransactionReceipt'){
      if(pending && arg===valid.tx.hash)return null;
      const row=receipts.find(r=>r.transactionHash===arg);
      assert(row);
      if(mode==='targetBloom' && arg===tx.hash){
        changes.add(mode);
        return {...row,logsBloom:flip(row.logsBloom)};
      }
      return row;
    }
    if(method==='eth_getTransactionByHash'){
      assert.equal(arg,valid.tx.hash);
      if(mode==='SEEN_PENDING')return {...tx,blockHash:null,blockNumber:null,transactionIndex:null,gasPrice:tx.maxFeePerGas};
      if(pending)return null;
      return {...tx,blockNumber:mined};
    }
    if(method==='eth_getBlockReceipts'){
      assert.equal(arg,block.hash);
      if(mode==='replacementReceipt'){
        changes.add(mode);
        return [{...receipts[0],status:'0x0'}];
      }
      if(mode==='neighbor'){
        // Change only the first donation's price. The target receipt, logs,
        // gas totals and all pinned balances remain valid on each provider.
        const [gift,...rest]=receipts;
        assert(gift.transactionHash!==tx.hash && rest[0].transactionHash===tx.hash);
        changes.add(mode);
        return [{...gift,effectiveGasPrice:quantity(BigInt(gift.effectiveGasPrice)+1n)},...rest];
      }
      return receipts;
    }
    assert(['eth_call','eth_getBalance','eth_getCode','eth_getTransactionCount','eth_getProof'].includes(method));
    if(method==='eth_getProof')assert.deepEqual(params,[arg,keys.get(arg)??[],pin]);
    assert(pin.requireCanonical===true);
    if(!heights.has(pin.blockHash)){
      assert(heights.has(flip(pin.blockHash)));
      if(mode==='ignoredProofPin' && method==='eth_getProof' && arg===p.binding.executor.factory){
        changes.add(mode);
        return rpc(method,arg,[],heights.get(flip(pin.blockHash)));
      }
      return 'unknownBlock';
    }
    pinned.add(pin.blockHash);
    if(replaced && pin.blockHash===block.hash){
      assert.equal(arg,tx.from);
      if(method==='eth_getTransactionCount')return state.replacement.count;
      assert.equal(method,'eth_getProof');
      const {proof}=state.replacement;
      if(mode!=='nonceProof')return proof;
      changes.add(mode);
      return {...proof,accountProof:proof.accountProof.map((v,i)=>i===0?flip(v):v)};
    }
    if(method==='eth_getProof'){
      // The adapter changes only the header links and height. Prove each
      // account at the original VM height against the unchanged state root.
      const proof=await rpc(method,arg,params[1],heights.get(pin.blockHash));
      assert.equal(proof.storageProof.length,params[1].length);
      if(mode==='valid')proofs.add(pin.blockHash+arg);
      const [row,approval]=proof.storageProof;
      if(arg===sellToken){
        assert.equal(BigInt(approval.key),BigInt(approvalKey));
        const before=pin.blockHash===parent.hash;
        assert.equal(BigInt(approval.value),BigInt(before?state.allowanceBefore:state.allowanceAfter));
        if(mode==='allowanceKey' && before){
          changes.add(mode);
          return {...proof,storageProof:[row,{...approval,key:flip(approval.key)}]};
        }
        if(mode==='allowanceValue' && !before){
          changes.add(mode);
          return {...proof,storageProof:[row,{...approval,value:quantity(BigInt(approval.value)^1n)}]};
        }
        if(mode==='allowancePath' && !before){
          changes.add(mode);
          return {...proof,storageProof:[row,{...approval,proof:[]}]};
        }
      }
      if(mode==='balanceKey' && arg===buyToken && pin.blockHash===parent.hash){
        changes.add(mode);
        return {...proof,storageProof:[{...row,key:flip(row.key)}]};
      }
      if(mode==='balanceValue' && arg===sellToken && pin.blockHash===parent.hash){
        changes.add(mode);
        return {...proof,storageProof:[{...row,value:quantity(BigInt(row.value)+1n)},approval]};
      }
      if(mode==='balancePath' && arg===buyToken && pin.blockHash===block.hash){
        assert(row.proof.length>0);
        changes.add(mode);
        return {...proof,storageProof:[{...row,proof:row.proof.map((v,i)=>i===0?flip(v):v)}]};
      }
      if(mode==='payerPath' && arg===tx.from && pin.blockHash===parent.hash){
        changes.add(mode);
        return {...proof,accountProof:proof.accountProof.map((node,i)=>i===0?flip(node):node)};
      }
      if(mode==='routerCode' && arg===tx.to && pin.blockHash===block.hash){
        changes.add(mode);
        return {...proof,codeHash:flip(proof.codeHash)};
      }
      if(mode==='stalePair' && arg===p.binding.touched_pool_ids.at(-1) && pin.blockHash===block.hash){
        const stale=await rpc(method,arg,[],heights.get(parent.hash));
        assert.equal(stale.codeHash,proof.codeHash);
        assert.notDeepEqual(stale.accountProof,proof.accountProof);
        changes.add(mode);
        return stale;
      }
      if(mode==='missingTokenProof' && arg===q.executionBinding.buyToken && pin.blockHash===block.hash){
        changes.add(mode);
        return null;
      }
      return proof;
    }
    const result=await rpc(method,arg,heights.get(pin.blockHash));
    if(mode==='shiftedToken' && method==='eth_call' && arg.to===buyToken){
      assert.equal(arg.data,'0x70a08231'+recipient.slice(2).padStart(64,'0'));
      await shifted(mode,pin.blockHash);
      return utils.hexZeroPad(quantity(BigInt(result)+1n),32);
    }
    if(mode==='shiftedAllowance' && method==='eth_call' && arg.to===sellToken && arg.data===approvalCall){
      await shifted(mode,pin.blockHash);
      const offset=state.allowanceSource==='ORIGINAL_MAX'?-1n:1n;
      return utils.hexZeroPad(quantity(BigInt(result)+offset),32);
    }
    if(mode==='balance' && method==='eth_getBalance' && pin.blockHash===block.hash){
      changes.add(mode);
      return quantity(BigInt(result)+1n);
    }
    if(mode==='shifted' && method==='eth_getBalance'){
      changes.add(pin.blockHash);
      return quantity(BigInt(result)+1n);
    }
    return result;
  };
  return {request,counts,pinned,changes,proofs,checkProofs,block:valid.block,parent:valid.parent,other,end};
}

// Intercept the second provider at the HTTP boundary. Both test views use
// the same VM, but can report distinct heads, observations and finality tags.
async function checkWitness(page,p,q,state,peer,shifts){
  const {block,parent}=peer;
  const {audit}=state;
  const number=BigInt(q.snapshotRef.block.number_or_slot)+2n;
  const url='https://router02-witness.invalid/rpc';
  const headers={'access-control-allow-origin':new URL(page.url()).origin,
    'access-control-allow-methods':'POST','access-control-allow-headers':'content-type'};
  let mode,unexpected=false;
  await page.route('https://router02-witness.invalid/**',async route=>{
    const req=route.request();
    if(req.method()==='OPTIONS')return route.fulfill({status:204,headers});
    let json;
    try{
      assert.equal(req.url(),url);
      assert.equal(req.method(),'POST');
      assert(!req.headers().referer && !req.headers().cookie);
      const payload=req.postDataJSON();
      assert.equal(payload.jsonrpc,'2.0');
      const result=await peer.request(payload,mode);
      const reply=result==='unknownBlock'?{error:{code:-32000,message:'unknown block'}}:{result};
      json={jsonrpc:'2.0',id:payload.id,...reply};
    }catch{
      unexpected=true;
      return route.abort();
    }
    await route.fulfill({headers,json});
  });
  const button='#router02ReceiptCheck',status='#router02ReceiptStatus';
  async function review(primary,secondary=primary){
    mode=secondary;
    peer.counts.clear();
    peer.pinned.clear();
    peer.changes.clear();
    peer.proofs.clear();
    await page.evaluate(m=>{window.reviewMode=m;},primary);
    await page.click(button);
    await page.waitForFunction(sel=>!document.querySelector(sel).disabled,button);
    assert(!unexpected);
    return page.textContent(status);
  }
  async function previous(height,hash){
    await page.fill('#router02PreviousNumber',String(height));
    await page.fill('#router02PreviousHash',hash);
  }
  await page.check('#router02WitnessEnabled');
  assert.equal(await page.textContent(status),'');
  await page.fill('#router02WitnessUrl',url+'?private');
  assert.match(await review('valid'),/请填写/);
  assert.equal(peer.counts.size,0);
  await page.fill('#router02WitnessUrl',url);
  await previous(number,block.hash);
  const covered=await review('valid');
  assert.match(covered,/所填原区块哈希与规范链一致/);
  assert.match(covered,/双节点 finalized 标签已覆盖交易区块/);
  assert(covered.includes('检查点 '+number+' · '+block.hash+' · 检查点即收录块'));
  assert(covered.includes(allowanceText(state)));
  for(const item of [audit.status,'实付 '+audit.spent+'（','实收 '+audit.received+'（','Gas 费 '+audit.feeWei+' wei'])
    assert(covered.includes(item));
  assert.deepEqual(peer.pinned,new Set([block.hash,parent.hash]));
  peer.checkProofs();
  assert(peer.changes.has('finalized'));
  const reads=Object.fromEntries(peer.counts);
  for(const method of ['eth_getTransactionByHash','eth_getBlockReceipts','eth_getBlockByHash','eth_getCode',
    'eth_getTransactionCount','eth_getBalance','eth_call'])assert(reads[method]>0);
  assert(reads.eth_getTransactionReceipt>=2);
  const extended=await review('extended');
  assert(extended.includes('检查点 '+(number+2n)+' · '+peer.end.hash));
  assert(extended.includes('已核对从收录块至检查点的 2 个连续父块链接') && peer.changes.has('extended'));
  assert.match(await review('extended','badLink'),/双节点核账未通过/);
  assert(peer.changes.has('badLink'));
  await previous(number-1n,flip(parent.hash));
  const lag=await review('valid','lag');
  assert.match(lag,/所填原区块哈希与规范链不符，交易当前已收录/);
  assert.match(lag,/双节点 finalized 标签尚未覆盖交易区块/);
  assert(lag.includes('共同检查点 '+(number-1n)+' · '+parent.hash));
  assert.match(await review('valid','conflict'),/双节点核账未通过/);
  assert(peer.changes.has('finalized'));
  assert.match(await review('valid','shifted'),/双节点核账未通过/);
  assert(peer.changes.has(parent.hash) && peer.changes.has(block.hash));
  for(const mode of ['shiftedToken','shiftedAllowance']){
    assert.match(await review(mode),/双节点核账未通过/);
    assert.equal(shifts.get(mode).seen.size,4);
    assert(!peer.changes.has('finalized'));
  }
  assert.match(await review('valid','missingTokenProof'),/双节点核账未通过/);
  assert(peer.changes.has('missingTokenProof') && !peer.changes.has('finalized'));
  assert.match(await review('valid','neighborWire'),/双节点核账未通过/);
  assert(peer.changes.has('neighborWire') && !peer.changes.has('finalized'));
  const extra={};
  if(p.binding.touched_pool_ids.length===1){
    assert.match(await review('valid','neighbor'),/双节点核账未通过/);
    assert(peer.changes.has('neighbor') && !peer.changes.has('finalized'));
    assert.deepEqual(peer.pinned,new Set([parent.hash,block.hash]));
    extra.neighborRejected=true;
  }
  const observations=[];
  for(const key of Object.keys(pendingMessages)){
    const text=await review(key);
    assert.match(text,/所填原区块哈希与规范链不符，当前暂无回执/);
    checkPending(text,key,'双节点',peer.other);
    assert.deepEqual(peer.pinned,new Set(key==='NONCE_CONSUMED'?[parent.hash,peer.other.block.hash]:[parent.hash]));
    assert(peer.counts.get('eth_getProof')>=3);
    assert(peer.counts.get('eth_getTransactionCount')>=3);
    observations.push(key);
  }
  assert.match(await review('NONCE_CONSUMED','replacementReceipt'),/双节点核账未通过/);
  assert(peer.changes.has('replacementReceipt'));
  assert.match(await review('UNKNOWN','NONCE_CONSUMED'),/双节点核账未通过/);
  assert(peer.counts.get('eth_getTransactionCount')>=2);
  await page.uncheck('#router02WitnessEnabled');
  assert.equal(await page.textContent(status),'');
  return {syntheticFinalized:true,covered:true,lagged:true,reIncluded:true,disappeared:true,
    rejected:['url','badLink','finalizedConflict','shiftedBalances','shiftedToken','shiftedAllowance','missingTokenProof','neighborWire','replacementReceipt','pendingDisagreement'],observations,reads,...extra};
}

export async function reviewSettlement(source,{file,digest},p,q,hash,state,isolatedSend){
  const page=isolatedSend?await source.context().newPage():await source.context().browser().newPage();
  // Both nodes report the same offset at both heights. Preserve the token
  // delta and ensure neither review can fail before both have seen the lie.
  const shifts=new Map();
  const shifted=side=>(mode,hash)=>{
    if(!shifts.has(mode)){
      const barrier={seen:new Set()};
      barrier.ready=new Promise(resolve=>{barrier.release=resolve;});
      shifts.set(mode,barrier);
    }
    const barrier=shifts.get(mode);
    barrier.seen.add(side+hash);
    if(barrier.seen.size===4)barrier.release();
    return barrier.ready;
  };
  const {request,counts,pinned,changes,proofs,checkProofs,block,parent,other}=walletView(p,q,state,shifted('wallet'));
  const peer=walletView(p,q,state,shifted('witness'));
  const {audit}=state;
  const rejected=[];
  let failed=false;
  try{
    await page.goto(source.url());
    await page.reload();
    await page.uncheck('#autoQuote');
    await page.uncheck('#autoRefresh');
    await page.exposeFunction('readIsolatedBlock',async(payload,mode)=>{
      try{return await request(payload,mode);}
      catch{failed=true;throw Error('Unexpected wallet read');}
    });
    await page.evaluate(()=>{
      const listeners=new Map();
      window.switchWalletNetwork=()=>listeners.get('chainChanged')('0x1');
      window.ethereum={
        on:(event,fn)=>listeners.set(event,fn),
        removeListener:(event,fn)=>{if(listeners.get(event)===fn)listeners.delete(event);},
        request:async payload=>{
          const result=await window.readIsolatedBlock(payload,window.reviewMode);
          if(result==='unknownBlock')throw Object.assign(Error('unknown block'),{code:-32000});
          return result;
        }
      };
    });
    await page.click('#router02Receipt summary');
    const input='#router02ReceiptFile',button='#router02ReceiptCheck';
    if(isolatedSend){
      const saved=page.locator('#router02BroadcastHistory button');
      await saved.click();
      assert((await saved.textContent()).includes(isolatedSend));
      assert.equal(await page.inputValue('#router02ReceiptHash'),hash);
      assert.equal(await page.inputValue('#router02ExpectedHash'),digest);
      assert.equal(counts.size,0);
      await page.evaluate(()=>{window.reviewMode='valid';});
      await page.click(button);
      await page.waitForFunction(sel=>!document.querySelector(sel).disabled,button);
      const text=await page.textContent('#router02ReceiptStatus');
      for(const value of [hash,audit.status,block.hash,'实付 '+audit.spent+'（','实收 '+audit.received+'（'])
        assert(text.includes(value));
      assert(!failed && counts.has('eth_getTransactionReceipt'));
      counts.clear();
      pinned.clear();
      changes.clear();
    }
    const check=async(mode,upload=file,expected=digest,id=hash)=>{
      await page.evaluate(mode=>{window.reviewMode=mode;},mode);
      await page.setInputFiles(input,upload);
      await page.fill('#router02ExpectedHash',expected);
      await page.fill('#router02ReceiptHash',id);
      await page.click(button);
      await page.waitForFunction(sel=>!document.querySelector(sel).disabled,button);
      const text=await page.textContent('#router02ReceiptStatus');
      assert(!failed);
      if(mode==='valid' || Object.hasOwn(pendingMessages,mode))return text;
      assert.match(text,/未通过/);
      rejected.push(mode);
    };
    await check('digest',file,flip(digest));
    await check('hash',file,digest,flip(hash));
    assert.equal(counts.size,0);
    const pack=parseQuoteResponse(file.buffer.toString());
    pack.preparation.inputLimit=String(BigInt(p.inputLimit)+1n);
    const buffer=Buffer.from(encodeTransactionTemplate(pack));
    await check('preparation',{...file,buffer},sha(buffer));
    assert.equal(counts.size,0);
    const observations=[];
    for(const mode of Object.keys(pendingMessages)){
      counts.clear();
      pinned.clear();
      const text=await check(mode);
      checkPending(text,mode,'钱包节点',other);
      assert.deepEqual(pinned,new Set(mode==='NONCE_CONSUMED'?[parent.hash,other.block.hash]:[parent.hash]));
      for(const method of ['eth_getTransactionReceipt','eth_getTransactionByHash','eth_getTransactionCount','eth_getProof'])
        assert(counts.get(method)>=2);
      await page.evaluate(()=>window.switchWalletNetwork());
      assert.match(await page.textContent('#router02ReceiptStatus'),/钱包状态已变化/);
      observations.push(mode);
    }
    await check('balance');
    assert(changes.has('balance'));
    for(const mode of ['nonceProof','replacementWire','payerPath','routerCode','stalePair','balanceKey','balanceValue','balancePath',
      'allowanceKey','allowanceValue','allowancePath',
      'ignoredProofPin','reorg','rereadRoot','parentHeader','transactionsRoot','receiptsRoot','targetBloom']){
      await check(mode);
      assert(changes.has(mode));
    }
    pinned.clear();
    counts.clear();
    proofs.clear();
    const text=await check('valid');
    assert(text.includes(allowanceText(state)));
    for(const item of [audit.status,block.hash,'实付 '+audit.spent+'（','实收 '+audit.received+'（',
      '未使用额度 '+audit.unusedInput+' ·','Gas 费 '+audit.feeWei+' wei'])
      assert(text.includes(item));
    assert.deepEqual(pinned,new Set([block.hash,parent.hash]));
    checkProofs();
    for(const method of ['eth_getTransactionByHash','eth_getTransactionReceipt','eth_getBlockReceipts','eth_getBlockByHash',
      'eth_getCode','eth_getTransactionCount','eth_getBalance','eth_call'])assert(counts.has(method));
    const reads=Object.fromEntries(counts);
    const witness=await checkWitness(page,p,q,state,peer,shifts);
    assert(!failed);
    await page.fill('#router02ReceiptHash','');
    assert.equal(await page.textContent('#router02ReceiptStatus'),'');
    return {status:audit.status,blockHash:block.hash,vmBlockHash:state.block.hash,packageSha256:digest,syntheticHeight:true,
      transactionsRoot:block.transactionsRoot,receiptsRoot:block.receiptsRoot,
      rejected,observations,pendingInvalidated:true,reads,witness};
  }finally{await page.close();}
}
