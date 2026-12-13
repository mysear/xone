// Only latest/finalized tags are supplied by the scenario. Heights, both
// competing inclusions, account state and receipt logs come from the VM.
export function replayNode(sample,fixture,{lag=false,pending=false,mutate}={}){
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
      if(arg==='latest')value=head;
      if(arg==='finalized')value=lag?parent:head;
    }
    if(method==='eth_getCode' && pin?.requireCanonical)value=code.get(arg);
    if(method==='eth_getTransactionReceipt' && pending && arg===sample.hash)value=null;
    if(value===undefined){
      unexpected.push(method);
      throw Error('Unrecorded RPC '+method);
    }
    const result=structuredClone(value);
    return mutate?mutate(method,arg,result):result;
  }};
}
