// Also injected as an isolated Playwright init script. Only synthetic RLP
// scalars reach this provider. The captured state contains no signed bytes.
export function pancakeWalletProvider({prepared,wire,install=false}){
  if(install && prepared.unsignedTransaction && wire===undefined){
    // Build a dummy signature inside the isolated browser only.
    const payload=prepared.unsignedTransaction.slice(10)+'800101';
    wire='0x02f9'+(payload.length/2).toString(16).padStart(4,'0')+payload;
  }
  const rows=prepared.rpcObservations.filter(row=>!row.result?.rpcError);
  const anchor=rows.find(row=>row.method==='eth_getBlockByNumber' &&
    row.result.hash===prepared.snapshotRef.block.hash).result;
  const quantity=value=>'0x'+value.toString(16);
  const head={...anchor,number:quantity(BigInt(anchor.number)+1n),parentHash:anchor.hash,
    timestamp:quantity(BigInt(anchor.timestamp)+1n),gasLimit:'0x1c9c380',hash:'0x'+'cc'.repeat(32)};
  const listeners=new Map(),methods=[],signed=[],controls=[];
  const tx=prepared.transaction;
  const provider={
    head,methods,signed,controls,
    on(event,fn){
      if(!listeners.has(event)) listeners.set(event,new Set());
      listeners.get(event).add(fn);
    },
    removeListener(event,fn){listeners.get(event)?.delete(fn);},
    emit(event,value){for(const fn of listeners.get(event)??[]) fn(value);},
    async request({method,params=[]}){
      methods.push(method);
      const arg=params[0],tag=params.at(-1);
      switch(method){
        case 'eth_signTransaction':
          signed.push(structuredClone(arg));
          await provider.onPrompt?.();
          return wire;
        case 'eth_chainId':return '0x38';
        case 'eth_accounts':
        case 'eth_requestAccounts':return [tx.from];
        case 'eth_getBlockByNumber':
          if(tag!==false) throw Error('expected header');
          if(arg==='latest'||arg===head.number) return structuredClone(head);
          if(arg===anchor.number) return structuredClone(anchor);
          if(arg==='0x0') return structuredClone(rows.find(r=>r.method===method && r.params[0]===arg).result);
          throw Error('unexpected height');
        case 'eth_getTransactionCount':
          if(arg===tx.from && tag==='pending') return tx.nonce;
          break;
        case 'eth_getStorageAt':
          if(params.length!==3 || params[1]!=='0x10008') throw Error('unexpected storage slot');
          break;
        case 'eth_getCode':
        case 'eth_getBalance':
        case 'eth_call':break;
        default:throw Error('unexpected method');
      }
      if(!tag?.requireCanonical || !/^0x[0-9a-f]{64}$/.test(tag.blockHash))
        throw Error('missing canonical block reference');
      if(tag.blockHash!==head.hash){
        controls.push(method);
        throw Object.assign(Error('unknown block'),{code:-32000});
      }
      const row=rows.find(r=>r.method===method && r.params.at(-1)?.blockHash===anchor.hash &&
        (method==='eth_call'?arg.to===r.params[0].to && arg.from===r.params[0].from && arg.data===r.params[0].data:
          arg===r.params[0] && (method!=='eth_getStorageAt' || params[1]===r.params[1])));
      if(!row) throw Error('unexpected wallet state read');
      return row.result;
    }
  };
  if(install) window.ethereum=provider;
  else return provider;
}
