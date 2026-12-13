import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {pancakeReceiptText,pancakeReceiptRequest,pancakeVerifiedTerms,pancakeTrackedPageMatches,
  pancakeRegisteredPoolsMatch,preparedSignatureMatches} from '../src/model.js';

const hash='0x'+'12'.repeat(32);
const success={
  chainKey:'evm:56',transactionHash:hash,status:'SUCCESS',authority:'NODE_OBSERVATION',
  independentExecutionVerified:false,productionReady:false,
  swap:{
    kind:'EXACT_IN',payer:'0x'+'33'.padStart(40,'0'),recipient:'0x'+'34'.padStart(40,'0'),
    sellToken:'0x254dffcd3277c0b1660f6d42efbb754edababc2b',buyToken:'0x5b1869d9a4c187f2eaa108f3062412ecf0526b24',
    pool:'0x09e5bb45850ceb9a86cb85a1eccce6c36a697f31',feeTier:'3000',inputLimit:'10000',outputLimit:'9919',
    nonce:'1',deadline:'1797102975',gasLimit:'500000',maxFeePerGas:'3000000000',maxPriorityFeePerGas:'1000000000'
  },
  receipt:{blockHash:'0x'+'34'.repeat(32),blockNumber:'100',gasUsed:'165117',effectiveGasPrice:'1000000007',
    networkFee:String(165117n*1000000007n),spent:'10000',received:'9969'}
};
const tracking={transactionHash:hash,status:'SUCCESS',revision:2,reorganizations:0,checkBalances:false,
  checkWitness:false,checkFinality:false,blockNumber:success.receipt.blockNumber,blockHash:success.receipt.blockHash,coverage:null};

test('Pancake registration survives refresh, matching quote, signature and observed swap',async()=>{
  const registration={quoteId:'a'.repeat(64),preparationHash:'b'.repeat(64),planHash:'c'.repeat(64),
    bindingHash:'d'.repeat(64),quotedInput:'10000',quotedOutput:'9970',swap:success.swap};
  const registered={...tracking,registration,status:'REGISTERED',revision:1,blockNumber:null,blockHash:null};
  const page=row=>({items:[row],nextAfter:null});
  const {quoteId,preparationHash}=registration;
  const p={ready:true,quoteId,preparationHash,transaction:{from:success.swap.payer}};
  const verified={transactionHash:hash,quoteId,preparationHash,signer:p.transaction.from,tracking:registered,
    signatureVerified:true,templateMatched:true,submitted:false,productionReady:false};
  assert(pancakeTrackedPageMatches(page(registered)));
  assert(await pancakeRegisteredPoolsMatch(page(registered)));
  assert(preparedSignatureMatches(p,hash,verified,registration));
  assert(!preparedSignatureMatches(p,hash,verified));
  assert(!preparedSignatureMatches(p,hash,verified,{...registration,quotedOutput:'9999'}));
  for(const patch of [{revision:0},{revision:2},{checkBalances:true},{blockNumber:'99'},{registration:null},
    {registration:{...registration,quotedInput:'10001'}},{registration:{...registration,quotedOutput:'1'}},
    {registration:{...registration,quoteId:'xo-'+quoteId}},{registration:{...registration,raw:true}}])
    assert(!pancakeTrackedPageMatches(page({...registered,...patch})));
  const restored=(row,previous=registered)=>pancakeReceiptText(row,hash,null,false,false,false,!!row.tracking,previous);
  assert.match(await restored(success),/预计收到 9970.*\n实际支付 10000 · 实际收到 9969/);
  assert.match(await restored({...success,tracking:{...tracking,registration}}),/登记报价/);
  await assert.rejects(restored({...success,tracking}));
  await assert.rejects(restored({...success,tracking:{...tracking,registration:{...registration,planHash:'e'.repeat(64)}}}));
  await assert.rejects(restored({...success,swap:{...success.swap,nonce:'2'}}));
  const wrongPool={...registration,swap:{...success.swap,pool:'0x'+'ee'.repeat(20)}};
  assert(!await pancakeRegisteredPoolsMatch(page({...registered,registration:wrongPool})));
});

test('Pancake journal pages enforce strict cursor, identity, status and option combinations',()=>{
  const unseen={...tracking,transactionHash:'0x'+'99'.repeat(32),status:'NOT_OBSERVED',blockNumber:null,blockHash:null};
  const page={items:[tracking,unseen],nextAfter:unseen.transactionHash};
  assert(pancakeTrackedPageMatches(page,{limit:2}));
  assert(pancakeTrackedPageMatches({items:[unseen],nextAfter:null},{after:hash}));
  assert(pancakeTrackedPageMatches({items:[],nextAfter:null}));
  assert(!pancakeTrackedPageMatches(page,{limit:2,after:hash}));
  assert(!pancakeTrackedPageMatches(page,{limit:3}));
  for(const patch of [{nextAfter:hash},{items:[unseen,tracking]},{items:[tracking,tracking]},
    {items:[tracking,null]},{transaction:'raw'},{items:[]},{items:[tracking,{...unseen,coverage:'COVERED'}]}])
    assert(!pancakeTrackedPageMatches({...page,...patch},{limit:2}));
  for(const patch of [{status:'REGISTERED'},{checkWitness:1},{checkFinality:true,coverage:'NOT_COVERED'},
    {blockHash:null},{blockNumber:'0'},{blockNumber:'01'},{status:'PENDING'},{coverage:'COVERED'},
    {revision:0},{reorganizations:-1},{reorganizations:2},{revision:2**53},{extra:null}])
    assert(!pancakeTrackedPageMatches({items:[{...tracking,...patch}],nextAfter:null}));
});

test('Pancake persisted observations match requested options, receipt and prior journal history',async()=>{
  assert.deepEqual(pancakeReceiptRequest(hash,false,false,false,true),{transactionHash:hash,persist:true});
  assert.throws(()=>pancakeReceiptRequest(hash,false,false,false,1));
  const read=(row,previous=tracking)=>pancakeReceiptText({...success,tracking:row},hash,null,false,false,false,true,previous);
  assert.match(await read(tracking),/已保存跟踪记录/);
  await assert.rejects(pancakeReceiptText({...success,tracking},hash));
  await assert.rejects(pancakeReceiptText(success,hash,null,false,false,false,true));
  for(const patch of [{checkWitness:true},{transactionHash:'0x'+'ab'.repeat(32)},{status:'REVERTED'},
    {revision:1},{blockNumber:'101'},{blockHash:'0x'+'cd'.repeat(32)},{reorganizations:1}])
    await assert.rejects(read({...tracking,...patch}));
  const old={...tracking,revision:1,blockHash:'0x'+'cd'.repeat(32)};
  await assert.rejects(read(tracking,old));
  assert.match(await read({...tracking,reorganizations:1},old),/重组 1 次/);
  await assert.rejects(read(tracking,{...tracking,revision:1,checkBalances:true}));
  const witnessed={...tracking,checkWitness:true,checkFinality:true,coverage:'COVERED'};
  const finality={blockNumber:tracking.blockNumber,blockHash:tracking.blockHash,status:'COVERED'};
  const response={...success,witness:{sources:2,matched:true},tracking:witnessed,finality};
  assert.match(await pancakeReceiptText(response,hash,null,false,true,true,true),/已保存跟踪记录/);
  await assert.rejects(pancakeReceiptText({...response,tracking:{...witnessed,coverage:'NOT_COVERED'}},hash,null,false,true,true,true));
  await assert.rejects(pancakeReceiptText({...response,tracking:{...witnessed,reorganizations:1}},hash,null,false,true,true,true,
    {...old,checkWitness:true,checkFinality:true,coverage:'COVERED'}));
});

test('Pancake hash, observed and pending states do not imply settlement',async()=>{
  assert.deepEqual(pancakeReceiptRequest(hash),{transactionHash:hash});
  assert.deepEqual(pancakeReceiptRequest(hash,false),{transactionHash:hash});
  assert.deepEqual(pancakeReceiptRequest(hash,true),{transactionHash:hash,checkBalances:true});
  assert.throws(()=>pancakeReceiptRequest(hash,'true'));
  for (const invalid of ['0x'+'0'.repeat(64),'0x'+'A'.repeat(64),hash+'0','',null])
    assert.throws(()=>pancakeReceiptRequest(invalid));
  for (const status of ['PENDING','NOT_OBSERVED']){
    const row={...success,status,swap:status==='PENDING'?success.swap:null,receipt:null};
    assert.doesNotMatch(await pancakeReceiptText(row,hash),/网络费|按事件核对/);
    assert.match(await pancakeReceiptText(row,hash,null,true),/暂无法核对余额/);
    await assert.rejects(pancakeReceiptText({...row,balances:null},hash,null,true));
    await assert.rejects(pancakeReceiptText({...row,receipt:success.receipt},hash));
  }
});

const before={nonce:'1',native:'10000000000000000',sell:'11200',buy:'3',allowance:'11000',
  poolSell:'90000',poolBuy:'10000',routerSell:'2',routerBuy:'3'};
const charged={...before,nonce:'2',native:String(BigInt(before.native)-BigInt(success.receipt.networkFee))};
const settled={...success,balances:{transactionIndex:'0',afterPoint:'NEXT_TRANSACTION',before,
  after:{...charged,sell:'1200',buy:'9972',allowance:'1000',poolSell:'100000',poolBuy:'31'},
  allowanceBehavior:'DECREMENTED'}};
const rolledBack={...success,status:'REVERTED',receipt:{...success.receipt,spent:'0',received:'0'},
  balances:{transactionIndex:'1',afterPoint:'BLOCK_END',before,after:charged,allowanceBehavior:'REVERTED_UNCHANGED'}};
const checked=row=>pancakeReceiptText(row,hash,success.swap,true);

const witness={sources:2,matched:true};
const finality={status:'COVERED',blockNumber:'100',blockHash:success.receipt.blockHash};
const otherHash='0x'+'71'.repeat(32);
test('Pancake dual observation requires two matching sources even before mining',async()=>{
  assert.deepEqual(pancakeReceiptRequest(hash,false,true),{transactionHash:hash,checkWitness:true});
  assert.deepEqual(pancakeReceiptRequest(hash,true,true,true),
    {transactionHash:hash,checkBalances:true,checkWitness:true,checkFinality:true});
  for(const flags of [[false,false,true],[false,null,false],[false,true,1]]){
    assert.throws(()=>pancakeReceiptRequest(hash,...flags));
    await assert.rejects(pancakeReceiptText(success,hash,null,...flags));
  }
  for(const status of ['PENDING','NOT_OBSERVED']){
    const row={...success,status,swap:status==='PENDING'?success.swap:null,receipt:null,witness};
    assert.match(await pancakeReceiptText(row,hash,null,true,true,true),/双节点观察一致[\s\S]*暂无法检查 finalized/);
    await assert.rejects(pancakeReceiptText({...row,finality},hash,null,true,true,true));
    await assert.rejects(pancakeReceiptText({...row,witness:null},hash,null,false,true));
  }
  const dual={...success,witness};
  assert.match(await pancakeReceiptText(dual,hash,null,false,true),/双节点观察一致.*未验证最终性/);
  await assert.rejects(pancakeReceiptText(dual,hash));
  await assert.rejects(pancakeReceiptText(success,hash,null,false,true));
  await assert.rejects(pancakeReceiptText(dual,hash,null,false,true,true));
  await assert.rejects(pancakeReceiptText({...dual,finality},hash,null,false,true));
  for(const change of [{sources:1},{sources:'2'},{matched:false},{matched:1},{verified:true}]){
    await assert.rejects(pancakeReceiptText({...dual,witness:{...witness,...change}},hash,null,false,true));
  }
});

test('Pancake finalized checkpoint must agree with the receipt within the ancestry window',async()=>{
  const inspect=(row,checkpoint)=>pancakeReceiptText({...row,witness,finality:checkpoint},hash,null,true,true,true);
  for(const row of [settled,rolledBack]){
    assert.match(await inspect(row,finality),/未独立验证最终性[\s\S]*已覆盖交易区块/);
    const above={...finality,blockNumber:'132',blockHash:otherHash};
    const below={...above,blockNumber:'68',status:'NOT_COVERED'};
    assert.match(await inspect(row,above),/已覆盖交易区块/);
    assert.match(await inspect(row,below),/尚未覆盖交易区块/);
    for(const bad of [null,{...finality,status:'NOT_COVERED'},{...finality,blockHash:otherHash},
      {...finality,blockNumber:'101'},{...above,status:'NOT_COVERED'},{...below,status:'COVERED'},
      {...above,blockNumber:'133'},{...below,blockNumber:'67'},{...above,blockNumber:'0101'},
      {...above,blockNumber:102},{...above,blockHash:'0x'+'00'.repeat(32)},{...above,verified:true}]){
      await assert.rejects(inspect(row,bad));
    }
  }
  const early={...settled,receipt:{...success.receipt,blockNumber:'2'}};
  const genesis={status:'NOT_COVERED',blockNumber:'0',blockHash:'0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b'};
  assert.match(await inspect(early,genesis),/尚未覆盖交易区块/);
  await assert.rejects(inspect(early,{...genesis,blockHash:otherHash}));
  await assert.rejects(inspect(early,{...genesis,blockNumber:'1'}));
});

test('Pancake requires the exact requested evidence and checks transaction boundaries',async()=>{
  await assert.rejects(pancakeReceiptText(settled,hash));
  await assert.rejects(checked(success));
  await assert.rejects(checked({...rolledBack,balances:null}));
  assert.match(await checked(settled),/授权按实付扣减[\s\S]*下一笔交易前[\s\S]*11200 → 1200/);
  assert.match(await checked(rolledBack),/兑换回滚，授权不变[\s\S]*区块末[\s\S]*nonce 1 → 2/);
  for(const change of [{transactionIndex:'01'},{transactionIndex:String(1n<<64n)},{transactionIndex:0},
    {afterPoint:'LATEST'},{verified:true},{before:{...before,unknown:'0'}},{allowanceBehavior:'REVERTED_UNCHANGED'}])
    await assert.rejects(checked({...settled,balances:{...settled.balances,...change}}));
  for(const row of [settled,rolledBack]){
    for(const side of ['before','after']) for(const key of Object.keys(before)){
      const copy=structuredClone(row);
      const snapshot=copy.balances[side];
      snapshot[key]=String(BigInt(snapshot[key])+1n);
      await assert.rejects(checked(copy),/核对失败/);
    }
    for(const value of [0,null,'00','-1',String(1n<<256n)]){
      const copy=structuredClone(row);
      copy.balances.before.routerBuy=copy.balances.after.routerBuy=value;
      await assert.rejects(checked(copy),/核对失败/);
    }
    const wrongNonce=structuredClone(row);
    wrongNonce.balances.before.nonce='2';
    wrongNonce.balances.after.nonce='3';
    await assert.rejects(checked(wrongNonce));
  }
});

test('Pancake allows unchanged successful authorization only for maximum allowance',async()=>{
  const row=structuredClone(settled);
  const {before,after}=row.balances;
  row.balances.allowanceBehavior='UNLIMITED_UNCHANGED';
  after.allowance=before.allowance;
  await assert.rejects(checked(row));
  before.allowance=after.allowance=String((1n<<256n)-1n);
  assert.match(await checked(row),/无限授权不变/);
  row.balances.allowanceBehavior='DECREMENTED';
  await assert.rejects(checked(row));
  const revert=structuredClone(rolledBack);
  revert.balances.allowanceBehavior='DECREMENTED';
  await assert.rejects(checked(revert));
});
for(const kind of ['in','out']) test('Pancake signed '+kind+' compares against local reviewed limits',async()=>{
  const {quote,chain,binding}=JSON.parse(await readFile(new URL('./evm-preparation/pancake-exact-'+kind+'.json',import.meta.url)));
  const terms=pancakeVerifiedTerms(quote,{transaction:{from:binding.transaction.from,nonce:'0x1',gas:'0x7a120',
    maxFeePerGas:'0xb2d05e00',maxPriorityFeePerGas:'0x3b9aca00'},inputLimit:binding.required_input},chain);
  const row=structuredClone(success);
  if(kind==='out'){
    Object.assign(row.swap,{kind:'EXACT_OUT',inputLimit:'10083',outputLimit:'10000'});
    Object.assign(row.receipt,{spent:'10032',received:'10000'});
  }
  assert.deepEqual(terms,row.swap);
  const message=await pancakeReceiptText(row,hash,terms);
  assert.match(message,/按事件核对/);
  assert.match(message,/未验证最终性/);
  await assert.rejects(pancakeReceiptText(row,hash,{...terms,nonce:'2'}));
  for(const [spent,received] of [['10084','10000'],['9999','10001'],['10000','9918'],['0','10000']])
    await assert.rejects(pancakeReceiptText({...row,receipt:{...row.receipt,spent,received}},hash));
});
test('Pancake rejects crossed identities, overclaims, malformed amounts and inconsistent fees',async()=>{
  for(const change of [{chainKey:'evm:1'},{productionReady:true},{independentExecutionVerified:true},
    {authority:'VERIFIED'},{status:'REVERTED'},{transactionHash:success.receipt.blockHash},{finalized:true}])
    await assert.rejects(pancakeReceiptText({...success,...change},hash));
  for(const change of [{feeTier:'500'},{pool:success.swap.recipient},{gasLimit:'100000'},{nonce:'01'},
    {maxPriorityFeePerGas:'3000000001'},{buyToken:success.swap.sellToken},{payer:null}])
    await assert.rejects(pancakeReceiptText({...success,swap:{...success.swap,...change}},hash));
  for(const change of [{networkFee:'1'},{gasUsed:165117},{spent:'010000'},{received:'-1'},
    {received:String(1n<<256n)},{blockNumber:'0x64'},{blockHash:hash.slice(0,-2)}])
    await assert.rejects(pancakeReceiptText({...success,receipt:{...success.receipt,...change}},hash));
  const reverted={...success,status:'REVERTED',receipt:{...success.receipt,spent:'0',received:'0'}};
  assert.match(await pancakeReceiptText(reverted,hash),/兑换已回滚[\s\S]*网络费/);
});

test('Pancake rejects genesis, impossible gas and amount bounds even with recomputed fees',async()=>{
  const {receipt,swap}=success;
  for(const change of [{blockNumber:'0'},{effectiveGasPrice:'999999999'},{effectiveGasPrice:'3000000001'},
    {gasUsed:'21000'},{received:String(1n<<255n)}]){
    const r={...receipt,...change};
    r.networkFee=String(BigInt(r.gasUsed)*BigInt(r.effectiveGasPrice));
    await assert.rejects(pancakeReceiptText({...success,receipt:r},hash));
  }
  const atTip={...receipt,effectiveGasPrice:swap.maxPriorityFeePerGas};
  atTip.networkFee=String(BigInt(atTip.gasUsed)*BigInt(atTip.effectiveGasPrice));
  assert.match(await pancakeReceiptText({...success,receipt:atTip},hash),/执行成功/);
  for(const change of [{nonce:String((1n<<64n)-1n)},{gasLimit:'21000'},
    {maxFeePerGas:String(1n<<255n)},{inputLimit:String(1n<<255n)},{outputLimit:String(1n<<255n)},
    {payer:swap.sellToken},{recipient:swap.pool}]){
    await assert.rejects(pancakeReceiptText({...success,status:'PENDING',swap:{...swap,...change},receipt:null},hash));
  }
});
