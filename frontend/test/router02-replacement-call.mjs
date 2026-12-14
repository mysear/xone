import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {findReplacementCall} from '../src/direct-v2-replacement.js';
import {keccak256} from '../src/keccak.js';
import {rebuild} from './router02-settle-vm.mjs';

const ganache=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ganache');
const corpus=new URL('../../dex-router/test/contracts/v2-path-execution.json',import.meta.url);
const {cases}=JSON.parse(await readFile(corpus,'utf8'));
const {fixture,transaction:{from,to,data,value},transaction_context:c}=cases.find(row=>row.id==='EXACT_IN-1-false');
const hex=n=>'0x'+BigInt(n).toString(16);
const original={from,to,data,value:hex(value),chainId:hex(c.chain_id),nonce:hex(c.nonce),gas:hex(c.gas_limit),
  type:'0x2',maxFeePerGas:hex(c.gas_price),maxPriorityFeePerGas:'0x1'};
const vm=ganache.provider({logging:{quiet:true},wallet:{deterministic:true,totalAccounts:1},
  chain:{chainId:c.chain_id,networkId:c.chain_id,hardfork:'shanghai',time:new Date((fixture.state_anchor.timestamp-3600)*1000)},
  miner:{timestampIncrement:1,instamine:'eager'}});
const rpc=(method,...params)=>vm.request({method,params});
try{
  await rebuild(rpc,fixture.accounts);
  await rpc('evm_mine',fixture.state_anchor.timestamp);
  const hash=keccak256(await rpc('eth_signTransaction',original));
  const fee={maxFeePerGas:hex(3000000000)};
  for(const [name,overrides,repriced] of [
    ['fee cap',fee,true],
    ['priority fee',{maxPriorityFeePerGas:hex(1000000000)},true],
    ['fee cap and gas limit',{...fee,gas:hex(c.gas_limit+1)},false],
    ['fee cap and access list',{...fee,accessList:[{address:to,storageKeys:[]}]},false]
  ]){
    const snapshot=await rpc('evm_snapshot');
    try{
      const signed=await rpc('eth_signTransaction',{...original,...overrides});
      const other=await rpc('eth_sendRawTransaction',signed);
      const header=await rpc('eth_getBlockByNumber','latest',false);
      const receipt=await rpc('eth_getTransactionReceipt',other);
      assert.equal(receipt.status,'0x1',name);
      const provider={request(req){
        if(req.method!=='eth_getBlockReceipts')return vm.request(req);
        assert.deepEqual(req.params,[header.hash]);
        return [receipt];
      }};
      const match=await findReplacementCall(provider,header,original,hash,()=>{},original);
      assert.equal(match.reference.transactionHash,other,name);
      assert.equal(match.input,data,name);
      assert.equal(match.repriced,repriced,name);
    }finally{
      assert(await rpc('evm_revert',snapshot));
    }
  }
  console.log('Router02 signed replacements: fee cap, priority fee, gas limit and access list passed');
}finally{await vm.disconnect();}
