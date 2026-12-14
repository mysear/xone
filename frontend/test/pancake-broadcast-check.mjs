import assert from 'node:assert/strict';
import {keccak256} from '../src/keccak.js';

export async function checkPancakeBroadcast(page,{
  approved,quote,prepared,wire,reviews,verifications,receipts,reviewHash,invalidate
}){
  const status=page.locator('#preparedStatus'),panel=page.locator('#pancakeBroadcastPanel');
  const consent=page.locator('#pancakeBroadcastConsent'),send=page.locator('#pancakeBroadcast');
  const hash=keccak256(wire),lost=quote.kind==='EXACT_OUT',tx=prepared.transaction;
  const key='xone:direct-v2:broadcast:v1:evm:56:'+tx.from.toLowerCase()+':'+BigInt(tx.nonce);
  const sends=[];
  await page.exposeFunction('recordSubmission',check=>{sends.push(check);});
  await page.evaluate(({hash,key,wire,lost})=>{
    const wallet=window.ethereum,request=wallet.request.bind(wallet);
    wallet.request=async req=>{
      if(req.method!=='eth_sendRawTransaction') return request(req);
      const stored=JSON.parse(localStorage.getItem(key));
      await window.recordSubmission({
        original:req.params.length===1 && req.params[0]===wire,
        reserved:stored?.transactionHash===hash && stored.status==='UNKNOWN'
      });
      if(lost) throw Error('Lost acknowledgement');
      return hash;
    };
  },{hash,key,wire,lost});
  const sign=async register=>{
    if(register) await page.check('#preparedRegister');
    await page.check('#preparedWalletTrust');
    await page.click('#preparedWalletSign');
    await status.filter({hasText:register?'已登记，可读取跟踪首页复查':'本次未登记'}).waitFor();
    assert.equal(await panel.isVisible(),approved && register);
    assert(await send.isDisabled());
    assert(!await consent.isChecked());
    assert.deepEqual(sends,[]);
  };
  await sign(false);
  await sign(true);
  if(!approved){
    assert(await consent.isDisabled());
    return 'DISABLED';
  }
  // An obsolete review must not submit or consume the nonce.
  invalidate(true);
  await consent.check();
  await send.click();
  await status.filter({hasText:'广播未确认'}).waitFor();
  assert(await panel.isHidden());
  assert.deepEqual(sends,[]);
  assert(await page.evaluate(k=>localStorage.getItem(k)===null,key));
  assert.equal(reviews.length,5);
  invalidate(false);
  await sign(true);
  await consent.check();
  await send.evaluate(button=>{button.click();button.click();});
  const outcome=lost?'UNKNOWN':'SUBMITTED';
  await status.filter({hasText:outcome}).waitFor();
  assert((await status.textContent()).includes(hash));
  assert(await panel.isHidden());
  assert(await send.isDisabled());
  assert.deepEqual(sends,[{original:true,reserved:true}]);
  assert.equal(await page.evaluate(()=>window.ethereum.signed.length),3);
  assert.deepEqual(reviews,Array(8).fill({simulationReviewHash:reviewHash}));
  assert.deepEqual(verifications,[undefined,true,true].map(persistBinding=>({simulationReviewHash:reviewHash,persistBinding})));
  assert(await page.evaluate(w=>![JSON.stringify(localStorage),JSON.stringify(sessionStorage),
    document.body.innerText,document.querySelector('#preparedWire').value].some(t=>t.includes(w)),wire));

  // Resume read-only reconciliation after expiry, including an ambiguous submission.
  await page.clock.setFixedTime(new Date(quote.validity.expiresAtMs+1000));
  await page.reload();
  await page.waitForFunction(()=>document.querySelector('#healthBadge').textContent==='已连接');
  await page.click('#pancakeReceipt summary');
  const history=page.locator('#pancakeBroadcastHistory button').filter({hasText:hash});
  await history.click();
  assert((await history.textContent()).includes(outcome));
  assert.equal(await page.inputValue('#pancakeHash'),hash);
  assert.deepEqual(receipts,[]);
  await page.click('#pancakeLookup');
  const result=page.locator('#pancakeResult');
  await result.filter({hasText:'待打包'}).waitFor();
  const text=await result.textContent();
  for(const value of [hash,quote.quoteId,reviewHash]) assert(text.includes(value));
  assert.deepEqual(receipts,[{transactionHash:hash}]);
  assert.equal(await page.evaluate(()=>window.ethereum.signed.length),0);
  assert(!await page.evaluate(()=>window.ethereum.methods.includes('eth_sendRawTransaction')));
  return outcome;
}
