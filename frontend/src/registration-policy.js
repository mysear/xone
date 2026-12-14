// Only deployments reviewed for the specified chain and adapter may submit.
const approved=[];

export function evmBroadcastAllowed(result,quote){
  const chainKey=quote?.chainKey,adapter=result?.executionAdapterVersion;
  const tx=result?.transaction,executor=result?.binding?.executor;
  if(!approved.length || !tx || !executor || !quote?.quoteId || result.quoteId!==quote.quoteId ||
      tx.chain_key!==chainKey || result.deploymentVerified!==true || tx.to!==executor.target ||
      !/^0x[0-9a-f]{40}$/.test(tx.to) || !/^[0-9a-f]{64}$/.test(executor.code_sha256)) return false;
  const adapters=chainKey==='evm:8453'?['xone-base-slipstream/1','xone-base-v3-split/1']:
    chainKey==='evm:43114'?['xone-lfj-single/1','xone-lfj-v3/1']:[];
  return adapters.includes(adapter) && approved.some(entry=>entry.chainKey===chainKey &&
    entry.adapterVersion===adapter && entry.target===tx.to && entry.codeSha256===executor.code_sha256);
}
