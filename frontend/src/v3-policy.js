import {isOpV3Chain,v3BuildAvailable,routerBalanceProofRequired,routerBalanceSlot} from './model.js?v=v3-chain-scope';

// Explicit deployment approvals only. Historical OP simulations cannot
// authorize a new transaction at the recorded block's fee parameters.
const approved=[];

export function v3BroadcastAllowed(template,quote,chain){
  const executor=template?.executor,key=quote?.chainKey;
  if(!approved.length || !executor || !key || isOpV3Chain(key) ||
      template.executionAdapterVersion!=='uniswap-v3-swap-router/2' ||
      template.quoteId!==quote.quoteId || template.transaction?.chain_key!==key ||
      template.transaction.to!==executor.target || !/^[0-9a-f]{64}$/.test(template.simulationEvidenceHash) ||
      !Array.isArray(chain?.pools) || !v3BuildAvailable(quote,chain) ||
      !approved.some(({chainKey,target,codeSha256})=>chainKey===key &&
        /^0x[0-9a-f]{40}$/.test(target) && target===executor.target &&
        /^[0-9a-f]{64}$/.test(codeSha256) && codeSha256===executor.code_sha256)) return false;
  const {sellToken,buyToken}=quote.executionBinding??{};
  const prove=routerBalanceProofRequired(key);
  if(prove){
    if(sellToken===buyToken) return false;
    for(const token of [sellToken,buyToken]){
      const digest=template.codeDependencies?.[token];
      if(!/^[0-9a-f]{64}$/.test(digest) || digest!==executor.token_code_sha256?.[token] ||
          routerBalanceSlot(key,token,digest,template.executionAdapterVersion)===undefined) return false;
    }
  }
  return Array.isArray(template.legs) && template.legs.length===quote.routes.length &&
    template.legs.every((leg,i)=>{
      const route=quote.routes[i],edges=quote.kind==='EXACT_OUT'?route.edges:route.path.edges;
      return Array.isArray(leg.hops) && leg.hops.length===edges.length && leg.hops.every((hop,j)=>{
        const pools=chain.pools.filter(pool=>pool.poolId===hop.pool_id);
        const profile=pools[0]?.execution?.v3LocalBuild;
        if(prove){
          const matches=token=>profile && (token===pools[0].token0?profile.token0CodeSha256:
            token===pools[0].token1?profile.token1CodeSha256:null)===template.codeDependencies[token];
          if((j===0 && !matches(sellToken)) || (j===edges.length-1 && !matches(buyToken))) return false;
        }
        return hop.pool_id===edges[j].pool_id && pools.length===1 && profile?.target===executor.target &&
          profile.codeSha256===executor.code_sha256 && profile.factory===executor.factory &&
          profile.factoryCodeSha256===executor.factory_code_sha256;
      });
    });
}
