import assert from 'node:assert/strict';
import {readFile,readdir} from 'node:fs/promises';
import {join} from 'node:path';
import {parseQuoteResponse} from '../src/model.js';

export async function lfjSamples(){
  const dir=process.env.XONE_LFJ_PREFLIGHT_DIR;
  const files=(await readdir(dir)).filter(name=>/^(single|mixed)-\d+\.json$/.test(name)).sort();
  return Promise.all(files.map(async name=>parseQuoteResponse(await readFile(join(dir,name),'utf8'))));
}

const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const usdc='0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e';
const usdt='0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7';

export function lfjApprovalFixture(sample){
  const {build,options,quote,header,head,code,implementation,genesis}=sample;
  const chain=options.chains.find(c=>c.chainKey==='evm:43114');
  const {owner,token,spender,requiredInput,observedAllowance}=build.callerApproval;
  const provider={calls:[],approvals:[],latest:head,request:async({method,params=[]})=>{
    provider.calls.push(method);
    const [arg,second]=params;
    if(method==='eth_chainId')return '0xa86a';
    if(method==='eth_accounts' || method==='eth_requestAccounts')return [owner];
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0')return {number:arg,hash:genesis};
      if(arg==='latest' || arg===provider.latest.number)return provider.latest;
      if(arg===head.number)return head;
      assert.equal(arg,header.number);
      return header;
    }
    if(method==='eth_getTransactionCount' && second==='pending')return provider.pending??'0x3';
    assert.equal(params.at(-1).requireCanonical,true);
    if(![provider.latest.hash,head.hash].includes(params.at(-1).blockHash) && !provider.ignorePin)
      throw Object.assign(Error('unknown block'),{code:-32000});
    if(method==='eth_getCode')return provider.badCode===arg?'0x00':arg===owner?'0x':code[arg];
    if(method==='eth_getTransactionCount' || method==='eth_getBalance'){
      assert.equal(arg,owner);
      return method==='eth_getBalance'?quantity(build.callerNativeBalance):'0x3';
    }
    if(method==='eth_getStorageAt'){
      assert([usdc,usdt].includes(arg));
      assert.equal(second,arg===usdc?'0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3':
        '0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc');
      return '0x'+word(provider.badProxy===arg?0:arg===usdc?implementation:'0xba2a995bd4ab9e605454ccef88169352cd5f75a6');
    }
    assert.equal(method,'eth_call');
    assert.equal(arg.from,owner);
    assert.equal(arg.to,token);
    if(arg.data==='0x70a08231'+word(owner))return '0x'+word(build.callerBalance.observedBalance);
    if(arg.data==='0xdd62ed3e'+word(owner)+word(spender))
      return '0x'+word(provider.changed?BigInt(observedAllowance)+1n:observedAllowance);
    assert.equal(arg.data,'0x095ea7b3'+word(spender)+word(observedAllowance==='0'?requiredInput:0));
    assert.equal(arg.value,'0x0');
    provider.approvals.push(params.at(-1).blockHash);
    return '0x'+word(provider.denied?0:1);
  }};
  return {...sample,provider,chain,now:quote.validity.expiresAtMs-4000};
}
