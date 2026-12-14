// Archived Ethereum account and storage proofs only. No local funding
// overrides or live RPC calls are needed to check these four balances.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {gunzipSync} from 'node:zlib';
import {verifyEvmStorageProof} from '../src/evm-account-proof.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {routerBalanceKey} from '../src/evm-wallet.js';
import {v3WireHash} from '../src/keccak.js';

const base=new URL('../../integration/test/source/deployment-catalog/evidence/ethereum-historical-current-v2/current-v2-execution-public/',import.meta.url);
const read=async(name,digest)=>{
  const bytes=await readFile(new URL(name,base));
  assert.equal(createHash('sha256').update(bytes).digest('hex'),digest);
  return bytes;
};
const manifest=JSON.parse(await read('manifest.json','0f1bd2c9f01f7643092897a539d2499698bd4f4d9bc00d685156042ccec0a33a'));
const bundle=await read('responses.json.gz',manifest.bundle_sha256);
const extras=JSON.parse(await read('extra-proofs.json',manifest.execution_extras.sha256));
const decode=data=>JSON.parse(Buffer.from(data,'base64'));
const rows=JSON.parse(gunzipSync(bundle,{maxOutputLength:manifest.decoded_bytes})).records.map(row=>{
  const {method,params,response}=decode(decode(row.data).Payload.Data);
  return {method,params,result:decode(response).result};
});
const {hash,chain_key:chain,number_or_slot:height}=manifest.block;
assert.equal(height,26439090);
assert.equal(chain,'evm:1');
const header=rows.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]==='0x'+height.toString(16)).result;
assert.equal(header.hash,hash);
assert.equal(evmHeaderHash('0x1',header),hash);
const find=(method,match)=>{
  const row=rows.find(r=>r.method===method && match(...r.params));
  assert.deepEqual(row.params.at(-1),{blockHash:hash,requireCanonical:true});
  return row.result;
};
const {sellToken,buyToken,caller,recipient}=manifest.quote_request;
const pool=manifest.pool.id;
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
  assert.throws(()=>routerBalanceKey(chain,token,hash,owner));
  assert.throws(()=>routerBalanceKey(chain,pool,codeHash,owner));
  assert.throws(()=>routerBalanceKey('evm:31337',token,codeHash,owner));
}
console.log('Ethereum 26439090 DAI/WETH: 4 historical balances verified, 14 mismatches rejected.');
