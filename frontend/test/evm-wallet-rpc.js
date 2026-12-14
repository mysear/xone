import {isDeepStrictEqual} from 'node:util';
import {readFileSync} from 'node:fs';
import {gunzipSync} from 'node:zlib';
import {baseWalletReads} from './evm-base-wallet-rpc.js';

export const fixtureRuntime='0x60006000f3';
const quantity=value=>'0x'+BigInt(value).toString(16);
const word=value=>BigInt(value).toString(16).padStart(64,'0');

const usdc='0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e';
const usdt='0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7';
const archive=new Map();
function tokenCode(mixed){
  if(archive.has(mixed))return archive.get(mixed);
  const gzip=path=>JSON.parse(gunzipSync(readFileSync(path)).toString());
  const dir=new URL('../../chain-parser-go/test/fixtures/native-contract-storage/testdata/',import.meta.url);
  const code=new Map();
  const records=gzip(new URL('avalanche-99661976'+(mixed?'-window-state':'')+'.json.gz',dir));
  for(const [key,record] of Object.entries(records)){
    if(key.endsWith('-eth_getCode'))code.set(key.split('-')[0],JSON.parse(record.response).result);
  }
  // Match the historical BTC.b/USDC and USDC implementation in the Rust
  // mixed route. Ordinary WAVAX/USDC tests only need the tracked fixture.
  if(mixed){
    const rpc=gzip(process.env.XONE_AVALANCHE_RPC);
    const header=rpc['["eth_getBlockByNumber",["0x1f1b426",false]]'];
    for(const [key,value] of Object.entries(rpc)){
      if(!key.startsWith('["eth_getCode",'))continue;
      const [address,pin]=JSON.parse(key)[1];
      if(pin.blockHash===header.hash)code.set(address,value);
    }
  }
  archive.set(mixed,code);
  return code;
}

function lfjReads(reads,result,buyToken,anchor,latest,pin){
  const {from}=result.transaction;
  const {latest:router}=result.lfjSimulation;
  const snapshot=result.snapshotRef.block;
  const genesis={number:'0x0',hash:'0x31ced5b9beb7f8782b014660da0cb18cc409f121f408186886e1ca3e8eeca96b'};
  const time=BigInt(snapshot.timestamp_ms)/1000n;
  Object.assign(anchor,{parentHash:snapshot.parent_hash,stateRoot:'0x'+'aa'.repeat(32),
    timestamp:quantity(time),timestampMilliseconds:quantity(snapshot.timestamp_ms),gasLimit:latest.gasLimit,
    baseFeePerGas:latest.baseFeePerGas});
  const observed=router.isSnapshot?anchor:{...anchor,number:quantity(router.number),hash:router.hash,
    parentHash:router.number===snapshot.number_or_slot+1?anchor.hash:'0x'+'f2'.repeat(32),
    stateRoot:'0x'+'bb'.repeat(32),timestamp:quantity(time+2n),timestampMilliseconds:quantity((time+2n)*1000n)};
  if(BigInt(latest.timestamp)<BigInt(observed.timestamp))latest.timestamp=observed.timestamp;
  Object.assign(latest,{parentHash:observed.hash,stateRoot:'0x'+'f1'.repeat(32),
    timestampMilliseconds:quantity(BigInt(latest.timestamp)*1000n+999n)});
  reads[9].result=structuredClone(latest);
  const block=(result,tag=result.number)=>({method:'eth_getBlockByNumber',params:[tag,false],result});
  // The signer reads both anchors even when their heights coincide.
  reads.push(block(genesis),block(observed),block(genesis),block(anchor),block(observed),block(latest,'latest'),
    {method:'eth_getTransactionCount',params:[from,'pending'],result:quantity(result.lfjFees.nonce)});
  const mixed=result.executionAdapterVersion==='xone-lfj-v3/1';
  const code=tokenCode(mixed);
  for(const at of [pin,{blockHash:observed.hash,requireCanonical:true}]){
    const runtime=address=>reads.push({method:'eth_getCode',params:[address,at],result:code.get(address)});
    reads.push({method:'eth_getCode',params:[from,at],result:'0x'});
    for(const token of [result.binding.allowance.token,buyToken,...(mixed?[usdc]:[])]){
      runtime(token);
      if(token!==usdc && token!==usdt)continue;
      const slot=token===usdc?'0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3':
        '0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc';
      const implementation=token===usdt?'0xba2a995bd4ab9e605454ccef88169352cd5f75a6':
        mixed?'0xa3fa3d254bf6af295b5b22cc6730b04144314890':'0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6';
      reads.push({method:'eth_getStorageAt',params:[token,slot,at],result:'0x'+word(implementation)});
      runtime(implementation);
    }
  }
}

// Read-only EIP-1193 responses, independent of the wallet implementation.
// The head advances beyond both the quote and any LFJ Router recheck.
export function walletReads(result,runtime=fixtureRuntime,nowMs=Date.now(),buyToken,nativeBalance){
  const {from,to,data,chain_key:chain}=result.transaction;
  const block=result.snapshotRef.block;
  const base=chain==='evm:8453';
  const estimate=base?result.opFees.estimate:result.lfjFees;
  const simulation=base?result.baseSimulation:result.lfjSimulation;
  const height=BigInt(block.number_or_slot);
  const observed=base?height:BigInt(simulation.latest.number);
  const hash='0x'+'a5'.repeat(32);
  const latest={number:quantity(observed+1n),hash,gasLimit:'0x1c9c380',baseFeePerGas:'0x1',
    timestamp:quantity(Math.max(Math.floor(nowMs/1000)-2,Math.floor(Number(block.timestamp_ms??0)/1000)))};
  const anchor={number:quantity(height),hash:block.hash};
  const pin={blockHash:hash,requireCanonical:true};
  const nonce=quantity(estimate.nonce);
  const tx={type:'0x2',chainId:quantity(chain.slice(4)),from,to,data,value:'0x0',accessList:[],nonce,
    gas:quantity(estimate.gasLimit),maxFeePerGas:quantity(estimate.maxFeePerGas),
    maxPriorityFeePerGas:quantity(estimate.maxPriorityFeePerGas)};
  const amounts=[simulation.spent,simulation.received];
  if(result.executionAdapterVersion==='xone-lfj-v3/1') amounts.push(simulation.intermediateSurplus);
  const balance=base?(nativeBalance??estimate.nativeBalance):result.callerNativeBalance;
  const {allowance,max_input}=result.binding;
  const tokenRead=data=>({method:'eth_call',params:[{from,to:allowance.token,data},pin],result:'0x'+word(max_input)});
  const reads=[
    {method:'eth_getBlockByNumber',params:[anchor.number,false],result:anchor},
    {method:'eth_getBlockByNumber',params:['latest',false],result:latest},
    {method:'eth_getCode',params:[to,pin],result:runtime},
    {method:'eth_getTransactionCount',params:[from,pin],result:nonce},
    {method:'eth_getTransactionCount',params:[from,'pending'],result:nonce},
    {method:'eth_getBalance',params:[from,pin],result:quantity(balance)},
    {method:'eth_call',params:[tx,pin],result:'0x'+amounts.map(word).join('')},
    tokenRead('0x70a08231'+word(from)),
    tokenRead('0xdd62ed3e'+word(from)+word(to)),
    {method:'eth_getBlockByNumber',params:[latest.number,false],result:structuredClone(latest)}
  ];
  if(base)baseWalletReads(reads,result,buyToken,anchor,latest,pin,runtime,nonce,balance);
  else lfjReads(reads,result,buyToken??usdc,anchor,latest,pin);
  // Pin controls differ from the valid hash only in its low bit.
  for(const {method,params} of reads.filter(r=>r.params.at(-1)?.requireCanonical)){
    const hash=params.at(-1).blockHash;
    const unknown={blockHash:hash.slice(0,-1)+(parseInt(hash.at(-1),16)^1).toString(16),requireCanonical:true};
    reads.push({method,params:[...params.slice(0,-1),unknown],error:{code:-32000,message:'unknown block'}});
  }
  return reads;
}

export function walletRead(reads,method,params){
  const read=reads.find(entry=>entry.method===method && isDeepStrictEqual(entry.params,params));
  if(!read) throw new Error('Unexpected wallet RPC parameters');
  if(read.error) throw read.error;
  return read.result;
}
