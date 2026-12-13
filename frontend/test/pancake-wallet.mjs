// Run against a sanitized pancake_prepared_signed_vm export.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import {connectPancakeWallet,signPancakeTransaction} from '../src/evm-wallet.js';
import {keccak256} from '../src/keccak.js';
import {parseQuoteResponse} from '../src/model.js';
import {pancakeWalletProvider} from './pancake-wallet-rpc.js';
import {pancakeTestSignature} from './pancake-test-signer.mjs';

const directory=process.env.XONE_PANCAKE_PREP_DIR;
assert(directory,'XONE_PANCAKE_PREP_DIR is required');
const now=Date.now,timeout=globalThis.setTimeout;
let passed=0,rejected=0;
try{
  for(const kind of ['in','out']) for(const direction of ['forward','reverse']){
    const file=resolve(directory,'pancake-'+kind+'-'+direction+'-ready.json');
    const {prepared,quote,chain,request:fields,fees}=parseQuoteResponse(await readFile(file,'utf8'));
    const build={prepared,quote,chain,fields,fees};
    Date.now=()=>quote.validity.expiresAtMs-2500;
    const wire=await pancakeTestSignature(prepared);
    const foreign=await pancakeTestSignature(prepared,true);
    const tx=prepared.transaction;
    function make(){
      const provider=pancakeWalletProvider({prepared,wire});
      return {provider,sign:(current=()=>true)=>signPancakeTransaction(provider,build,current)};
    }
    const {provider,sign}=make();
    assert.deepEqual(await connectPancakeWallet(provider),{account:tx.from,chainKey:'evm:56'});
    const success=await sign();
    assert(success.signedTransaction===wire && success.transactionHash===keccak256(wire));
    assert.equal(success.blockHash,provider.head.hash);
    assert.equal(success.blockNumber,String(BigInt(provider.head.number)));
    assert.deepEqual(provider.signed,[tx]);
    assert.equal(provider.methods.filter(m=>m==='eth_requestAccounts').length,1);
    const prompt=provider.methods.indexOf('eth_signTransaction');
    for(const phase of [provider.methods.slice(0,prompt),provider.methods.slice(prompt+1)]){
      for(const method of provider.controls) assert(phase.includes(method),method);
    }
    assert.deepEqual(new Set(provider.controls),new Set(['eth_call','eth_getBalance','eth_getCode','eth_getTransactionCount','eth_getStorageAt']));
    assert(!provider.methods.some(m=>m.startsWith('eth_send')));
    passed++;

    // Replace a response only when the expected method and field were read.
    async function reject(label,match,replace,signs=0){
      const {provider,sign}=make(),read=provider.request.bind(provider);
      let changed=0;
      provider.request=async req=>{
        if(match(req,provider)){
          changed++;
          return replace(req,provider,read);
        }
        return read(req);
      };
      await assert.rejects(sign(),e=>!e.message.includes(wire),label);
      assert(changed>0,label);
      assert.equal(provider.signed.length,signs,label);
      assert(!provider.methods.some(m=>m.startsWith('eth_send')));
      rejected++;
    }
    const on=method=>r=>r.method===method;
    const pinned=method=>(r,p)=>r.method===method && r.params.at(-1)?.blockHash===p.head.hash;
    const zero='0x'+'0'.repeat(64);
    await reject('network',on('eth_chainId'),()=> '0x1');
    await reject('account',on('eth_accounts'),()=>[]);
    await reject('genesis',r=>r.method==='eth_getBlockByNumber' && r.params[0]==='0x0',()=>({number:'0x0',hash:zero}));
    await reject('head fork',(r,p)=>r.method==='eth_getBlockByNumber' && r.params[0]===p.head.number,
      (_,p)=>({...p.head,hash:zero}));
    const latest=r=>r.method==='eth_getBlockByNumber' && r.params[0]==='latest';
    for(const key of ['parentHash','stateRoot']){
      await reject('invalid head '+key,latest,(_,p)=>({...p.head,[key]:zero}));
    }
    const anchor=prepared.rpcObservations.find(r=>r.result?.hash===prepared.snapshotRef.block.hash).result;
    await reject('same-height state conflict',latest,(_,p)=>({...anchor,gasLimit:p.head.gasLimit,stateRoot:'0x'+'ab'.repeat(32)}));
    await reject('pending nonce',r=>r.method==='eth_getTransactionCount' && r.params[1]==='pending',()=> '0x9');
    await reject('state nonce',pinned('eth_getTransactionCount'),()=> '0x9');
    await reject('native balance',pinned('eth_getBalance'),()=> '0x0');
    for(const addr of [tx.to,prepared.binding.executor.factory,chain.pools[0].poolId,fields.sellToken,fields.buyToken,tx.from]){
      await reject('runtime '+addr,(r,p)=>pinned('eth_getCode')(r,p) && r.params[0]===addr,()=> '0x01');
    }
    for(const data of ['0x70a08231','0xdd62ed3e',tx.data]){
      await reject('call '+data.slice(0,10),(r,p)=>pinned('eth_call')(r,p) && r.params[0].data.startsWith(data),()=>zero);
    }
    // Keep the prepared anchor unchanged. Detect activation even if both
    // reads agree, and independently reject each inconsistent source.
    const getter=(r,p)=>pinned('eth_call')(r,p) && r.params[0].data==='0x540d4918';
    const slot=pinned('eth_getStorageAt');
    const active='0x'+'0'.repeat(63)+'1';
    await reject('latest LM active',(r,p)=>getter(r,p)||slot(r,p),()=>active);
    for(const [name,match] of [['lmPool',getter],['LM slot',slot]]){
      await reject(name+' changed',match,()=>active);
      await reject(name+' truncated',match,()=> '0x00');
    }
    const factory=prepared.rpcObservations.filter(r=>r.method==='eth_call' &&
      r.params[0].to===prepared.binding.executor.factory && r.params[0].data.startsWith('0x1698ee82'));
    assert.equal(new Set(factory.map(row=>row.params[0].data)).size,2);
    for(const row of factory){
      await reject('factory pair changed',(r,p)=>pinned('eth_call')(r,p) &&
        r.params[0].data===row.params[0].data,()=>active);
    }
    for(const method of new Set(provider.controls)){
      await reject('ignored block '+method,(r,p)=>r.method===method && r.params.at(-1)?.blockHash &&
        r.params.at(-1).blockHash!==p.head.hash,()=>zero);
    }
    await reject('rejection',on('eth_signTransaction'),()=>{throw Error(wire);});
    await reject('wrong payer',on('eth_signTransaction'),()=>foreign);
    await reject('altered payload',on('eth_signTransaction'),()=>wire.replace(tx.data.slice(2),'ff'+tx.data.slice(4)));
    await reject('wrong hash',on('eth_signTransaction'),()=>({raw:wire,hash:zero}));
    await reject('network changed',(r,p)=>r.method==='eth_chainId' && p.signed.length===1,()=> '0x1',1);
    await reject('account changed',(r,p)=>r.method==='eth_accounts' && p.signed.length===1,()=>[],1);
    const after=match=>(r,p)=>p.signed.length===1 && match(r,p);
    await reject('head switched after prompt',after(latest),(_,p)=>({...p.head,hash:'0x'+'ab'.repeat(32)}),1);
    await reject('pending nonce after prompt',after(r=>r.method==='eth_getTransactionCount' && r.params[1]==='pending'),
      ()=> '0x'+(BigInt(tx.nonce)+1n).toString(16),1);
    await reject('native balance after prompt',after(pinned('eth_getBalance')),()=> '0x0',1);
    await reject('LM activation after prompt',after((r,p)=>getter(r,p)||slot(r,p)),()=>active,1);
    for(const data of ['0x70a08231','0xdd62ed3e',tx.data]){
      await reject('call after prompt '+data.slice(0,10),
        after((r,p)=>pinned('eth_call')(r,p) && r.params[0].data.startsWith(data)),()=>zero,1);
    }
    const late=make();
    late.provider.onPrompt=()=>{Date.now=()=>quote.validity.expiresAtMs;};
    await assert.rejects(late.sign(),e=>!e.message.includes(wire));
    assert.equal(late.provider.signed.length,1);
    rejected++;
    Date.now=()=>quote.validity.expiresAtMs-2500;
    const stale=make();
    await assert.rejects(stale.sign(()=>false));
    assert.equal(stale.provider.signed.length,0);
    const expired=make();
    Date.now=()=>quote.validity.expiresAtMs;
    await assert.rejects(expired.sign());
    assert.equal(expired.provider.signed.length,0);
    rejected+=2;
    Date.now=()=>quote.validity.expiresAtMs-2500;
    // Fire the preflight watchdog only after the asynchronous template checks.
    let watchdog;
    globalThis.setTimeout=fn=>{watchdog=fn;};
    try{
      await reject('timeout',on('eth_getBlockByNumber'),()=>{watchdog();return new Promise(()=>{});});
    }finally{globalThis.setTimeout=timeout;}
  }
}finally{Date.now=now;}
console.log(JSON.stringify({passed,rejected}));
