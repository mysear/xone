// Test-only Shanghai state reconstruction. The submitted bytes come from
// the browser export, but the VM, mined headers and gas charges are local.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {preparedSignatureRequest} from '../src/model.js';
import {keccak256} from '../src/keccak.js';
import {checkRouter02Receipt} from './router02-receipt.mjs';
import {canonicalGanacheBlock,shanghaiHash} from './ganache-receipts.mjs';
import {evmHeaderHash} from '../src/evm-block-roots.js';

const require=createRequire(import.meta.url);
const ganache=require('../../integration/.runtime/stable-reference/node_modules/ganache');
const quantity=value=>'0x'+BigInt(value).toString(16);

async function retainedState(q,p){
  const route=q.routes[0],{tokens}=route.path??route;
  const multi=tokens.length>2;
  const file=multi?'v2-path-execution.json':'v2-complete.json';
  const {cases}=JSON.parse(await readFile(new URL('../../dex-router/test/contracts/'+file,import.meta.url),'utf8'));
  const source=cases.find(c=>multi?
    c.kind===q.kind && c.amount_in===q.consumedIn && c.amount_out===q.grossBuyAmount &&
      c.path.length===tokens.length && tokens.every((v,i)=>c.path[i]===v):
    c.service_eligible && c.state_anchor.block_hash===q.snapshotRef.block.hash &&
      c.token_in===tokens[0] && c.token_out===tokens[1]);
  assert(source && source.transaction.from===p.transaction.from && source.transaction.to===p.transaction.to &&
    source.recipient===q.executionBinding.recipient);
  const bank=multi?source.fixture:source;
  assert.equal(bank.state_anchor.block_hash,q.snapshotRef.block.hash);
  assert.equal(bank.state_anchor.chain_key,q.chainKey);
  return bank;
}

export async function rebuild(rpc,accounts){
  for(const {address,balance,nonce,code,storage} of accounts){
    await rpc('evm_setAccountBalance',address,quantity(balance));
    await rpc('evm_setAccountNonce',address,quantity(nonce));
    if(code!=='0x')await rpc('evm_setAccountCode',address,code);
    for(const {slot,value} of storage){
      if(BigInt(value))await rpc('evm_setAccountStorageAt',address,slot,value);
    }
  }
  for(const {address,balance,nonce,code,storage} of accounts){
    assert.equal(await rpc('eth_getCode',address,'latest'),code);
    assert.equal(BigInt(await rpc('eth_getBalance',address,'latest')),BigInt(balance));
    assert.equal(BigInt(await rpc('eth_getTransactionCount',address,'latest')),BigInt(nonce));
    for(const {slot,value} of storage){
      const stored=await rpc('eth_getStorageAt',address,slot,'latest');
      assert.equal(stored==='0x'?0n:BigInt(stored),BigInt(value));
    }
  }
}

const word=n=>BigInt(n).toString(16).padStart(64,'0');
const giftIn=7,giftOut=11;
// Local-only funding: both retained ERC20 runtimes use balanceOf at slot 1.
// Only the two disposable donors get new token storage, before the parent.
async function fundDonors(rpc,binding,accounts,token){
  const donors=await rpc('eth_accounts');
  assert.equal(donors.length,2);
  assert.notEqual(donors[0],donors[1]);
  for(const [i,to] of [binding.sellToken,binding.buyToken].entries()){
    const donor=donors[i],amount=i===0?giftIn:giftOut;
    assert(!accounts.some(a=>a.address===donor));
    assert.equal(await token(to,donor),0n);
    const slot=keccak256('0x'+word(donor)+word(1));
    await rpc('evm_setAccountStorageAt',to,slot,'0x'+word(amount));
    assert.equal(await token(to,donor),BigInt(amount));
  }
  return donors;
}

async function mineBatch(rpc,tx,binding,donors,submit){
  const transfer=(from,to,recipient,amount,tip)=>rpc('eth_sendTransaction',{
    from,to,gas:quantity(100000),type:'0x2',maxFeePerGas:tx.maxFeePerGas,
    maxPriorityFeePerGas:quantity(tip),data:'0xa9059cbb'+word(recipient)+word(amount)
  });
  const tip=BigInt(tx.maxPriorityFeePerGas);
  assert(tip>0n);
  // A batch owns this VM until disconnect. Restarting the miner before
  // reading the receipts can advance the head beyond the intended block.
  await rpc('miner_stop');
  const first=await transfer(donors[0],binding.sellToken,tx.from,giftIn,tip+1n);
  const swap=await submit();
  const last=await transfer(donors[1],binding.buyToken,binding.recipient,giftOut,tip-1n);
  await rpc('evm_mine');
  return [first,swap,last];
}

// Ganache may index individual receipts from zero. Match every log to
// the full block before substituting the canonical block-wide index.
async function blockReceipts(rpc,block){
  const rows=await Promise.all(block.transactions.map(h=>rpc('eth_getTransactionReceipt',h)));
  if(rows.length===1)return rows;
  const logs=await rpc('eth_getLogs',{fromBlock:block.number,toBlock:block.number});
  let cursor=0;
  for(const row of rows){
    for(const [i,log] of row.logs.entries()){
      const index=quantity(cursor);
      assert(log.logIndex===index || log.logIndex===quantity(i));
      assert.deepEqual({...log,logIndex:index},logs[cursor++]);
      log.logIndex=index;
    }
  }
  assert.equal(cursor,logs.length);
  return rows;
}

async function replacementBlock(rpc,parent,from,nonce,wire){
  const snap=await rpc('evm_snapshot');
  try{
    const hash=await rpc('eth_sendRawTransaction',wire);
    const block=await rpc('eth_getBlockByNumber','latest',false);
    assert.equal(block.parentHash,parent.hash);
    assert.deepEqual(block.transactions,[hash]);
    const fullBlock=await rpc('eth_getBlockByHash',block.hash,true);
    const [tx]=fullBlock.transactions;
    assert.equal(tx.from,from);
    assert.equal(tx.to,from);
    assert.equal(tx.nonce,nonce);
    const rows=await blockReceipts(rpc,block);
    assert.equal(rows[0].status,'0x1');
    canonicalGanacheBlock({chainId:'0x7a69',block,fullBlock,rows,index:0,signedHex:wire});
    const proof=await rpc('eth_getProof',from,[],block.number);
    const count=await rpc('eth_getTransactionCount',from,block.number);
    assert.equal(count,quantity(BigInt(nonce)+1n));
    assert.equal(proof.nonce,count);
    return {parent,block,fullBlock,rows,tx,receiptsRoot:block.receiptsRoot,proof,count};
  }finally{
    assert(await rpc('evm_revert',snap));
    assert.equal((await rpc('eth_getBlockByNumber','latest',false)).hash,parent.hash);
  }
}

async function branch(rpc,q,p,wire,hash,expired,accounts,review,alternate){
  const {from,nonce}=p.transaction;
  const {sellToken,buyToken,recipient}=q.executionBinding;
  const deadline=Math.floor(q.validity.expiresAtMs/1000);
  const header=()=>rpc('eth_getBlockByNumber','latest',false);
  const start=await header(),snap=await rpc('evm_snapshot');
  const token=async(to,owner)=>BigInt(await rpc('eth_call',{
    to,data:'0x70a08231'+owner.slice(2).padStart(64,'0')
  },'latest'));
  const allowance=async()=>BigInt(await rpc('eth_call',{
    to:sellToken,data:'0xdd62ed3e'+word(from)+word(p.transaction.to)
  },'latest'));
  const max=(1n<<256n)-1n;
  const balances=async()=>{
    const [sell,buy,native,count,approved]=await Promise.all([token(sellToken,from),token(buyToken,recipient),
      rpc('eth_getBalance',from,'latest'),rpc('eth_getTransactionCount',from,'latest'),allowance()]);
    return {sell,buy,balance:BigInt(native),nonce:BigInt(count),allowance:approved};
  };
  let sends=0;
  async function submit(){
    const next=await rpc('eth_getTransactionCount',from,'pending');
    if(BigInt(next)!==BigInt(nonce) || await rpc('eth_getTransactionByHash',hash)!==null)
      throw new Error('Already submitted or stale nonce');
    sends++;
    return rpc('eth_sendRawTransaction',wire);
  }
  try{
    const donors=accounts?await fundDonors(rpc,q.executionBinding,accounts,token):null;
    const limited=donors!==null && q.kind==='EXACT_OUT';
    assert.equal(await allowance(),max);
    if(limited){
      // Only in this isolated branch, cap the archived MAX approval before
      // the parent block. The actual transferFrom must consume only spent.
      const owner=keccak256('0x'+word(from)+word(2));
      const key=keccak256('0x'+word(p.transaction.to)+word(owner));
      await rpc('evm_setAccountStorageAt',sellToken,key,'0x'+word(p.inputLimit));
    }
    if(expired)await rpc('evm_mine',deadline+1);
    const parent=await header();
    const before=await balances();
    assert.equal(before.allowance,limited?BigInt(p.inputLimit):max);
    assert.equal(before.nonce,BigInt(nonce));
    const replacement=donors?await replacementBlock(rpc,parent,from,nonce,alternate):null;
    const hashes=donors?await mineBatch(rpc,p.transaction,q.executionBinding,donors,submit):[await submit()];
    const index=donors?1:0;
    assert.equal(hashes[index],hash);
    const block=await header();
    assert.equal(block.parentHash,parent.hash);
    assert.deepEqual(block.transactions,hashes);
    assert.equal(BigInt(block.timestamp)>BigInt(deadline),expired);
    const tx=await rpc('eth_getTransactionByHash',hash);
    const rows=await blockReceipts(rpc,block),receipt=rows[index];
    // Verify the original VM headers and both tries before the browser
    // harness moves this state onto a synthetic continuation of the quote.
    const fullBlock=await rpc('eth_getBlockByHash',block.hash,true);
    assert.equal(evmHeaderHash('0x7a69',parent),parent.hash);
    const canonical=canonicalGanacheBlock({chainId:'0x7a69',block,fullBlock,rows,index,signedHex:wire});
    if(donors){
      for(const i of [0,2]){
        assert.equal(rows[i].status,'0x1');
        assert.equal(rows[i].logs.length,1);
        assert.equal(rows[i].from,donors[i/2]);
      }
      assert.equal(await token(sellToken,donors[0]),0n);
      assert.equal(await token(buyToken,donors[1]),0n);
    }
    assert.equal(receipt.status,expired?'0x0':'0x1');
    await assert.rejects(submit(),/Already submitted or stale nonce/);
    assert.equal(sends,1);
    const after=await balances();
    const audit=await checkRouter02Receipt(p,q,hash,tx,receipt,block,rows,before,after);
    const spent=before.sell+BigInt(donors?giftIn:0)-after.sell;
    const received=after.buy-before.buy-BigInt(donors?giftOut:0);
    const fee=before.balance-after.balance;
    assert.equal(spent,expired?0n:BigInt(q.consumedIn));
    assert.equal(after.allowance,limited?before.allowance-spent:max);
    assert.equal(received,expired?0n:BigInt(q.grossBuyAmount));
    assert.equal(fee,BigInt(receipt.gasUsed)*BigInt(receipt.effectiveGasPrice));
    assert(fee>0n && fee<=BigInt(p.maxNetworkFee));
    assert.equal(after.nonce,before.nonce+1n);
    assert.equal(await rpc('eth_getTransactionCount',from,'pending'),quantity(after.nonce));
    assert.equal(audit.status,expired?'REVERTED':'SUCCESS');
    assert.equal(audit.spent,String(spent));
    assert.equal(audit.received,String(received));
    assert.equal(audit.unusedInput,String(BigInt(p.inputLimit)-spent));
    assert.equal(audit.feeWei,String(fee));
    assert.equal(audit.transactionIndex,String(index));
    assert.equal(audit.transactionCount,hashes.length);
    const {receiptsRoot}=canonical.block;
    const approval={allowanceBefore:String(before.allowance),allowanceAfter:String(after.allowance),
      allowanceSource:limited?'LOCAL_INPUT_LIMIT_SLOT_INJECTION':'ORIGINAL_MAX'};
    const browserReview=review?await review({rpc,parent,block,rows,tx,audit,fullBlock,receiptsRoot,replacement,...approval}):null;
    return {...audit,...approval,transactionHash:hash,blockHash:block.hash,nonceBefore:String(before.nonce),
      transactionsRoot:block.transactionsRoot,vmReceiptsRoot:block.receiptsRoot,receiptsRoot,
      ...(donors?{giftIn,giftOut,browserReview,globalLogIndexSource:'eth_getLogs',funding:'LOCAL_DONOR_BALANCE_SLOT_INJECTION',
        sellBefore:String(before.sell),sellAfter:String(after.sell),buyBefore:String(before.buy),buyAfter:String(after.buy)}:{}),
      nonceAfter:String(after.nonce),duplicateBlocked:true,gasUsed:String(BigInt(receipt.gasUsed)),
      effectiveGasPrice:String(BigInt(receipt.effectiveGasPrice)),expired};
  }finally{
    assert(await rpc('evm_revert',snap));
    assert.equal((await header()).hash,start.hash);
  }
}

async function isolated(bank,multi,run){
  const vm=ganache.provider({logging:{quiet:true},wallet:{totalAccounts:multi?2:0},
    chain:{chainId:31337,networkId:31337,hardfork:'shanghai',time:new Date(bank.state_anchor.timestamp*1000)},
    miner:{timestampIncrement:0,instamine:'eager'}});
  const rpc=(method,...params)=>vm.request({method,params});
  try{
    assert.equal(await rpc('eth_chainId'),quantity(31337));
    await rebuild(rpc,bank.accounts);
    return await run(rpc);
  }catch(error){
    // A rejected RPC can contain the whole signed transaction.
    const frames=String(error?.stack).match(/(?:router02-(?:settle-vm|receipt|review-browser)\.mjs|evm-block-(?:roots|transactions)\.js):\d+:\d+/g);
    throw new Error('Router02 isolated execution failed '+(frames??[]).join(' '));
  }finally{
    await vm.disconnect();
  }
}

// The archive does not contain an authenticated header for its synthetic
// quote. Present an H+1 continuation with the rebuilt VM's actual state
// trie. The browser independently checks this header and every proof.
export async function router02PreflightState(q,p,getter){
  const bank=await retainedState(q,p);
  return isolated(bank,false,async rpc=>{
    const {from,to}=p.transaction,{sellToken}=q.executionBinding;
    const block=await rpc('eth_getBlockByNumber','latest',false);
    assert.equal(shanghaiHash(block),block.hash);
    const anchor=q.snapshotRef.block;
    const head={...block,parentHash:anchor.hash,number:quantity(BigInt(anchor.number_or_slot)+1n),
      timestamp:quantity(BigInt(anchor.timestamp_ms)/1000n+1n)};
    head.hash=shanghaiHash(head);
    const ownerSlot=keccak256('0x'+word(from)+word(2));
    const slots=[keccak256('0x'+word(from)+word(1)),keccak256('0x'+word(to)+word(ownerSlot))];
    const {tokens,edges}=q.routes[0].path??q.routes[0];
    const addresses=[...new Set([from,to,p.binding.executor.factory,...tokens,...edges.map(e=>e.pool_id)])];
    const values=[];
    async function capture(method,...args){
      const result=await rpc(method,...args,block.number);
      values.push({method,params:[...args,{blockHash:head.hash,requireCanonical:true}],result});
      return result;
    }
    for(const address of addresses){
      await capture('eth_getCode',address);
      await capture('eth_getProof',address,address===sellToken?slots:[]);
    }
    await capture('eth_getBalance',from);
    const nonce=await capture('eth_getTransactionCount',from);
    assert.equal(nonce,p.transaction.nonce);
    assert.equal(nonce,await rpc('eth_getTransactionCount',from,'pending'));
    for(const data of ['0x70a08231'+word(from),'0xdd62ed3e'+word(from)+word(to)])
      await capture('eth_call',{from,to:sellToken,data});
    await capture('eth_call',{from,to,data:'0xc45a0155'});
    const output=await rpc('eth_call',p.transaction,block.number);
    const amounts=getter?await rpc('eth_call',{from,to,data:getter},block.number):null;
    return {head,values,nonce,addresses,output,amounts};
  });
}

export async function settleRouter02(q,p,wire,transactionHash,alternate,review){
  assert(q.chainKey==='evm:31337' && BigInt(p.transaction.chainId)===31337n);
  await preparedSignatureRequest(p,transactionHash,wire);
  const bank=await retainedState(q,p);
  const {success,reverted}=await isolated(bank,false,async rpc=>({
    success:await branch(rpc,q,p,wire,transactionHash,false),
    reverted:await branch(rpc,q,p,wire,transactionHash,true)
  }));
  // A reverted batch may leave a pending hash in Ganache's transaction
  // index. Fresh VMs keep duplicate protection strict across both batches.
  const batch=expired=>isolated(bank,true,rpc=>branch(rpc,q,p,wire,transactionHash,expired,bank.accounts,review,alternate));
  const multiSuccess=await batch(false),multiReverted=await batch(true);
  assert.equal(new Set([success,reverted,multiSuccess,multiReverted].map(r=>r.blockHash)).size,4);
  return {chainId:31337,transactionHash,success,reverted,multiSuccess,multiReverted};
}
