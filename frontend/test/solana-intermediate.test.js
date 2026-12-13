import assert from 'node:assert/strict';
import test from 'node:test';
import {receiptUpdateMatches,solanaIntermediatePlan,trackedReceiptMatches} from '../src/model.js';

const key=n=>'1'.repeat(31)+n;
const address=key(2), mint=key(3),signature='1'.repeat(64),chainKey='solana:localnet';
const leg={destinationTokenAccount:address,buyToken:mint};
const prep={operation:'SOLANA_CLASSIC_ATOMIC_ROUTE',routeLegs:[leg,{},leg,{}],
  routePathEnds:[2,4],routeAtaCreations:[{address}]};
const plan=solanaIntermediatePlan(prep);
const row={address,mint,creditedTokenAmount:'7',rentDepositNative:'3'};
const settlement={verified:true,actualInput:'20',actualOutput:'4',feeLamports:'5000',
  actualPersistentRentLamports:'3',intermediateAccounts:[row]};
const pending={chainKey,signature,quoteId:'q',recipient:key(4),sellToken:key(5),buyToken:key(6),
  state:'SUBMITTED',createdAtMs:1,updatedAtMs:1,signed:true,sendAttempted:true,productionReady:false};
const receipt={...pending,state:'FINALIZED',settlement};

test('aggregate repeated caller ATAs but skip path ends and vault-only Orca transfers',()=>{
  assert.deepEqual(plan,[{address,mint,created:true}]);
  assert.deepEqual(solanaIntermediatePlan({...prep,routePathEnds:[1,2,3,4]}),[]);
  assert.deepEqual(solanaIntermediatePlan({...prep,routeLegs:[{orcaTwoHop:'FIRST'},{}],routePathEnds:[2]}),[]);
  assert.throws(()=>solanaIntermediatePlan({...prep,sourceTokenAccount:address}));
  assert.throws(()=>solanaIntermediatePlan({...prep,routeLegs:[leg,{},{...leg,buyToken:key(7)},{}]}));
});

test('validate intermediate deltas and rent separately, keeping the submitted plan across pending receipts',()=>{
  const update=rows=>receiptUpdateMatches(pending,{...receipt,settlement:{...settlement,intermediateAccounts:rows}},plan);
  assert(update([row]));
  assert(update([{...row,rentDepositNative:'0',creditedTokenAmount:'18446744073709551615'}]));
  assert(!receiptUpdateMatches(pending,receipt,[]));
  assert(!receiptUpdateMatches(pending,receipt,solanaIntermediatePlan({...prep,routeAtaCreations:[]})));
  const legacy=structuredClone(receipt);
  delete legacy.settlement.intermediateAccounts;
  assert(receiptUpdateMatches(pending,legacy));
  assert(!receiptUpdateMatches(pending,legacy,plan));
  for(const change of [{mint:key(7)},{address:key(8)}]) assert(!update([{...row,...change}]));
  for(const rows of [null,[],[null],[row,row],[{...row,address:'bad'}],[{...row,mint:'bad'}],
      [{...row,creditedTokenAmount:'18446744073709551616'}],[{...row,creditedTokenAmount:'-1'}],
      [{...row,rentDepositNative:'03'}],[{...row,rentDepositNative:'4'}],[row,{...row,address:key(8)}]])
    assert(!trackedReceiptMatches({...receipt,settlement:{...settlement,intermediateAccounts:rows}},chainKey));
});
