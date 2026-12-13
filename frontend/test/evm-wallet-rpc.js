import {isDeepStrictEqual} from 'node:util';

export const fixtureRuntime='0x60006000f3';
const quantity=value=>'0x'+BigInt(value).toString(16);
const word=value=>BigInt(value).toString(16).padStart(64,'0');

// Read-only EIP-1193 responses, independent of the wallet implementation.
// The head advances beyond both the quote and any LFJ Router recheck.
export function walletReads(result,runtime=fixtureRuntime,nowMs=Date.now()){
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
  const balance=base?estimate.nativeBalance:result.callerNativeBalance;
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
  if(observed>height){
    const number=quantity(observed);
    reads.push({method:'eth_getBlockByNumber',params:[number,false],result:{number,hash:simulation.blockHash}});
  }
  // Pin controls differ from the valid hash only in its low bit.
  const unknown={blockHash:'0x'+'a5'.repeat(31)+'a4',requireCanonical:true};
  for(const {method,params} of reads.filter(r=>r.params[1]===pin)){
    reads.push({method,params:[params[0],unknown],error:{code:-32000,message:'unknown block'}});
  }
  return reads;
}

export function walletRead(reads,method,params){
  const read=reads.find(entry=>entry.method===method && isDeepStrictEqual(entry.params,params));
  if(!read) throw new Error('Unexpected wallet RPC parameters');
  if(read.error) throw read.error;
  return read.result;
}
