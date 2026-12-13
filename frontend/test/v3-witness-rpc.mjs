import {createHash} from 'node:crypto';

// The VM supplies the blocks and signed transaction. For no-receipt
// scenarios, stop before inclusion and simulate the pool observation and
// (only in the consumed case) a different transaction advancing the nonce.
// Each latest tag advances to the requested offset from that VM parent.
export function replayNode(sample,fixture,{lag=false,pending=false,observation='UNKNOWN',advances=[0],mutate}={}){
  const key=(method,params)=>JSON.stringify([method,params]);
  const replies=new Map(sample.records.map(r=>[key(r.method,r.params),r.result]));
  const code=new Map(fixture.accounts.map(a=>[a.address,a.code]));
  const blocks=sample.records.filter(r=>r.method==='eth_getBlockByNumber').map(r=>r.result);
  const receipt=replies.get(key('eth_getTransactionReceipt',[sample.hash]));
  const head=blocks.find(b=>b.hash===receipt.blockHash);
  const parent=blocks.find(b=>b.hash===head.parentHash);
  const branch=[parent];
  let cursor=0;
  if(pending){
    const quantity=n=>'0x'+n.toString(16);
    for(let i=1;i<=Math.max(...advances);i++){
      const prev=branch.at(-1);
      const next={...prev,number:quantity(BigInt(prev.number)+1n),parentHash:prev.hash,
        hash:'0x'+createHash('sha256').update(prev.hash).digest('hex'),
        timestamp:quantity(BigInt(prev.timestamp)+1n),transactions:[],gasUsed:'0x0'};
      branch.push(next);
      replies.set(key('eth_getBlockByNumber',[next.number,false]),next);
    }
  }
  const calls=[],unexpected=[];
  return {head,parent,branch,calls,unexpected,async request({method,params=[]}){
    const [arg,pin]=params;
    calls.push([method,arg,pin]);
    const onBranch=pin?.requireCanonical && branch.some(b=>b.hash===pin.blockHash);
    if(pin?.requireCanonical && !onBranch && !blocks.some(b=>b.hash===pin.blockHash))
      throw Object.assign(Error('unknown block'),{code:-32000});
    let value=replies.get(key(method,params));
    if(method==='eth_getBlockByNumber' && pin===false){
      if(arg==='latest')value=pending?branch[advances[Math.min(cursor++,advances.length-1)]]:head;
      if(arg==='finalized')value=lag||pending?parent:head;
    }
    if(method==='eth_getCode' && pin?.requireCanonical)value=code.get(arg);
    if(pending){
      if(method==='eth_getTransactionReceipt' && arg===sample.hash)value=null;
      if(method==='eth_getTransactionByHash' && arg===sample.hash && value)
        value=observation==='SEEN_PENDING'?{...value,blockHash:null,blockNumber:null,transactionIndex:null}:null;
      if(method==='eth_getTransactionCount' && onBranch){
        value=replies.get(key(method,[arg,{...pin,blockHash:parent.hash}]));
        if(observation==='NONCE_CONSUMED' && value!==undefined)value='0x'+(BigInt(value)+1n).toString(16);
      }
    }
    if(value===undefined){
      unexpected.push(method);
      throw Error('Unrecorded RPC '+method);
    }
    const result=structuredClone(value);
    return mutate?mutate(method,arg,result,pin):result;
  }};
}
