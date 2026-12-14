// Reviewed at deployment. Never take this list from the Router, URL or storage.
const approved=[];

export function directV2BroadcastAllowed(p,q,chain){
  if(!approved.length || !p?.ready || p.executionAdapterVersion!=='direct-v2/1' ||
      !q?.chainKey || q.chainKey!==chain?.chainKey || p.quoteId!==q.quoteId ||
      p.executor?.chain_key!==q.chainKey || p.transaction?.to!==p.executor?.target ||
      !Array.isArray(chain.pools)) return false;
  const matching=chain.pools.filter(pool=>pool?.poolId===p.poolId);
  const executor=matching[0]?.execution?.directV2Router?.executor;
  return matching.length===1 && executor?.chain_key===q.chainKey &&
    executor.target===p.executor.target && executor.code_sha256===p.executor.code_sha256 &&
    approved.some(({chainKey,target,codeSha256})=>chainKey===q.chainKey &&
      /^0x[0-9a-f]{40}$/.test(target) && target===executor.target &&
      /^[0-9a-f]{64}$/.test(codeSha256) && codeSha256===executor.code_sha256);
}
