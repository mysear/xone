// Archived Ethereum account and storage proofs only. No local funding
// overrides or live RPC calls are needed to check these four balances.
import assert from 'node:assert/strict';
import {verifyEvmStorageProof} from '../src/evm-account-proof.js';
import {routerBalanceKey} from '../src/evm-wallet.js';
import {v3WireHash} from '../src/keccak.js';
import {header,chain,find,sellToken,buyToken,caller,recipient,pool,extras} from './router-token-archive.mjs';

for(const [token,owner,value] of [[sellToken,caller,100000000000n],[buyToken,recipient,0n]]){
  const codeHash=v3WireHash(find('eth_getCode',address=>address===token));
  const poolBalance=BigInt(find('eth_call',call=>call.to===token && call.data==='0x70a08231'+pool.slice(2).padStart(64,'0')));
  const poolProof=find('eth_getProof',(address,keys)=>address===token && keys.length===1);
  const userProof=extras.find(row=>row.address===token);
  for(const [address,amount,proof] of [[pool,poolBalance,poolProof],[owner,value,userProof]]){
    const key=routerBalanceKey(chain,token,codeHash,address);
    const check=(slot,balance)=>verifyEvmStorageProof(header.stateRoot,token,proof,codeHash,new Map([[slot,balance]]));
    assert.equal(check(key,amount),true);
    assert.throws(()=>check(key,amount+1n));
    assert.throws(()=>check(routerBalanceKey(chain,token,codeHash,token),amount));
  }
  assert.throws(()=>routerBalanceKey(chain,token,header.hash,owner));
  assert.throws(()=>routerBalanceKey(chain,pool,codeHash,owner));
  assert.throws(()=>routerBalanceKey('evm:31337',token,codeHash,owner));
}
console.log('Ethereum 26439090 DAI/WETH: 4 historical balances verified, 14 mismatches rejected.');
