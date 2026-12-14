import {evmPreparationPools,routerBalanceProofRequired,routerBalanceSlot} from './model.js?v=direct-v2-allowance';

// Static deployment approvals only. RPC data must never grant permission.
const approved=[];

export function router02BroadcastAllowed(p,q,chain){
  const executor=p?.binding?.executor;
  if(!approved.length || p?.ready!==true || p.executionAdapterVersion!=='uniswap-v2-router02/1.1.0-beta.0' ||
      executor?.adapter_version!==p.executionAdapterVersion || p.transaction?.to!==executor.target ||
      p.quoteId!==q?.quoteId || p.binding.plan?.context?.chain_key!==q?.chainKey ||
      !Array.isArray(chain?.pools)) return false;
  const pools=evmPreparationPools(q,chain);
  if(routerBalanceProofRequired(q.chainKey)){
    const {sellToken,buyToken}=q.executionBinding??{};
    const context=p.binding.plan.context;
    if(!pools.length || sellToken===buyToken || sellToken!==context.sell_token || buyToken!==context.buy_token) return false;
    for(const [token,pool] of [[sellToken,pools[0]],[buyToken,pools.at(-1)]]){
      const digest=pool.execution.evmRouter?.tokenCodeSha256?.[token];
      if(![pool.token0,pool.token1].includes(token) || !/^[0-9a-f]{64}$/.test(digest) ||
          routerBalanceSlot(q.chainKey,token,digest)===undefined) return false;
    }
  }
  return pools.length>0 && pools.every(pool=>{
    const configured=pool.execution.evmRouter?.executor;
    return configured?.adapter_version===executor.adapter_version && configured.target===executor.target &&
      configured.code_sha256===executor.code_sha256 &&
      chain.pools.filter(candidate=>candidate.poolId===pool.poolId).length===1;
  }) && approved.some(({chainKey,target,codeSha256})=>chainKey===q.chainKey &&
    /^0x[0-9a-f]{40}$/.test(target) && target===executor.target &&
    /^[0-9a-f]{64}$/.test(codeSha256) && codeSha256===executor.code_sha256);
}
