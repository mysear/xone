import {evmPreparationPools} from './model.js?v=v3-chain-scope';

// Only reviewed deployments in this file may enable wallet submission.
const approved=[];

export function pancakeBroadcastAllowed(p,q,chain){
  const executor=p?.binding?.executor;
  if(!approved.length || !executor || p.ready!==true || q?.chainKey!=='evm:56' ||
      p.binding.context?.chain_key!==q.chainKey || p.quoteId!==q.quoteId ||
      p.transaction?.chainId!=='0x38' || p.transaction.to!==executor.target ||
      p.executionAdapterVersion!=='pancake-v3/bsc-official-swap-router-single-1' ||
      executor.adapter_version!==p.executionAdapterVersion || !Array.isArray(chain?.pools)) return false;
  const pools=evmPreparationPools(q,chain);
  if(pools?.length!==1 || pools[0]?.protocol!=='pancake-v3') return false;
  const pool=pools[0],meta=pool.execution?.evmRouter,configured=meta?.executor;
  return !!configured && chain.pools.filter(candidate=>candidate.poolId===pool.poolId).length===1 &&
    /^[0-9a-f]{64}$/.test(meta.pancakePoolHash) && p.binding.pool_state_hash===meta.pancakePoolHash &&
    /^[0-9a-f]{64}$/.test(meta.pancakePoolCodeSha256) &&
    /^0x[0-9a-f]{40}$/.test(executor.factory) && /^[0-9a-f]{64}$/.test(executor.factory_code_sha256) &&
    ['adapter_version','target','code_sha256','factory','factory_code_sha256'].every(k=>executor[k]===configured[k]) &&
    approved.some(({chainKey,target,codeSha256})=>chainKey===q.chainKey &&
      /^0x[0-9a-f]{40}$/.test(target) && target===executor.target &&
      /^[0-9a-f]{64}$/.test(codeSha256) && codeSha256===executor.code_sha256);
}
