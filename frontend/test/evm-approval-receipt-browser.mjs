import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {fileURLToPath} from 'node:url';
import {approval,ledger} from './evm-approval-receipt-fixture.mjs';

const {chromium}=createRequire(import.meta.url)(process.env.PLAYWRIGHT_MODULE||'playwright');
const origin='http://127.0.0.1:18484';
const browser=await chromium.launch({headless:true,channel:process.env.XONE_CHROME_CHANNEL||'chrome'});
try{
  const page=await browser.newPage({locale:'zh-CN',serviceWorkers:'block'});
  page.setDefaultTimeout(8000);
  const pkg=approval(),unexpected=[];
  let node=ledger(pkg),peer=ledger(pkg),hold;
  const endpoint=origin+'/approval-rpc';
  page.on('pageerror',()=>unexpected.push('pageerror'));
  await page.route('**/*',async route=>{
    const req=route.request(),{origin:host,pathname:path}=new URL(req.url());
    if(req.method()==='POST' && req.url()===endpoint){
      const {id,method,params}=req.postDataJSON();
      assert(!req.headers().authorization && !req.headers().referer && !req.headers().cookie);
      if(hold){
        await hold.promise;
        return route.abort();
      }
      const json={id,jsonrpc:'2.0'};
      try{json.result=await peer.request({method,params});}
      catch(error){
        if(error.code!==-32000)unexpected.push(method);
        json.error={code:-32000,message:'unknown block'};
      }
      return route.fulfill({json});
    }
    if(req.method()==='GET' && host===origin){
      if(path==='/favicon.ico')return route.fulfill({status:204});
      if(path==='/'||/^\/src\/[\w-]+\.(?:js|css)$/.test(path))
        return route.fulfill({path:fileURLToPath(new URL('..'+(path==='/'?'/index.html':path),import.meta.url))});
      if(path==='/v1/quote-options')return route.fulfill({json:{chains:[{chainKey:'evm:56',ready:true,pools:[],
        tokens:[pkg.token,pkg.spender]}],limits:{maxHops:1}}});
    }
    unexpected.push(req.method());
    return route.abort();
  });
  await page.exposeFunction('readWallet',async request=>{
    try{return {value:await node.request(request)};}
    catch(error){
      if(error.code!==-32000)unexpected.push(request.method);
      return {unknown:true};
    }
  });
  await page.addInitScript(()=>{
    window.ethereum={on(){},removeListener(){},async request(req){
      const reply=await window.readWallet(req);
      if(reply.unknown)throw Object.assign(Error('unknown block'),{code:-32000});
      return reply.value;
    }};
  });
  await page.goto(origin+'/?api='+encodeURIComponent(origin));
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.uncheck('#autoRefresh');
  const field=name=>page.locator('#evmApprovalReceipt'+name);
  const upload=json=>field('File').setInputFiles({name:'approval.json',mimeType:'application/json',
    buffer:Buffer.from(JSON.stringify(json))});
  await page.click('#evmApprovalReceipt summary');
  await upload({...pkg,signed:true});
  await field('Status').filter({hasText:'核账未通过'}).waitFor();
  assert(await field('Check').isDisabled());
  await upload(pkg);
  await field('Terms').filter({hasText:pkg.spender}).waitFor();
  await field('Hash').fill(node.hash);
  assert(pkg.expiresAtMs<Date.now() && await field('Check').isDisabled());
  assert.deepEqual(node.reads,[]);
  for(const [mode,status,canonical='original'] of [['absent','UNSEEN'],['pending','PENDING'],['mined','SUCCESS'],
    ['absent','UNSEEN'],['absent','核账未通过','missing'],['absent','REORGED','replaced']]){
    node.mode=mode;
    node.canonical=canonical;
    assert(!await field('Consent').isChecked());
    await field('Consent').check();
    await field('Check').click();
    await field('Status').filter({hasText:status}).waitFor();
    assert(await field('Check').isDisabled());
  }
  await field('Clear').click();
  assert.equal(await field('Hash').inputValue(),'');
  assert.equal(await field('Terms').textContent(),'');
  assert.deepEqual([...node.unexpected,...peer.reads,...unexpected],[]);
  node=ledger(pkg,'reincluded');
  peer=ledger(pkg,'reincluded');
  peer.extend();
  peer.finalized=peer.sibling;
  const consent=field('Consent'),check=field('Check'),url=field('WitnessUrl'),status=field('Status');
  await upload(pkg);
  await field('Terms').filter({hasText:pkg.spender}).waitFor();
  await field('Hash').fill(node.hash);
  await consent.check();
  await field('WitnessEnabled').check();
  assert(await consent.isDisabled() && !await consent.isChecked());
  await url.fill(endpoint+'?unsafe=1');
  const query=async text=>{
    assert(!await consent.isChecked() && await check.isDisabled());
    await consent.check();
    await check.click();
    await status.filter({hasText:text}).waitFor();
    assert(await check.isDisabled());
    return status.innerText();
  };
  await query('核账未通过');
  assert.equal(node.reads.length+peer.reads.length,0);
  await url.fill(endpoint);
  await consent.check();
  await field('Finalized').check();
  const waiting=await query('NOT_COVERED');
  assert(waiting.includes('双节点') && waiting.includes('共同') && waiting.includes(node.head.hash));
  peer.finalized=peer.block;
  const covered=await query('COVERED · 两个节点');
  assert(covered.includes(node.block.hash) && covered.includes('共同观测额度 '+pkg.amount));
  peer.mode='absent';
  assert(!(await query('核账未通过')).includes('SUCCESS'));
  assert.deepEqual([...node.unexpected,...peer.unexpected,...unexpected],[]);
  const ethereum=approval(1);
  node=ledger(ethereum,'changed');
  peer=ledger(ethereum,'changed');
  await upload(ethereum);
  await field('Terms').filter({hasText:ethereum.chainKey}).waitFor();
  await field('Hash').fill(node.hash);
  const changed=await query('SUCCESS');
  assert(changed.includes('收录块末额度 '+ethereum.amount+' · 共同观测额度 17'));
  assert(node.reads.includes('eth_getProof') && peer.reads.includes('eth_getProof'));
  // The witness still agrees with both eth_call values and every header.
  // A broken allowance proof must clear the earlier successful observation.
  const read=peer.request;
  let tampered=false;
  peer.request=async req=>{
    const value=await read(req);
    if(req.method!=='eth_getProof'||!req.params[1].length||req.params[2].blockHash!==peer.head.hash)return value;
    const invalid=structuredClone(value);
    invalid.storageProof[0].proof=[];
    tampered=true;
    return invalid;
  };
  const rejected=await query('核账未通过');
  assert(tampered && !rejected.includes('SUCCESS') && !rejected.includes('共同观测额度'));
  peer.request=read;
  // A changed endpoint must cancel a blocked witness read and clear consent.
  hold=Promise.withResolvers();
  const started=page.waitForRequest(endpoint);
  await consent.check();
  await check.click();
  await started;
  await url.fill(endpoint+'/new');
  hold.resolve();
  assert(await check.isDisabled() && !await consent.isChecked());
  await page.click('#evmApprovalReceipt summary');
  await page.waitForFunction(()=>document.querySelector('#evmApprovalReceiptWitnessUrl').value==='');
  assert(!await field('WitnessEnabled').isChecked() && !await field('Finalized').isChecked());
  assert.equal(await status.textContent(),'');
  assert.deepEqual([...node.unexpected,...peer.unexpected,...unexpected],[]);
  // The file contains no signed nonce. Only a remembered pending signature
  // can link a later missing transaction to an authenticated replacement.
  hold=null;
  await page.click('#evmApprovalReceipt summary');
  for(const dual of [false,true]){
    node=ledger(ethereum,'replacement');
    peer=ledger(ethereum,'replacement');
    const other=node.block.transactions.at(-1);
    assert.notEqual(other,node.hash);
    await upload(ethereum);
    await field('Terms').filter({hasText:ethereum.chainKey}).waitFor();
    await field('Hash').fill(node.hash);
    if(dual){
      await field('WitnessEnabled').check();
      await url.fill(endpoint);
    }
    node.mode=peer.mode='pending';
    assert((await query('PENDING')).includes('nonce 3'));
    node.mode=peer.mode='absent';
    const replaced=await query('同 nonce 替换交易');
    assert(replaced.includes('UNSEEN') && replaced.includes(other) && replaced.includes(node.block.hash));
    assert(replaced.includes('授权调用不同') && !replaced.includes('收录块末额度'));
    assert(!replaced.includes('授权交易成功') && replaced.includes('勿重复提交'));
    assert.equal(replaced.includes('双节点复核一致'),dual);
    assert(node.reads.includes('eth_getProof'));
    assert.equal(peer.reads.includes('eth_getProof'),dual);
    await field('Hash').fill('');
    await field('Hash').fill(node.hash);
    assert(!(await query('UNSEEN')).includes(other));
    node.mode=peer.mode='pending';
    await query('PENDING');
    await field('Clear').click();
    await upload(ethereum);
    await field('Terms').filter({hasText:ethereum.chainKey}).waitFor();
    await field('Hash').fill(node.hash);
    node.mode=peer.mode='absent';
    assert(!(await query('UNSEEN')).includes(other));
    assert.deepEqual([...node.unexpected,...peer.unexpected,...unexpected],[]);
    await field('Clear').click();
  }
  // A fee change preserves the call. Only the replacement has a receipt.
  for(const [fault,dual] of [['speedup',false],['speedupRevert',false],['speedupChanged',true]]){
    node=ledger(ethereum,fault);
    peer=ledger(ethereum,fault);
    await upload(ethereum);
    await field('Terms').filter({hasText:ethereum.chainKey}).waitFor();
    await field('Hash').fill(node.hash);
    if(dual){
      await field('WitnessEnabled').check();
      await url.fill(endpoint);
      await field('Finalized').check();
      peer.finalized=peer.sibling;
    }
    assert((await field('ConsentText').textContent()).includes('替换交易'));
    await query('PENDING');
    node.mode=peer.mode='absent';
    const reverted=fault==='speedupRevert';
    const text=await query(reverted?'替换交易 REVERTED':'替换交易 SUCCESS');
    assert(text.startsWith('UNSEEN') && text.includes('原授权交易哈希 '+node.hash));
    assert(text.includes('同 nonce 替换交易 '+node.tx.hash) && text.includes('原交易仍未见'));
    assert.equal(await field('Hash').inputValue(),node.hash);
    assert(text.includes('执行费 '+String(BigInt(node.row.gasUsed)*BigInt(node.row.effectiveGasPrice))+' wei'));
    assert(text.includes('收录块末额度 '+(reverted?ethereum.observedAllowance:ethereum.amount)));
    if(reverted)assert(text.includes('本次调用未设置额度') && !text.includes('SUCCESS'));
    if(dual){
      assert(text.includes('共同观测额度 17') && text.includes('观测额度与本次授权目标不一致'));
      assert(text.includes('NOT_COVERED · 尚未共同覆盖替换交易收录区块'));
      peer.finalized=peer.block;
      assert((await query('COVERED · 两个节点均已覆盖替换交易收录区块')).includes(peer.block.hash));
      peer.forkHead();
      const failed=await query('核账未通过');
      assert(!failed.includes('SUCCESS') && !failed.includes('共同观测额度'));
    }else assert(!text.includes('finalized') && !peer.reads.length);
    assert.deepEqual([...node.unexpected,...peer.unexpected,...unexpected],[]);
    await field('Clear').click();
  }
  // A signed pending observation survives witness edits. An out-of-window
  // block can locate a matching call but cannot supply an unverified nonce.
  const height=field('ReplacementNumber'),blockHash=field('ReplacementHash');
  node=ledger(ethereum,'speedupChanged');
  peer=ledger(ethereum,'speedupChanged');
  await upload(ethereum);
  await field('Terms').filter({hasText:ethereum.chainKey}).waitFor();
  await field('Hash').fill(node.hash);
  assert(await height.isDisabled() && await blockHash.isDisabled());
  await query('PENDING');
  node.mode=peer.mode='absent';
  node.extend(17);
  peer.extend(17);
  await field('WitnessEnabled').check();
  await url.fill(endpoint);
  await field('Finalized').check();
  assert((await query('未能确认替换交易')).includes('UNSEEN'));
  const reads=node.reads.length+peer.reads.length;
  await consent.check();
  await height.fill(String(BigInt(node.block.number)));
  await query('请同时填写');
  assert.equal(node.reads.length+peer.reads.length,reads);
  await blockHash.fill(node.head.hash);
  assert(!(await query('核账未通过')).includes('SUCCESS'));
  await blockHash.fill(node.block.hash);
  const located=await query('COVERED · 两个节点均已覆盖替换交易收录区块');
  assert(located.startsWith('UNSEEN') && located.includes(node.tx.hash) && located.includes('共同观测额度 17'));
  await height.fill('');
  await blockHash.fill('');
  assert.equal(await status.textContent(),'');
  assert((await query('替换交易 SUCCESS')).includes(node.block.hash));
  await field('WitnessEnabled').uncheck();
  assert((await query('替换交易 SUCCESS')).includes('当前额度 17'));
  node=ledger(ethereum,'speedupRevert');
  node.mode='absent';
  const fork=await query('替换交易 REVERTED');
  assert(fork.includes('此前记录的替换区块哈希') && !fork.includes('SUCCESS'));
  await field('WitnessEnabled').check();
  await url.fill(endpoint);
  await height.fill(String(BigInt(node.block.number)));
  await blockHash.fill(node.block.hash);
  await field('Hash').fill(node.tx.hash);
  assert(await height.isDisabled() && await blockHash.isDisabled());
  assert.equal(await height.inputValue()+await blockHash.inputValue(),'');
  peer=ledger(ethereum,'speedupRevert');
  peer.mode='absent';
  const direct=await query('REVERTED');
  assert(!direct.includes('同 nonce 替换交易') && !direct.includes('此前记录的替换区块哈希'));
  assert.deepEqual([...node.unexpected,...peer.unexpected,...unexpected],[]);
  await field('Clear').click();
  // A consumed nonce outside the search window must not name a replacement.
  for(const [fault,text] of [['unspent','尚未消耗'],['replacement','未能确认替换交易']]){
    node=ledger(ethereum,fault);
    await upload(ethereum);
    await field('Terms').filter({hasText:ethereum.chainKey}).waitFor();
    await field('Hash').fill(node.hash);
    await query('PENDING');
    node.mode='absent';
    if(fault==='replacement')node.extend(16);
    const missing=await query(text);
    assert(missing.includes('UNSEEN') && !missing.includes('替换交易收录区块'));
    if(fault==='replacement')assert(!missing.includes(node.block.transactions.at(-1)));
    assert.deepEqual([...node.unexpected,...unexpected],[]);
    await field('Clear').click();
  }
  console.log('Expired approval: single and dual reads, replacement, reorg, allowance proofs, finalized coverage, divergence and cancellation passed.');
}finally{await browser.close();}
