// The VM supplies the blocks and signed transaction. For no-receipt
// scenarios, stop before inclusion and simulate the pool observation and
// (only in the consumed case) a different transaction advancing the nonce.
export function replayNode(sample,fixture,{lag=false,pending=false,observation='UNKNOWN',mutate}={}){
  const key=(method,params)=>JSON.stringify([method,params]);
  const replies=new Map(sample.records.map(r=>[key(r.method,r.params),r.result]));
  const code=new Map(fixture.accounts.map(a=>[a.address,a.code]));
  const blocks=sample.records.filter(r=>r.method==='eth_getBlockByNumber').map(r=>r.result);
  const receipt=replies.get(key('eth_getTransactionReceipt',[sample.hash]));
  const head=blocks.find(b=>b.hash===receipt.blockHash);
  const parent=blocks.find(b=>b.hash===head.parentHash);
  const calls=[],unexpected=[];
  return {head,parent,calls,unexpected,async request({method,params=[]}){
    const [arg,pin]=params;
    calls.push([method,arg]);
    if(pin?.requireCanonical && !blocks.some(b=>b.hash===pin.blockHash))
      throw Object.assign(Error('unknown block'),{code:-32000});
    let value=replies.get(key(method,params));
    if(method==='eth_getBlockByNumber' && pin===false){
      if(arg==='latest')value=pending?parent:head;
      if(arg==='finalized')value=lag||pending?parent:head;
    }
    if(method==='eth_getCode' && pin?.requireCanonical)value=code.get(arg);
    if(pending){
      if(method==='eth_getTransactionReceipt' && arg===sample.hash)value=null;
      if(method==='eth_getTransactionByHash' && arg===sample.hash && value)
        value=observation==='SEEN_PENDING'?{...value,blockHash:null,blockNumber:null,transactionIndex:null}:null;
      if(method==='eth_getTransactionCount' && pin?.blockHash===parent.hash && value!==undefined &&
          observation==='NONCE_CONSUMED')value='0x'+(BigInt(value)+1n).toString(16);
    }
    if(value===undefined){
      unexpected.push(method);
      throw Error('Unrecorded RPC '+method);
    }
    const result=structuredClone(value);
    return mutate?mutate(method,arg,result):result;
  }};
}
