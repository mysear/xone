import {decodeBase64, encodeBase64} from './wallet.js';

export function retryAfterSeconds(header) {
  const seconds = typeof header === 'string' && /^[0-9]+$/.test(header) ? Number(header) : 0;
  return Number.isSafeInteger(seconds * 1000) && seconds > 0 ? seconds : 1;
}

function unsigned64(value) {
  return typeof value === 'string' && /^(0|[1-9][0-9]{0,19})$/.test(value) &&
    BigInt(value) < (1n << 64n);
}

export function quoteStateMessage(chainKey, body) {
  const reason = body?.error === 'CHAIN_NOT_READY' ? '当前链未就绪（CHAIN_NOT_READY）'
    : body?.error === 'STATE_TOO_OLD' ? '报价快照已过期（STATE_TOO_OLD）' : '';
  if (!reason) return '';
  const hint = reason + '。请刷新链和池，等待新快照后重新报价。';
  const mark = body.stateWatermark;
  if (typeof chainKey !== 'string' || body.chainKey !== chainKey || !mark) return hint;
  const solana = chainKey.startsWith('solana:');
  const validHash = solana ? /^[1-9A-HJ-NP-Za-km-z]{32,44}$/ : /^0x[0-9a-fA-F]{64}$/;
  if ((!solana && !chainKey.startsWith('evm:')) || typeof mark.blockHash !== 'string' ||
      !validHash.test(mark.blockHash) || ![mark.numberOrSlot, mark.journalSeq, mark.canonicalEpoch,
        mark.onlineGeneration, mark.timestampMs].every(unsigned64)) return hint;
  const time = snapshotTimestamp({block:{timestampMs:Number(mark.timestampMs)}});
  if (!time) return hint;
  return hint + ` 本地最近发布的水位仅供诊断，可能已撤销。${chainKey} · ${solana ? '槽位' : '区块'} ${mark.numberOrSlot} · ${time} · 日志序号 ${mark.journalSeq} · 规范链纪元 ${mark.canonicalEpoch} · 在线代次 ${mark.onlineGeneration} · 哈希 ${mark.blockHash}`;
}

const budgetLabels = new Map([
  ['CANDIDATE_LIMIT', '候选路线数量上限'],
  ['POOL_LIMIT', '每跳候选池上限'],
  ['SEARCH_WORK_LIMIT', '候选展开或评估上限'],
  ['TRAVERSAL_LIMIT', '池状态遍历上限'],
  ['CANDIDATE_DEADLINE', '候选搜索超时'],
  ['ALLOCATION_LIMIT', '路线分配评估上限'],
  ['ALLOCATION_DEADLINE', '路线分配超时'],
  ['OPTIONAL_EVIDENCE_DEADLINE', '补充证据计算超时'],
  ['SHARED_REFINEMENT_DEADLINE', '共享路线优化超时'],
  ['SHARED_BRANCH_LIMIT', '共享分支评估上限'],
  ['SHARED_DAG_INTEGER_LIMIT', '共享路径图整数枚举上限'],
  ['SHARED_DAG_REFINEMENT_LIMIT', '共享路径图精调上限'],
  ['FEE_PROBE_PATH_LIMIT', '费用探测路线数量上限'],
  ['SIMULATION_LIMIT', '成本模拟次数上限'],
  ['SIMULATION_BUSY', '成本模拟资源繁忙'],
  ['SBF_SIMULATION_BUSY', 'Solana 成本模拟资源繁忙'],
  ['SIMULATION_DEADLINE', '成本模拟总时限'],
  ['SIMULATION_ATTEMPT_DEADLINE', '单次成本模拟超时'],
  ['PRICING_INTERRUPTED', '成本计价中断'],
  ['VERIFICATION_LIMIT', '方案验证次数上限'],
  ['VERIFICATION_DEADLINE', '方案验证超时'],
]);

const sharedLimits = new Map([
  ['SHARED_BRANCH_LIMIT', ['branchTruncated', 'branchEvaluations']],
  ['SHARED_DAG_INTEGER_LIMIT', ['integerTruncated', 'integerReplays']],
  ['SHARED_DAG_REFINEMENT_LIMIT', ['refinementTruncated', 'refinementReplays']],
]);

export function quoteBudgetText(quality) {
  if (quality?.budgetExhausted !== true) return '';
  const search = quality.candidateSearch;
  const dropped = search?.candidateLimitDropped;
  const shared = quality.sharedSearch;
  const flows = [['sharedPrefix','前缀'], ['sharedSuffix','后缀'], ['sharedDag','路径图']];
  const label = code => {
    const name = budgetLabels.get(code) ?? code;
    if (code === 'CANDIDATE_LIMIT' && Number.isSafeInteger(dropped) && dropped > 0)
      return `${name}（截断 ${dropped} 条）`;
    if (!sharedLimits.has(code)) return name;
    const [flag, count] = sharedLimits.get(code);
    const totals = [];
    for (const [key, scope] of flows) {
      const row = shared?.[key];
      if (row?.[flag] !== true || !Number.isSafeInteger(row[count]) || row[count] < 0) continue;
      const prefix = code === 'SHARED_BRANCH_LIMIT' ? scope : '';
      totals.push(`${prefix}累计 ${row[count]} 次`);
    }
    return totals.length ? `${name}（${totals.join('、')}）` : name;
  };
  const codes = Array.isArray(quality.budgetReasons)
    ? quality.budgetReasons.filter(code => typeof code === 'string' && code.trim()) : [];
  if (codes.length) return codes.map(label).join(' / ');

  // Older Routers report only the per-stage flags.
  const allocation = quality.allocationSearch;
  const reasons = [];
  if (search?.poolLimitHit) reasons.push(label('POOL_LIMIT'));
  if (dropped > 0) reasons.push(label('CANDIDATE_LIMIT'));
  if (search?.searchWorkLimitHit) reasons.push(label('SEARCH_WORK_LIMIT'));
  if (search?.traversalLimitHit || quality.traversalBudget?.budgetExhausted) reasons.push(label('TRAVERSAL_LIMIT'));
  if (search?.refinementDeadlineHit || allocation?.refinementDeadlineHit) reasons.push('搜索时间上限');
  if (search?.budgetExhausted && !reasons.length) reasons.push('候选搜索预算');
  if (allocation?.budgetExhausted && !allocation.refinementDeadlineHit) reasons.push('路线分配预算');
  if (quality.sharedRefinementDeadlineHit) reasons.push(label('SHARED_REFINEMENT_DEADLINE'));
  for (const [code, [flag]] of sharedLimits) {
    if (flows.some(([key]) => shared?.[key]?.[flag] === true)) reasons.push(label(code));
  }
  if (quality.costRanking?.simulationBudgetExhausted) reasons.push('成本模拟预算');
  return reasons.join(' / ') || '计算预算';
}

export function quoteRequest(fields) {
  const {kind, verification, caller, recipient, ...params} = fields;
  if (!['EXACT_IN','EXACT_OUT'].includes(kind) || Object.hasOwn(fields, 'mode')) {
    throw new Error('报价类型不明确');
  }
  if (!Object.hasOwn(fields,'caller') && !Object.hasOwn(fields,'recipient') && verification === 'FAST') {
    return {path:kind === 'EXACT_OUT' ? '/v1/quote-exact-out' : '/v1/quote', body:fields};
  }
  if (!caller?.trim() || !recipient?.trim()) throw new Error('请填写调用方和收款方地址');
  if (!['FAST','VERIFIED'].includes(verification)) throw new Error('请指定交易报价验证方式');
  return {path:'/v1/quotes', body:{...params,mode:kind,verification,caller,recipient}};
}

export function quoteVerificationMatches(fields, quote) {
  const proof = quote?.verification;
  if (!proof || quote.kind !== fields.kind) return false;
  if (fields.verification === 'FAST') return proof.level === 'INDICATIVE' && proof.success === false;
  const selection = quote.quality?.costRanking?.executionSelection;
  const shared = ['SHARED_PREFIX','SHARED_SUFFIX','SHARED_DAG'].includes(quote.routeKind);
  const costSelection = quote.costs?.executionSelectionHash;
  if (shared || selection !== undefined || costSelection !== undefined || quote.executionSelectionHash !== undefined) {
    if (!shared || typeof quote.executionSelectionHash !== 'string' || !quote.executionSelectionHash.trim() ||
        costSelection !== quote.executionSelectionHash || selection?.kind !== quote.routeKind ||
        selection?.selectionHash !== quote.executionSelectionHash ||
        selection.basisPlanHash !== quote.planHash ||
        selection.executionBlockHash !== proof.executionContextBlockHash) return false;
  }
  return fields.verification === 'VERIFIED' && proof.level === 'VERIFIED' && proof.success === true &&
    proof.planHash === quote.planHash && proof.executionSelectionHash === quote.executionSelectionHash &&
    [proof.planHash, proof.evidenceId, proof.simulatorVersion, proof.executionContextBlockHash]
      .every(value => typeof value === 'string' && value.trim().length > 0);
}

export function positiveInteger(value, label) {
  if (value.length > 78 || !/^[0-9]+$/.test(value) || BigInt(value) === 0n || BigInt(value) >= (1n << 256n)) {
    throw new Error(`${label}必须是大于 0 的最小单位整数`);
  }
  return BigInt(value).toString();
}
export function boundedInteger(value, min, max, label) {
  if (!/^[0-9]+$/.test(value) || !Number.isSafeInteger(Number(value)) || Number(value) < min || Number(value) > max) {
    throw new Error(`${label}应在 ${min} 至 ${max} 之间`);
  }
  return Number(value);
}
export function minimumQuoteHops(pools, sellToken, buyToken, kind, limit, {funded = false} = {}) {
  const destinations = new Map();
  for (const pool of pools) {
    if (!pool.available) continue;
    if (funded && pool.estimateOnlyQuoteModes?.includes(kind)) continue;
    for (const direction of pool.directions || []) {
      if (!direction.quoteModes?.includes(kind)) continue;
      const targets = destinations.get(direction.sellToken) || [];
      targets.push({
        token: direction.buyToken,
        poolId: pool.poolId ?? pool,
        trident: pool.protocol === 'sushiswap-trident-constant-product',
        mixedExactOutEligible: pool.mixedExactOutEstimateEligible === true,
        exactOutRequiresFirstHop: pool.exactOutRequiresFirstHop === true,
      });
      destinations.set(direction.sellToken, targets);
    }
  }
  const lowerBound = tokenHopLowerBound(destinations, sellToken, buyToken, limit);
  if (kind !== 'EXACT_OUT' || lowerBound === null || lowerBound === 1) return lowerBound;
  // Reverse pricing requires distinct physical pools and a simple token path.
  let paths = [{
    token: sellToken, tokens: new Set([sellToken]), pools: new Set(),
    tridentHops: 0, mixedExactOutEligible: true, usesFirstHopOnlyPool: false,
  }];
  let expansions = 0;
  for (let hops = 1; hops <= limit && paths.length; hops++) {
    const next = [];
    for (const path of paths) {
      for (const edge of destinations.get(path.token) || []) {
        // On an unusually dense graph, retain the optimistic token-only hint.
        if (++expansions > 4096) return lowerBound;
        if (path.tokens.has(edge.token) || path.pools.has(edge.poolId)) continue;
        if (hops > 1 && edge.exactOutRequiresFirstHop) continue;
        const tridentHops = path.tridentHops + Number(edge.trident);
        const mixedExactOutEligible = path.mixedExactOutEligible && edge.mixedExactOutEligible;
        const usesFirstHopOnlyPool = path.usesFirstHopOnlyPool || edge.exactOutRequiresFirstHop;
        if (hops > 1 && usesFirstHopOnlyPool && (funded || !mixedExactOutEligible)) continue;
        if (tridentHops > 0 && tridentHops < hops &&
            (funded || tridentHops > 1 || !mixedExactOutEligible)) continue;
        if (edge.token === buyToken) return hops;
        if (hops < limit) {
          next.push({
            token: edge.token,
            tokens: new Set([...path.tokens, edge.token]),
            pools: new Set([...path.pools, edge.poolId]),
            tridentHops,
            mixedExactOutEligible,
            usesFirstHopOnlyPool,
          });
        }
      }
    }
    paths = next;
  }
  return null;
}

function tokenHopLowerBound(destinations, sellToken, buyToken, limit) {
  const visited = new Set([sellToken]);
  let frontier = [sellToken];
  for (let hops = 1; hops <= limit && frontier.length; hops++) {
    const next = [];
    for (const token of frontier) {
      for (const {token: destination} of destinations.get(token) || []) {
        if (destination === buyToken) return hops;
        if (visited.has(destination)) continue;
        visited.add(destination);
        next.push(destination);
      }
    }
    frontier = next;
  }
  return null;
}
export function routeView(route, settlement) {
  const path = route.path || route;
  const edges = path.edges || [];
  const tokens = path.tokens || [edges[0]?.from_token, ...edges.map(edge => edge.to)].filter(Boolean);
  const amounts = settlement?.amounts ?? path.amounts;
  const suppliedUnits = settlement?.amountUnits ?? path.amount_units;
  const units = Array.isArray(amounts) && (suppliedUnits == null
    || (Array.isArray(suppliedUnits) && suppliedUnits.length === 0))
    ? amounts.map(() => 'token-atom')
    : suppliedUnits;
  const hasTrace = Array.isArray(amounts) && Array.isArray(units) && tokens.length === amounts.length
    && tokens.length === units.length && units.every(unit => ['token-atom', 'bentobox-share'].includes(unit));
  return {
    tokens,
    pools: edges.map(e => e.pool_id || e.poolId),
    protocols: [...new Set(edges.map(e => e.protocol))],
    input: route.amount_in ?? route.amountIn ?? path.amount_in ?? '—',
    output: route.amount_out ?? route.amountOut ?? path.amount_out ?? '—',
    ...(hasTrace ? {settlements: amounts.map((amount, i) => {
      const surplus = i > 0 && i + 1 < tokens.length ? path.intermediate_surplus?.[tokens[i]] : undefined;
      return {amount, unit: units[i], ...(surplus === undefined ? {} : {surplus})};
    })} : {}),
  };
}

export function tridentBuildAvailable(quote, chain) {
  if (!quote?.chainKey?.startsWith('evm:') || chain?.chainKey !== quote.chainKey || quote.routes?.length !== 1) return false;
  const route = quote.routes[0];
  const edges = route.path?.edges ?? route.edges ?? [];
  return edges.length > 0 && edges.length <= 8 && edges.every(edge =>
    edge.protocol === 'sushiswap-trident-constant-product' && chain.pools?.some(pool =>
      pool.available && pool.poolId === edge.pool_id && pool.protocol === edge.protocol &&
      pool.transactionBuildEndpoint === '/v1/quotes/{id}/build' &&
      !(pool.estimateOnlyQuoteModes || []).includes(quote.kind)));
}

const evmAddress = value => typeof value==='string' && /^0x[0-9a-f]{40}$/.test(value) && BigInt(value)!==0n;
const digestHex = value => typeof value==='string' && /^[0-9a-f]{64}$/.test(value);
const sameJson = (a,b) => canonicalJson(a)===canonicalJson(b);

// Rebuild both Trident entry points from the accepted quote and the matching
// snapshot's pool metadata. Never take target, pool order or TWAP flags from tx.
function tridentBinding(q,chain) {
  const b=q.executionBinding, exactOut=q.kind==='EXACT_OUT', route=q.routes[0];
  const input=exactOut?q.maxSellAmount:q.consumedIn;
  if (![b.caller,b.recipient,b.sellToken,b.buyToken].every(evmAddress) ||
      ![input,q.minBuyAmount,q.consumedIn,q.grossBuyAmount].every(n=>isAmount(n)&&n!=='0') ||
      !Number.isSafeInteger(b.expiresAtMs) || b.expiresAtMs<=0 ||
      BigInt(input)<BigInt(q.consumedIn) || BigInt(q.grossBuyAmount)<BigInt(q.minBuyAmount) ||
      q.refund!=='0' || route.amount_in!==q.consumedIn || route.amount_out!==q.grossBuyAmount ||
      (exactOut ? q.minBuyAmount!==q.buyAmount : q.sellAmount!==input)) return null;
  const edges=exactOut?route.edges:route.path?.edges;
  if (!Array.isArray(edges) || !edges.length || edges.length>8) return null;
  const pools=new Map(chain.pools.map(p=>[p.poolId,p]));
  const executor=pools.get(edges[0]?.pool_id)?.execution?.tridentExecutor;
  if (!executor || (exactOut && (executor.exact_out!==true || route.factory!==executor.factory?.address))) return null;
  const contracts=[executor.contract,executor.factory,executor.master_deployer,executor.bento_box];
  if (contracts.some(c=>!evmAddress(c?.address)||!digestHex(c.code_sha256))) return null;
  const reserved=new Set(contracts.map(c=>c.address));
  if (reserved.size!==4 || reserved.has(b.caller) || reserved.has(b.recipient)) return null;
  const words=[224,b.sellToken,b.buyToken,input,q.minBuyAmount,b.recipient,Math.floor(b.expiresAtMs/1000),edges.length];
  const hashes=[], dependencies={}, implementations=new Map(), seen=new Set([b.sellToken]);
  let token=b.sellToken;
  for (const edge of edges) {
    const pool=pools.get(edge.pool_id), meta=pool?.execution;
    if (!meta || !sameJson(meta.tridentExecutor,executor) || typeof meta.tridentTwap!=='boolean' ||
        !digestHex(meta.tridentPoolHash) || ![pool.poolId,pool.token0,pool.token1].every(evmAddress) ||
        reserved.has(pool.poolId) || pool.poolId===b.caller || pool.poolId===b.recipient ||
        typeof edge.zero_for_one!=='boolean') return null;
    const [from,to]=edge.zero_for_one?[pool.token0,pool.token1]:[pool.token1,pool.token0];
    if (from!==token || (edge.from_token!=null && edge.from_token!==from) || edge.to!==to || seen.has(to)) return null;
    seen.add(to);
    token=to;
    for (const address of [pool.poolId,from,to]) {
      const digest=meta.tridentCodeDependencies?.[address];
      if (!digestHex(digest) || (dependencies[address] && dependencies[address]!==digest)) return null;
      dependencies[address]=digest;
    }
    for (const address of [from,to]) {
      const impl=meta.tridentTokenImplementations?.[address];
      if (impl!==undefined && (!evmAddress(impl?.address) || !digestHex(impl.code_sha256))) return null;
      if (implementations.has(address) && !sameJson(implementations.get(address),impl)) return null;
      implementations.set(address,impl);
    }
    hashes.push(meta.tridentPoolHash);
    words.push(pool.poolId,Number(meta.tridentTwap));
  }
  if (token!==b.buyToken) return null;
  const data=(exactOut?'0x2c12ea13':'0x31326eda')+words.map(n=>BigInt(n).toString(16).padStart(64,'0')).join('');
  const proxies=[...implementations].filter(([,impl])=>impl!==undefined);
  return {
    transaction:{chain_key:q.chainKey,from:b.caller,to:executor.contract.address,data,value:'0'},
    executor,sell_token:b.sellToken,pool_state_hashes:hashes,code_dependencies:dependencies,
    ...(proxies.length?{token_implementations:Object.fromEntries(proxies)}:{}),
    input,min_output:q.minBuyAmount,quoted_input:q.consumedIn,quoted_output:q.grossBuyAmount,
    ...(exactOut?{exact_out:true}:{}),binding_hash:''
  };
}

function tridentObservationMatches(build,bound) {
  const obs=build.nodeObservation;
  if (!isAmount(obs?.allowance) || !isAmount(obs.balance) || Object.keys(obs).length!==4) return false;
  // Approval covers the maximum debit. A pinned simulation only needs the
  // smaller quoted input, so it can succeed even when approval is required.
  const sufficient=BigInt(obs.allowance)>=BigInt(bound.input);
  const tx=bound.transaction;
  if (!sameJson(build.callerApproval,{
    status:sufficient?'SUFFICIENT':'APPROVAL_REQUIRED',scope:'CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT',
    bindingHash:build.bindingHash,token:bound.sell_token,owner:tx.from,spender:tx.to,
    requiredInput:bound.input,observedAllowance:obs.allowance,authority:'BLOCK_HASH_PINNED_RPC',
    additionalApprovalNative:sufficient?'0':null
  })) return false;
  const funded=[obs.allowance,obs.balance].every(n=>BigInt(n)>=BigInt(bound.quoted_input));
  if (!sameJson(obs.simulation,funded?{spent:bound.quoted_input,received:bound.quoted_output}:null)) return false;
  const gas=obs.gasEstimate;
  return gas===null || (funded && gas?.blockHash===build.snapshotRef.block.hash && Object.keys(gas).length===4 &&
    isHeight(gas.gasUnits) && gas.gasUnits>=21000 && isAmount(gas.baseFeePerGas) &&
    isAmount(gas.estimatedBaseFee) && BigInt(gas.estimatedBaseFee)===BigInt(gas.gasUnits)*BigInt(gas.baseFeePerGas));
}

// Preserve integer precision on download, including u64 block metadata.
export function encodeTransactionTemplate(template) {
  return canonicalJson(template);
}

const v3BuildVersion='uniswap-v3-swap-router/2';
const v3PoolInitCode='e34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54';
const v3Fields=new Set([
  'quoteId','quoteViewId','planHash','snapshotRef','bindingHash','bundleHash','simulationEvidenceHash',
  'transaction','transactionContext','costs','authority','verified','ready','blockers','requiresSignature',
  'signed','submitted','routeLimits','executionAdapterVersion','executor','legs','codeDependencies','fees',
  'simulatorVersion','executionBaseFee','executionCoinbase','productionReady','independentExecutionVerified',
  'approvalForMaximumInput','transactionCommitment','quoteKind','expiresAtMs','executionScope',
  'executionBindingHash','costsHash','buildHash'
]);
const opV3Fields=new Set([...v3Fields].filter(key=>![
  'simulationEvidenceHash','costs','fees','simulatorVersion','executionBaseFee','executionCoinbase'
].includes(key)).concat(['purpose','rpcTransaction','sourceAnchor','executionEnvironment','requiredSigners',
  'rollupAttributesCalldata','maximumExecutionReserveNative','preSignatureFeeReserve','completeChainFeeNative','chainFeeCompleteness']));

export const isOpV3Chain=key=>key==='evm:10' || key==='evm:8453';
const portableV3Fields=new Set([...v3Fields,'sourceAnchor','executionEnvironment']);
const portableForks=Object.freeze({'evm:137':'polygon-v3-local','evm:43114':'avalanche-v3-local'});
const portableVersion=fork=>'provided-local-state/'+fork+'-shanghai-subset-v1';

export function v3BuildAvailable(q,chain) {
  if (!q?.chainKey?.startsWith('evm:') || q.chainKey!==chain?.chainKey ||
      !['EXACT_IN','EXACT_OUT'].includes(q.kind) || q.executionSelectionHash!=null ||
      q.verification?.level==='VERIFIED' || !Array.isArray(q.routes) || !q.routes.length || q.routes.length>8) return false;
  const pools=new Map(chain.pools?.map(pool=>[pool.poolId,pool]));
  let primary;
  return q.routes.every(route=>{
    const edges=q.kind==='EXACT_OUT'?route?.edges:route?.path?.edges;
    return Array.isArray(edges) && edges.length>0 && edges.length<=8 && edges.every(edge=>{
      const pool=pools.get(edge?.pool_id), profile=pool?.execution?.v3LocalBuild;
      const fork=portableForks[q.chainKey];
      if (fork && pool?.execution?.localSimulationModel!==portableVersion(fork)) return false;
      primary??=profile;
      return profile && pool.available && pool.protocol==='uniswap-v3' && edge.protocol===pool.protocol &&
        pool.transactionBuildEndpoint==='/v1/quotes/{id}/build' &&
        pool.quoteModes?.includes(q.kind) && !pool.estimateOnlyQuoteModes?.includes(q.kind) &&
        ['factory','target','factoryCodeSha256','codeSha256'].every(key=>profile[key]===primary[key]);
    });
  });
}

// The original SwapRouter uses a dynamic tuple and reverses both the fee
// sequence and the tokens for exact-output paths. A multicall's offsets are
// relative to the first offset word, excluding the array length.
function v3SwapCall(tokens,fees,exactOut,b,leg) {
  if (exactOut) {tokens.reverse();fees.reverse();}
  const path=tokens[0].slice(2)+fees.map((fee,i)=>fee.toString(16).padStart(6,'0')+tokens[i+1].slice(2)).join('');
  const amounts=exactOut?[leg.min_output,leg.input_limit]:[leg.input_limit,leg.min_output];
  return (exactOut?'f28c0498':'c04b8d59')+[32,160,b.recipient,Math.floor(b.expiresAtMs/1000),...amounts,path.length/2]
    .map(abiWord).join('')+path.padEnd(Math.ceil(path.length/64)*64,'0');
}

function v3Multicall(calls) {
  if (calls.length===1) return '0x'+calls[0];
  const offsets=[];
  let data='';
  for(const call of calls){
    offsets.push(calls.length*32+data.length/2);
    data+=abiWord(call.length/2)+call.padEnd(Math.ceil(call.length/64)*64,'0');
  }
  return '0xac9650d8'+[32,calls.length,...offsets].map(abiWord).join('')+data;
}

export async function v3Binding(q,chain,executor) {
  if (!v3BuildAvailable(q,chain)) return null;
  const {keccak256}=await import('./keccak.js');
  const b=q.executionBinding,exactOut=q.kind==='EXACT_OUT';
  const maximum=exactOut?q.maxSellAmount:q.consumedIn;
  if (![b.caller,b.recipient,b.sellToken,b.buyToken,executor.target,executor.factory].every(evmAddress) ||
      executor.target===executor.factory || b.recipient===executor.target ||
      ![maximum,q.consumedIn,q.grossBuyAmount,q.minBuyAmount].every(isAmount) ||
      q.consumedIn==='0' || q.grossBuyAmount==='0' || q.refund!=='0' ||
      (exactOut?q.minBuyAmount!==q.grossBuyAmount || q.buyAmount!==q.minBuyAmount:
        q.sellAmount!==q.consumedIn || q.maxSellAmount!=null) ||
      !Number.isSafeInteger(b.expiresAtMs) || b.expiresAtMs<=0 ||
      !digestHex(executor.code_sha256) || !digestHex(executor.factory_code_sha256) ||
      Object.keys(executor).length!==5 || !executor.token_code_sha256 || Object.keys(executor.token_code_sha256).length>128 ||
      !Object.entries(executor.token_code_sha256).every(([address,hash])=>evmAddress(address)&&digestHex(hash))) return null;
  const pools=new Map(chain.pools.map(pool=>[pool.poolId,pool]));
  const basis=BigInt(exactOut?q.consumedIn:q.grossBuyAmount);
  const slack=exactOut?BigInt(maximum)-basis:basis-BigInt(q.minBuyAmount);
  if(slack<0n) return null;
  const legs=[],calls=[],dependencies={};
  let input=0n,output=0n,assigned=0n;
  for(const route of q.routes){
    if (![route.amount_in,route.amount_out].every(x=>isAmount(x)&&x!=='0'&&BigInt(x)<(1n<<255n)) ||
        (exactOut && ((route.target_output??route.amount_out)!==route.amount_out ||
          Object.keys(route.intermediate_surplus??{}).length || Object.keys(route.intermediate_transfer_fees??{}).length))) return null;
    input+=BigInt(route.amount_in);
    output+=BigInt(route.amount_out);
    // Cumulative division distributes all slippage atoms in route order.
    const next=slack*(exactOut?input:output)/basis, share=next-assigned;
    assigned=next;
    const hops=[],fees=[],tokens=[b.sellToken],seen=new Set();
    for(const edge of (exactOut?route.edges:route.path.edges)){
      const pool=pools.get(edge.pool_id),m=pool.execution.v3LocalBuild;
      if (!evmAddress(pool.poolId) || !evmAddress(pool.token0) || !evmAddress(pool.token1) ||
          pool.token0>=pool.token1 || typeof edge.zero_for_one!=='boolean' || edge.from_token!=null || edge.orca_two_hop ||
          seen.has(pool.poolId) || Object.hasOwn(executor.token_code_sha256,pool.poolId) ||
          [b.caller,b.recipient,executor.target,executor.factory].includes(pool.poolId) ||
          tokens.at(-1)!==(edge.zero_for_one?pool.token0:pool.token1) || edge.to!==(edge.zero_for_one?pool.token1:pool.token0) ||
          !Number.isInteger(m.feeTier) || m.feeTier<0 || m.feeTier>=1000000 ||
          executor.factory!==m.factory || executor.target!==m.target || executor.code_sha256!==m.codeSha256 ||
          executor.factory_code_sha256!==m.factoryCodeSha256 || !digestHex(m.stateHash) || !digestHex(m.poolCodeSha256) ||
          !digestHex(m.token0CodeSha256) || !digestHex(m.token1CodeSha256) ||
          executor.token_code_sha256[pool.token0]!==m.token0CodeSha256 ||
          executor.token_code_sha256[pool.token1]!==m.token1CodeSha256) return null;
      const salt=keccak256('0x'+[pool.token0,pool.token1,m.feeTier].map(abiWord).join(''));
      if (keccak256('0xff'+m.factory.slice(2)+salt.slice(2)+v3PoolInitCode).slice(-40)!==pool.poolId.slice(2)) return null;
      seen.add(pool.poolId);
      dependencies[pool.poolId]=m.poolCodeSha256;
      dependencies[pool.token0]=m.token0CodeSha256;
      dependencies[pool.token1]=m.token1CodeSha256;
      hops.push({pool_id:pool.poolId,zero_for_one:edge.zero_for_one,state_hash:m.stateHash});
      tokens.push(edge.to);
      fees.push(m.feeTier);
    }
    if(tokens.at(-1)!==b.buyToken) return null;
    const leg={hops,quoted_input:route.amount_in,quoted_output:route.amount_out,
      input_limit:exactOut?String(BigInt(route.amount_in)+share):route.amount_in,
      min_output:exactOut?route.amount_out:String(BigInt(route.amount_out)-share)};
    legs.push(leg);
    calls.push(v3SwapCall(tokens,fees,exactOut,b,leg));
  }
  if (String(input)!==q.consumedIn || String(output)!==q.grossBuyAmount) return null;
  const transaction={chain_key:q.chainKey,from:b.caller,to:executor.target,value:'0',data:v3Multicall(calls)};
  return {transaction,executor,legs,code_dependencies:dependencies,input_limit:maximum,min_output:q.minBuyAmount,
    quoted_input:q.consumedIn,quoted_output:q.grossBuyAmount,exact_out:exactOut,binding_hash:''};
}

const templateFields=[
  'quoteId','quoteViewId','quoteKind','planHash','snapshotRef','bindingHash','executionBindingHash',
  'executionAdapterVersion','costsHash','executorFee','binding','transaction','callerApproval',
  'independentExecutionVerified','productionReady','buildHash'
];
const settlementFields=['routeSettlements','routeSettlementHash'];
const tridentTemplateFields=new Set([...templateFields,...settlementFields,'nodeObservation']);

function selectedQuoteMatches(q,caller,chain) {
  const b=q?.executionBinding;
  if (!b || q.estimateOnly || q.quoteViewId!==chain.viewId ||
      !q.snapshotRef?.block?.hash || !sameJson(q.snapshotRef,chain.snapshotRef) ||
      b.version!=='xone-execution-binding/1' || b.maxSellAmount!==(q.maxSellAmount??null) ||
      b.executionSelectionHash!==null || q.executionSelectionHash!=null || !q.costs ||
      ['chainKey','planHash','requestHash','quoteViewId','consumedIn','grossBuyAmount','minBuyAmount','refund']
        .some(key=>typeof q[key]!=='string'||q[key]!==b[key]) ||
      b.caller!==caller || b.expiresAtMs!==q.validity?.expiresAtMs || b.mode!==q.kind ||
      !['EXACT_OUT','EXACT_IN'].includes(q.kind)) return false;
  return true;
}

function templateMatchesQuote(build,q,caller,chain,fields) {
  const b=q?.executionBinding;
  if (!build || !selectedQuoteMatches(q,caller,chain) || Object.keys(build).some(key=>!fields.has(key)) ||
      !sameJson(build.snapshotRef,q.snapshotRef) || build.quoteId!==q.quoteId || build.quoteKind!==q.kind ||
      build.quoteViewId!==q.quoteViewId || build.planHash!==q.planHash ||
      build.executionBindingHash!==q.executionBindingHash || build.costsHash!==b.costsHash ||
      build.productionReady!==false || !digestHex(build.bindingHash) || !digestHex(build.buildHash)) return false;
  return fields===v3Fields || fields===opV3Fields || fields===portableV3Fields || (sameJson(build.executorFee,{amount:'0',recipient:null}) &&
    sameJson(build.routeSettlements,q.routeSettlements) && build.routeSettlementHash===q.routeSettlementHash);
}

async function v3CostsMatch(build,q,bound) {
  const {costs:c,fees,transactionContext:ctx,executionCoinbase:coinbase,executionBaseFee,bindingHash,authority}=build;
  const ranking=q.quality?.costRanking,selected=ranking?.selectedExecution;
  if (selected && (selected.bindingHash!==bindingHash || selected.bundleHash!==build.bundleHash ||
      !sameJson(selected.transaction,bound.transaction) || !sameJson(selected.transactionContext,ctx) ||
      selected.costs?.gasNative!==c.gasNative || selected.costs?.payerNetNativeDebit!==c.payerNetNativeDebit)) return false;
  if (ranking?.costAdjustmentApplied && (!selected || !sameJson(selected.costs.arbitrumFeeEstimate,c.arbitrumFeeEstimate) ||
      !sameJson(selected.costs.transactionEconomics,c.transactionEconomics))) return false;
  const observedAllowance=c.callerApproval?.observedAllowance;
  const approval={status:'SUFFICIENT',scope:'CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT',bindingHash,
    token:q.executionBinding.sellToken,owner:bound.transaction.from,spender:bound.transaction.to,
    requiredInput:bound.quoted_input,observedAllowance,authority,additionalApprovalNative:'0'};
  if (!isAmount(observedAllowance) || BigInt(observedAllowance)<BigInt(bound.input_limit) ||
      !sameJson(c.callerApproval,approval) || !sameJson(build.approvalForMaximumInput,
        {...approval,scope:'CALLER_ERC20_ALLOWANCE_FOR_INPUT_LIMIT',requiredInput:bound.input_limit})) return false;
  const priority=ctx.max_priority_fee_per_gas;
  if (!isHeight(ctx.chain_id) || 'evm:'+ctx.chain_id!==q.chainKey || !isHeight(ctx.nonce) ||
      !isHeight(ctx.gas_limit) || !isHeight(fees.evmGasUsed) || fees.evmGasUsed<21000 || fees.evmGasUsed>ctx.gas_limit ||
      !isAmount(ctx.gas_price) || !isAmount(executionBaseFee) || !/^0x[0-9a-f]{40}$/.test(coinbase) ||
      Object.keys(ctx).length!==(priority===undefined?4:5) ||
      (priority!==undefined && (!isAmount(priority) || BigInt(priority)>BigInt(ctx.gas_price)))) return false;
  const gas=BigInt(fees.evmGasUsed),cap=BigInt(ctx.gas_price),base=BigInt(executionBaseFee);
  const price=priority===undefined || base+BigInt(priority)>cap?cap:base+BigInt(priority);
  const fee=gas*price,burn=base*gas,tip=fee-burn,reserve=cap*BigInt(ctx.gas_limit);
  const caller=approval.owner,sameAccount=caller===coinbase,returned=sameAccount?tip:0n;
  if (base>cap || !isAmount(String(reserve)) || !sameJson(fees,{evmGasUsed:fees.evmGasUsed,
      gasPriceWei:String(price),evmFeeWei:String(fee),chainFeeCompleteness:c.chainFeeCompleteness}) ||
      c.scope!=='DECLARED_LOCAL_EVM_TRANSACTION' || c.authority!==authority || c.bindingHash!==bindingHash ||
      c.chainKey!==q.chainKey || c.nativeUnit!=='EVM_NATIVE_ATOMS' || c.gasUnits!==String(gas) ||
      c.gasPriceNativePerUnit!==String(price) || c.gasNative!==String(fee) || c.nativeKnownSubtotal!==String(fee) ||
      c.maxExecutionReserveNative!==String(reserve) || c.reserveHeadroomNative!==String(reserve-fee) ||
      c.payerNetNativeDebit!==String(fee-returned) || c.priorityReturnedToPayerNative!==String(returned) ||
      c.deductedFromQuoteOutput!==false || c.totalNativeEstimate!==null || c.approvalNative!=='0' ||
      !isAmount(c.nativeFunding?.sourceBalanceNative) || BigInt(c.nativeFunding.sourceBalanceNative)<reserve ||
      !sameJson(c.nativeFunding,{scope:'DECLARED_ZERO_VALUE_EVM_OPERATIONS',payer:caller,bindingHash,
        sourceBalanceNative:c.nativeFunding.sourceBalanceNative,minimumOpeningBalanceNative:String(reserve),
        totalNetDebitNative:String(fee-returned),additionalNativeRequired:'0'}) ||
      !sameJson(c.balanceReconciliation,{status:'MATCHED',scope:'ZERO_VALUE_BOUND_ERC20_TRANSACTION',caller,coinbase,sameAccount}) ||
      !sameJson(c.feeBreakdown,[{kind:'EVM_EXECUTION',amountNative:String(fee),
        parts:{baseFeeBurnedNative:String(burn),priorityFeeNative:String(tip)}}])) return false;
  if (c.chainFeeCompleteness===arbitrumScope) {
    const proof=c.arbitrumFeeEstimate,anchor=proof?.anchor,block=q.snapshotRef.block;
    return q.chainKey==='evm:42161' && proof?.bindingHash===bindingHash && c.arbitrumFeeUnavailable==null &&
      proof.source==='ARBITRUM_NODE_INTERFACE_GAS_ESTIMATE_L1_COMPONENT_V1' &&
      proof.configHash===q.economicPolicyHash && proof.baseFee===anchor?.base_fee_per_gas &&
      anchor.chain_key===q.chainKey && anchor.block_hash===block.hash && anchor.parent_hash===block.parent_hash &&
      anchor.block_number===block.number_or_slot && Number.isSafeInteger(anchor.timestamp) &&
      anchor.timestamp*1000===block.timestamp_ms &&
      [proof.baseFee,proof.l1BaseFeeEstimate,proof.gasEstimateForL1,c.l1DataNative].every(x=>isAmount(x)&&x!=='0') &&
      BigInt(proof.gasEstimateForL1)<=maxU64 && BigInt(c.l1DataNative)===BigInt(proof.baseFee)*BigInt(proof.gasEstimateForL1) &&
      c.estimatedPayerNetNativeDebit===String(fee-returned+BigInt(c.l1DataNative)) &&
      arbitrumRequestMatches(build,c);
  }
  return c.chainFeeCompleteness==='LOCAL_EVM_ONLY' && c.arbitrumFeeEstimate==null &&
    c.l1DataNative===null && c.estimatedPayerNetNativeDebit==null;
}

// OP transactions have no unsigned execution result. Bind the maximum cost
// of the exact call, including the RLP space for a full-width signature.
async function opV3ReserveMatches(build,q,bound) {
  const {transaction:t,transactionContext:c,sourceAnchor:a,executionEnvironment:e,bindingHash,
    preSignatureFeeReserve:r}=build;
  const {verifyOpAttributes,v3OpFeeReserve}=await import('./v3-op-fees.js');
  const block=q.snapshotRef.block,tip=c.max_priority_fee_per_gas;
  if (build.purpose!=='LOCAL_HISTORICAL_OP_SIGNED_SIMULATION' ||
      build.chainFeeCompleteness!=='AWAITING_SIGNED_ENVELOPE' || build.completeChainFeeNative!==null ||
      !sameJson(build.requiredSigners,[t.from]) || !sameJson(build.blockers,['SIGNED_OP_CHAIN_COST_AND_FUNDING_VALIDATION_REQUIRED']) ||
      !sameJson(build.approvalForMaximumInput,{owner:t.from,token:q.executionBinding.sellToken,spender:t.to,
        bindingHash,requiredInput:bound.input_limit,scope:'CALLER_ERC20_ALLOWANCE_FOR_INPUT_LIMIT',
        authority:'QUOTE_PLAN',status:'UNKNOWN',observedAllowance:null,additionalApprovalNative:null}) ||
      !fields(a,['chain_key','block_hash','block_number','parent_hash','timestamp','genesis_hash','state_root','base_fee_per_gas']) ||
      a.chain_key!==q.chainKey || a.block_hash!==block.hash || a.block_number!==block.number_or_slot ||
      a.parent_hash!==block.parent_hash || !Number.isSafeInteger(a.timestamp) || a.timestamp*1000!==block.timestamp_ms ||
      ![a.genesis_hash,a.state_root,a.block_hash,a.parent_hash,e.block_hash].every(evmHash) ||
      a.block_hash===a.parent_hash || a.genesis_hash===a.block_hash || !isAmount(a.base_fee_per_gas) ||
      !isHeight(c.chain_id) || 'evm:'+c.chain_id!==q.chainKey || e.chain_id!==c.chain_id ||
      !Number.isSafeInteger(a.block_number) || !Number.isSafeInteger(e.block_number) ||
      e.block_number!==a.block_number+1 || e.parent_hash!==a.block_hash || e.block_hash===a.block_hash ||
      !Number.isSafeInteger(e.timestamp) || e.timestamp<a.timestamp || e.timestamp*1000>=build.expiresAtMs ||
      !/^0x[0-9a-f]{40}$/.test(e.coinbase) ||
      !isHeight(c.nonce) || !isHeight(c.gas_limit) || !isHeight(e.gas_limit) || c.gas_limit<21000 || c.gas_limit>e.gas_limit ||
      !isAmount(c.gas_price) || !isAmount(e.base_fee) || BigInt(c.gas_price)<BigInt(e.base_fee) ||
      (tip!==undefined && (!isAmount(tip) || BigInt(tip)>BigInt(c.gas_price))) ||
      Object.keys(c).length!==(tip===undefined?4:5)) return false;
  const hex=n=>'0x'+BigInt(n).toString(16);
  const rpc={from:t.from,to:t.to,data:t.data,value:'0x0',chainId:hex(c.chain_id),nonce:hex(c.nonce),gas:hex(c.gas_limit),
    ...(tip===undefined?{type:'0x0',gasPrice:hex(c.gas_price)}:
      {type:'0x2',maxFeePerGas:hex(c.gas_price),maxPriorityFeePerGas:hex(tip),accessList:[]})};
  const maxV=tip===undefined?2n*BigInt(c.chain_id)+36n:1n;
  const bytes=(v3ReceiptWire(build,maxV,(1n<<256n)-1n,(1n<<255n)-1n).length-2)/2;
  const execution=BigInt(c.gas_price)*BigInt(c.gas_limit);
  await verifyOpAttributes(build);
  const {l1,operator}=v3OpFeeReserve(build,bytes);
  const selected=q.quality?.costRanking?.preSignatureFeeReserves?.selected;
  return sameJson(build.rpcTransaction,rpc) && r.modelVersion==='xone-op-template-fee-reserve/1' &&
    r.scope==='UNSIGNED_OP_CALL_TEMPLATE_WITH_FIXED_FIELDS' && r.bindingHash===bindingHash &&
    r.transactionTemplateHash===await executionDigest(rpc) && digestHex(r.rollupAttributesSha256) &&
    r.maximumSignedEnvelopeBytes===bytes && r.sourceBalanceCoversUpperBound===true &&
    r.maximumExecutionFeeNative===String(execution) && build.maximumExecutionReserveNative===r.maximumExecutionFeeNative &&
    [r.maximumL1DataFeeNative,r.maximumOperatorFeeNative,r.maximumTotalFeeNative].every(isAmount) &&
    r.maximumL1DataFeeNative===String(l1) && r.maximumOperatorFeeNative===String(operator) &&
    execution+l1+operator===BigInt(r.maximumTotalFeeNative) &&
    (!selected || (selected.bundleHash===build.bundleHash && sameJson(selected.sourceAnchor,a) &&
      sameJson(selected.preSignatureFeeReserve,r)));
}

// A payer can also receive one or more of the OP fee credits. Both
// signed simulation and receipt review reconcile the net balance change.
export function v3OpPayerDebit({executionEnvironment:e,transaction:t},execution,gas,data,operator) {
  const base=BigInt(e.base_fee)*gas;
  const credits=[[e.coinbase,execution-base],['0x4200000000000000000000000000000000000019',base],
    ['0x420000000000000000000000000000000000001a',data],['0x420000000000000000000000000000000000001b',operator]];
  return credits.reduce((net,[address,value])=>address===t.from?net-value:net,execution+data+operator);
}

// The signed fee response must refer to the actual byte sequence sent for
// verification. The template is still unsigned and is never mutated here.
export async function v3SignedFeesMatch(build,f,wire) {
  const {transactionContext:c,executionEnvironment:e,preSignatureFeeReserve:r}=build;
  if (!fields(f,['evmGasUsed','gasPriceWei','evmFeeWei','l1DataFeeWei','operatorFeeWei','totalChargedWei',
      'payerNetDebitWei','chainFeeCompleteness','maximumFundingNative','rollupAttributesSha256',
      'signedEnvelopeSha256','observedAllowance']) ||
      f.chainFeeCompleteness!=='SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION' ||
      f.rollupAttributesSha256!==r.rollupAttributesSha256 ||
      !digestHex(f.signedEnvelopeSha256) || !isHeight(f.evmGasUsed) || f.evmGasUsed<21000 || f.evmGasUsed>c.gas_limit ||
      ![f.gasPriceWei,f.evmFeeWei,f.l1DataFeeWei,f.operatorFeeWei,f.totalChargedWei,
        f.payerNetDebitWei,f.maximumFundingNative,f.observedAllowance].every(isAmount) ||
      BigInt(f.observedAllowance)<BigInt(build.approvalForMaximumInput.requiredInput)) return false;
  const gas=BigInt(f.evmGasUsed),base=BigInt(e.base_fee),cap=BigInt(c.gas_price);
  const offered=c.max_priority_fee_per_gas===undefined?cap:base+BigInt(c.max_priority_fee_per_gas);
  const price=offered<cap?offered:cap;
  const {verifyOpAttributes,v3OpFeeAmounts}=await import('./v3-op-fees.js');
  let charges;
  try{
    await verifyOpAttributes(build);
    charges=v3OpFeeAmounts(build,wire,gas);
  }catch{
    return false;
  }
  const {l1:data,operator}=charges;
  const gross=gas*price+data+operator;
  return f.signedEnvelopeSha256===await v3SignedWireDigest(wire) &&
    f.l1DataFeeWei===String(data) && f.operatorFeeWei===String(operator) &&
    f.gasPriceWei===String(price) && f.evmFeeWei===String(gas*price) &&
    data<=BigInt(r.maximumL1DataFeeNative) && operator<=BigInt(r.maximumOperatorFeeNative) &&
    f.maximumFundingNative===String(BigInt(r.maximumExecutionFeeNative)+data+BigInt(r.maximumOperatorFeeNative)) &&
    f.totalChargedWei===String(gross) && gross<=BigInt(f.maximumFundingNative) &&
    f.payerNetDebitWei===String(v3OpPayerDebit(build,gas*price,gas,data,operator));
}

export function v3SignedWireDigest(wire){
  return sha256Hex(Uint8Array.from(wire.slice(2).match(/../g),x=>parseInt(x,16)));
}

// The declared successor is simulation context. Wallet and receipt reads
// authenticate the actual source H, never an invented system contract.
function portableV3ContextMatches(build,q,fork){
  const {sourceAnchor:a,executionEnvironment:e,transactionContext:ctx}=build;
  const block=q.snapshotRef.block;
  return fields(a,['chain_key','genesis_hash','state_root','block_hash','parent_hash','block_number','timestamp','base_fee_per_gas']) &&
    fields(e,['chain_id','fork','block_number','block_hash','parent_hash','timestamp','coinbase','gas_limit','base_fee','prevrandao']) &&
    a.chain_key===q.chainKey && a.chain_key===block.chain_key && e.chain_id===ctx.chain_id && e.fork===fork &&
    [a.genesis_hash,a.state_root,a.block_hash,a.parent_hash,e.block_hash].every(evmHash) &&
    new Set([a.parent_hash,a.block_hash,e.block_hash]).size===3 &&
    a.genesis_hash!==a.block_hash && a.genesis_hash!==e.block_hash &&
    a.block_hash===block.hash && a.parent_hash===block.parent_hash &&
    Number.isSafeInteger(a.block_number) && a.block_number>0 && a.block_number===block.number_or_slot &&
    Number.isSafeInteger(e.block_number) && e.block_number===a.block_number+1 && e.parent_hash===a.block_hash &&
    Number.isSafeInteger(a.timestamp) && a.timestamp>0 && a.timestamp*1000===block.timestamp_ms &&
    Number.isSafeInteger(e.timestamp) && e.timestamp>=a.timestamp && e.timestamp*1000<build.expiresAtMs &&
    [a.base_fee_per_gas,e.base_fee].every(n=>isAmount(n)&&n!=='0') &&
    e.base_fee===build.executionBaseFee && e.coinbase===build.executionCoinbase &&
    isHeight(e.gas_limit) && ctx.gas_limit<=e.gas_limit && /^0x[0-9a-f]{64}$/.test(e.prevrandao);
}

// Derive only the approval terms. No build, simulated costs or signature
// authority is implied by an indicative quote and its deployment metadata.
export async function v3QuoteApprovalPlan(q,chain) {
  const b=q.executionBinding;
  if(!routerBalanceProofRequired(q.chainKey) || chain.ready!==true || !b || !v3BuildAvailable(q,chain) ||
      !selectedQuoteMatches(q,b.caller,chain) || !quoteVerificationMatches({kind:q.kind,verification:'FAST'},q) ||
      !quoteFeesMatch({...b,kind:q.kind},q) || !protocolBindingsMatch(q,chain) ||
      !executionStepsMatch(q,chain) || !await executionDigestsMatch(q)) return null;
  if(q.kind==='EXACT_OUT' && (!isAmount(q.inputBudget) || q.requiredSellAmount!==q.consumedIn ||
      !isAmount(q.maxSellAmount) || BigInt(q.maxSellAmount)>BigInt(q.inputBudget))) return null;
  const touched=new Set(b.touchedPoolIds);
  const pools=chain.pools.filter(pool=>touched.has(pool.poolId));
  if(!pools.length || pools.length!==touched.size) return null;
  const profile=pools[0].execution.v3LocalBuild;
  if(!v3ApprovalAllowed(q.chainKey,b.sellToken,profile.target)) return null;
  const pins=new Map();
  for(const pool of pools){
    const m=pool.execution.v3LocalBuild;
    for(const [token,digest] of [[pool.token0,m.token0CodeSha256],[pool.token1,m.token1CodeSha256]]){
      if(q.chainKey==='evm:31337' && routerBalanceSlot(q.chainKey,token,digest,v3BuildVersion)===undefined) return null;
      if(pins.has(token) && pins.get(token)!==digest) return null;
      pins.set(token,digest);
    }
  }
  const executor={target:profile.target,factory:profile.factory,code_sha256:profile.codeSha256,
    factory_code_sha256:profile.factoryCodeSha256,token_code_sha256:Object.fromEntries(pins)};
  const bound=await v3Binding(q,chain,executor);
  if(!bound || pins.has(executor.target) || pins.has(executor.factory)) return null;
  const bindingHash=await executionDigest([v3BuildVersion,q.planHash,q.snapshotRef,bound]);
  return {bindingHash,executionAdapterVersion:v3BuildVersion,executor,codeDependencies:bound.code_dependencies,
    approvalForMaximumInput:{owner:b.caller,token:b.sellToken,spender:executor.target,requiredInput:bound.input_limit}};
}

export function v3QuoteApprovalDigest(q,bindingHash,nonce) {
  return executionDigest(['v3-quote-approval/1',q.quoteId,q.executionBindingHash,bindingHash,String(nonce)]);
}

export async function v3BuildMatches(build,q,caller,chain) {
  try {
    const op=isOpV3Chain(q.chainKey),fork=portableForks[q.chainKey];
    const version=fork?portableVersion(fork):q.chainKey==='evm:42161'?'provided-local-state/arbitrum-one-v3-local-shanghai-subset-v1':
      'provided-local-state/uniswap-v3-swap-router-v4';
    if (!v3BuildAvailable(q,chain) || !templateMatchesQuote(build,q,caller,chain,op?opV3Fields:fork?portableV3Fields:v3Fields) ||
        (fork && !portableV3ContextMatches(build,q,fork)) ||
        !quoteVerificationMatches({kind:q.kind,verification:'FAST'},q) || !quoteFeesMatch({...q.executionBinding,kind:q.kind},q) ||
        !protocolBindingsMatch(q,chain) || !executionStepsMatch(q,chain) ||
        build.executionAdapterVersion!==v3BuildVersion || (!op && build.simulatorVersion!==version) ||
        build.expiresAtMs!==q.validity.expiresAtMs || build.executionScope!=='SELECTED_QUOTE' ||
        build.authority!=='PROVIDED_LOCAL_STATE' || build.requiresSignature!==true ||
        ['verified','ready','signed','submitted','independentExecutionVerified'].some(key=>build[key]!==false) ||
        !digestHex(build.bundleHash) || (!op && (!sameJson(build.blockers,['LIVE_STATE_AND_COMPLETE_CHAIN_FEE_VALIDATION_REQUIRED']) ||
          !digestHex(build.simulationEvidenceHash)))) return false;
    const bound=await v3Binding(q,chain,build.executor);
    if (!bound || !sameJson(build.transaction,bound.transaction) || !sameJson(build.legs,bound.legs) ||
        !sameJson(build.codeDependencies,bound.code_dependencies) ||
        !sameJson(build.routeLimits,bound.legs.map(leg=>({maxInput:leg.input_limit,minOutput:leg.min_output})))) return false;
    const {buildHash,...body}=build;
    const [binding,commitment,template,identity,costs]=await Promise.all([
      executionDigest([v3BuildVersion,q.planHash,q.snapshotRef,bound]),
      executionDigest([bound.transaction,build.transactionContext]),executionDigest(body),
      executionDigestsMatch(q),op?opV3ReserveMatches(build,q,bound):v3CostsMatch(build,q,bound)
    ]);
    return binding===build.bindingHash && commitment===build.transactionCommitment && template===buildHash && identity && costs;
  } catch (error) {
    if (error instanceof TypeError || error instanceof RangeError || error instanceof SyntaxError) return false;
    throw error;
  }
}

export async function tridentBuildMatches(build,q,caller,chain) {
  if (!tridentBuildAvailable(q,chain) || !templateMatchesQuote(build,q,caller,chain,tridentTemplateFields) ||
      build.executionAdapterVersion!=='xone-trident-swap/1' || build.independentExecutionVerified!==false ||
      !Array.isArray(q.routeSettlements)) return false;
  const bound=tridentBinding(q,chain);
  if (!bound || !sameJson(build.transaction,bound.transaction) ||
      !sameJson(build.binding,{...bound,binding_hash:build.bindingHash}) ||
      !tridentObservationMatches(build,bound)) return false;
  const {buildHash,...body}=build;
  const [binding,template,identity]=await Promise.all([
    executionDigest([q.planHash,bound]),executionDigest(body),executionDigestsMatch(q)
  ]);
  return binding===build.bindingHash && template===buildHash && identity;
}

const curveNg='curve-stableswap-ng';
const uniswapV4='uniswap-v4-advanced';
const infinityCl='pancake-infinity-cl-advanced';
const infinityBin='pancake-infinity-bin';
const nativeCurrency='0x'+'0'.repeat(40);

function singleBuildPool(q,chain) {
  if (!q?.chainKey?.startsWith('evm:') || q.chainKey!==chain?.chainKey ||
      !['EXACT_IN','EXACT_OUT'].includes(q.kind) || q.routes?.length!==1) return null;
  const route=q.routes[0], edges=route?.path?.edges ?? route?.edges;
  if (edges?.length!==1 || !edges[0]) return null;
  const pool=chain.pools?.find(p=>p.poolId===edges[0].pool_id);
  if (!pool?.available || pool.protocol!==edges[0].protocol ||
      pool.transactionBuildEndpoint!=='/v1/quotes/{id}/build' ||
      !pool.quoteModes?.includes(q.kind) || pool.estimateOnlyQuoteModes?.includes(q.kind)) return null;
  if (pool.protocol===curveNg) return q.kind==='EXACT_IN' && pool.execution?.curveNg ? pool : null;
  return [uniswapV4,infinityCl,infinityBin].includes(pool.protocol) && pool.execution?.singleton ? pool : null;
}

export function singleBuildAvailable(q,chain) {
  return Boolean(singleBuildPool(q,chain));
}

// All three single-swap ABIs have only static arguments. Recreate every
// word from the accepted route, its anchored pool metadata and debit limit.
function singleTransaction(q,to,selector,words) {
  const b=q.executionBinding;
  const deadline=Math.floor(b.expiresAtMs/1000);
  const payload=[...words,b.recipient,deadline].map(v=>BigInt(v).toString(16).padStart(64,'0')).join('');
  return {
    chain_key:q.chainKey,from:b.caller,to,data:selector+payload,
    value:b.sellToken===nativeCurrency?(q.maxSellAmount??q.consumedIn):'0'
  };
}

function curveBinding(pool,q,edge) {
  const b=q.executionBinding, {executor,poolCodeSha256,assets}=pool.execution.curveNg;
  if (!evmAddress(pool.poolId) || !evmAddress(executor) || !digestHex(poolCodeSha256) ||
      [pool.poolId,executor].includes(b.caller) || [pool.poolId,executor].includes(b.recipient) ||
      executor===pool.poolId || edge.from_token!==b.sellToken || !Array.isArray(assets) ||
      !assets.every(evmAddress) || new Set(assets).size!==assets.length) return null;
  const sell=assets.indexOf(b.sellToken), buy=assets.indexOf(b.buyToken);
  if (sell<0 || buy<0 || sell===buy) return null;
  return {
    plan_hash:q.planHash,pool:pool.poolId,pool_code_sha256:poolCodeSha256,
    sell_index:sell,buy_index:buy,input:q.consumedIn,minimum_received:q.minBuyAmount,
    transaction:singleTransaction(q,executor,'0x090af877',[sell,buy,q.consumedIn,q.minBuyAmount])
  };
}

function singletonBinding(pool,q,edge,input) {
  const b=q.executionBinding, meta=pool.execution.singleton;
  const {executor,executorCodeSha256,manager,managerCodeSha256,hooks,keyFee,parameters,
    tickSpacing,infinity,poolStateHash,tokenCodeSha256}=meta;
  const currencies=[pool.token0,pool.token1];
  const tokens=currencies.filter(t=>t!==nativeCurrency);
  if (!tokens.every(evmAddress) || pool.token0===pool.token1 ||
      !evmAddress(executor) || !evmAddress(manager) || !(evmAddress(hooks)||hooks===nativeCurrency) ||
      ![executorCodeSha256,managerCodeSha256,poolStateHash].every(digestHex) ||
      !tokenCodeSha256 || tokens.length!==Object.keys(tokenCodeSha256).length ||
      !tokens.every(t=>digestHex(tokenCodeSha256[t])) ||
      !Number.isInteger(keyFee) || keyFee<0 || keyFee>=2**24 || typeof edge.zero_for_one!=='boolean' ||
      (edge.zero_for_one?pool.token0:pool.token1)!==b.sellToken ||
      (edge.zero_for_one?pool.token1:pool.token0)!==b.buyToken ||
      (edge.from_token!=null && edge.from_token!==b.sellToken) ||
      BigInt(input)>=(1n<<127n) || BigInt(q.minBuyAmount)>=(1n<<127n)) return null;
  const v4=pool.protocol===uniswapV4;
  const reserved=[manager,hooks,...currencies];
  let key;
  if (v4) {
    if (infinity!==null || !Number.isInteger(tickSpacing) || tickSpacing<1 || tickSpacing>=32768) return null;
    key=[...currencies,keyFee,tickSpacing,hooks];
  } else {
    if (!evmAddress(infinity?.vault) || !digestHex(infinity.vault_code_sha256) ||
        infinity.is_bin!==(pool.protocol===infinityBin) || reserved.includes(infinity.vault) ||
        typeof parameters!=='string' || !/^0x[0-9a-f]{64}$/.test(parameters)) return null;
    reserved.push(infinity.vault);
    key=[...currencies,hooks,manager,keyFee,parameters];
  }
  if ([executor,b.caller,b.recipient].some(v=>reserved.includes(v)) ||
      [b.caller,b.recipient].includes(executor)) return null;
  const words=[...key,Number(edge.zero_for_one),Number(q.kind==='EXACT_OUT'),input,q.minBuyAmount];
  return {
    transaction:singleTransaction(q,executor,v4?'0x31d2461f':'0xaa5397ac',words),
    executor_code_sha256:executorCodeSha256,manager,manager_code_sha256:managerCodeSha256,
    ...(v4?{}:{infinity}),pool_state_hash:poolStateHash,input_limit:input,output_limit:q.minBuyAmount,
    binding_hash:''
  };
}

export async function singleBuildMatches(build,q,caller,chain) {
  const pool=singleBuildPool(q,chain);
  if (!pool) return false;
  const curve=pool.protocol===curveNg, exactOut=q.kind==='EXACT_OUT';
  const verified=!curve && q.verification?.level==='VERIFIED';
  const fields=new Set([...templateFields,...(exactOut?settlementFields:[])]);
  if (!curve) {
    fields.add('tokenCodeSha256');
    fields.add('nativeRefund');
  }
  if (verified) fields.add('quoteVerificationEvidenceId');
  if (!templateMatchesQuote(build,q,caller,chain,fields)) return false;
  const b=q.executionBinding, route=q.routes[0], edge=(exactOut?route.edges:route.path?.edges)?.[0];
  const version=curve?'xone-curve-ng-swap/1':pool.protocol===uniswapV4?'xone-v4-single/1':'xone-infinity-single/1';
  const input=exactOut?q.maxSellAmount:q.consumedIn;
  if (!edge || edge.pool_id!==pool.poolId || edge.protocol!==pool.protocol || edge.to!==b.buyToken ||
      !quoteVerificationMatches({kind:q.kind,verification:verified?'VERIFIED':'FAST'},q) ||
      !protocolBindingsMatch(q,chain) || !sameJson(b.touchedPoolIds,[pool.poolId]) ||
      !sameJson(b.allowedProtocols,[pool.protocol]) ||
      !sameJson(b.steps,[{routeIndex:0,hopIndex:0,poolId:pool.poolId,protocol:pool.protocol,
        adapterVersion:pool.adapterVersion,protocolViewId:pool.protocolViewId}]) ||
      build.executionAdapterVersion!==version || !evmAddress(b.caller) || !evmAddress(b.recipient) ||
      build.independentExecutionVerified!==verified ||
      (verified && (!q.verification.evidenceId || build.quoteVerificationEvidenceId!==q.verification.evidenceId)) ||
      !Number.isSafeInteger(b.expiresAtMs) || !isHeight(q.snapshotRef.block.timestamp_ms) ||
      BigInt(b.expiresAtMs)/1000n<=BigInt(q.snapshotRef.block.timestamp_ms)/1000n ||
      ![input,q.consumedIn,q.minBuyAmount,q.grossBuyAmount].every(n=>isAmount(n)&&n!=='0') ||
      q.refund!=='0' || route.amount_in!==q.consumedIn || route.amount_out!==q.grossBuyAmount ||
      BigInt(input)<BigInt(q.consumedIn) || BigInt(q.minBuyAmount)>BigInt(q.grossBuyAmount) ||
      (exactOut ? q.buyAmount!==q.minBuyAmount || q.buyAmount!==q.grossBuyAmount || !Array.isArray(q.routeSettlements)
                : q.sellAmount!==input || q.maxSellAmount!==undefined)) return false;
  const bound=curve?curveBinding(pool,q,edge):singletonBinding(pool,q,edge,input);
  if (!bound || !sameJson(build.transaction,bound.transaction) ||
      !sameJson(build.binding,curve?bound:{...bound,binding_hash:build.bindingHash}) ||
      (!curve && !sameJson(build.tokenCodeSha256,pool.execution.singleton.tokenCodeSha256))) return false;
  const native=b.sellToken===nativeCurrency;
  const refund=native && exactOut?{recipient:caller,paidLimit:input,basis:'MSG_VALUE_MINUS_ACTUAL_INPUT'}:null;
  if (!curve && !sameJson(build.nativeRefund,refund)) return false;
  const approval=native?null:{
    status:'UNKNOWN',scope:'CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT',bindingHash:build.bindingHash,
    token:b.sellToken,owner:caller,spender:bound.transaction.to,requiredInput:input,
    observedAllowance:null,authority:'QUOTE_PLAN',additionalApprovalNative:null
  };
  if (!sameJson(build.callerApproval,approval)) return false;
  const {buildHash,...body}=build;
  const [binding,template,identity]=await Promise.all([
    executionDigest(curve?bound:[q.planHash,bound]),executionDigest(body),executionDigestsMatch(q)
  ]);
  return binding===build.bindingHash && template===buildHash && identity;
}
export function estimateCandidatePools(quote, chain) {
  const ids = quote?.quality?.candidatePoolIds ?? quote?.quality?.candidateSearch?.candidatePoolIds;
  if (!Array.isArray(ids) || !ids.length) return [];
  const byId = new Map((chain?.pools || []).map(pool => [pool.poolId, pool.protocol]));
  const grouped = new Map();
  for (const id of new Set(ids)) {
    const protocol = byId.get(id);
    if (!protocol) continue;
    grouped.set(protocol, (grouped.get(protocol) || 0) + 1);
  }
  return [...grouped].sort(([a], [b]) => a.localeCompare(b));
}
export function poolQuoteModes(pool) {
  const estimateOnly = pool.estimateOnlyQuoteModes || [];
  return (pool.quoteModes || [])
    .map(mode => estimateOnly.includes(mode) ? `${mode}（仅估算）` : mode)
    .join(' / ') || '—';
}
const combinationReasons = new Map([
  ['MISSING_V2_SWAP_STATE', '缺少 V2 交换状态'],
  ['MISSING_RAW_BALANCES', '缺少池内实际余额'],
  ['NO_EXACT_OUT_DIRECTION', '没有可用的买入方向'],
  ['DEPLOYMENT_OR_STATE_MISMATCH', '部署或池状态不匹配'],
  ['ROUTING_LIMITS', '受路由配置限制'],
]);

export function poolCombinationText(pool, chainKey) {
  const rules = pool.capabilities?.exactOutCombinations;
  const eligibility = pool.exactOutCombinationEligibility;
  if (!Array.isArray(rules) || !rules.some(rule =>
    rule?.chainKey === chainKey && Array.isArray(rule.protocols) && rule.protocols.includes(pool.protocol)
  ) || eligibility?.scope !== 'POOL_ONLY') return '';
  const {multiHop, orderedSplit, reason} = eligibility;
  if (typeof multiHop !== 'boolean' || typeof orderedSplit !== 'boolean') return '';
  const modes = [];
  if (multiHop) modes.push('多跳');
  if (orderedSplit) modes.push('有序拆单');
  if (modes.length) return `双地址 ExactOut 候选 · ${modes.join('、')}`;
  return `双地址 ExactOut 组合不可用 · ${combinationReasons.get(reason) || reason || '未满足组合条件'}`;
}
export function poolSnapshotPath(chain, pool) {
  if (!chain?.ready || !chain.viewId || !chain.chainKey || !pool?.protocolViewId ||
      !pool.poolId || pool.poolId === '.' || pool.poolId === '..') return null;
  const query = new URLSearchParams({
    chainKey: chain.chainKey, viewId: chain.viewId, protocolViewId: pool.protocolViewId,
  });
  return '/v1/pools/' + encodeURIComponent(pool.poolId) + '?' + query;
}

export function poolSnapshotMatches(data, chain, pool) {
  const block = chain?.snapshotRef?.block;
  const received = data?.snapshotRef?.block;
  return !!poolSnapshotPath(chain, pool) && !!block?.hash &&
    data?.chainKey === chain.chainKey && data.viewId === chain.viewId &&
    data.protocolViewId === pool.protocolViewId && data.graphVersion === chain.graphVersion &&
    data.poolId === pool.poolId && data.pool?.pool_id === pool.poolId &&
    data.pool.chain_key === chain.chainKey && data.pool.protocol === pool.protocol &&
    data.pool.adapter_version === pool.adapterVersion &&
    received?.hash === block.hash && received.chain_key === chain.chainKey &&
    received.number_or_slot === block.number_or_slot &&
    /^[a-f0-9]{64}$/.test(data.stateHash);
}

export function snapshotView(q) {
  const b = q.snapshotRef?.block || {};
  return `${b.chain_key || b.chainKey || q.chainKey || '—'} / ${b.number_or_slot ?? b.numberOrSlot ?? '—'}`;
}

const maxU64 = (1n << 64n) - 1n;

export function headPolicy(value) {
  if (!unsigned64(value)) throw new Error('最大落后量应为 0 至 18446744073709551615 的整数');
  const limit = BigInt(value);
  return {consistency:'HEAD',maxAgeBlocks:limit <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(limit) : limit};
}

// JSON numbers on the wire are u64, including a saturated maxBlock.
export function encodeQuoteRequest(body) {
  return JSON.stringify(body,(key,value)=>{
    if (key !== 'maxAgeBlocks' || typeof value !== 'bigint') return value;
    if (!JSON.rawJSON) throw new Error('当前浏览器无法精确发送该最大落后量');
    return JSON.rawJSON(value.toString());
  });
}

export function parseQuoteResponse(raw) {
  return JSON.parse(raw,(key,value,context)=>{
    // Preserve u64 in paths and fee evidence, too. Rounding would change their hashes.
    if (typeof value === 'number' && !Number.isSafeInteger(value) &&
        unsigned64(context?.source)) return BigInt(context.source);
    return value;
  });
}

function isHeight(n) {
  return typeof n === 'bigint' ? n >= 0n && n <= maxU64 : Number.isSafeInteger(n) && n >= 0;
}

export function quoteFreshnessMatches(fields,q) {
  const block=q.snapshotRef?.block, head=q.observedHead, policy=fields.statePolicy;
  if (block?.chain_key !== fields.chainKey || !isHeight(block.number_or_slot) || !isHeight(q.stateAgeMs) ||
      q.finality !== 'UNKNOWN') return false;
  if (q.estimateOnly ? q.validity != null : !snapshotTimestamp({block:{timestampMs:q.validity?.expiresAtMs}})) return false;
  if (!policy) return q.statePolicy == null && head === null && q.observedAtMs === null &&
    q.stateAgeBlocks === null && (q.estimateOnly || q.validity.maxBlock === null);
  if (q.statePolicy?.consistency !== 'HEAD' || q.statePolicy.maxAgeBlocks !== policy.maxAgeBlocks ||
      head?.chain_key !== fields.chainKey || !isHeight(head.number_or_slot) || !isHeight(q.stateAgeBlocks) ||
      !snapshotTimestamp({block:{timestampMs:q.observedAtMs}}) || !head.hash || !block.hash) return false;
  const lag=BigInt(head.number_or_slot)-BigInt(block.number_or_slot);
  if (lag !== BigInt(q.stateAgeBlocks) || lag > BigInt(policy.maxAgeBlocks) ||
      (lag === 0n && head.hash !== block.hash) || (lag === 1n && head.parent_hash !== block.hash)) return false;
  const max=BigInt(block.number_or_slot)+BigInt(policy.maxAgeBlocks);
  return q.estimateOnly || (isHeight(q.validity.maxBlock) && BigInt(q.validity.maxBlock) === (max > maxU64 ? maxU64 : max));
}

export function quoteFreshnessRows(q) {
  const unit=q.chainKey.startsWith('solana:') ? '槽位' : '区块';
  const rows=[['响应时快照年龄',`${q.stateAgeMs} 毫秒`],['最终性','未知（无独立最终性证明）']];
  if (q.observedHead) {
    rows.push(['链头观测',`${unit} ${q.observedHead.number_or_slot} · ${snapshotTimestamp({block:{timestampMs:q.observedAtMs}})}`],
      ['快照落后量',`${q.stateAgeBlocks} / ${q.statePolicy.maxAgeBlocks} ${unit}`]);
  } else rows.push(['链头观测','未请求，仅使用本地快照']);
  if (!q.estimateOnly) {
    rows.push(['报价到期时间',new Date(q.validity.expiresAtMs).toISOString()]);
    if (q.validity.maxBlock != null) rows.push(['链头上限',`${unit} ${q.validity.maxBlock}`]);
  }
  return rows;
}

export function snapshotHistoryGaps(quote) {
  const gaps = quote.quality?.historyGaps;
  const archive = quote.quality?.historyGapArchive;
  const details = [];
  const unit = quote.chainKey?.startsWith('solana:') ? '槽位' : '区块';
  if (Array.isArray(gaps) && gaps.length) {
    const ranges = gaps.map(({from, to}) => from === to ? String(from) : `${from}–${to}`);
    details.push(`${unit} ${ranges.join('、')}`);
  }
  if (archive && Number.isSafeInteger(archive.through) && archive.through > 0) {
    details.push(`历史归档至第 ${archive.through} 条`);
  }
  return details.length ? details.join('，') : null;
}
export function snapshotTimestamp(snapshot) {
  const timestamp = snapshot?.block?.timestamp_ms ?? snapshot?.block?.timestampMs;
  if (!Number.isSafeInteger(timestamp) || timestamp <= 0) return null;
  const date = new Date(timestamp);
  return Number.isNaN(date.getTime()) ? null : `${date.toISOString().split('.')[0].replace('T', ' ')} UTC`;
}
export function escapeHtml(value) {
  return String(value).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
}

export function protocolBindingsMatch(quote,chain) {
  return Object.entries(quote?.protocolViewIds||{}).every(([key,id])=>{
    const view=(chain?.protocolViews||[]).find(p=>`${p.protocol}@${p.adapterVersion}`===key);
    return view?.ready===true && view.viewId===id;
  });
}

// Match xone_domain::hash. JSON.stringify by itself reorders integer-like keys.
function canonicalJson(value) {
  if (typeof value === 'bigint') return value.toString();
  if (typeof value === 'number' && !Number.isSafeInteger(value)) {
    throw new RangeError('交易计划包含无法精确核对的数值');
  }
  if (Array.isArray(value)) return '[' + value.map(canonicalJson).join(',') + ']';
  if (value && typeof value === 'object') {
    const keys = Object.keys(value).sort((a,b)=>{
      for (let i=0;i<Math.min(a.length,b.length);i++) {
        const diff=a.codePointAt(i)-b.codePointAt(i);
        if (diff) return diff;
      }
      return a.length-b.length;
    });
    return '{' + keys.map(key=>JSON.stringify(key)+':'+canonicalJson(value[key])).join(',') + '}';
  }
  return JSON.stringify(value);
}

async function executionDigest(value) {
  const json = canonicalJson(value).replace(/[<>&\u2028\u2029]/g,
    c=>'\\u'+c.charCodeAt(0).toString(16).padStart(4,'0'));
  return sha256Hex(new TextEncoder().encode(json));
}

async function sha256Hex(data) {
  const bytes = await crypto.subtle.digest('SHA-256',data);
  return Array.from(new Uint8Array(bytes),x=>x.toString(16).padStart(2,'0')).join('');
}

async function quoteIdentityMatches(q) {
  const exactOut=q.kind==='EXACT_OUT', ranking=q.quality?.costRanking;
  const identity={
    request_hash:q.requestHash, plan_hash:q.planHash, expires:q.validity.expiresAtMs,
    execution_binding_hash:q.executionBindingHash
  };
  let basis=q;
  if (q.executionSelectionHash) {
    if (ranking?.executionSelection?.selectionHash!==q.executionSelectionHash ||
        ranking.executionSelection.basisPlanHash!==q.planHash || ranking.executionSelection.kind!==q.routeKind ||
        canonicalJson(ranking.executionSelection.steps)!==canonicalJson(q.routes) ||
        q.routeSettlements!==undefined || q.routeSettlementHash!==undefined) return false;
    basis=q.quality.orderedExecution ?? q.quality.sharedBasis;
    if (basis?.planHash!==q.planHash) return false;
    identity.execution_selection_hash=q.executionSelectionHash;
  }
  if (basis.routeSettlements!==undefined || basis.routeSettlementHash!==undefined || exactOut) {
    if (!Array.isArray(basis.routeSettlements)) return false;
    const tag=exactOut?'exact-out-route-settlement/v1':'exact-in-route-settlement/v1';
    identity.route_settlement_hash=await executionDigest([tag,q.planHash,basis.routeSettlements]);
    if (identity.route_settlement_hash!==basis.routeSettlementHash) return false;
  }
  if (ranking?.version==='xone-solana-candidate-execution-costs/1' && ranking.selectedExecution) {
    identity.solana_fee_binding={evidence_hash:ranking.selectedExecution.bindingHash,
      cost_adjustment_applied:ranking.costAdjustmentApplied};
  }
  if (ranking?.solanaSingleRouteComparison!==undefined) {
    if (!identity.solana_fee_binding || !await solanaComparisonMatches(q,ranking)) return false;
    identity.solana_fee_binding.single_route_comparison_hash=await executionDigest(ranking.solanaSingleRouteComparison);
  }
  if (q.verification?.level==='VERIFIED') {
    identity.verified_execution_block_hash=q.verification.executionContextBlockHash;
    identity[q.chainKey.startsWith('solana:')?'verified_solana_evidence_id':'verified_evm_evidence_id']=q.verification.evidenceId;
  }
  return q.quoteId===(exactOut?'xo-':'')+await executionDigest(identity);
}

function withinRequestedAmounts(fields,q) {
  if (!Number.isInteger(fields.slippageBps) || fields.slippageBps<0 || fields.slippageBps>10000 ||
      ![q.consumedIn,q.grossBuyAmount,q.minBuyAmount,q.refund].every(isAmount)) return false;
  const bps=BigInt(fields.slippageBps), input=BigInt(q.consumedIn), gross=BigInt(q.grossBuyAmount);
  if (fields.kind==='EXACT_IN') {
    // An executor may enforce a stricter minimum than the rounded floor.
    const minimum=BigInt(q.minBuyAmount);
    return q.sellAmount===fields.sellAmount && isAmount(q.sellAmount) &&
      input+BigInt(q.refund)===BigInt(q.sellAmount) &&
      minimum<=gross && minimum>=gross*(10000n-bps)/10000n;
  }
  if (fields.kind!=='EXACT_OUT' || q.buyAmount!==fields.buyAmount || q.minBuyAmount!==q.buyAmount ||
      q.inputBudget!==fields.maxSellAmount || q.requiredSellAmount!==q.consumedIn ||
      !isAmount(q.inputBudget) || !isAmount(q.maxSellAmount)) return false;
  const cap=BigInt(q.maxSellAmount);
  return gross>=BigInt(q.buyAmount) && input<=cap && cap<=BigInt(q.inputBudget) &&
    cap<=(input*(10000n+bps)+9999n)/10000n;
}

export async function executionBindingMatches(fields,q,chain) {
  if (q?.quality?.orderedSingleRouteComparison !== undefined ||
      q?.costs?.sourceEvidence?.orderedSingleRouteComparisonHash !== undefined) {
    if (!(await evmComparisonRows(fields,q,true)).length) return false;
  }
  if (!fields.caller && !fields.recipient) {
    return q?.estimateOnly===true && q.quoteId===undefined &&
      q.executionBinding===undefined && q.executionBindingHash===undefined;
  }
  const b=q?.executionBinding;
  if (!b || q.estimateOnly || !q.validity || !q.costs || !Array.isArray(q.routes) || !q.routes.length ||
      !Array.isArray(chain?.pools) || !Array.isArray(b.steps) ||
      b.version!=='xone-execution-binding/1' || b.mode!==fields.kind || q.kind!==fields.kind ||
      q.chainKey!==fields.chainKey || chain?.chainKey!==q.chainKey || q.quoteViewId!==chain.viewId ||
      !protocolBindingsMatch(q,chain) || b.expiresAtMs!==q.validity.expiresAtMs ||
      b.executionSelectionHash!==(q.executionSelectionHash??null) || b.maxSellAmount!==(q.maxSellAmount??null)) return false;
  for (const key of ['caller','recipient','sellToken','buyToken']) {
    if (!fields[key] || b[key]!==fields[key]) return false;
  }
  for (const key of ['chainKey','planHash','requestHash','quoteViewId','consumedIn','grossBuyAmount','minBuyAmount','refund']) {
    if (typeof q[key]!=='string' || !q[key] || b[key]!==q[key]) return false;
  }
  if (!withinRequestedAmounts(fields,q)) return false;
  return executionStepsMatch(q,chain,fields.constraints?.maxHops) && executionDigestsMatch(q);
}

function executionStepsMatch(q,chain,maxHops) {
  const b=q.executionBinding;
  if (maxHops!==undefined && (!Number.isSafeInteger(maxHops) || maxHops<1)) return false;
  const depths=[];
  const protocols=new Set(), touched=new Set(), views=new Set();
  const pools=new Map(chain.pools.map(p=>[p.poolId,p]));
  let index=0;
  for (const [routeIndex,route] of q.routes.entries()) {
    const edges=route?.path?.edges ?? route?.edges;
    if (!Array.isArray(edges) || !edges.length) return false;
    // Follow token flow through a split or merge. Pool-state dependencies
    // impose execution order but do not add hops to the token path.
    const parents=q.executionSelectionHash ? route.inputFromSteps : [];
    if (!Array.isArray(parents)) return false;
    let upstream=0;
    for (const parent of parents) {
      if (!Number.isSafeInteger(parent) || parent<0 || parent>=routeIndex) return false;
      upstream=Math.max(upstream,depths[parent]);
    }
    const depth=upstream+edges.length;
    if (maxHops!==undefined && depth>maxHops) return false;
    depths.push(depth);
    for (const [hopIndex,edge] of edges.entries()) {
      const step=b.steps[index++], pool=pools.get(edge?.pool_id);
      if (!step || !pool?.available || step.routeIndex!==routeIndex || step.hopIndex!==hopIndex ||
          step.poolId!==pool.poolId || step.protocol!==edge.protocol || step.protocol!==pool.protocol ||
          !step.adapterVersion || step.adapterVersion!==pool.adapterVersion ||
          !step.protocolViewId || step.protocolViewId!==pool.protocolViewId) return false;
      const key=step.protocol+'@'+step.adapterVersion;
      if (q.protocolViewIds?.[key]!==step.protocolViewId) return false;
      views.add(key);
      touched.add(step.poolId);
      protocols.add(step.protocol);
    }
  }
  if (index!==b.steps.length || views.size!==Object.keys(q.protocolViewIds).length ||
      JSON.stringify([...protocols])!==JSON.stringify(b.allowedProtocols) ||
      JSON.stringify([...touched])!==JSON.stringify(b.touchedPoolIds)) return false;
  return true;
}

async function executionDigestsMatch(q) {
  const b=q.executionBinding;
  if (!globalThis.crypto?.subtle) throw new Error('核对交易计划需要 HTTPS 或本机浏览器环境');
  if (q.costs.chainFeeCompleteness === arbitrumScope && !await arbitrumCommitmentMatches(q)) return false;
  const [routes,costs,binding]=await Promise.all([q.routes,q.costs,b].map(executionDigest));
  return routes===b.routesHash && costs===b.costsHash && binding===q.executionBindingHash && quoteIdentityMatches(q);
}

export function executionBindingRows(q) {
  const b=q.executionBinding;
  return [
    ['执行顺序',b.steps.map(s=>`${s.routeIndex+1}.${s.hopIndex+1} ${s.poolId}`).join(' → ')],
    ['池适配器',[...new Set(b.steps.map(s=>s.protocol+' · '+s.adapterVersion))].join(' / ')],
    ['执行绑定',b.version+' · '+q.executionBindingHash],
  ];
}

export function singlePreparationPool(quote,chain) {
  const routes=quote?.routes||[];
  if(routes.length!==1)return null;
  const edges=routes[0].path?.edges||routes[0].edges||[];
  if(edges.length!==1)return null;
  return (chain?.pools||[]).find(pool=>pool.available&&pool.poolId===edges[0].pool_id&&pool.protocol===edges[0].protocol)||null;
}

export function solanaAtomicPreparationAvailable(quote, chain) {
  if (!quote?.chainKey?.startsWith('solana:') || quote.chainKey !== chain?.chainKey) return false;
  const paths = (quote.routes || []).map(route => route.path?.edges || route.edges || []);
  const edges = paths.flat();
  if (paths.some(path => !path.length) || edges.length < 2 || edges.length > 8) return false;
  if (quote.kind === 'EXACT_OUT' && (quote.routes.some(route =>
    route.target_output != null || Object.keys(route.intermediate_surplus || {}).length) ||
    (quote.buyAmount != null && quote.grossBuyAmount !== quote.buyAmount))) return false;
  return edges.every(edge => (chain.pools || []).some(pool => pool.available &&
    pool.poolId === edge.pool_id && pool.protocol === edge.protocol &&
    pool.execution?.solanaAtomicRoutePreparation === true));
}

export function solanaAtomicSimulationAvailable(quote, chain) {
  return solanaAtomicPreparationAvailable(quote, chain) && quote.routes.every(route =>
    (route.path?.edges || route.edges).every(edge => chain.pools.some(pool =>
      pool.poolId === edge.pool_id && pool.protocol === edge.protocol &&
      pool.execution?.solanaAtomicRouteSimulation === true)));
}

export function solanaAtomicPreparationMatches(prepared, quote, caller) {
  const block = quote?.snapshotRef?.block;
  const exactOut = quote?.kind === 'EXACT_OUT';
  if (!block?.hash || prepared?.quoteId !== quote.quoteId || prepared.quoteKind !== quote.kind ||
      prepared.planHash !== quote.planHash || prepared.quoteViewId !== quote.quoteViewId ||
      prepared.snapshotRef?.block?.hash !== block.hash ||
      prepared.snapshotRef.block.number_or_slot !== block.number_or_slot ||
      prepared.snapshotRef.block.chain_key !== block.chain_key ||
      prepared.exactOut !== exactOut || prepared.quotedInput !== quote.consumedIn ||
      prepared.quotedOutput !== quote.grossBuyAmount ||
      prepared.allocationLimit !== (exactOut ? quote.maxSellAmount : quote.minBuyAmount) ||
      prepared.requiredSigners?.length !== 1 || prepared.requiredSigners[0] !== caller ||
      !Array.isArray(prepared.routeLegs) || !Array.isArray(prepared.routePathEnds) ||
      prepared.routePathEnds.length !== quote.routes.length) return false;
  let start = 0;
  for (const [index, route] of quote.routes.entries()) {
    const path = route.path || route;
    const end = start + path.edges.length;
    const legs = prepared.routeLegs.slice(start, end);
    if (prepared.routePathEnds[index] !== end || legs.length !== path.edges.length ||
        legs[0]?.input !== route.amount_in || legs.at(-1)?.output !== route.amount_out) return false;
    for (const [i, edge] of path.edges.entries()) {
      const leg = legs[i];
      const pair = edge.orca_two_hop ? 'FIRST' : path.edges[i-1]?.orca_two_hop ? 'SECOND' : null;
      if (leg.poolId !== edge.pool_id || leg.protocol !== edge.protocol ||
          leg.sellToken !== path.tokens[i] || leg.buyToken !== path.tokens[i+1] ||
          (leg.orcaTwoHop ?? null) !== pair || (i && legs[i-1].output !== leg.input) ||
          (exactOut && (path.amounts[i] !== leg.input || path.amounts[i+1] !== leg.output))) return false;
    }
    start = end;
  }
  return start === prepared.routeLegs.length;
}


const computeBudgetProgram='ComputeBudget111111111111111111111111111111';
function swapBudgetMatches(q, budget, total) {
  const price=q.searchPolicyLimits?.solanaComputeUnitPriceMicroLamports;
  if (price===undefined || price==='0') {
    return budget.computeUnitPriceMicroLamports===undefined && budget.priorityFeeLamports===undefined;
  }
  if (!unsigned64(price) || BigInt(price)>maxU64/1400000n || !unsigned64(total)) return false;
  const legs=q.routes?.flatMap(route=>(route.path || route).edges);
  if (!legs?.length || legs.length>8) return false;
  const concentrated=legs.some(edge=>/^(orca-whirlpools-|raydium-clmm-)/.test(edge.protocol));
  const limit=concentrated?1400000:Math.min(1400000,legs.length*200000);
  const priority=(BigInt(limit)*BigInt(price)+999999n)/1000000n;
  return budget.computeUnitLimit===limit && budget.computeUnitPriceMicroLamports===price &&
    budget.priorityFeeLamports===String(priority) && priority<=BigInt(total);
}

// Single-hop executions have no route metadata. One multi-hop path is also
// a single-route baseline. Never infer a split from the number of swaps.
function solanaPathCount(execution) {
  const {routeLegs:legs,routePathEnds:ends}=execution;
  if (legs===undefined && ends===undefined && execution.routeIntermediateBalancesReconciled===undefined) return 1;
  if (!Array.isArray(legs) || legs.length<2 || legs.length>8 || !Array.isArray(ends) ||
      ends.at(-1)!==legs.length || execution.routeIntermediateBalancesReconciled!==true) return 0;
  let start=0, input=0n, output=0n;
  for (const end of ends) {
    if (!Number.isInteger(end) || end<=start || end>legs.length ||
        legs[start]?.sellToken!==execution.sellToken || legs[end-1]?.buyToken!==execution.buyToken) return 0;
    for (let i=start;i<end;i++) {
      const leg=legs[i];
      if (!leg?.poolId || !leg.protocol || !leg.sellToken || !leg.buyToken ||
          !unsigned64(leg.input) || !unsigned64(leg.output) || leg.input==='0' || leg.output==='0' ||
          (i>start && (leg.sellToken!==legs[i-1].buyToken || leg.input!==legs[i-1].output))) return 0;
    }
    input+=BigInt(legs[start].input);
    output+=BigInt(legs[end-1].output);
    start=end;
  }
  return String(input)===execution.actualInput && String(output)===execution.actualOutput ? ends.length : 0;
}

function solanaComparisonFee(q,ranking,e) {
  const {feeAtoms,feeBank:bank,tokenValuation:price}=e;
  if (!unsigned64(feeAtoms) || bank.networkFeeLamports!==feeAtoms) return null;
  if (e.routeLegs) {
    if (!swapBudgetMatches({...q,routes:[{edges:e.routeLegs}]},bank,feeAtoms)) return null;
  } else if (bank.computeUnitPriceMicroLamports!==undefined) {
    // A direct execution doesn't carry its pool protocol. The only legal
    // single-swap limits are CPMM's 200k and concentrated liquidity's 1.4M.
    const units=bank.computeUnitLimit, micro=bank.computeUnitPriceMicroLamports;
    if (![200000,1400000].includes(units) || !unsigned64(micro) ||
        micro!==q.searchPolicyLimits.solanaComputeUnitPriceMicroLamports ||
        bank.priorityFeeLamports!==String((BigInt(units)*BigInt(micro)+999999n)/1000000n) ||
        BigInt(bank.priorityFeeLamports)>BigInt(feeAtoms)) return null;
  }
  const token=q.feeAdjustedAmount.token;
  if (token==='So11111111111111111111111111111111111111112' &&
      e[q.kind==='EXACT_OUT'?'sourceTokenProgram':'destinationTokenProgram']!=='TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA') return null;
  if (token==='native:solana:sol' || token==='So11111111111111111111111111111111111111112') {
    return price==null ? BigInt(feeAtoms) : null;
  }
  const chosen=ranking.selectedExecution.tokenValuation, ratio=price?.ratios;
  const block=q.snapshotRef.block;
  if (!ratio || !chosen || ratio.token!==token || !sameJson(ratio,chosen.ratios) ||
      !sameJson(ratio.anchor,{chain_key:q.chainKey,genesis_hash:e.genesisHash,block_number:block.number_or_slot,
        block_hash:block.hash,parent_hash:block.parent_hash,timestamp_ms:block.timestamp_ms}) ||
      ratio.authority!=='CONFIGURED_ORACLE_SIGNER_QUORUM' || ratio.priceTimePolicy!=='QUOTE_TIME_WITH_FINALIZED_BANK_ANCHOR' ||
      ![ratio.observedAtMs,ratio.validUntilMs,price.pricedAtMs,block.timestamp_ms,q.validity?.expiresAtMs,price.publicationRevision].every(isHeight) ||
      ratio.observedAtMs>block.timestamp_ms || price.pricedAtMs<block.timestamp_ms ||
      ratio.validUntilMs<=price.pricedAtMs || ratio.validUntilMs<=q.validity.expiresAtMs ||
      price.pricedAtMs!==chosen.pricedAtMs || !/^[a-f0-9]{64}$/.test(price.priceBookHash) || price.priceBookHash!==ranking.priceBookHash ||
      price.publicationRevision!==ranking.publicationRevision || (ratio.publicationRevision??0)!==price.publicationRevision ||
      !isAmount(ratio.tokenAtoms) || !isAmount(ratio.nativeAtoms) || ratio.nativeAtoms==='0' || ratio.tokenAtoms==='0') return null;
  const denominator=BigInt(ratio.nativeAtoms);
  const fee=(BigInt(feeAtoms)*BigInt(ratio.tokenAtoms)+denominator-1n)/denominator;
  return price.feeTokenAtoms===String(fee) ? fee : null;
}

async function solanaComparisonMatches(q,ranking) {
  const {selectedExecution:selected,candidateExecutions:candidates,solanaSingleRouteComparison:comparison}=ranking;
  const b=q.executionBinding, out=q.kind==='EXACT_OUT', block=q.snapshotRef?.block;
  if (!comparison || !b || !q.chainKey?.startsWith('solana:') || !block?.hash || !selected?.genesisHash ||
      ranking.selectedPlanHash!==q.planHash || !candidates || Object.keys(candidates).length>16 || !sameJson(candidates[q.planHash],selected) ||
      !sameJson(q.costs?.sourceEvidence,selected) || selected.planHash!==q.planHash ||
      !Array.isArray(q.routes) || q.routes.length<2 || solanaPathCount(selected)!==q.routes.length ||
      selected.actualInput!==q.consumedIn || selected.actualOutput!==q.grossBuyAmount ||
      !q.feeAdjustedAmount?.rankingApplied || !quoteFeesMatch({...b,kind:b.mode},q) ||
      (out && !unsigned64(q.buyAmount))) return false;
  const expected=BigInt(q.feeAdjustedAmount.signedAmountAtoms);
  let best=null, winner=null;
  for (const [plan,e] of Object.entries(candidates)) {
    if (!e || !/^[a-f0-9]{64}$/.test(plan) || e.planHash!==plan || e.quoteViewId!==q.quoteViewId ||
        !sameJson(e.snapshotRef,q.snapshotRef) || e.genesisHash!==selected.genesisHash ||
        e.quoteBankCoverage?.authority!=='OWNER_VERSIONED_QUOTE_ACCOUNTS' ||
        e.feeBank?.slot!==block.number_or_slot || e.feeBank?.blockhash!==block.hash ||
        e.feeBank.computeUnitPriceMicroLamports!==selected.feeBank?.computeUnitPriceMicroLamports ||
        ['caller','recipient','sellToken','buyToken'].some(key=>!b[key] || e[key]!==b[key])) return false;
    const {bindingHash,...body}=e;
    if (bindingHash!==await executionDigest(body)) return false;
    if (e.rejection!=null) {
      if (e.rejection.sourceBankUnchanged!==true || e.actualInput!=null || e.actualOutput!=null ||
          e.feeAtoms!=null || e.tokenValuation!=null) return false;
      continue;
    }
    const paths=solanaPathCount(e);
    if (!paths || !unsigned64(e.actualInput) || !unsigned64(e.actualOutput) ||
        e.actualInput==='0' || e.actualOutput==='0' || (out ? e.targetOutput!==q.buyAmount ||
          BigInt(e.actualOutput)<BigInt(q.buyAmount) || (e.routeLegs && e.actualOutput!==q.buyAmount)
          : e.actualInput!==q.consumedIn || e.targetOutput!=null)) return false;
    const fee=solanaComparisonFee(q,ranking,e);
    if (fee===null) return false;
    const score=out ? BigInt(e.actualInput)+fee : BigInt(e.actualOutput)-fee;
    if (plan===q.planHash) winner=score;
    if (out ? score<expected : score>expected) return false;
    if (paths===1 && (!best || (score===best.score ? plan<best.plan :
        out ? score<best.score : score>best.score))) best={plan,score,bindingHash};
  }
  if (!best || winner===null || String(winner)!==q.feeAdjustedAmount.signedAmountAtoms) return false;
  return sameJson(comparison,{
    scope:'EVALUATED_SAME_BANK_SOLANA_SINGLE_ROUTES',token:q.feeAdjustedAmount.token,
    selectedPlanHash:q.planHash,selectedEvidenceHash:selected.bindingHash,singlePlanHash:best.plan,
    singleEvidenceHash:best.bindingHash,selectedObjectiveAtoms:String(winner),singleObjectiveAtoms:String(best.score),
    improvementAtoms:String(out ? best.score-winner : winner-best.score),
  });
}

export async function solanaSingleRouteRows(fields,q) {
  const comparison=q.quality?.costRanking?.solanaSingleRouteComparison;
  if (!comparison || q.chainKey!==fields.chainKey || !q.validity ||
      ['caller','recipient','sellToken','buyToken'].some(key=>fields[key]!==q.executionBinding?.[key]) ||
      !quoteFeesMatch(fields,q) || !await quoteIdentityMatches(q)) return [];
  const out=q.kind==='EXACT_OUT';
  return [
    [out?'本次已计价单路径最低含费输入':'本次已计价单路径最高扣费后输出',
      `${comparison.singleObjectiveAtoms}（最小单位，同一 Bank）`],
    ['拆单与最佳单路径对比',comparison.improvementAtoms==='0'?'计入网络费后持平':
      `计入网络费后${out?'少付':'多收'} ${comparison.improvementAtoms}（最小单位）`],
  ];
}

export function solanaPriorityText(budget) {
  return budget?.priorityFeeLamports===undefined?'':'其中优先费 '+budget.priorityFeeLamports+
    ' lamports（'+budget.computeUnitLimit+' CU × '+budget.computeUnitPriceMicroLamports+' 微 lamports/CU，向上取整）';
}

function budgetInstruction(tag,value,size) {
  const bytes=new Uint8Array(size+1);
  bytes[0]=tag;
  for (let i=1;i<=size;i++,value>>=8n) bytes[i]=Number(value&255n);
  return {programId:computeBudgetProgram,accounts:[],dataBase64:encodeBase64(bytes)};
}

// Rebuild the backend's legacy single-signer message so hidden or reordered
// budget instructions cannot override the displayed fee.
function solanaBytes(key, size) {
  if (typeof key!=='string' || key.length>Math.ceil(size*8/Math.log2(58))) return null;
  let n=0n;
  for (const c of key) {
    const digit='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'.indexOf(c);
    if (digit<0) return null;
    n=n*58n+BigInt(digit);
  }
  const raw=[];
  for (;n;n>>=8n) raw.unshift(Number(n&255n));
  raw.unshift(...Array(key.match(/^1*/)[0].length).fill(0));
  return raw.length===size ? raw : null;
}

export const receiptStates=Object.freeze({
  SUBMITTING:'正在发送或结果待核对', SUBMITTED:'RPC已接受，等待链上确认',
  UNKNOWN:'发送或链上状态不明确，按签名查询', PROCESSED:'已处理，等待确认',
  RECEIPT_PENDING:'链上状态已返回，等待回执校验', CONFIRMED:'已确认，等待最终确认',
  FINALIZED:'已最终确认', FAILED:'链上执行失败', EXPIRED:'有效期已过且当前节点未观察到签名',
  SETTLEMENT_MISMATCH:'链上回执或收付不一致'
});

function receiptWitnessMatches(r) {
  const w=r.witness;
  if (Object.hasOwn(r,'legacyObservationHash') &&
      (!w?.block || !digestHex(r.legacyObservationHash))) return false;
  if (w==null) return true; // Includes journal entries written before witness support.
  const hasBlock=Object.hasOwn(w,'block');
  if (typeof w!=='object' || Array.isArray(w) || Object.keys(w).length!==(hasBlock?5:4) ||
      ![w.primaryFingerprint,w.witnessFingerprint,w.observationHash,r.transactionSha256].every(digestHex) ||
      w.primaryFingerprint===w.witnessFingerprint || !Number.isSafeInteger(w.slot) ||
      w.slot<0 || w.slot!==r.slot || r.confirmationStatus!=='finalized') return false;
  if (hasBlock) {
    const b=w.block;
    if (!b || typeof b!=='object' || Array.isArray(b) ||
        Object.keys(b).length!==(Object.hasOwn(b,'ancestry')?7:6) ||
        !solanaBytes(b.blockhash,32)?.some(Boolean) || !solanaBytes(b.previousBlockhash,32)?.some(Boolean) ||
        b.blockhash===b.previousBlockhash || !Number.isSafeInteger(b.parentSlot) || b.parentSlot<0 ||
        b.parentSlot>=w.slot || !Number.isSafeInteger(b.signatureCount) || b.signatureCount>65536 ||
        !Number.isSafeInteger(b.signatureIndex) || b.signatureIndex<0 || b.signatureIndex>=b.signatureCount ||
        !digestHex(b.signaturesHash)) return false;
  }
  if (r.state==='FAILED') return Boolean(r.failureFee && failedFeeMatches(r));
  return r.state==='FINALIZED' && r.error==null && r.failureFee==null &&
    r.settlement?.transactionSha256===r.transactionSha256;
}

// Signed SBF runs on the same captured state. Compute the expected commitment
// locally before submission, retaining neither the wire nor all post accounts.
export async function solanaReplayBinding(evidence,signed) {
  const {evidenceHash,...body}=evidence;
  if (evidenceHash!==signed.evidenceHash || body.preparationHash!==signed.preparationHash ||
      body.signed!==false || body.submitted!==false || body.success!==true ||
      body.costs?.transactionSha256!==body.transactionSha256 || !Array.isArray(body.postAccounts) ||
      await executionDigest(body.postAccounts)!==body.postAccountsHash ||
      await executionDigest(body)!==evidenceHash) throw Error('独立模拟摘要与待签交易不一致。');
  const {signature,transactionSha256,messageSha256,preparationHash}=signed;
  const signedEvidenceHash=await executionDigest({...body,signed:true,walletSignature:signature,
    transactionSha256,messageSha256,costs:{...body.costs,transactionSha256}});
  const {bankSha256,runtimeManifestSha256,workerSha256,postAccountsHash,accountSource,
    actualInput,actualOutput,feeLamports,unitsConsumed}=body;
  return executionDigest({modelVersion:'xone-solana-signed-sbf/1',signature,transactionSha256,
    messageSha256,preparationHash,unsignedEvidenceHash:evidenceHash,signedEvidenceHash,
    bankSha256,runtimeManifestSha256,workerSha256,postAccountsHash,accountSource,
    actualInput,actualOutput,feeLamports,unitsConsumed,signed:true,submitted:false,
    independentProductionVerification:false});
}

// The original witness can be reconstructed even after a page reload. A v2
// receipt from before the upgrade API has no such link and cannot replace v1.
function originalWitness(r) {
  if (!r.witness?.block || !digestHex(r.legacyObservationHash)) return null;
  const {primaryFingerprint,witnessFingerprint,slot}=r.witness;
  return {primaryFingerprint,witnessFingerprint,slot,observationHash:r.legacyObservationHash};
}

async function blockLinkMatches(r) {
  if (!Object.hasOwn(r,'legacyObservationHash')) return true;
  return Boolean(originalWitness(r)) && r.witness.observationHash===await executionDigest([
    'xone-solana-receipt-witness/2',r.legacyObservationHash,r.witness.block]);
}

function settlementAncestryMatches(block,slot,anchor) {
  const path=block?.ancestry;
  if (!Array.isArray(path) || path.length<1 || path.length>160 ||
      path[0]?.slot!==anchor.slot || path[0]?.blockhash!==anchor.blockhash ||
      !Number.isSafeInteger(slot) || !solanaBytes(block.blockhash,32)?.some(Boolean)) return false;
  const seen=new Set([block.blockhash]);
  let child=block;
  for (let i=path.length-1;i>=0;i--) {
    const b=path[i];
    if (!fields(b,['slot','blockhash','parentSlot','previousBlockhash']) ||
        !Number.isSafeInteger(b.slot) || b.slot>=slot || child.parentSlot!==b.slot ||
        child.previousBlockhash!==b.blockhash || seen.has(b.blockhash) ||
        !solanaBytes(b.blockhash,32)?.some(Boolean)) return false;
    seen.add(b.blockhash);
    child=b;
    slot=b.slot;
  }
  return Number.isSafeInteger(child.parentSlot) && child.parentSlot>=0 && child.parentSlot<slot &&
    !seen.has(child.previousBlockhash) && Boolean(solanaBytes(child.previousBlockhash,32)?.some(Boolean));
}

function expiryMatches(r) {
  const e=r.error;
  if (e==null || !Object.hasOwn(e,'expiryReview')) return true;
  const x=e.expiryReview,fee=r.feePreflight,original=fee?.finalizedBlockReview;
  // Older public receipts may lack the pre-send review or the entire
  // preflight. Require every available binding, including legacy limits.
  const minimum=fee==null ? 0 : fee.minimumSendContextSlot;
  return r.state==='EXPIRED' && r.slot==null && r.confirmationStatus==null &&
    r.settlement==null && r.failureFee==null && r.witness==null && r.legacyObservationHash==null &&
    fields(e,['code','height','expiryReview']) && e.code==='SIGNATURE_NOT_OBSERVED' &&
    fields(x,['primaryFingerprint','witnessFingerprint','lastValidBlockHeight','primaryHeight',
      'witnessHeight','primaryContextSlot','witnessContextSlot']) &&
    digestHex(x.primaryFingerprint) && digestHex(x.witnessFingerprint) &&
    x.primaryFingerprint!==x.witnessFingerprint &&
    (!original || (original.primaryFingerprint===x.primaryFingerprint &&
      (original.witnessFingerprint===null || original.witnessFingerprint===x.witnessFingerprint))) &&
    [minimum,x.lastValidBlockHeight,x.primaryHeight,x.witnessHeight,x.primaryContextSlot,x.witnessContextSlot]
      .every(n=>Number.isSafeInteger(n) && n>=0) &&
    ((!original && (fee==null || !Object.hasOwn(fee,'blockhashValidity'))) ||
      x.lastValidBlockHeight===fee?.blockhashValidity?.lastValidBlockHeight) && e.height===x.primaryHeight &&
    Math.min(x.primaryHeight,x.witnessHeight)>x.lastValidBlockHeight &&
    Math.min(x.primaryContextSlot,x.witnessContextSlot)>=minimum;
}

const solanaFeeV2='xone-solana-fee-preflight/2';
const slotOrHeight=n=>Number.isSafeInteger(n) && n>=0;
function dispatchMatches(r) {
  const fee=r.feePreflight,skipped=Object.hasOwn(r,'localSendSkipped');
  const initial=r.error?.code==='TRANSACTION_LOCAL_SEND_SKIPPED';
  if (fee?.modelVersion!==solanaFeeV2)
    return !skipped && !initial && (!fee || !Object.hasOwn(fee,'finalBlockhashValidity'));
  if (r.sendAttempted!==!skipped || (initial && !skipped)) return false;
  if (skipped) {
    if (!['QUOTE_EXPIRED','QUOTE_STATE_CHANGED'].includes(r.localSendSkipped) ||
        ['SUBMITTING','SUBMITTED'].includes(r.state) || (initial && r.state!=='UNKNOWN')) return false;
    if (r.state==='UNKNOWN' && (r.slot!=null || r.confirmationStatus!=null || r.settlement!=null ||
        r.failureFee!=null || r.witness!=null || r.legacyObservationHash!=null ||
        !(initial ? fields(r.error,['code','reason']) && r.error.reason===r.localSendSkipped :
          r.error?.code==='SIGNATURE_NOT_OBSERVED' && fields(r.error,['code','height']) &&
          slotOrHeight(r.error.height) && r.error.height<=fee.blockhashValidity?.lastValidBlockHeight))) return false;
  }
  const a=fee.blockhashValidity,b=fee.finalBlockhashValidity;
  const valid=x=>fields(x,['authority','recentBlockhash','minimumContextSlot','observedSlot','blockHeight','lastValidBlockHeight']) &&
    x.authority==='CONFIRMED_RPC_OBSERVATION' && solanaBytes(x.recentBlockhash,32)?.some(Boolean) &&
    [x.minimumContextSlot,x.observedSlot,x.blockHeight,x.lastValidBlockHeight].every(slotOrHeight) &&
    x.minimumContextSlot<=x.observedSlot && x.blockHeight<=x.lastValidBlockHeight;
  const anchor=fee.finalizedBlockReview?.accountBlock;
  return valid(a) && valid(b) && a.recentBlockhash===b.recentBlockhash &&
    a.lastValidBlockHeight===b.lastValidBlockHeight && a.blockHeight<=b.blockHeight &&
    anchor?.slot<=a.minimumContextSlot && fee.preparationMinimumContextSlot===a.minimumContextSlot &&
    [fee.feeObservedSlot,fee.accountObservedSlot].every(slotOrHeight) &&
    a.observedSlot<=fee.feeObservedSlot && fee.feeObservedSlot<=fee.accountObservedSlot &&
    fee.accountObservedSlot<=fee.simulationObservedSlot && fee.simulationObservedSlot===b.minimumContextSlot &&
    b.observedSlot===fee.minimumSendContextSlot && (r.slot==null || (slotOrHeight(r.slot) && r.slot>=b.observedSlot));
}

function preSendReviewMatches(r) {
  if (!expiryMatches(r) || !dispatchMatches(r)) return false;
  const fee=r.feePreflight;
  const anchor=fee?.finalizedBlockReview?.accountBlock;
  if (r.witness?.block && Object.hasOwn(r.witness.block,'ancestry') && !anchor) return false;
  if (!fee || !Object.hasOwn(fee,'finalizedBlockReview')) return true;
  const review=fee.finalizedBlockReview;
  const keys=['primaryFingerprint','witnessFingerprint','blocksHash'];
  if (anchor) {
    keys.push('accountBlock');
    if (!fields(anchor,['slot','blockhash']) || !Number.isSafeInteger(anchor.slot) || anchor.slot<=0 ||
        !solanaBytes(anchor.blockhash,32)?.some(Boolean) ||
        (r.witness && (!digestHex(r.legacyObservationHash) || r.witness.slot!==r.slot ||
          !settlementAncestryMatches(r.witness.block,r.slot,anchor)))) return false;
  }
  if (!fields(review,keys) ||
      !fee.signedSimulation || !digestHex(review.blocksHash) || !digestHex(review.primaryFingerprint)) return false;
  const {primaryFingerprint:primary,witnessFingerprint:secondary}=review;
  if (r.witness && r.witness.primaryFingerprint!==primary) return false;
  if (secondary===null) return true;
  return digestHex(secondary) && secondary!==primary &&
    (!['FINALIZED','FAILED'].includes(r.state) ||
      Boolean(r.witness?.block && r.witness.witnessFingerprint===secondary));
}

export async function solanaReplayMatches(r,expected) {
  if (!preSendReviewMatches(r) || !await blockLinkMatches(r)) return false;
  const fee=r.feePreflight;
  if (!fee || !Object.hasOwn(fee,'signedSimulation')) return expected===undefined;
  const s=fee.signedSimulation;
  if (!s || s.modelVersion!=='xone-solana-signed-sbf/1' || Object.keys(s).length!==20 ||
      s.signed!==true || s.submitted!==false || s.independentProductionVerification!==false ||
      !['xone-solana-fee-preflight/1',solanaFeeV2].includes(fee.modelVersion) || fee.chainKey!==r.chainKey ||
      s.signature!==r.signature || s.unsignedEvidenceHash!==r.evidenceHash ||
      s.messageSha256!==fee.feeMessageSha256 || s.feeLamports!==fee.networkFeeNative ||
      ['preparationHash','transactionSha256'].some(k=>s[k]!==r[k] || s[k]!==fee[k]) ||
      ![s.transactionSha256,s.messageSha256,s.preparationHash,s.unsignedEvidenceHash,s.signedEvidenceHash,
        s.bankSha256,s.runtimeManifestSha256,s.workerSha256,s.postAccountsHash,s.bindingHash].every(digestHex) ||
      !['PREPARATION_RPC_CAPTURE','PINNED_LOCAL_BANK'].includes(s.accountSource) ||
      ![s.actualInput,s.actualOutput,s.feeLamports].every(unsigned64) ||
      !Number.isSafeInteger(s.unitsConsumed) || s.unitsConsumed<0) return false;
  const {bindingHash,...body}=s;
  return (expected===undefined || bindingHash===expected) && bindingHash===await executionDigest(body);
}

export function solanaReceiptSource(r) {
  const review=r.feePreflight?.finalizedBlockReview;
  const valid=preSendReviewMatches(r);
  let prefix=review && valid
    ? ' · 提交前区块复核（'+(review.witnessFingerprint?'双源':'单源')+' RPC）' : '';
  if (valid && r.feePreflight?.modelVersion===solanaFeeV2) {
    const x=r.feePreflight.finalBlockhashValidity;
    prefix+=` · 模拟后复核区块哈希 · 观察槽 ${x.observedSlot} · 区块高度 ${x.blockHeight} / 最后有效高度 ${x.lastValidBlockHeight}`;
    if (r.localSendSkipped) prefix+=` · ${r.localSendSkipped==='QUOTE_EXPIRED'?'报价已过期':'报价视图已变化'}，本 Router 未发送。其他渠道仍可能广播，请按原签名查询，勿重复发送。`;
  }
  if (r.state==='EXPIRED' && valid && r.error?.expiryReview) {
    const x=r.error.expiryReview;
    return prefix+` · 双源 RPC 过期复查（主节点高度 ${x.primaryHeight}，见证节点高度 ${x.witnessHeight}） · 均未查到交易，仍可复查`;
  }
  if (!['FINALIZED','FAILED'].includes(r.state)) return prefix;
  if (r.witness==null) return prefix+' · 单源 RPC，未核对第二节点';
  const b=r.witness.block;
  const links=b?.ancestry ? ` · 回溯 ${b.ancestry.length} 条父链接至账户槽 ${b.ancestry[0].slot}` : '';
  return prefix+' · 双源 RPC 核对一致'+(b ? ` · 区块 ${b.blockhash} · 父槽 ${b.parentSlot} · 签名位置 ${b.signatureIndex+1}/${b.signatureCount}${links} · 未独立验证共识最终性` : '');
}

// Path ends pay the recipient. Orca's first native two-hop leg transfers
// directly between vaults, so neither creates a caller-side intermediate.
export function solanaIntermediatePlan(p) {
  if (p.operation!=='SOLANA_CLASSIC_ATOMIC_ROUTE') return [];
  const rows=new Map();
  for (const [i,leg] of p.routeLegs.entries()) {
    if (p.routePathEnds.includes(i+1) || leg.orcaTwoHop==='FIRST') continue;
    const address=leg.destinationTokenAccount,mint=leg.buyToken;
    if (!solanaBytes(address,32) || !solanaBytes(mint,32) ||
        address===p.sourceTokenAccount || address===p.destinationTokenAccount ||
        (rows.has(address) && rows.get(address).mint!==mint))
      throw Error('中间代币账户与交易路径不一致');
    rows.set(address,{address,mint,created:p.routeAtaCreations.some(a=>a.address===address)});
  }
  return [...rows.values()].sort((a,b)=>a.address<b.address?-1:1);
}

function intermediateMatches(settlement,plan) {
  if (!Object.hasOwn(settlement,'intermediateAccounts')) return !plan?.length;
  const rows=settlement.intermediateAccounts;
  if (!Array.isArray(rows) || !rows.length || rows.length>7 || (plan && rows.length!==plan.length) ||
      !unsigned64(settlement.actualPersistentRentLamports)) return false;
  let rent=0n;
  for (const [i,row] of rows.entries()) {
    if (!solanaBytes(row?.address,32) || !solanaBytes(row.mint,32) ||
        (i && rows[i-1].address>=row.address) || !unsigned64(row.creditedTokenAmount) ||
        !unsigned64(row.rentDepositNative)) return false;
    if (plan && (row.address!==plan[i].address || row.mint!==plan[i].mint ||
        (!plan[i].created && row.rentDepositNative!=='0'))) return false;
    rent+=BigInt(row.rentDepositNative);
  }
  return rent<=BigInt(settlement.actualPersistentRentLamports);
}

export function trackedReceiptMatches(r,chainKey,plan) {
  if (!r || r.chainKey!==chainKey || !solanaBytes(r.signature,64) ||
      typeof chainKey!=='string' || !chainKey.startsWith('solana:') || !receiptWitnessMatches(r) || !preSendReviewMatches(r) ||
      typeof r.state!=='string' || !Object.hasOwn(receiptStates,r.state) ||
      r.signed!==true || r.sendAttempted!==!Object.hasOwn(r,'localSendSkipped') || r.productionReady!==false ||
      ![r.quoteId,r.recipient,r.sellToken,r.buyToken].every(v=>typeof v==='string' && v.length>0) ||
      !Number.isSafeInteger(r.createdAtMs) || !Number.isSafeInteger(r.updatedAtMs) ||
      r.createdAtMs<0 || r.updatedAtMs<r.createdAtMs || r.updatedAtMs>8640000000000000 ||
      'signedTransaction' in r || 'preparation' in r) return false;
  if (['CONFIRMED','FINALIZED'].includes(r.state)) {
    const s=r.settlement;
    return !r.failureFee && s?.verified===true && [s.actualInput,s.actualOutput,s.feeLamports].every(unsigned64) &&
      intermediateMatches(s,plan);
  }
  return r.settlement==null;
}

function signatureAfterExpiry(r) {
  const minimum=r.feePreflight==null ? 0 : r.feePreflight.minimumSendContextSlot;
  if (!Number.isSafeInteger(minimum) || minimum<0 || !Number.isSafeInteger(r.slot) || r.slot<minimum) return false;
  switch (r.state) {
    case 'PROCESSED': return r.confirmationStatus==='processed';
    case 'CONFIRMED': return r.confirmationStatus==='confirmed';
    case 'FINALIZED':
    case 'FAILED': return r.confirmationStatus==='finalized';
    case 'RECEIPT_PENDING':
    case 'SETTLEMENT_MISMATCH': return ['processed','confirmed','finalized'].includes(r.confirmationStatus);
    default: return false;
  }
}

export function receiptUpdateMatches(prior,next,plan) {
  // Session recovery initially knows only the signature. Once a field is
  // known, a later observation must belong to that same submission.
  if (!next || next.signature!==prior.signature || !trackedReceiptMatches(next,prior.chainKey??next.chainKey,plan) ||
      (prior.replayBinding!==undefined && prior.replayBinding!==next.feePreflight?.signedSimulation?.bindingHash) ||
      (prior.updatedAtMs!=null && next.updatedAtMs<prior.updatedAtMs) ||
      (Object.hasOwn(prior,'sendAttempted') && (prior.sendAttempted!==next.sendAttempted ||
        prior.localSendSkipped!==next.localSendSkipped)) ||
      ['quoteId','caller','recipient','sellToken','buyToken','preparationHash','evidenceHash',
        'transactionSha256','createdAtMs'].some(key=>prior[key]!==undefined && prior[key]!==next[key]) ||
      (Object.hasOwn(prior,'feePreflight') && !sameJson(prior.feePreflight,next.feePreflight))) return false;
  if (prior.error?.expiryReview && (next.state==='EXPIRED'
      ? !sameJson(prior.error.expiryReview,next.error?.expiryReview)
      : !signatureAfterExpiry(next))) return false;
  if (!['FINALIZED','FAILED'].includes(prior.state)) return true;
  // A terminal observation can gain a witness but cannot change its outcome.
  return (!prior.witness || sameJson(prior.witness,next.witness) ||
          (!prior.witness.block && sameJson(prior.witness,originalWitness(next)))) &&
    ['state','slot','confirmationStatus','settlement','error','failureFee']
      .every(key=>sameJson(prior[key]??null,next[key]??null));
}

// A session record is a local comparison point, not proof against a writer
// with access to this origin. Never persist the signed wire or account data.
function submissionHash(intent,replayBinding) {
  const {signature,chainKey,quoteId,caller,recipient,sellToken,buyToken,
    transactionSha256,preparationHash,evidenceHash}=intent;
  if (!solanaBytes(signature,64) || typeof chainKey!=='string' || !chainKey.startsWith('solana:') ||
      ![quoteId,caller,recipient,sellToken,buyToken].every(v=>typeof v==='string' && v.length>0) ||
      ![transactionSha256,preparationHash,evidenceHash,replayBinding].every(digestHex))
    return null;
  return executionDigest({signature,chainKey,quoteId,caller,recipient,sellToken,buyToken,
    transactionSha256,preparationHash,evidenceHash,replayBinding});
}

const accountHash=rows=>executionDigest(rows.map(({address,mint})=>[address,mint]));
const sessionChecksum=(router,body)=>executionDigest(['xone-solana-session',router,body]);

async function sealIntent(router,body) {
  const commitment={...body,checksum:await sessionChecksum(router,body)};
  return {raw:JSON.stringify(commitment),commitment};
}

const limitsHash=(maxSell,minBuy,exactPayment)=>executionDigest([maxSell,minBuy,exactPayment]);

export async function encodeSolanaIntent(router,intent,intermediates,{preparation:p,quote:q}) {
  const intentHash=await submissionHash(intent,intent.replayBinding);
  if (!intentHash) throw Error('交易意图不完整');
  const exactIn=p.quoteKind==='EXACT_IN';
  // A native ExactOut may deliver more than the requested amount. Keep
  // the explicit minimum, not the simulated surplus or the payment cap.
  const minimum=p.minBuyAmount??(exactIn?q.minBuyAmount:p.quotedOutput);
  if (p.quoteKind!==q.kind || (!exactIn && p.quoteKind!=='EXACT_OUT') ||
      !unsigned64(minimum) || !unsigned64(p.requiredInput) || p.requiredInput==='0' ||
      (exactIn && (!unsigned64(p.quotedInput) || p.quotedInput==='0' || BigInt(p.quotedInput)>BigInt(p.requiredInput))))
    throw Error('交易限额不完整');
  if (!Array.isArray(intermediates) || intermediates.length>7 ||
      intermediates.some((row,i)=>!solanaBytes(row?.address,32) || !solanaBytes(row.mint,32) ||
        typeof row.created!=='boolean' || (i && intermediates[i-1].address>=row.address)))
    throw Error('中间账户计划无效');
  const binding={version:1};
  if (p.ready || Object.hasOwn(p,'finalizedBlocks')) {
    const source=p.rpcSourceSelection;
    if (!solanaFinalizedBlocksMatch(p,q) || (Object.hasOwn(p,'rpcSourceSelection') &&
        (source?.policy!=='ONE_ENDPOINT_PER_ATTEMPT' || !digestHex(source.selectedSourceFingerprint) ||
        !Number.isSafeInteger(source.configuredSources) || source.configuredSources<2)))
      throw Error('交易准备的区块或来源不一致');
    const {slot,blockhash,parentSlot,previousBlockhash}=p.finalizedBlocks.accounts;
    Object.assign(binding,{version:3,blocksHash:await executionDigest([await executionDigest(p.finalizedBlocks),{slot,blockhash}]),
      anchorHash:await executionDigest({slot,blockhash,parentSlot,previousBlockhash}),
      primaryFingerprint:source?.selectedSourceFingerprint??null,reviewHash:null});
    if (Object.hasOwn(p,'recentBlockhash') || Object.hasOwn(p,'lastValidBlockHeight')) {
      const minimum=p.costs?.feeObservedSlot??p.observedSlot;
      if (!solanaBytes(p.recentBlockhash,32)?.some(Boolean) || !slotOrHeight(p.lastValidBlockHeight) ||
          !slotOrHeight(minimum) || minimum<slot) throw Error('交易准备的有效区块范围不一致');
      binding.version=4;
      binding.blocksHash=await executionDigest([binding.blocksHash,p.recentBlockhash,p.lastValidBlockHeight,minimum]);
    }
  }
  const {raw}=await sealIntent(router,{
    ...binding,signature:intent.signature,intentHash,exactIn,
    limitsHash:await limitsHash(p.requiredInput,minimum,exactIn?p.quotedInput:null),
    accountHash:await accountHash(intermediates),creationMask:intermediates.map(row=>row.created?'1':'0').join(''),
    terminalHash:null,witnessHash:null
  });
  return raw;
}

const solanaIntentSize=1024;
export async function decodeSolanaIntent(router,raw) {
  if (solanaBytes(raw,64)) return {intent:{signature:raw},raw};
  const error=Error('本地交易记录已损坏或与 Router 不一致');
  if (typeof raw!=='string' || raw.length>solanaIntentSize) throw error;
  let record;
  try {record=JSON.parse(raw);} catch {throw error;}
  const expiry=record!=null && Object.hasOwn(record,'expiryHash');
  if (!record || ![1,2,3,4].includes(record.version) || Object.keys(record).length!==[0,10,13,14,14][record.version]+Number(expiry) ||
      (expiry && (!digestHex(record.expiryHash) || record.terminalHash!==null)) ||
      (record.version>=3 && !digestHex(record.anchorHash)) ||
      (record.version>=2 && (!digestHex(record.blocksHash) ||
        !(record.primaryFingerprint===null || digestHex(record.primaryFingerprint)) ||
        !(record.reviewHash===null || digestHex(record.reviewHash)))) ||
      typeof record.exactIn!=='boolean' || !digestHex(record.limitsHash) ||
      !solanaBytes(record.signature,64) || !digestHex(record.intentHash) || !digestHex(record.accountHash) ||
      typeof record.creationMask!=='string' || !/^[01]{0,7}$/.test(record.creationMask) ||
      !(record.terminalHash===null || digestHex(record.terminalHash)) ||
      !(record.witnessHash===null || (record.terminalHash && digestHex(record.witnessHash))) ||
      JSON.stringify(record)!==raw) throw error;
  const {checksum,...body}=record;
  if (checksum!==await sessionChecksum(router,body)) throw error;
  return {intent:{signature:record.signature},raw,commitment:record};
}

// The caller supplies newest-first order. Seal the entire list so moving or
// dropping an otherwise valid commitment can't silently change the default.
export const solanaIntentLimit=20;
const invalidIntents=()=>Error('本地交易列表已损坏或与 Router 不一致');
async function restoreIntents(router,records) {
  const locals=await Promise.all(records.map(raw=>decodeSolanaIntent(router,raw)));
  if (new Set(locals.map(local=>local.intent.signature)).size!==locals.length) throw invalidIntents();
  return locals;
}

export async function encodeSolanaIntents(router,locals) {
  if (!Array.isArray(locals) || !locals.length || locals.length>solanaIntentLimit) throw invalidIntents();
  // Live plans can include full receipts and wallet context. Only a validated
  // single-record wire is eligible for persistence.
  const records=Array.from(locals,local=>local?.raw);
  const restored=await restoreIntents(router,records);
  if (restored.some((local,i)=>local.intent.signature!==locals[i]?.intent?.signature)) throw invalidIntents();
  if (records.length===1) return records[0];
  const body={version:1,records};
  return JSON.stringify({...body,checksum:await sessionChecksum(router,body)});
}

export async function decodeSolanaIntents(router,raw) {
  // Bound parsing before allocation, including escaped quotes in nested JSON.
  if (typeof raw!=='string' || raw.length>128+solanaIntentLimit*(2*solanaIntentSize+3)) throw invalidIntents();
  if (!raw.startsWith('{"version":1,"records":')) return [await decodeSolanaIntent(router,raw)];
  let envelope;
  try {envelope=JSON.parse(raw);} catch {throw invalidIntents();}
  const {records,checksum}=envelope;
  if (!Array.isArray(records) || records.length<2 || records.length>solanaIntentLimit ||
      records.some(row=>typeof row!=='string' || row.length>solanaIntentSize) || !digestHex(checksum))
    throw invalidIntents();
  const body={version:1,records};
  if (raw!==JSON.stringify({...body,checksum}) || checksum!==await sessionChecksum(router,body)) throw invalidIntents();
  return restoreIntents(router,records);
}

function terminalHash(r) {
  const fields=['createdAtMs','feePreflight','state','slot','confirmationStatus','settlement','error','failureFee'];
  return executionDigest(fields.map(key=>r[key]??null));
}

// A first observation is not trustworthy just because no terminal digest
// has been pinned yet. Apply the receipt rules even on a single RPC.
function observedSolanaOutcome(r) {
  if (!['CONFIRMED','FINALIZED','FAILED'].includes(r.state) && r.failureFee==null) return true;
  const minimum=r.feePreflight?.minimumSendContextSlot;
  if (!Number.isSafeInteger(minimum) || minimum<0 || !Number.isSafeInteger(r.slot) || r.slot<minimum)
    return false;
  if (r.state==='FAILED' || r.failureFee!=null) {
    if (!r.failureFee || !failedFeeMatches(r)) return false;
    const error=r.failureFee.onchainError;
    const reason=error.InstructionError[1];
    return Object.keys(error).length===1 && ((typeof reason==='string' && reason.length>0) ||
      (Number.isInteger(reason?.Custom) && reason.Custom>=0 && reason.Custom<=0xffffffff &&
       Object.keys(reason).length===1));
  }
  const s=r.settlement;
  return r.confirmationStatus===(r.state==='FINALIZED'?'finalized':'confirmed') &&
    r.error==null && s.transactionSha256===r.transactionSha256 &&
    [s.maxSellAmount,s.minBuyAmount,s.actualPersistentRentLamports].every(unsigned64) &&
    s.actualInput!=='0' && BigInt(s.actualInput)<=BigInt(s.maxSellAmount) &&
    BigInt(s.actualOutput)>=BigInt(s.minBuyAmount);
}

function sessionReviewHash(version,r) {
  return executionDigest(version===4?[r.feePreflight,r.sendAttempted,r.localSendSkipped??null]:
    r.feePreflight.finalizedBlockReview);
}

// Called alongside solanaReplayMatches. A self-consistent replay returned by
// the server still has to match the digest computed at signing time.
export async function solanaIntentMatches(local,next) {
  if (!local || next?.signature!==local.intent.signature) return true;
  if (!receiptUpdateMatches(local.intent,next,local.intermediates) || !await blockLinkMatches(next)) return false;
  const c=local.commitment;
  if (!c) return true; // Signature-only legacy session.
  if (c.expiryHash && (next.state==='EXPIRED'
      ? !next.error?.expiryReview || c.expiryHash!==await executionDigest([next.feePreflight,next.error.expiryReview])
      : !signatureAfterExpiry(next))) return false;
  if (c.version>=2) {
    const review=next.feePreflight?.finalizedBlockReview;
    if (!review || (c.version>=3 && (!review.accountBlock ||
        (next.witness && c.anchorHash!==await executionDigest(next.witness.block.ancestry[0])))) ||
        (c.primaryFingerprint && (review.primaryFingerprint!==c.primaryFingerprint || !review.witnessFingerprint)) ||
        (c.reviewHash && c.reviewHash!==await sessionReviewHash(c.version,next))) return false;
    let blocks=c.version>=3?await executionDigest([review.blocksHash,review.accountBlock]):review.blocksHash;
    if (c.version===4) {
      if (next.feePreflight.modelVersion!==solanaFeeV2) return false;
      const {recentBlockhash,lastValidBlockHeight,minimumContextSlot}=next.feePreflight.blockhashValidity;
      blocks=await executionDigest([blocks,recentBlockhash,lastValidBlockHeight,minimumContextSlot]);
    }
    if (blocks!==c.blocksHash) return false;
  }
  const replay=next.feePreflight?.signedSimulation?.bindingHash;
  if (c.signature!==next.signature || !digestHex(replay) || !observedSolanaOutcome(next) ||
      c.intentHash!==await submissionHash(next,replay)) return false;
  if (next.settlement) {
    const {maxSellAmount,minBuyAmount,actualInput}=next.settlement;
    if (c.limitsHash!==await limitsHash(maxSellAmount,minBuyAmount,c.exactIn?actualInput:null)) return false;
    const rows=next.settlement.intermediateAccounts??[];
    if (rows.length!==c.creationMask.length || rows.some((row,i)=>
        c.creationMask[i]==='0' && row.rentDepositNative!=='0') ||
        c.accountHash!==await accountHash(rows)) return false;
  }
  if (c.terminalHash && c.terminalHash!==await terminalHash(next)) return false;
  if (!c.witnessHash) return true;
  if (!next.witness) return false;
  if (c.witnessHash===await executionDigest(next.witness)) return true;
  const original=originalWitness(next);
  return Boolean(original) && c.witnessHash===await executionDigest(original);
}

// Bind the first pre-send review even if the terminal result is still pending.
// A later observation may add the first witness without changing settlement.
export async function pinSolanaTerminal(router,local,next) {
  const c=local?.commitment;
  const terminal=['FINALIZED','FAILED'].includes(next.state);
  const expiry=next.error?.expiryReview;
  if (!c || c.signature!==next.signature ||
      (!terminal && !expiry && !c.expiryHash && (c.version<2 || c.reviewHash))) return null;
  const {checksum,...body}=c;
  if (checksum!==await sessionChecksum(router,body) || !await solanaIntentMatches(local,next))
    throw Error('终态回执与本地交易不一致');
  if (c.version>=2 && !c.reviewHash) body.reviewHash=await sessionReviewHash(c.version,next);
  if (expiry) {
    if (c.expiryHash) return null;
    body.expiryHash=await executionDigest([next.feePreflight,expiry]);
  } else {
    delete body.expiryHash;
  }
  if (!terminal) return sealIntent(router,body);
  const witnessHash=next.witness?await executionDigest(next.witness):null;
  if (c.terminalHash && c.witnessHash===witnessHash) return null;
  return sealIntent(router,{...body,terminalHash:await terminalHash(next),witnessHash});
}

export function trackedPageMatches(page,{chainKey,limit,after='',refresh,activeOnly}) {
  if (page?.chainKey!==chainKey || page.productionReady!==false ||
      !Array.isArray(page.items) || page.items.length>limit) return false;
  let cursor=after;
  for (const item of page.items) {
    const r=item?.receipt;
    if (!trackedReceiptMatches(r,chainKey) || r.signature<=cursor ||
        (activeOnly && !refresh && ['FINALIZED','FAILED','SETTLEMENT_MISMATCH'].includes(r.state)) ||
        ('error' in item && (!refresh || typeof item.error!=='string' || !/^[A-Z_]{1,80}$/.test(item.error)))) return false;
    cursor=r.signature;
  }
  return page.nextAfter===null || (page.items.length===limit && page.nextAfter===cursor);
}

function solanaMessageMatches(p,caller,message) {
  const instructions=p.instructions;
  if (!Array.isArray(instructions) || instructions.length>8) return false;
  const prefix=[];
  if (p.computeUnitLimit!==undefined) {
    if (p.computeUnitPriceMicroLamports===undefined && p.computeUnitLimit!==1400000) return false;
    prefix.push(budgetInstruction(2,BigInt(p.computeUnitLimit),4));
  }
  if (p.computeUnitPriceMicroLamports!==undefined) {
    prefix.push(budgetInstruction(3,BigInt(p.computeUnitPriceMicroLamports),8));
  }
  if (instructions.length<=prefix.length || !sameJson(instructions.slice(0,prefix.length),prefix) ||
      instructions.slice(prefix.length).some(ix=>ix.programId===computeBudgetProgram)) return false;
  const writable=new Set([caller]), all=new Set();
  for (const ix of instructions) {
    all.add(ix.programId);
    if (!Array.isArray(ix.accounts) || ix.accounts.length>1232) return false;
    for (const meta of ix.accounts) {
      if (typeof meta.isSigner!=='boolean' || typeof meta.isWritable!=='boolean' ||
          (meta.isSigner && meta.pubkey!==caller)) return false;
      all.add(meta.pubkey);
      if (meta.isWritable) writable.add(meta.pubkey);
    }
  }
  if (all.size>38 || instructions.some(ix=>writable.has(ix.programId))) return false;
  const pubkey=key=>{
    const raw=solanaBytes(key,32);
    if (!raw) throw new Error('Solana 地址无效');
    return raw;
  };
  const readonly=[...all].filter(key=>!writable.has(key)).sort();
  const keys=[caller,...[...writable].filter(key=>key!==caller).sort(),...readonly];
  const bytes=[1,0,readonly.length,keys.length,...keys.flatMap(pubkey),...pubkey(p.recentBlockhash),instructions.length];
  const size=n=>n<128?[n]:[(n&127)|128,n>>7];
  for (const ix of instructions) {
    const data=decodeBase64(ix.dataBase64);
    bytes.push(keys.indexOf(ix.programId),...size(ix.accounts.length),...ix.accounts.map(m=>keys.indexOf(m.pubkey)),
      ...size(data.length),...data);
  }
  return bytes.length===message.length && bytes.every((v,i)=>message[i]===v);
}

// Slots can be skipped. Follow the reported parent and its hash, never slot-1.
function solanaFinalizedBlocksMatch(p,q) {
  const snapshot=q.snapshotRef?.block, blocks=p.finalizedBlocks;
  const {quote,accounts,relationship,intermediates}=blocks??{};
  const multi=relationship==='VERIFIED_ANCESTRY';
  const keys=['relationship','quote','accounts'];
  if (multi) keys.push('intermediates');
  if (!fields(blocks,keys) || snapshot?.chain_key!==q.chainKey ||
      quote?.slot!==snapshot.number_or_slot || quote.blockhash!==snapshot.hash ||
      quote.previousBlockhash!==snapshot.parent_hash || quote.timestampMs!==snapshot.timestamp_ms ||
      accounts?.slot!==p.observedSlot || accounts.slot!==p.costs.accountObservedSlot) return false;
  if (multi && (!Array.isArray(intermediates) || !intermediates.length || intermediates.length>31)) return false;
  const validHash=value=>solanaBytes(value,32)?.some(Boolean);
  const validBlock=b=>fields(b,['slot','blockhash','previousBlockhash','parentSlot','timestampMs']) &&
    isHeight(b.slot) && isHeight(b.parentSlot) && b.parentSlot<b.slot &&
    isHeight(b.timestampMs) && BigInt(b.timestampMs)%1000n===0n && validHash(b.blockhash);
  if (!validBlock(quote) || !validHash(quote.previousBlockhash) ||
      quote.blockhash===quote.previousBlockhash) return false;
  if (relationship==='SAME_SLOT') return sameJson(quote,accounts);
  if (!multi && relationship!=='DIRECT_PARENT') return false;
  const seen=new Set([quote.previousBlockhash,quote.blockhash]);
  let parent=quote;
  for (const block of multi?[...intermediates,accounts]:[accounts]) {
    if (!validBlock(block) || block.parentSlot!==parent.slot ||
        block.previousBlockhash!==parent.blockhash || seen.has(block.blockhash)) return false;
    seen.add(block.blockhash);
    parent=block;
  }
  return true;
}

export async function solanaPreparationMatches(p,q,caller) {
  try {
    if (!q.chainKey.startsWith('solana:') || p.ready!==true || p.quoteId!==q.quoteId || p.quoteKind!==q.kind ||
        p.planHash!==q.planHash || p.quoteViewId!==q.quoteViewId || !sameJson(p.snapshotRef,q.snapshotRef) ||
        !solanaFinalizedBlocksMatch(p,q) || !sameJson(p.requiredSigners,[caller]) || !unsigned64(p.feeLamports) ||
        p.costs.networkFeeNative!==p.feeLamports || !swapBudgetMatches(q,p,p.feeLamports) ||
        !swapBudgetMatches(q,p.costs,p.feeLamports)) return false;
    const message=decodeBase64(p.messageBase64);
    const wire=decodeBase64(p.unsignedTransaction);
    if (wire.length!==65+message.length || wire[0]!==1 || wire.slice(1,65).some(Boolean) ||
        !message.every((byte,i)=>wire[65+i]===byte) || !solanaMessageMatches(p,caller,message)) return false;
    if (q.verification?.level==='VERIFIED') {
      const evidence=q.quality?.costRanking?.selectedExecution;
      if (!evidence || !q.verification.success || q.verification.evidenceId!==p.quoteVerificationEvidenceId ||
          await executionDigest(evidence)!==p.quoteVerificationEvidenceId ||
          evidence.feeAtoms!==p.feeLamports || evidence.unsignedTransactionSha256!==await sha256Hex(wire)) return false;
    }
    const {preparationHash,...body}=p;
    return preparationHash===await executionDigest(body) && p.costs.messageSha256===await sha256Hex(message);
  } catch {
    return false;
  }
}

export function evmPreparationPools(quote, chain) {
  if (!quote?.chainKey?.startsWith('evm:') || quote.chainKey !== chain?.chainKey || quote.routes?.length !== 1) return [];
  const path = quote.routes[0].path || quote.routes[0];
  const edges = path.edges || [];
  if (!edges.length || edges.length > 8 || new Set(edges.map(e => e.pool_id)).size !== edges.length) return [];
  const pools = edges.map(e => (chain.pools || []).find(p => p.available && p.poolId === e.pool_id && p.protocol === e.protocol && p.execution?.evmPreparation));
  return pools.every(Boolean) ? pools : [];
}
export function unsignedInteger(value, label) {
  if (value.length > 78 || !/^[0-9]+$/.test(value) || BigInt(value) >= (1n << 256n)) throw new Error(`${label}必须是非负整数`);
  return BigInt(value).toString();
}
export function evmFeeRequest(gas, maximum, priority, budget) {
  const gas_limit = String(boundedInteger(gas, 21000, 15000000, 'Gas上限'));
  const max_fee_per_gas = unsignedInteger(maximum, '最高Gas单价');
  const max_priority_fee_per_gas = unsignedInteger(priority, '优先费');
  const max_network_fee = unsignedInteger(budget, '网络费预算');
  if (BigInt(max_priority_fee_per_gas) > BigInt(max_fee_per_gas)) throw new Error('优先费不能大于最高Gas单价');
  if (BigInt(gas_limit) * BigInt(max_fee_per_gas) > BigInt(max_network_fee)) throw new Error('网络费预算小于Gas上限乘以最高单价');
  return {gas_limit, max_fee_per_gas, max_priority_fee_per_gas, max_network_fee};
}

const evmQuantity = n => '0x'+BigInt(n).toString(16);
const abiWord = n => BigInt(n).toString(16).padStart(64,'0');
const intrinsicGas=data=>data.slice(2).match(/../g).reduce((n,byte)=>n+(byte==='00'?4:16),21000);

function rlpInteger(value) {
  const hex=BigInt(value).toString(16);
  return hex==='0'?'':hex.padStart(hex.length+(hex.length%2),'0');
}
export function rlp(hex,base=128) {
  const length=hex.length/2;
  if (base===128 && length===1 && parseInt(hex,16)<128) return hex;
  if (length<56) return (base+length).toString(16)+hex;
  const size=rlpInteger(length);
  return (base+55+size.length/2).toString(16)+size+hex;
}

// Rebuild the exact EIP-1559 signing payload. Integer zero is the empty RLP
// string, and the last item is an empty access list, not an empty string.
function unsignedEvmWire(tx) {
  const fields=[tx.chain_id,tx.nonce,tx.max_priority_fee_per_gas,tx.max_fee_per_gas,tx.gas_limit].map(rlpInteger);
  fields.push(tx.to.slice(2),rlpInteger(tx.value),tx.data.slice(2));
  return '0x02'+rlp(fields.map(hex=>rlp(hex)).join('')+'c0',192);
}

function v3Wire({transaction:t,transactionContext:c},suffix){
  const typed=c.max_priority_fee_per_gas!==undefined;
  const numbers=typed?[c.chain_id,c.nonce,c.max_priority_fee_per_gas,c.gas_price,c.gas_limit]:
    [c.nonce,c.gas_price,c.gas_limit];
  const fields=[...numbers.map(rlpInteger),t.to.slice(2),rlpInteger(t.value),t.data.slice(2)];
  const body=fields.map(hex=>rlp(hex)).join('')+(typed?'c0':'')+
    suffix.map(value=>rlp(rlpInteger(value))).join('');
  return (typed?'0x02':'0x')+rlp(body,192);
}

// Legacy EIP-155 appends the chain ID and two empty fields to the preimage.
// Type 2 already includes the chain ID and ends in an empty access list.
export function v3SigningWire(template){
  const c=template.transactionContext;
  return v3Wire(template,c.max_priority_fee_per_gas===undefined?[c.chain_id,0,0]:[]);
}

export function v3ReceiptWire(template,v,r,s){
  return v3Wire(template,[v,r,s]);
}

function routerTransaction(q,pools) {
  const b=q.executionBinding, exactOut=q.kind==='EXACT_OUT', route=q.routes[0];
  const {edges,tokens}=route.path??route;
  const meta=pools[0].execution.evmRouter, executor=meta?.executor;
  const pancake=pools[0].protocol==='pancake-v3';
  if (!executor || ![executor.target,executor.factory,b.caller,b.recipient].every(evmAddress) ||
      ![executor.code_sha256,executor.factory_code_sha256].every(digestHex) ||
      !Array.isArray(tokens) || tokens.length!==edges.length+1 || !tokens.every(evmAddress) ||
      tokens[0]!==b.sellToken || tokens.at(-1)!==b.buyToken ||
      route.amount_in!==q.consumedIn || route.amount_out!==q.grossBuyAmount ||
      q.refund!=='0' || q.executionSelectionHash!=null || q.minBuyAmount==='0' ||
      (exactOut && q.grossBuyAmount!==q.buyAmount)) return null;
  for (const [i,pool] of pools.entries()) {
    const m=pool.execution.evmRouter, edge=edges[i];
    if (!sameJson(m?.executor,executor) || !evmAddress(pool.poolId) ||
        typeof edge.zero_for_one!=='boolean' || edge.to!==tokens[i+1] ||
        tokens[i]!== (edge.zero_for_one?pool.token0:pool.token1) ||
        tokens[i+1]!== (edge.zero_for_one?pool.token1:pool.token0) ||
        ![pool.token0,pool.token1].every(t=>digestHex(m.tokenCodeSha256?.[t])) ||
        (!pancake && (!['uniswap-v2','uniswap-v2-complete'].includes(pool.protocol) || m.feeNumerator!==3))) return null;
  }
  const deadline=Math.floor(b.expiresAtMs/1000), limit=exactOut?q.maxSellAmount:q.sellAmount;
  const amounts=exactOut?[q.buyAmount,limit]:[limit,q.minBuyAmount];
  let selector,words;
  if (pancake) {
    if (pools.length!==1 || q.chainKey!=='evm:56' || executor.target!=='0x1b81d678ffb9c0263b24a97847620c99d213eb14' ||
        executor.factory!=='0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865' ||
        executor.code_sha256!=='4697892c533f4b891875765d28fc24cfccf579834f41644c139e7a4986a08566' ||
        executor.factory_code_sha256!=='d897214b5c44a04cf1e9be8546eaa60afd4bf29ad9ab17c16db40fa6c2c89d00' ||
        executor.adapter_version!=='pancake-v3/bsc-official-swap-router-single-1' ||
        !Number.isInteger(meta.feeNumerator) || meta.feeNumerator<0 || meta.feeNumerator>=1000000) return null;
    selector=exactOut?'0xdb3e2198':'0x414bf389';
    words=[b.sellToken,b.buyToken,meta.feeNumerator,b.recipient,deadline,...amounts,0];
  } else {
    if (executor.adapter_version!=='uniswap-v2-router02/1.1.0-beta.0') return null;
    selector=exactOut?'0x8803dbee':'0x38ed1739';
    words=[...amounts,160,b.recipient,deadline,tokens.length,...tokens];
  }
  const transaction={chain_key:q.chainKey,from:b.caller,to:executor.target,data:selector+words.map(abiWord).join(''),value:'0'};
  return {transaction,limit,pancake,exactOut,executor};
}

async function routerBindingMatches(bound,q,fields,pools,router,chain) {
  const {transaction,limit,pancake,exactOut,executor}=router;
  const context={chain_key:q.chainKey,caller:fields.caller,recipient:fields.recipient,
    sell_token:fields.sellToken,buy_token:fields.buyToken,slippage_bps:fields.slippageBps,deadline_ms:q.validity.expiresAtMs};
  if (!bound || !digestHex(bound.binding_hash) || !digestHex(bound.pool_state_hash)) return false;
  if (pancake) {
    const meta=pools[0].execution.evmRouter;
    // Pool state is represented by its digest, not the full tick image.
    const body={context,snapshot:q.snapshotRef,plan_hash:q.planHash,transaction,executor,
      pool_state_hash:meta.pancakePoolHash,token_code_sha256:meta.tokenCodeSha256,required_input:limit,
      quoted_result:exactOut?q.consumedIn:q.grossBuyAmount,exact_out:exactOut,binding_hash:''};
    return sameJson(bound,{...body,binding_hash:bound.binding_hash}) && await executionDigest(body)===bound.binding_hash;
  }
  if (!bound.plan) return false;
  const {plan_hash,...plan}=bound.plan;
  if (plan_hash!==q.planHash || !sameJson(plan.context,context) || !sameJson(plan.snapshot,q.snapshotRef) ||
      !sameJson(plan.allocation?.routes,q.routes) || plan.min_buy_amount!==q.minBuyAmount ||
      plan.economic_policy_hash!==q.economicPolicyHash || (exactOut && plan.max_sell_amount!==limit) ||
      await executionDigest(plan)!==plan_hash) return false;
  const body={plan:bound.plan,transaction,executor,touched_pool_ids:pools.map(pool=>pool.poolId),pool_state_hash:chain.evmPoolStateHash};
  return sameJson(bound,{...body,binding_hash:bound.binding_hash}) && await executionDigest(body)===bound.binding_hash;
}

const bscGenesis='0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b';
async function pancakeReadsMatch(reads,rows,anchor,tx,pool) {
  const {executor,feeNumerator,pancakeGetterHash}=pool.execution.evmRouter;
  const {poolId,token0,token1}=pool;
  const wbnb='0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c';
  const control=rows.find(row=>row?.method==='eth_getBalance' && row.result?.rpcError===true)?.params?.[1];
  if (!evmHash(control?.blockHash) || control.blockHash===anchor.blockHash ||
      !sameJson(control,{blockHash:control.blockHash,requireCanonical:true}) ||
      !reads('eth_getBlockByNumber',['0x0',false],1,r=>r?.number==='0x0' && r.hash===bscGenesis)) return false;
  for (const [method,...args] of [
    ['eth_getBalance',tx.from],['eth_getTransactionCount',tx.from],['eth_getCode',tx.to],
    ['eth_getStorageAt',executor.factory,'0x0'],['eth_call',{from:tx.from,to:tx.to,data:'0xc45a0155'}]
  ]) {
    if (!reads(method,[...args,control],1,r=>sameJson(r,{rpcError:true}))) return false;
  }
  const call=(to,data,predicate)=>reads('eth_call',[{from:tx.from,to,data},anchor],1,predicate);
  const word=(to,data,n)=>call(to,data,r=>r==='0x'+abiWord(n));
  if (!word(tx.to,'0xd5f39488','0x41ff9aa7e16b8b1a8a8dc4f0efacd93d02d071c9') || // deployer
      !word(tx.to,'0x4aa4a4fc',wbnb) ||
      !word(poolId,'0xc45a0155',executor.factory) || !word(poolId,'0x0dfe1681',token0) ||
      !word(poolId,'0xd21220a7',token1) || !word(poolId,'0x540d4918',0) || // lmPool
      !reads('eth_getStorageAt',[poolId,'0x10008',anchor],1,r=>r==='0x'+abiWord(0)) ||
      !word(poolId,'0xddca3f43',feeNumerator)) return false;
  for (const [a,b] of [[token0,token1],[token1,token0]]) {
    if (!word(executor.factory,'0x1698ee82'+[a,b,feeNumerator].map(abiWord).join(''),poolId)) return false;
  }
  // Compare the exact slot0, liquidity, protocol fees, growth and current
  // observation with the quote options. Signed ABI fields are sign-extended.
  const words=[];
  const getter=(data,count,signed)=>call(poolId,data,r=>{
    if (typeof r!=='string' || r.length!==2+64*count || !/^0x[0-9a-f]+$/.test(r)) return false;
    for (let i=0;i<count;i++){
      const n=BigInt('0x'+r.slice(2+64*i,66+64*i));
      words.push(String(i===signed?BigInt.asIntN(256,n):n));
    }
    return true;
  });
  return getter('0x3850c7bd',7,1) && getter('0x1a686502',1) && getter('0x1ad8b03b',2) &&
    getter('0xf3058399',1) && getter('0x46141319',1) && getter('0x252c09d7'+abiWord(words[2]),4,1) &&
    pancakeGetterHash===await executionDigest(words);
}

// Check the actual funding reads against the same block and caller. This
// verifies response consistency, without claiming independent RPC consensus.
async function observedFundingMatches(rows,q,f,tx,pancakeReady,gas,pools) {
  const block=q.snapshotRef.block, anchor={blockHash:block.hash,requireCanonical:true};
  const pancake=pools[0].protocol==='pancake-v3', matched=new Set();
  function reads(method,params,count,predicate) {
    const values=rows.filter(r=>r?.method===method && sameJson(r.params,params));
    if (pancake) for (const row of values) matched.add(row);
    return values.length===count && values.every(r=>predicate(r.result));
  }
  const equals=target=>value=>value===target;
  const {executor}=pools[0].execution.evmRouter;
  const pins=new Map([[executor.target,executor.code_sha256],[executor.factory,executor.factory_code_sha256]]);
  if (pancake) {
    const pool=pools[0], digest=pool.execution.evmRouter.pancakePoolCodeSha256;
    if (pins.has(pool.poolId) || !digestHex(digest) || !await pancakeReadsMatch(reads,rows,anchor,tx,pool)) return false;
    pins.set(pool.poolId,digest);
    if (f.sell_token==='0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c' &&
        !reads('eth_getBalance',[tx.to,anchor],1,r=>r==='0x0')) return false;
  }
  for (const pool of pools) {
    for (const token of [pool.token0,pool.token1]) {
      const digest=pool.execution.evmRouter.tokenCodeSha256[token];
      if (pins.has(token) && pins.get(token)!==digest) return false;
      pins.set(token,digest);
    }
  }
  if (pancake && pins.size!==5) return false;
  for (const [address,digest] of pins) {
    let code;
    if (!reads('eth_getCode',[address,anchor],1,raw=>{
      if (typeof raw!=='string' || raw.length>49154 || !/^0x(?:[0-9a-f]{2})+$/.test(raw)) return false;
      code=Uint8Array.from(raw.slice(2).match(/../g),v=>parseInt(v,16));
      return true;
    })) return false;
    const hash=await crypto.subtle.digest('SHA-256',code);
    if (Array.from(new Uint8Array(hash),b=>b.toString(16).padStart(2,'0')).join('')!==digest) return false;
  }
  const call=(data,amount)=>reads('eth_call',[{from:f.caller,to:f.sell_token,data},anchor],1,equals('0x'+abiWord(amount)));
  const height=evmQuantity(block.number_or_slot);
  const headers=rows.filter(r=>r?.method==='eth_getBlockByNumber' && sameJson(r.params,[height,false]));
  const header=headers[0]?.result;
  if (pancake) for (const row of headers) matched.add(row);
  if (headers.length!==2 || !sameJson(header,headers[1].result) || header?.number!==height ||
      header.hash!==block.hash || header.parentHash!==block.parent_hash ||
      !isHeight(block.timestamp_ms) || BigInt(block.timestamp_ms)%1000n!==0n ||
      header.timestamp!==evmQuantity(BigInt(block.timestamp_ms)/1000n) ||
      !/^0x(?!0{64}$)[a-f0-9]{64}$/.test(header.stateRoot) ||
      header.baseFeePerGas!==evmQuantity(f.base_fee_per_gas)) return false;
  return reads('eth_chainId',[],2,equals(evmQuantity(q.chainKey.slice(4)))) &&
    reads('eth_getCode',[f.caller,anchor],1,equals('0x')) &&
    reads('eth_call',[{from:f.caller,to:executor.target,data:'0xc45a0155'},anchor],1,equals('0x'+abiWord(executor.factory))) &&
    reads('eth_getTransactionCount',[f.caller,anchor],1,equals(evmQuantity(f.pending_nonce))) &&
    reads('eth_getTransactionCount',[f.caller,'pending'],2,equals(evmQuantity(f.pending_nonce))) &&
    reads('eth_getBalance',[f.caller,anchor],1,equals(evmQuantity(f.native_balance))) &&
    call('0x70a08231'+abiWord(f.caller),f.token_balance) &&
    call('0xdd62ed3e'+abiWord(f.caller)+abiWord(f.spender),f.allowance) &&
    (!pancakeReady || reads('eth_call',[{from:tx.from,to:tx.to,data:tx.data,value:'0x0',gas:evmQuantity(gas)},anchor],
      1,equals('0x'+abiWord(q.kind==='EXACT_OUT'?q.consumedIn:q.grossBuyAmount)))) &&
    (!pancake || matched.size===rows.length);
}

async function checkedRouter(bound,q,fields,chain) {
  const pools=evmPreparationPools(q,chain);
  if (!pools.length || !sameJson(chain.snapshotRef,q.snapshotRef) ||
      !await executionBindingMatches(fields,q,chain)) return null;
  const router=routerTransaction(q,pools);
  return router && await routerBindingMatches(bound,q,fields,pools,router,chain)?{...router,pools}:null;
}

export async function evmRouterBindingMatches(binding,q,fields,chain) {
  return Boolean(await checkedRouter(binding,q,fields,chain));
}

const directV2Profiles = new Map([
  ['evm:56','pancake-v2'], ['evm:8453','aerodrome-v2-volatile'], ['evm:10','velodrome-v2-volatile']
]);
const runtimeDigest = value => digestHex(value) && value!=='0'.repeat(64);

// Keep this capability separate from Router02 and its simulation/signing paths.
export function directV2PreparationPool(q,chain) {
  if (!q?.quoteId || q.estimateOnly || q.executionSelectionHash!=null || q.quality?.orderedExecutionAvailable===false ||
      !directV2Profiles.has(q.chainKey) || chain?.chainKey!==q.chainKey || chain.viewId!==q.quoteViewId ||
      !Array.isArray(chain.pools) || !Array.isArray(q.routes) || q.routes.length!==1) return null;
  const route=q.routes[0], path=q.kind==='EXACT_IN'?route?.path:route;
  if (!['EXACT_IN','EXACT_OUT'].includes(q.kind) || !Array.isArray(path?.edges) || path.edges.length!==1) return null;
  const edge=path.edges[0], b=q.executionBinding;
  if (!b || edge?.protocol!==directV2Profiles.get(q.chainKey) || typeof edge.zero_for_one!=='boolean') return null;
  const matches=chain.pools.filter(p=>p?.poolId===edge.pool_id);
  if (matches.length!==1) return null;
  const pool=matches[0], e=pool.execution, meta=e?.directV2Router, executor=meta?.executor;
  if (pool.available!==true || pool.protocol!==edge.protocol || e?.directV2Preparation!==true ||
      e.directV2PreparationEndpoint!=='/v1/quotes/{id}/prepare-direct-v2' || executor?.chain_key!==q.chainKey ||
      ![pool.poolId,pool.token0,pool.token1,executor.target,b.caller,b.recipient].every(evmAddress) ||
      new Set([pool.poolId,pool.token0,pool.token1,executor.target]).size!==4 ||
      [b.caller,b.recipient].some(a=>[pool.poolId,pool.token0,pool.token1,executor.target].includes(a)) ||
      ![meta.poolStateHash,meta.poolCodeSha256,meta.factoryCodeSha256,executor.code_sha256].every(runtimeDigest)) return null;
  if (q.chainKey==='evm:56') {
    if (meta.opOracleCodeSha256!==null ||
        meta.poolCodeSha256!=='ab89a0244c7e5a86aa8e1673b4c5b825db93bc406c7934e923ebb0a7c4548ac7' ||
        meta.factoryCodeSha256!=='74aa65f879c1865d63680e869d990a43a151431b52836929dd0d166e4f056f7f') return null;
  } else if (!runtimeDigest(meta.opOracleCodeSha256)) return null;
  const tokens=edge.zero_for_one?[pool.token0,pool.token1]:[pool.token1,pool.token0];
  if (!Array.isArray(path.tokens) || path.tokens.length!==2 || !tokens.every((t,i)=>t===path.tokens[i] &&
      runtimeDigest(meta.tokenCodeSha256?.[t]) && directTokenVersion(chain.chainKey,t,meta.tokenCodeSha256[t])!==null &&
      ['DECREMENT','PRESERVE_MAX'].includes(meta.allowanceModes?.[t])) ||
      b.sellToken!==tokens[0] || b.buyToken!==tokens[1] || edge.to!==tokens[1] ||
      (edge.from_token!=null && edge.from_token!==tokens[0])) return null;
  return pool;
}

// Balance and allowance mappings of fixed deployments. Broadcast
// checks the SHA-256 deployment pin, settlement checks the same runtime's
// Keccak hash in the account trie. An RPC cannot supply a mapping index.
const controlledV3Token={chain:'evm:1',localAdapter:v3BuildVersion,tokens:['0x5b1869d9a4c187f2eaa108f3062412ecf0526b24',
  '0xcfeb869f69431e42cdb54a4f4f105c19c080a601'],slot:0,allowanceSlot:1,mode:'DECREMENT'};
// Ethereum block 26511767. The proxy hash alone does not identify FiatTokenV2_2.
export const ethereumUsdc=Object.freeze({
  chain:'evm:1',token:'0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48',
  sha:'c1bcd4dc4f30c4dcf6c9fe462abeaf2efefc065dcb4dec74996e471f1ce219b4',
  hash:'0xd80d4b7c890cb9d6a4893e6b52bc34b56b25335cb13716e0d1d31383e6b41505',
  implementation:'0x43506849d7c04f9138d1a2050bbf3a0c054402dd',
  implementationCode:'0xcdfb7d322961af3acae7a8f7ee8b69c205b36f576cc5b077f170c7eb8ecbe3ea'
});
const routerTokenLayouts=[
  {...ethereumUsdc,tokens:[ethereumUsdc.token],slot:9,allowanceSlot:10,mode:'DECREMENT'},
  // Ethereum DAI and WETH9. See test/router-storage-history.mjs.
  {chain:'evm:1',tokens:['0x6b175474e89094c44da98b954eedeac495271d0f'],slot:2,
    allowanceSlot:3,mode:'PRESERVE_MAX',
    sha:'5ce810033426a017721777f241665c27bdd4663ca8a1c27558b4b372a1731f4e',
    hash:'0x4e36f96ee1667a663dfaac57c4d185a0e369a3a217e0079d49620f34f85d1ac7'},
  {chain:'evm:1',tokens:['0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2'],slot:3,
    allowanceSlot:4,mode:'PRESERVE_MAX',
    sha:'5566bf50796faf93c9b6f6adacd3b32c70bfe16b48ffc59db6cd144cbdc89739',
    hash:'0xd0a06b12ac47863b5c7be4185c2deaad1c61557033f56c7d4ea74429cbb25e23'},
  // Controlled SwapRouter ledger (ApprovedToken in arbitrum_v3.cjs).
  {...controlledV3Token,
    sha:'d2a365e4e6376d4170fc4e4f0b27eabd13c003a916dff72c992063c5510570f7',
    hash:'0x2d6eabce021ef10b318483ad1eb065e1c5b3150a3101bb1c47a9948c59085647'},
  // The deployment without prior grants also emits Approval on approve().
  {...controlledV3Token,
    sha:'8f328b9e8d860545d5e654a44619de590fabe9ef520e20603fa0ce856b842692',
    hash:'0xf17eb3aeba892daa568123ac1fe58f78ba3c250ab3309b866d750c7e6674e578'},
  // Local Router02 ledger deploys the same test token at multiple addresses.
  {chain:'evm:31337',slot:1,
    allowanceSlot:2,mode:'PRESERVE_MAX',
    sha:'6e15b709ac46d8d8d9e431827f706f53c29bfea1dbcea50242f517870ffbfa98',
    hash:'0x476f12a64f633ace0a770407de65dce50d3eb237c70815536cb36c92cb1dc697'}
];
export function routerBalanceProofRequired(chainKey){
  return chainKey==='evm:1' || chainKey==='evm:31337';
}
export function v3ApprovalAllowed(chainKey,token,spender){
  return chainKey==='evm:1' || (chainKey==='evm:31337' && controlledV3Token.tokens.includes(token) &&
    spender==='0xc89ce4735882c9f0f0fe26686c53074e09b0d550');
}
function routerTokenLayout(chainKey,token,digest,adapter){
  if(!evmAddress(token)) return undefined;
  // Only the isolated V3 ledger reproduces both ApprovedToken deployments
  // at the same deterministic addresses. Never alias the Router02 layout.
  const localV3=chainKey==='evm:31337' && adapter===v3BuildVersion;
  return routerTokenLayouts.find(({chain,tokens,sha,hash,localAdapter})=>(localV3?localAdapter===adapter:chain===chainKey) &&
    (sha===digest || hash===digest) && (tokens?tokens.includes(token):chain==='evm:31337'));
}
export function routerBalanceSlot(chainKey,token,digest,adapter){
  return routerTokenLayout(chainKey,token,digest,adapter)?.slot;
}
export function routerAllowanceLayout(chainKey,token,codeHash,adapter){
  const layout=routerTokenLayout(chainKey,token,codeHash,adapter);
  if(layout && codeHash===layout.hash) return {slot:layout.allowanceSlot,mode:layout.mode};
}

export const directTokenVersion=(()=>{
  // SHA-256 pins belong to the preparation, Keccak hashes to the state trie.
  // Keep the deployment rules in sync with execution-preparation/evm_rpc/direct_v2.rs.
  const weth='0x4200000000000000000000000000000000000006';
  const wrapped={balanceSlot:3,allowanceSlot:4,mode:'PRESERVE_MAX'};
  const fiat={balanceSlot:9,allowanceSlot:10,mode:'DECREMENT'};
  const versions=[
    {...wrapped,chain:'evm:8453',token:weth,
      sha:'667c900c2c6da80d452501a9c6332e046384a0c438c3334ce6f71c86dd7b8735',
      hash:'0x8a3a1f6a9f9dce633117adee5b458245835a8645a8c8726a26382a4622508b1c'},
    {...fiat,chain:'evm:8453',token:'0x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
      sha:'98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607',
      hash:'0xa6705a10bb756b5dea144591118be77d7af0c3eee3bf2dfe2583dcb0364fefab',
      implementation:'0x2ce6311ddae708829bc0784c967b7d77d19fd779',
      implementationCode:'0x11b75a237997ab8328f65b2d5a55c10f0346d0a175741ed42ddf4f2c66b9e873'},
    {...wrapped,chain:'evm:10',token:weth,
      sha:'8d75f3282b593592820b73745d79e2efb2dd9e7cf802bafac540f0d07d0caaa6',
      hash:'0x779bbf2a738ef09d961c945116197e2ac764c1b39304b2b4418cd4e42668b173'},
    {...fiat,chain:'evm:10',token:'0x0b2c639c533813f4aa9d7837caf62653d097ff85',
      sha:'82b9f5bf79f2088c128f6881cad81e6d0996ddf79289b2bde7186fe2e55113aa',
      hash:'0xaad43333d28e146557f1c682e8a4226743fb231fdd00a577512233bd9e920008',
      implementation:'0xded3b9a8dbedc2f9cb725b55d0e686a81e6d06dc',
      implementationCode:'0x24c6e8b8e0aaea31861e014c15e9da1564402d3512eb474d46def8e8bb2b2259'},
    {...wrapped,chain:'evm:56',token:'0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c',
      sha:'e96eee25c3a063ffcfbe4ae2aa2c44e5c99ddf236adb7828676f6fd7f8605742',
      hash:'0xb7d84205eaaf83ce7b3940c6beaad6d22790255e34a9a2b486aa8cdfff118fe6'},
    {balanceSlot:1,allowanceSlot:2,mode:'DECREMENT',approvalAfterTransfer:true,
      chain:'evm:56',token:'0x55d398326f99059ff775485246999027b3197955',
      sha:'a5a6d887c581c25cba4104e4281a530044ba59d718e62cdaa80ef89900299d50',
      hash:'0x97a48aa4c129657440dafdacd4c836389734d28cc4a0ca7403e68da660a74a59'}
  ].map(Object.freeze);

  // null rejects a misplaced pin. undefined retains the configured behaviour
  // of a different runtime. Base requires these specific versions at both addresses.
  return function directTokenVersion(chain,token,digest) {
    const version=versions.find(v=>v.sha===digest || v.hash===digest);
    if(version && version.chain===chain && version.token===token)return version;
    if(chain==='evm:8453' && versions.some(v=>v.chain===chain && v.token===token))return null;
    if(version && !(version.chain==='evm:8453' && version.token===weth))return null;
    return undefined;
  };
})();

export function directV2AllowanceMatches(chainKey,token,allowance,mode,pin) {
  const version=directTokenVersion(chainKey,token,pin);
  return version!==null && (!version || allowance!==(1n<<256n)-1n || mode===version.mode);
}

async function directV2Funding(p,fees,transaction,snapshotHash,meta,sellToken,spend) {
  const f=p.fundingObservation, nonce=f?.pending_nonce;
  if (!isAmount(nonce) || BigInt(nonce)>=maxU64) return null;
  const {native_balance,token_balance,allowance,base_fee_per_gas}=f;
  const {gas_limit,max_fee_per_gas,max_priority_fee_per_gas,max_network_fee}=fees;
  const {chain_key,from,to,data,value}=transaction;
  if (![native_balance,token_balance,allowance,base_fee_per_gas,gas_limit,max_fee_per_gas,
      max_priority_fee_per_gas,max_network_fee].every(isAmount) ||
      !directV2AllowanceMatches(chain_key,sellToken,BigInt(allowance),meta.allowanceModes[sellToken],meta.tokenCodeSha256[sellToken]) ||
      !sameJson(f,{snapshot_hash:snapshotHash,caller:from,sell_token:sellToken,spender:to,
        pending_nonce:nonce,native_balance,token_balance,allowance,base_fee_per_gas})) return null;
  const intrinsic=intrinsicGas(data), chain_id=chain_key.slice(4);
  const feeContext={chain_id,nonce,gas_limit,max_fee_per_gas,max_priority_fee_per_gas,max_network_fee};
  let reserve=BigInt(gas_limit)*BigInt(max_fee_per_gas);
  if (BigInt(gas_limit)<intrinsic || BigInt(gas_limit)>15000000n || reserve>BigInt(max_network_fee) ||
      BigInt(max_fee_per_gas)<BigInt(max_priority_fee_per_gas) || BigInt(max_fee_per_gas)<BigInt(base_fee_per_gas)) return null;
  const blockers=[];
  if (BigInt(native_balance)<reserve) blockers.push('INSUFFICIENT_EVM_FEE_BALANCE');
  if (BigInt(token_balance)<BigInt(spend)) blockers.push('INSUFFICIENT_EVM_TOKEN_BALANCE');
  const sufficient=BigInt(allowance)>=BigInt(spend);
  if (!sufficient) blockers.push('EVM_APPROVAL_REQUIRED');
  // The node only consults the OP oracle after the initial funding checks.
  let opFees=null;
  if (chain_key!=='evm:56' && !blockers.length) {
    const {l1_data_fee,l1_fee_upper_bound,operator_fee}=p.opFees??{};
    if (![l1_data_fee,l1_fee_upper_bound,operator_fee].every(isAmount) ||
        BigInt(l1_data_fee)>BigInt(l1_fee_upper_bound)) return null;
    const execution_reserve=String(reserve);
    reserve+=BigInt(l1_fee_upper_bound)+BigInt(operator_fee);
    if (reserve>BigInt(max_network_fee)) return null;
    if (BigInt(native_balance)<reserve) blockers.push('INSUFFICIENT_EVM_FEE_BALANCE');
    opFees={execution_reserve,l1_data_fee,l1_fee_upper_bound,operator_fee,total_reserve:String(reserve),
      oracle_code_sha256:meta.opOracleCodeSha256,fee_context_hash:await executionDigest(feeContext)};
  }
  const ready=!blockers.length;
  const tx=ready?{chain_id,nonce,gas_limit,max_fee_per_gas,max_priority_fee_per_gas,from,to,data,value}:null;
  const rpc=ready?{type:'0x2',chainId:evmQuantity(chain_id),nonce:evmQuantity(nonce),gas:evmQuantity(gas_limit),
    maxFeePerGas:evmQuantity(max_fee_per_gas),maxPriorityFeePerGas:evmQuantity(max_priority_fee_per_gas),
    from,to,value:'0x0',data,accessList:[]}:null;
  return {sufficient,ready,blockers,maxNetworkFee:String(reserve),feeContext,opFees,tx,rpc,
    wire:ready?unsignedEvmWire(tx):null,intrinsic};
}

export async function directV2PreparationMatches(p,q,fields,chain,fees) {
  return checkDirectV2Preparation(p,q,fields,chain,fees,false);
}

// A past receipt is judged at its block time. Never use this for signing.
export async function directV2ArchivedPreparationMatches(p,q,fields,chain,fees) {
  return checkDirectV2Preparation(p,q,fields,chain,fees,true);
}

async function checkDirectV2Preparation(p,q,fields,chain,fees,historical) {
  const pool=directV2PreparationPool(q,chain), expires=q?.validity?.expiresAtMs;
  if (!pool || !p || !fields || !fees || !Number.isSafeInteger(expires) || expires<=0 || (!historical && Date.now()>=expires) ||
      !sameJson(chain.snapshotRef,q.snapshotRef) || !await executionBindingMatches(fields,q,chain)) return false;
  const route=q.routes[0], exactOut=q.kind==='EXACT_OUT', spend=q.consumedIn, receive=q.grossBuyAmount;
  const budget=exactOut?q.inputBudget:q.sellAmount, limit=exactOut?q.maxSellAmount:q.sellAmount;
  const unused=String(BigInt(budget)-BigInt(spend));
  if (q.refund!=='0' || spend==='0' || receive==='0' || route.amount_in!==spend || route.amount_out!==receive ||
      (exactOut && (receive!==q.buyAmount || q.unusedInputBudget!==unused || !sameJson(route.amounts,[spend,receive])))) return false;
  const meta=pool.execution.directV2Router, executor=meta.executor;
  const {caller,recipient,sellToken,buyToken}=fields;
  // The plan expires exclusively; the contract accepts the deadline second inclusively.
  const words=[pool.poolId,sellToken,buyToken,recipient,spend,receive,Math.floor((expires-1)/1000)];
  const transaction={chain_key:q.chainKey,from:caller,to:executor.target,value:'0',data:'0x8fa8cf48'+words.map(abiWord).join('')};
  const bound={transaction,executor,pool_id:pool.poolId,pool_state_hash:meta.poolStateHash,
    plan_hash:q.planHash,amount_in:spend,amount_out:receive,binding_hash:''};
  const bindingHash=await executionDigest(['direct-v2/1',bound]), snapshotHash=await executionDigest(q.snapshotRef);
  const funding=await directV2Funding(p,fees,transaction,snapshotHash,meta,sellToken,spend);
  if (!funding) return false;
  const {sufficient,ready,blockers,maxNetworkFee,feeContext,opFees,tx,rpc,wire,intrinsic}=funding;
  const allowancePolicy={token:sellToken,code_sha256:meta.tokenCodeSha256[sellToken],mode:meta.allowanceModes[sellToken]};
  const callerApproval={status:sufficient?'SUFFICIENT':'APPROVAL_REQUIRED',scope:'CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT',
    bindingHash,token:sellToken,owner:caller,spender:executor.target,requiredInput:spend,
    observedAllowance:p.fundingObservation.allowance,authority:'CONFIGURED_RPC_OBSERVATION',additionalApprovalNative:sufficient?'0':null};
  const component={schema_version:1,plan_hash:q.planHash,binding_hash:bindingHash,snapshot_hash:snapshotHash,
    funding_observation_hash:await executionDigest(p.fundingObservation),ready,blockers,required_input:spend,
    max_network_fee:maxNetworkFee,intrinsic_gas_lower_bound:String(intrinsic),transaction:tx,rpc_transaction:rpc,
    unsigned_transaction:wire,required_signers:[caller],signed:false,submitted:false,independent_production_verification:false,
    allowance_policy:allowancePolicy,...(opFees?{op_fees:opFees}:{})};
  component.preparation_hash=await executionDigest(component);
  const expected={schemaVersion:1,quoteId:q.quoteId,quoteKind:q.kind,quoteViewId:q.quoteViewId,snapshotRef:q.snapshotRef,
    planHash:q.planHash,executionBindingHash:q.executionBindingHash,costsHash:q.executionBinding.costsHash,
    executionAdapterVersion:'direct-v2/1',bindingHash,poolId:pool.poolId,poolStateHash:meta.poolStateHash,
    caller,recipient,executor,deadlineMs:expires,requiredInput:spend,inputLimit:limit,inputBudget:budget,
    unusedInputBudget:unused,grossBuyAmount:receive,callerApproval,allowancePolicy,ready,blockers,requiredSigners:[caller],
    transaction:rpc,unsignedTransaction:wire,fundingObservation:p.fundingObservation,feeContext,maxNetworkFee,opFees,component,
    signed:false,submitted:false,independentExecutionVerified:false,chainFeesComplete:false,productionReady:false};
  const preparationHash=await executionDigest(expected);
  return (historical || Date.now()<expires) && sameJson(p,{...expected,preparationHash});
}

export async function evmPreparationMatches(p,q,fields,chain,fees) {
  const router=await checkedRouter(p?.binding,q,fields,chain);
  if (!router || p.bindingHash!==p.binding.binding_hash) return false;
  const {transaction,limit,pancake,exactOut,executor,pools}=router;
  const f=p.fundingObservation, nonce=f?.pending_nonce, chainId=q.chainKey.slice(4);
  if (!isAmount(nonce) || BigInt(nonce)>=maxU64 || !isAmount(chainId) || BigInt(chainId)>maxU64 ||
      ![f.native_balance,f.token_balance,f.allowance,f.base_fee_per_gas,...Object.values(fees)].every(isAmount)) return false;
  const snapshotHash=await executionDigest(q.snapshotRef);
  const {native_balance,token_balance,allowance,base_fee_per_gas}=f;
  if (!sameJson(f,{snapshot_hash:snapshotHash,caller:fields.caller,sell_token:fields.sellToken,
      spender:executor.target,pending_nonce:nonce,native_balance,token_balance,allowance,base_fee_per_gas}) ||
      !Array.isArray(p.rpcObservations)) return false;
  const {gas_limit,max_fee_per_gas,max_priority_fee_per_gas,max_network_fee}=fees;
  const reserve=BigInt(gas_limit)*BigInt(max_fee_per_gas);
  const intrinsic=intrinsicGas(transaction.data);
  if (BigInt(gas_limit)<intrinsic || BigInt(gas_limit)>15000000n || reserve>BigInt(max_network_fee) ||
      BigInt(max_fee_per_gas)<BigInt(max_priority_fee_per_gas) || BigInt(max_fee_per_gas)<BigInt(base_fee_per_gas)) return false;
  const blockers=[];
  if (BigInt(native_balance)<reserve) blockers.push('INSUFFICIENT_EVM_FEE_BALANCE');
  if (BigInt(token_balance)<BigInt(limit)) blockers.push('INSUFFICIENT_EVM_TOKEN_BALANCE');
  const sufficient=BigInt(allowance)>=BigInt(limit);
  if (!sufficient) blockers.push('EVM_APPROVAL_REQUIRED');
  const ready=blockers.length===0;
  if (!await observedFundingMatches(p.rpcObservations,q,f,transaction,pancake&&ready,gas_limit,pools)) return false;
  const feeContext={chain_id:chainId,nonce,gas_limit,max_fee_per_gas,max_priority_fee_per_gas,max_network_fee};
  const {from,to,data,value}=transaction;
  const tx=ready?{chain_id:chainId,nonce,gas_limit,max_fee_per_gas,max_priority_fee_per_gas,from,to,data,value}:null;
  const rpc=ready?{type:'0x2',chainId:evmQuantity(chainId),nonce:evmQuantity(nonce),gas:evmQuantity(gas_limit),
    maxFeePerGas:evmQuantity(max_fee_per_gas),maxPriorityFeePerGas:evmQuantity(max_priority_fee_per_gas),
    from,to,value:'0x0',data,accessList:[]}:null;
  const wire=ready?unsignedEvmWire(tx):null;
  const approval={status:sufficient?'SUFFICIENT':'APPROVAL_REQUIRED',scope:'CALLER_ERC20_ALLOWANCE_FOR_INPUT_LIMIT',
    bindingHash:p.bindingHash,token:f.sell_token,owner:from,spender:to,requiredInput:limit,observedAllowance:allowance,
    authority:'CONFIGURED_RPC_OBSERVATION',additionalApprovalNative:sufficient?'0':null};
  let component={schema_version:1,plan_hash:q.planHash,binding_hash:p.bindingHash,snapshot_hash:snapshotHash,
    funding_observation_hash:await executionDigest(f),ready,blockers,required_input:limit,max_network_fee:String(reserve),
    intrinsic_gas_lower_bound:String(intrinsic),transaction:tx,rpc_transaction:rpc,unsigned_transaction:wire,
    required_signers:[from],signed:false,submitted:false,independent_production_verification:false};
  component.preparation_hash=await executionDigest(component);
  if (exactOut && !pancake) {
    component={preparation:component,target_output:q.buyAmount,max_sell_amount:limit,unused_quoted_input_budget:q.unusedInputBudget};
    component.exact_out_preparation_hash=await executionDigest(component);
  }
  const observed=p.rpcPreparation?.rpc_observation?.observedAtMs;
  // stateAgeMs is refreshed on each quote response, including cache hits.
  if (!isAmount(observed) || !isHeight(q.stateAgeMs) || !isHeight(q.snapshotRef.block.timestamp_ms) ||
      BigInt(observed)<BigInt(q.snapshotRef.block.timestamp_ms)+BigInt(q.stateAgeMs) ||
      (q.observedAtMs!=null && (!isHeight(q.observedAtMs) || BigInt(observed)<BigInt(q.observedAtMs))) ||
      BigInt(observed)>=BigInt(q.validity.expiresAtMs)) return false;
  const rpcPreparation={schema_version:1,component,rpc_observation:{
    schemaVersion:1,authority:'HASH_PINNED_RPC_OBSERVATION',snapshotHash,captureHash:await executionDigest(p.rpcObservations),
    observedAtMs:observed,calls:p.rpcObservations.length,consensusVerified:false,independentExecutionVerified:false,
    currentNonceRechecked:true,chainFeesComplete:false,...(pancake?{sameCalldataReturnChecked:ready}:{})}};
  rpcPreparation.rpc_preparation_hash=await executionDigest(rpcPreparation);
  const expected={schemaVersion:1,quoteId:q.quoteId,quoteKind:q.kind,quoteViewId:q.quoteViewId,snapshotRef:q.snapshotRef,
    planHash:q.planHash,executionBindingHash:q.executionBindingHash,costsHash:q.executionBinding.costsHash,
    executionAdapterVersion:executor.adapter_version,executorFee:{amount:'0',recipient:null},
    bindingHash:p.bindingHash,binding:p.binding,fundingObservation:f,feeContext,callerApproval:approval,
    ready,blockers,unsignedTransaction:wire,transaction:rpc,requiredInput:q.consumedIn,inputLimit:limit,maxNetworkFee:String(reserve),
    requiredSigners:[from],component,rpcPreparation,rpcObservations:p.rpcObservations,
    signed:false,submitted:false,independentExecutionVerified:false,chainFeesComplete:false,productionReady:false};
  return sameJson(p,{...expected,preparationHash:await executionDigest(expected)});
}

export function evmPreparedSimulationAvailable(quote,chain) {
  const pools=evmPreparationPools(quote,chain);
  if (pools.some(p=>p.execution?.pancakePreparedCodeRequired===true&&
      p.execution.pancakeStorageDiscoveryRequired!==true)) return false;
  if (pools.some(p=>p.execution?.pancakeStorageDiscoveryRequired===true)) {
    return quote.chainKey==='evm:56'&&pools.length===1&&pools[0].protocol==='pancake-v3'&&
      pools[0].execution.pancakeBlockContextRefresh===true&&pools[0].execution.pancakeStorageDiscovery===true;
  }
  return pools.length>0 && (pools.every(p=>p.execution?.evmIndependentLocalSimulation===true)||
    (quote.chainKey==='evm:56'&&pools.length===1&&pools[0].protocol==='pancake-v3'&&
      pools[0].execution?.pancakeBlockContextRefresh===true));
}
function router02ExecutionMatches(q,p,{execution:tx,matches_plan,actual_input_consumed:debit,actual_buy_amount:credit}) {
  const route=q.routes[0],path=route.path??route;
  if (q.routes.length!==1 || !path.edges.length || path.tokens.length!==path.edges.length+1 ||
      !path.edges.every(edge=>['uniswap-v2','uniswap-v2-complete'].includes(edge.protocol)) ||
      !isHeight(tx.gas_refunded) || typeof tx.output!=='string' || !/^0x(?:[0-9a-f]{2})*$/.test(tx.output)) return false;
  if (!matches_plan) {
    // The worker classifies return bytes independently of execution status.
    // For failed plans only the balance probes establish actual token amounts.
    const classification=tx.output==='0x'?'EMPTY':
      tx.output.length===258 && tx.output.startsWith('0x'+abiWord(32)+abiWord(2))?'ABI_UINT256_ARRAY_2':'OPAQUE';
    if (tx.return_classification!==classification) return false;
    if (tx.status==='SUCCESS') return tx.halt_reason===null;
    if (debit!=='0' || credit!=='0' || tx.gas_refunded!==0) return false;
    if (tx.status==='REVERT') return tx.halt_reason===null;
    return tx.status==='HALT' && typeof tx.halt_reason==='string' && tx.halt_reason.trim().length>0 &&
      tx.output==='0x' && BigInt(tx.gas_used)===BigInt(p.feeContext.gas_limit);
  }
  // Router02 returns one amount per token. ExactIn quotes only bind the
  // endpoints, whereas ExactOut also supplies the full intermediate vector.
  const count=path.tokens.length;
  if (tx.status!=='SUCCESS' || tx.halt_reason!==null || tx.return_classification!==(count===2?'ABI_UINT256_ARRAY_2':'OPAQUE') ||
      tx.output.length!==2+(2+count)*64 || !tx.output.startsWith('0x'+abiWord(32)+abiWord(count)+abiWord(q.consumedIn)) ||
      !tx.output.endsWith(abiWord(q.grossBuyAmount))) return false;
  if (q.kind==='EXACT_OUT') return route.amounts.length===count && route.amounts.every(isAmount) &&
    tx.output==='0x'+[32,count,...route.amounts].map(abiWord).join('');
  for (let i=1;i<count-1;i++) if (tx.output.slice(2+(2+i)*64,2+(3+i)*64)===abiWord(0)) return false;
  return q.kind==='EXACT_IN';
}

function router02ObservationsMatch(q,p,{observations,balances}) {
  const f=p.fundingObservation,b=q.executionBinding;
  const read=(phase,target,calldata,value)=>{
    const rows=observations.filter(o=>o.phase===phase);
    return rows.length===1 && rows[0].target===target && rows[0].calldata===calldata &&
      rows[0].output==='0x'+abiWord(value) && rows[0].type===undefined && rows[0].slot===undefined;
  };
  return f.caller===b.caller && f.sell_token===b.sellToken && f.spender===p.transaction.to &&
    isAmount(f.allowance) && BigInt(f.allowance)>=BigInt(p.inputLimit) &&
    read('caller_allowance_before',b.sellToken,'0xdd62ed3e'+abiWord(b.caller)+abiWord(f.spender),f.allowance) &&
    ['before','after'].every(phase=>
      read('caller_sell_'+phase,b.sellToken,'0x70a08231'+abiWord(b.caller),balances['caller_sell_'+phase]) &&
      read('recipient_buy_'+phase,b.buyToken,'0x70a08231'+abiWord(b.recipient),balances['recipient_buy_'+phase]));
}

function router02CostsMatch(q,p,e,{gas,price,cost,burned,returned,same}) {
  const c=e.costs,f=p.fundingObservation,reserve=BigInt(p.maxNetworkFee);
  return c.schemaVersion===1 && c.chainKey===q.chainKey && c.bindingHash===p.bindingHash &&
    c.modelVersion==='xone-evm-native-cost/1' && c.payerCostModelVersion==='source-bound-native-payer/1' &&
    c.nativeUnit==='EVM_NATIVE_ATOMS' && c.nativeKnownSubtotalKind==='GROSS_EXECUTION_CHARGE' &&
    c.authority===e.authority && c.scope==='DECLARED_LOCAL_EVM_TRANSACTION' &&
    c.chainFeeCompleteness==='LOCAL_EVM_ONLY' && c.deductedFromQuoteOutput===false &&
    c.gasUnits===String(gas) && c.gasPriceNativePerUnit===String(price) &&
    c.gasNative===String(cost) && c.nativeKnownSubtotal===String(cost) &&
    c.maxExecutionReserveNative===String(reserve) && c.reserveHeadroomNative===String(reserve-cost) &&
    c.payerNetNativeDebit===String(cost-returned) && c.priorityReturnedToPayerNative===String(returned) &&
    sameJson(c.feeBreakdown,[{kind:'EVM_EXECUTION',amountNative:String(cost),
      parts:{baseFeeBurnedNative:String(burned),priorityFeeNative:String(cost-burned)}}]) &&
    sameJson(c.balanceReconciliation,{status:'MATCHED',scope:'ZERO_VALUE_BOUND_ERC20_TRANSACTION',
      caller:f.caller,coinbase:e.executionCoinbase,sameAccount:same}) &&
    sameJson(c.nativeFunding,{scope:'DECLARED_ZERO_VALUE_EVM_OPERATIONS',payer:f.caller,bindingHash:p.bindingHash,
      sourceBalanceNative:f.native_balance,minimumOpeningBalanceNative:String(reserve),
      totalNetDebitNative:String(cost-returned),additionalNativeRequired:'0'}) &&
    c.approvalNative==='0' && sameJson(c.callerApproval,{...p.callerApproval,authority:e.authority});
}

// Both Pancake directions use the same flat preparation. Router02 ExactOut
// additionally commits to an outer envelope containing the output target.
async function preparedWorkerMatches(q,p,e,pancake) {
  const {commitment_hash,...payload}=e.preparedExecution;
  const {execution:tx,native_fees:native,balances,observations,actual_input_consumed:debit,actual_buy_amount:credit}=e.outcome;
  const f=p.fundingObservation,fee=p.feeContext;
  const nested=!pancake && q.kind==='EXACT_OUT';
  const divergentExactIn=!pancake && q.kind==='EXACT_IN' && tx.status==='SUCCESS' &&
    e.outcome.matches_plan===false && e.verification.success===false;
  if (!digestHex(payload.preparation_hash) || (nested ? !digestHex(payload.exact_out_preparation_hash) :
      payload.exact_out_preparation_hash!==undefined) || e.bindingHash!==p.bindingHash ||
      !sameJson(e.executor,p.binding.executor)||!sameJson(e.transaction,p.binding.transaction)||
      !sameJson(e.snapshotRef,q.snapshotRef)||!sameJson(e.outcome,payload.simulation)||
      e.verification.level!=='LOCAL_EVM_EXECUTED'||e.verification.verified!==false||
      e.outcome.authority!==e.authority||e.outcome.plan_validation!=='BOUND_REVALIDATED'||
      e.outcome.signed_transaction_hash!==undefined||e.outcome.refund!=='0'||
      !isAmount(debit)||!isAmount(credit)||(!divergentExactIn && BigInt(debit)>BigInt(p.inputLimit))||
      e.outcome.unused_input_budget!==(q.kind==='EXACT_OUT'?String(BigInt(p.inputLimit)-BigInt(debit)):undefined)||
      ![e.bundleHash,e.workerHash,e.outcome.source_fixture_hash,e.outcome.receipt_hash,
        tx.post_state_digest].every(digestHex)||
      commitment_hash!==await executionDigest(payload)) return false;
  if (pancake) {
    if (q.chainKey!=='evm:56'||p.executionAdapterVersion!=='pancake-v3/bsc-official-swap-router-single-1'||
        p.component.preparation!==undefined||e.productionReady!==false||e.independentExecutionVerified!==false||
        e.outcome.simulator_version!=='provided-local-state/pancake-v3-shanghai-v1'||
        tx.status!=='SUCCESS'||tx.return_classification!=='ABI_UINT256'||!digestHex(tx.logs_hash)||
        tx.output!=='0x'+abiWord(p.binding.quoted_result)) return false;
  } else {
    const version=e.outcome.simulator_version;
    const atomic=['cancun','prague','osaka'].some(fork=>version==='provided-local-state/atomic-v2-'+fork+'-v2');
    if (p.executionAdapterVersion!=='uniswap-v2-router02/1.1.0-beta.0' ||
        e.executor.adapter_version!==p.executionAdapterVersion || e.simulationReviewHash!==undefined ||
        ![e.productionReady,e.independentExecutionVerified,e.signed,e.submitted].every(v=>v===undefined||v===false) ||
        ['approval','allowance_reset','wrap','op_fees'].some(key=>key in e.outcome) ||
        !/^0x[0-9a-f]{40}$/.test(e.executionCoinbase) ||
        (atomic ? !digestHex(tx.logs_hash) : version!=='provided-local-state/shanghai-v2'||tx.logs_hash!==undefined) ||
        !router02ExecutionMatches(q,p,e.outcome) || !router02ObservationsMatch(q,p,e.outcome)) return false;
  }
  const nonce=BigInt(fee.nonce),gas=tx.gas_used;
  if (q.chainKey!=='evm:'+fee.chain_id || !sameJson(e.transactionContext,{chain_id:BigInt(fee.chain_id),nonce,gas_limit:BigInt(fee.gas_limit),
        gas_price:fee.max_fee_per_gas,max_priority_fee_per_gas:fee.max_priority_fee_per_gas})||
      !isHeight(tx.sender_nonce_before)||!isHeight(tx.sender_nonce_after)||
      BigInt(tx.sender_nonce_before)!==nonce||BigInt(tx.sender_nonce_after)!==nonce+1n||
      !Number.isSafeInteger(gas)||gas<=0||BigInt(gas)>BigInt(fee.gas_limit)||
      !isAmount(e.executionBaseFee)||!Object.values(native).every(isAmount)||
      !Object.values(balances).every(isAmount)) return false;
  const base=BigInt(e.executionBaseFee),cap=BigInt(fee.max_fee_per_gas);
  const bid=base+BigInt(fee.max_priority_fee_per_gas);
  const price=bid<cap?bid:cap,cost=BigInt(gas)*price,burned=BigInt(gas)*base;
  const same=!pancake && e.executionCoinbase===f.caller,returned=same?cost-burned:0n;
  if (!pancake) {
    if (!router02CostsMatch(q,p,e,{gas,price,cost,burned,returned,same})) return false;
  } else {
    const allowance=observations.filter(o=>o.phase==='pancake_caller_allowance_before');
    if (allowance.length!==1 || allowance[0].target!==f.sell_token ||
        allowance[0].output!=='0x'+abiWord(f.allowance)) return false;
  }
  return base<=cap&&e.fees.evmGasUsed===gas&&e.fees.gasPriceWei===String(price)&&
    e.fees.evmFeeWei===String(cost)&&native.effective_gas_price===String(price)&&
    native.execution_fee===String(cost)&&native.base_fee_burned===String(burned)&&
    native.priority_fee_paid===String(cost-burned)&&native.caller_before===f.native_balance&&
    BigInt(native.caller_before)-BigInt(native.caller_after)===cost-returned&&
    (same?native.coinbase_before===native.caller_before&&native.coinbase_after===native.caller_after:
      BigInt(native.coinbase_after)-BigInt(native.coinbase_before)===cost-burned)&&
    balances.caller_sell_before===f.token_balance&&
    BigInt(balances.caller_sell_before)-BigInt(balances.caller_sell_after)===BigInt(debit)&&
    BigInt(balances.recipient_buy_after)-BigInt(balances.recipient_buy_before)===BigInt(credit);
}

// The Router checks the trie proofs. The browser can check their reported
// scope against both header reads in the reviewed RPC preparation.
function pancakeContextMatches(block,preparation,evidence,context) {
  return context?.scope==='H_PLUS_ONE_SHANGHAI_PROJECTION'&&context.authority==='HASH_VERIFIED_BSC_HEADER'&&
    context.parentHash===block.hash&&typeof context.blockHash==='string'&&context.blockHash!==block.hash&&
    /^0x(?!0{64}$)[a-f0-9]{64}$/.test(context.blockHash)&&
    isHeight(context.blockNumber)&&BigInt(context.blockNumber)===BigInt(block.number_or_slot)+1n&&
    isHeight(context.timestamp)&&BigInt(context.timestamp)*1000n>=BigInt(block.timestamp_ms)&&
    BigInt(context.timestamp)<BigInt(preparation.binding.context.deadline_ms)/1000n&&
    isHeight(context.gasLimit)&&BigInt(context.gasLimit)>=BigInt(preparation.feeContext.gas_limit)&&
    typeof context.coinbase==='string'&&/^0x[a-f0-9]{40}$/.test(context.coinbase)&&context.coinbase===evidence.executionCoinbase&&
    context.coinbase!==preparation.binding.context.caller&&
    context.baseFee===evidence.executionBaseFee&&
    typeof context.prevrandao==='string'&&/^0x[a-f0-9]{64}$/.test(context.prevrandao)&&BigInt(context.prevrandao)<1000n;
}

function pancakeSourceMatches(quote,preparation,evidence,checkHeader,refresh,context,discovery) {
  const proof=evidence.sourceAccountProofs;
  const storage=proof?.storageDiscovery;
  if (discovery) {
    if (storage?.scope!=='PANCAKE_V3_ACCESS_LIST_AND_LAYOUT'||storage.accessListCalls!==8||
        !Number.isSafeInteger(storage.addedSlots)||storage.addedSlots<0||storage.addedSlots>proof.storageSlots) return false;
  } else if (storage!==undefined) return false;
  const block=quote.snapshotRef.block;
  const height=evmQuantity(block.number_or_slot);
  const headers=preparation.rpcObservations.filter(r=>r.method==='eth_getBlockByNumber'&&
    sameJson(r.params,[height,false]));
  return proof?.scope==='FIXTURE_ACCOUNTS_AND_STORAGE'&&
    proof.authority===(checkHeader?'HASH_VERIFIED_HEADER_STATE_ROOT':'RPC_OBSERVED_HEADER_STATE_ROOT')&&
    proof.headerHashVerified===checkHeader&&
    proof.refreshed===(refresh?true:undefined)&&
    proof.blockHash===block.hash&&/^0x(?!0{64}$)[a-f0-9]{64}$/.test(proof.stateRoot)&&
    headers.length===2&&headers.every(({result})=>result.number===height&&
      result.hash===block.hash&&result.stateRoot===proof.stateRoot)&&
    (context?pancakeContextMatches(block,preparation,evidence,proof.executionContext):proof.executionContext===undefined)&&
    Number.isSafeInteger(proof.accounts)&&proof.accounts>=6&&proof.accounts<=(discovery?242:context?250:252)&&
    Number.isSafeInteger(proof.storageSlots)&&proof.storageSlots>0&&proof.storageSlots<=65536;
}

function preparedEnvelopeMatches(quote,preparation,evidence,unsignedHash,pancake,success) {
  const kind=quote?.kind;
  const nested=kind==='EXACT_OUT'&&!pancake;
  const component=nested?preparation?.component?.preparation:preparation?.component;
  const result=evidence?.preparedExecution;
  return (kind==='EXACT_IN'||kind==='EXACT_OUT') && preparation?.ready===true && !!result && digestHex(unsignedHash)
    && evidence.quoteKind===kind && evidence.quoteId===quote.quoteId && evidence.planHash===quote.planHash
    && evidence.quoteViewId===quote.quoteViewId && preparation.quoteViewId===quote.quoteViewId
    && evidence.apiPreparationHash===preparation.preparationHash
    && evidence.rpcPreparationHash===preparation.rpcPreparation?.rpc_preparation_hash
    && result.preparation_hash===component?.preparation_hash && result.unsigned_transaction_hash===unsignedHash
    && (!nested||result.exact_out_preparation_hash===preparation.component?.exact_out_preparation_hash)
    && evidence.verification?.success===success && evidence.verified===false
    && evidence.authority==='PROVIDED_LOCAL_STATE' && evidence.fees?.chainFeeCompleteness==='LOCAL_EVM_ONLY'
    && result.simulation?.verified===false && result.simulation.matches_plan===success
    && preparation.requiredInput===quote.consumedIn
    && preparation.inputLimit===(kind==='EXACT_OUT'?quote.maxSellAmount:quote.consumedIn)
    && (!success || (result.simulation.actual_input_consumed===quote.consumedIn
      && result.simulation.actual_buy_amount===quote.grossBuyAmount));
}

// A reconciled failure is diagnostic only. Never promote it to signing evidence.
export async function router02FailureText(q,p,e,unsignedHash) {
  try {
    if (!preparedEnvelopeMatches(q,p,e,unsignedHash,false,false) || e.sourceAccountProofs!==undefined ||
        !await preparedWorkerMatches(q,p,e,false)) return '';
    const {execution,actual_input_consumed:debit,actual_buy_amount:credit,unused_input_budget:unused}=e.outcome;
    const reason=execution.status==='REVERT'?'交易回滚（REVERT）':
      execution.status==='HALT'?'执行中止（HALT）':'执行结果与计划不符';
    const excess=BigInt(debit)-BigInt(p.inputLimit);
    const budget=q.kind==='EXACT_OUT'?' · 未用输入预算 '+unused:
      excess>0n?' · 警告，超出输入上限 '+excess+'（最小单位）':'';
    return `本地 EVM 模拟未通过 · ${reason} · 实际输入 ${debit} / 到账 ${credit}（最小单位）${budget}`+
      ` · Gas ${execution.gas_used} · 执行费 ${e.fees.evmFeeWei} wei · 付款人原生币净支出 ${e.costs.payerNetNativeDebit} wei · 仅为本地模拟，未广播`;
  } catch (error) {
    if (error instanceof TypeError || error instanceof RangeError || error instanceof SyntaxError) return '';
    throw error;
  }
}

export async function evmPreparedEvidenceMatches(quote,preparation,evidence,unsignedHash,checkPancakeSourceState=false,checkPancakeSourceHeader=false,refreshPancakeSourceState=false,refreshPancakeBlockContext=false,discoverPancakeStorage=false,chain) {
  const route=quote?.routes?.[0];
  const pancake=(route?.path??route)?.edges?.[0]?.protocol==='pancake-v3';
  const result=evidence?.preparedExecution;
  if (!preparedEnvelopeMatches(quote,preparation,evidence,unsignedHash,pancake,true)) return false;
  if (![checkPancakeSourceState,checkPancakeSourceHeader,refreshPancakeSourceState,refreshPancakeBlockContext,discoverPancakeStorage].every(v=>typeof v==='boolean')) return false;
  if (discoverPancakeStorage&&!refreshPancakeBlockContext) return false;
  if (refreshPancakeBlockContext&&!refreshPancakeSourceState) return false;
  if (refreshPancakeSourceState&&!checkPancakeSourceHeader) return false;
  if (!checkPancakeSourceState && (checkPancakeSourceHeader||evidence.sourceAccountProofs!==undefined)) return false;
  try {
    if (!pancake) return !checkPancakeSourceState && await preparedWorkerMatches(quote,preparation,evidence,false);
    if (refreshPancakeBlockContext) {
      if (!digestHex(evidence.simulationReviewHash) || evidence.simulationReviewHash!==await executionDigest({
        quoteId:quote.quoteId,apiPreparationHash:preparation.preparationHash,
        commitmentHash:result.commitment_hash,bundleHash:evidence.bundleHash,
        workerHash:evidence.workerHash,sourceAccountProofs:evidence.sourceAccountProofs
      })) return false;
    } else if (evidence.simulationReviewHash!==undefined) return false;
    const pools=chain?evmPreparationPools(quote,chain):[];
    const preparedCode=evidence.sourceAccountProofs?.preparedCode;
    if (pools[0]?.execution?.pancakePreparedCodeRequired===true) {
      if (!discoverPancakeStorage || !evmPreparedSimulationAvailable(quote,chain) ||
          evidence.sourceAccountProofs?.storageDiscovery?.addedSlots!==evidence.sourceAccountProofs?.storageSlots ||
          !sameJson(preparedCode,{scope:'PREPARATION_RPC_CODE',contracts:5,preparationHash:preparation.preparationHash}) ||
          !await observedFundingMatches(preparation.rpcObservations,quote,preparation.fundingObservation,
            preparation.binding.transaction,true,preparation.feeContext.gas_limit,pools)) return false;
    } else if (preparedCode!==undefined) return false;
    if (checkPancakeSourceState && !pancakeSourceMatches(quote,preparation,evidence,checkPancakeSourceHeader,refreshPancakeSourceState,refreshPancakeBlockContext,discoverPancakeStorage)) return false;
    return await preparedWorkerMatches(quote,preparation,evidence,true);
  } catch (error) {
    if (error instanceof TypeError || error instanceof RangeError || error instanceof SyntaxError) return false;
    throw error;
  }
}

// Display the evaluated transaction's economics without promoting the FAST quote.
export function nativeEconomicsText(observed, identity, receipt=false) {
  const c=observed?.costs;
  if (!c) return ''; // Older durable receipts remain displayable.
  const amount=v=>typeof v==='string'&&/^(0|[1-9][0-9]*)$/.test(v)&&v.length<=20&&BigInt(v)<(1n<<64n);
  const signed=v=>typeof v==='string'&&/^(0|-?[1-9][0-9]*)$/.test(v)&&v.length<=21&&BigInt(v)>-(1n<<64n)&&BigInt(v)<(1n<<64n);
  const allowed=receipt?['RPC_TRANSACTION_RECEIPT']:['PINNED_LOCAL_SBF_EXECUTION','RPC_CAPTURE_SBF_EXECUTION'];
  const valid=(receipt?observed?.verified===true:observed?.success===true)&&c.modelVersion==='xone-solana-native-economics/1'&&allowed.includes(c.sourceAuthority)
    &&c.scope==='EVALUATED_PREPARED_TRANSACTION_ONLY'&&c.amountBasis==='OBSERVED_ACTUAL_SETTLEMENT'
    &&c.nativeUnit==='LAMPORTS'&&c.chainKey===identity?.chainKey&&c.preparationHash===identity?.preparationHash
    &&c.transactionSha256===observed.transactionSha256&&(!receipt||c.transactionSha256===identity?.transactionSha256)&&c.historicalBankVerified===false
    &&c.independentProductionVerification===false&&c.quoteRankingApplied===false&&c.deductedFromQuoteOutput===false
    &&c.networkFeeIncludedInSwapAmounts===false&&c.depositTreatment==='CAPITAL_DEPOSIT_SEPARATE_FROM_NETWORK_FEE'
    &&amount(c.networkFeeNative)&&c.networkFeeNative===observed.feeLamports
    &&amount(c.retainedRentDepositNative)&&signed(c.actualPayerNativeDelta)&&c.actualPayerNativeDelta===observed.payerLamportDelta;
  if(!valid)return ' · 费用后金额不可用：费用证据与当前交易不一致';
  const native=c.tokenValuationStatus==='NATIVE_UNIT_IDENTITY';
  const input=c.netSellAmountEstimate,output=c.netBuyAmountEstimate;
  if ((input!==null&&!amount(input))||(output!==null&&!amount(output))
    ||(input!==null&&output!==null)||(!native&&(input!==null||output!==null)))return ' · 费用后金额不可用：金额或估值状态无效';
  if(native&&(c.nativeCashReconciliation!=='MATCHED'||c.valuationRatio?.numerator!=='1'||c.valuationRatio?.denominator!=='1'||c.valuationRatio?.method!=='NATIVE_UNIT_IDENTITY'))return ' · 费用后金额不可用：同单位估值证据无效';
  const basis=receipt?'RPC回执':'本地执行';
  const parts=[`${basis}网络费 ${c.networkFeeNative} lamports`];
  if(input!==null)parts.push(`费用后输入 ${input} lamports（SOL同单位）`);
  else if(output!==null)parts.push(`费用后收款 ${output} lamports（SOL同单位）`);
  else parts.push(c.netBuyUnavailableReason==='NETWORK_FEE_EXCEEDS_GROSS_OUTPUT'?'费用后收款不可用：网络费超过实际收款':'费用后金额不可用：缺少适用的同单位估值');
  parts.push(`留存租金押金 ${c.retainedRentDepositNative} lamports（资本另列）`);
  return ' · '+parts.join(' · ');
}

// Failure fees describe spent native funds; they never create swap settlement.
function failedFeeMatches(receipt) {
  const f=receipt.failureFee;
  const amount=v=>typeof v==='string'&&/^(0|[1-9][0-9]*)$/.test(v)&&v.length<=20&&BigInt(v)<(1n<<64n);
  const hash=v=>typeof v==='string'&&/^[a-f0-9]{64}$/.test(v);
  const failure=f.onchainError?.InstructionError;
  return ['FAILED','RECEIPT_PENDING'].includes(receipt.state)&&receipt.confirmationStatus===(receipt.state==='FAILED'?'finalized':'confirmed')
    &&receipt.settlement===null&&receipt.error?.code==='ONCHAIN_TRANSACTION_FAILED'
    &&f.modelVersion==='xone-solana-failed-fee/1'&&f.scope==='FAILED_PREPARED_RECENT_BLOCKHASH_INSTRUCTION'&&f.sourceAuthority==='RPC_TRANSACTION_RECEIPT'
    &&typeof receipt.chainKey==='string'&&receipt.chainKey.startsWith('solana:')&&f.chainKey===receipt.chainKey
    &&hash(f.preparationHash)&&f.preparationHash===receipt.preparationHash&&hash(f.transactionSha256)&&f.transactionSha256===receipt.transactionSha256
    &&typeof f.signature==='string'&&f.signature.length>0&&f.signature===receipt.signature&&Number.isSafeInteger(f.slot)&&f.slot>=0&&f.slot===receipt.slot
    &&hash(f.transactionResultHash)&&hash(f.metaProjectionHash)&&f.nativeUnit==='LAMPORTS'
    &&Array.isArray(failure)&&failure.length===2&&Number.isInteger(failure[0])&&failure[0]>=0&&failure[0]<=255
    &&JSON.stringify(f.onchainError)===JSON.stringify(receipt.error.detail)
    &&f.observedNativeRollbackMatched===true&&f.observedTokenRollbackMatched===true&&f.retainedRentDepositNative==='0'
    &&f.settlementApplied===false&&f.netBuyAmountEstimate===null&&f.netSellAmountEstimate===null
    &&f.quoteRankingApplied===false&&f.historicalBankVerified===false&&f.independentProductionVerification===false
    &&amount(f.networkFeeNative)&&amount(f.payerNativeBefore)&&amount(f.payerNativeAfter)
    &&BigInt(f.payerNativeBefore)-BigInt(f.payerNativeAfter)===BigInt(f.networkFeeNative)&&f.payerLamportDelta===String(-BigInt(f.networkFeeNative));
}

export function failedFeeText(receipt) {
  const f=receipt?.failureFee;
  if(!f) {
    if(receipt?.error?.code==='ONCHAIN_TRANSACTION_FAILED'&&receipt.state==='RECEIPT_PENDING')return ' · 失败交易网络费待核验';
    if(receipt?.error?.code==='ONCHAIN_TRANSACTION_FAILED'&&receipt.state==='SETTLEMENT_MISMATCH')return ' · 失败交易网络费不可用：费用或余额核验未通过';
    if(receipt?.state==='FAILED')return ' · 失败交易网络费不可用：尚无已核验费用记录';
    return '';
  }
  if(!failedFeeMatches(receipt))return ' · 失败交易网络费不可用：费用证据与当前失败回执不一致';
  return ` · RPC回执失败交易网络费 ${f.networkFeeNative} lamports（${receipt.state==='FAILED'?'已最终确认':'待最终确认'}） · 付款人SOL净变动 ${f.payerLamportDelta} lamports · 已报告余额回滚一致 · 留存租金押金 0 lamports · 失败收付不计为成交净额`;
}

const isAmount = value => typeof value === 'string' && /^(0|[1-9][0-9]{0,77})$/.test(value) && BigInt(value) < (1n << 256n);

function registrationCheck(ok){
  if(!ok) throw new Error('外部交易与报价、费率或核签结果不一致');
}

export function evmRegistrationFees(fees){
  const {gasLimit,maxFeePerGas,maxPriorityFeePerGas}=fees || {};
  if(!unsigned64(gasLimit) || BigInt(gasLimit)<21000n || BigInt(gasLimit)>5000000n ||
      ![maxFeePerGas,maxPriorityFeePerGas].every(isAmount) || BigInt(maxPriorityFeePerGas)>BigInt(maxFeePerGas) ||
      BigInt(maxFeePerGas)*BigInt(gasLimit)>=(1n<<256n)) throw new Error('Gas 上限或费率无效');
  return {gasLimit,maxFeePerGas,maxPriorityFeePerGas};
}

export function evmRegistrationRequest(chainKey,quoteId,fees){
  if(!['evm:8453','evm:43114'].includes(chainKey) || typeof quoteId!=='string' || !digestHex(quoteId.replace(/^xo-/,'')))
    throw new Error('请选择支持的链并填写完整报价 ID');
  return {[chainKey==='evm:8453'?'checkBaseFees':'checkLfjLatest']:evmRegistrationFees(fees)};
}

const baseSplitTokens=['0x4200000000000000000000000000000000000006','0x833589fcd6edb6e08f4c7c32d4f71b54bda02913'];
const basePools=['0xd0b53d9277642d899df5c87a3966a349a798f224','0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59'];
const baseAccount=value=>evmAddress(value) && !baseSplitTokens.includes(value) && !basePools.includes(value);

const lfjUsdc='0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e';
const lfjSingleTokens=['0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7',lfjUsdc];
const lfjMixedTokens=['0x152b9d0fdc40c096757f570a51e494bd4b943e50','0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7'];
// Compiled by lfj_execution.cjs and lfj_v3.cjs. The Router cannot choose the
// runtime that will be trusted to spend an allowance.
const lfjExecutors=new Map([
  ['xone-lfj-single/1',{sha:'25888b69dddfbba0a9736d1cecf6f193cca47d5beb42fdc08b2ceded011fd926',
    pools:['0xd446eb1660f766d533beceef890df7a69d26f7d1']}],
  ['xone-lfj-v3/1',{sha:'e7bc4b39d2cf9874a43ba201f6d3cc03bd679fd101da0becfd9585741d18bd03',
    pools:['0x2d8c887a9b691f2b185d76cb3f7408163bc6717d','0x804226ca4edb38e7ef56d16d16e92dc3223347a0']}]
]);

export const avalancheGenesis='0x31ced5b9beb7f8782b014660da0cb18cc409f121f408186886e1ca3e8eeca96b';
export function lfjApprovalAllowed(version,token,owner,spender){
  const executor=lfjExecutors.get(version);
  return Boolean(executor && (version==='xone-lfj-v3/1'?lfjMixedTokens:lfjSingleTokens).includes(token) &&
    [owner,spender].every(evmAddress) && owner!==spender &&
    ![...lfjSingleTokens,...lfjMixedTokens,...executor.pools].some(a=>a===owner || a===spender));
}

// These adapters use fixed-width ABI words. Read the recipient
// and inclusive deadline from the actual call that the wallet will sign.
function registrationCall(build,base,simulation){
  const {transaction:tx,binding:b,quoteKind,executionAdapterVersion:adapter}=build;
  const exactOut=quoteKind==='EXACT_OUT',mixed=adapter==='xone-lfj-v3/1';
  const slip=adapter==='xone-base-slipstream/1';
  registrationCheck((exactOut || quoteKind==='EXACT_IN') &&
    (base ? slip || adapter==='xone-base-v3-split/1' : mixed || adapter==='xone-lfj-single/1'));
  const selector=slip?'ba7d4b8a':base?'16b28920':mixed?(exactOut?'af8363a6':'7a420978'):'d6b59be2';
  const count=base && !slip?9:mixed?(exactOut?9:6):7;
  registrationCheck(typeof tx.data==='string' && tx.data.length===10+64*count &&
    tx.data.startsWith('0x'+selector) && /^0x[0-9a-f]+$/.test(tx.data));
  const words=tx.data.slice(10).match(/.{64}/g).map(w=>BigInt('0x'+w));
  const caller=base && !slip?3:mixed?1:2;
  const recipient='0x'+words[caller+1].toString(16).padStart(40,'0');
  const expiresAtMs=Number((words.at(-1)+1n)*1000n);
  registrationCheck(words.slice(0,caller).every(n=>n<=1n) && words[caller]===BigInt(tx.from) &&
    evmAddress(recipient) && recipient!==tx.to && expiresAtMs>1000 && expiresAtMs<=8640000000000000 &&
    (mixed ? b.lfj_first===Boolean(words[0]) && build.recipient===recipient :
      exactOut===Boolean(words[0]) && b.exact_out===exactOut));
  const tokens=[...(base?baseSplitTokens:mixed?lfjMixedTokens:lfjSingleTokens)];
  if(!words[mixed?0:1]) tokens.reverse();
  registrationCheck(b.allowance.token===tokens[0] &&
    [simulation.spent,simulation.received,b.max_input,b.min_output].every(v=>isAmount(v)&&v!=='0') &&
    BigInt(simulation.spent)<=BigInt(b.max_input) && BigInt(simulation.received)>=BigInt(b.min_output));
  let legs;
  if(base){
    const pools=slip?[basePools[1]]:words[2]?[...basePools].reverse():basePools;
    const amounts=words.slice(caller+2,-2);
    registrationCheck([tx.from,recipient,tx.to].every(baseAccount) &&
      amounts.every(n=>n>0n && n<(1n<<255n)) &&
      amounts.reduce((a,b)=>a+b,0n)===BigInt(exactOut?simulation.received:simulation.spent) &&
      words.at(-2)===BigInt(exactOut?b.max_input:b.min_output) &&
      (exactOut?simulation.received===b.min_output:simulation.spent===b.max_input));
    if(slip || b.pool_state_hashes!==undefined){
      registrationCheck(b.pool_state_hashes && Object.keys(b.pool_state_hashes).length===pools.length &&
        pools.every(pool=>digestHex(b.pool_state_hashes[pool])));
    }
    if(slip) registrationCheck(exactOut?digestHex(build.routeSettlementHash):build.routeSettlementHash===null);
    legs=pools.map((pool,i)=>({pool,amount:String(amounts[i])}));
  }else{
    registrationCheck(simulation.spent===b.max_input && simulation.received===b.expected_output &&
      words[caller+2]===BigInt(b.max_input) && words[mixed&&exactOut?6:count-2]===BigInt(b.min_output));
    if(mixed){
      registrationCheck([b.mid_input,b.mid_delivered,b.intermediate_surplus].every(isAmount) &&
        BigInt(b.mid_input)+BigInt(b.intermediate_surplus)===BigInt(b.mid_delivered) &&
        simulation.intermediateSurplus===b.intermediate_surplus && build.intermediateSurplusRecipient===tx.from &&
        (!exactOut || (words[4]===BigInt(b.mid_input) && words[5]===BigInt(b.mid_delivered) &&
          words[7]===BigInt(b.expected_output))));
    }
  }
  return {recipient,expiresAtMs,tokens,mixed,legs};
}

function registrationQuote(build,q,sim,{recipient,expiresAtMs,tokens,legs,mixed}){
  const b=q?.executionBinding,base=build.transaction.chain_key==='evm:8453',exactOut=build.quoteKind==='EXACT_OUT';
  registrationCheck(b?.version==='xone-execution-binding/1' && !q.estimateOnly &&
    q.chainKey===build.transaction.chain_key && q.quoteId===build.quoteId && q.kind===build.quoteKind && b.mode===q.kind &&
    sameJson(q.snapshotRef,build.snapshotRef) && q.planHash===build.planHash && q.quoteViewId===build.quoteViewId &&
    q.executionBindingHash===build.executionBindingHash && b.costsHash===build.costsHash &&
    (q.routeSettlementHash??null)===build.routeSettlementHash &&
    b.executionSelectionHash===(q.executionSelectionHash??null) && b.maxSellAmount===(q.maxSellAmount??null) &&
    ['chainKey','planHash','requestHash','quoteViewId','consumedIn','grossBuyAmount','minBuyAmount','refund']
      .every(key=>typeof q[key]==='string' && q[key] && b[key]===q[key]) &&
    b.caller===build.transaction.from && b.recipient===recipient && b.sellToken===tokens[0] && b.buyToken===tokens[1] &&
    Number.isSafeInteger(b.expiresAtMs) && q.validity?.expiresAtMs===b.expiresAtMs &&
    Math.floor((b.expiresAtMs-1)/1000)===expiresAtMs/1000-1 &&
    q.refund==='0' && q.consumedIn===sim.spent && q.grossBuyAmount===sim.received && q.minBuyAmount===build.binding.min_output &&
    build.binding.max_input===(base && exactOut?q.maxSellAmount:q.consumedIn) &&
    Array.isArray(q.routes) && q.routes.length===(base?legs.length:1));
  if(exactOut){
    registrationCheck(q.requiredSellAmount===q.consumedIn && q.buyAmount===q.minBuyAmount &&
      [q.maxSellAmount,q.inputBudget].every(isAmount) && BigInt(q.consumedIn)<=BigInt(q.maxSellAmount) &&
      BigInt(q.maxSellAmount)<=BigInt(q.inputBudget));
  }else registrationCheck(q.sellAmount===q.consumedIn && q.maxSellAmount==null);
  if(base){
    registrationCheck(q.routes.every((r,i)=>{
      const edges=exactOut?r.edges:r.path?.edges;
      return edges?.length===1 && edges[0].pool_id===legs[i].pool && r[exactOut?'amount_out':'amount_in']===legs[i].amount &&
        (legs.length===2 || (edges[0].protocol==='aerodrome-slipstream-context' && edges[0].to===tokens[1] &&
          edges[0].zero_for_one===(tokens[0]===baseSplitTokens[0]) && r.amount_in===sim.spent && r.amount_out===sim.received));
    }));
  }else if(mixed && exactOut){
    registrationCheck(q.routes[0].amounts?.[1]===build.binding.mid_input &&
      (q.routes[0].intermediate_surplus?.['0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e']??'0')===build.binding.intermediate_surplus);
  }
}

// Runtime pins for the two fixed-pool executors compiled by
// integration/tools/acceptance/base_execution.cjs. A build cannot supply its own trust root.
const baseApprovalExecutors=new Map([
  ['xone-base-v3-split/1',{
    sha:'9aecd976f98f98ee19cd9bc99fc2bf56e93123fa1981e226eb4696a8d29520a4',
    hash:'0x676a222e593c618295f3f049d3693f7338468197669c256afc7dfa39794fcd78'
  }],
  ['xone-base-slipstream/1',{
    sha:'d4068d2c2f5f521ff7fa8245099a20719488f807d1bce3a2751c664a247cd43e',
    hash:'0x11f47012d01ffdf64141fc2263b60866231f6299cfb8e9a0c3b73f3c829363a8'
  }]
]);

export function baseApprovalExecutorHash(version){
  return baseApprovalExecutors.get(version)?.hash;
}

export function baseApprovalAllowed(chainKey,token,spender,owner){
  return chainKey==='evm:8453' && baseSplitTokens.includes(token) && baseAccount(spender) && baseAccount(owner);
}

export async function baseFundingPlan(build,q,chain){
  const {transaction:tx,binding,bindingHash,executionAdapterVersion:version}=build;
  const pin=baseApprovalExecutors.get(version),{from:owner,to:spender}=tx;
  const {sellToken:token,costsHash}=q.executionBinding,exactOut=q.kind==='EXACT_OUT';
  const requiredInput=exactOut?q.maxSellAmount:q.consumedIn;
  registrationCheck(pin && chain.ready===true && chain.chainKey===q.chainKey &&
    baseApprovalAllowed(q.chainKey,token,spender,owner) && owner!==spender &&
    q.snapshotRef.block.chain_key===q.chainKey && selectedQuoteMatches(q,owner,chain) &&
    quoteVerificationMatches({kind:q.kind,verification:'FAST'},q) &&
    quoteFeesMatch({...q.executionBinding,kind:q.kind},q) && protocolBindingsMatch(q,chain) &&
    executionStepsMatch(q,chain,1) && await executionDigestsMatch(q) &&
    [bindingHash,q.planHash,q.quoteViewId].every(digestHex) && binding.pool_state_hashes &&
    isAmount(requiredInput) && BigInt(requiredInput)<(1n<<256n)-1n);
  // Funding has no simulation. Decode the call against the quoted amounts only.
  const amounts={spent:q.consumedIn,received:q.grossBuyAmount};
  const call=registrationCall(build,true,amounts);
  registrationQuote(build,q,amounts,call);
  registrationCheck(q.routes.every((route,i)=>{
    const [edge]=exactOut?route.edges:route.path.edges;
    return edge.protocol===(call.legs[i].pool===basePools[0]?'uniswap-v3':'aerodrome-slipstream-context') &&
      edge.zero_for_one===(token===baseSplitTokens[0]) && edge.to===call.tokens[1];
  }));
  const transaction={chain_key:q.chainKey,from:owner,to:spender,data:tx.data,value:'0'};
  const bound={transaction,executor:{target:spender,code_sha256:pin.sha},
    allowance:{token,owner,spender,amount:requiredInput},pool_state_hashes:binding.pool_state_hashes,
    min_output:q.minBuyAmount,max_input:requiredInput,exact_out:exactOut,plan_hash:q.planHash,binding_hash:''};
  registrationCheck(bindingHash===await executionDigest([version.slice(5),bound]));
  const {observedAllowance}=build.callerApproval,{observedBalance}=build.callerBalance;
  registrationCheck(isAmount(observedAllowance) && isAmount(observedBalance));
  const insufficient=BigInt(observedBalance)<BigInt(requiredInput),low=BigInt(observedAllowance)<BigInt(requiredInput);
  const authority='FIXED_BLOCK_RPC';
  const callerApproval={status:low?'APPROVAL_REQUIRED':'SUFFICIENT',scope:'CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT',
    bindingHash,token,owner,spender,requiredInput,observedAllowance,authority,additionalApprovalNative:low?null:'0'};
  const expected={quoteId:q.quoteId,quoteKind:q.kind,quoteViewId:q.quoteViewId,snapshotRef:q.snapshotRef,planHash:q.planHash,
    executionBindingHash:q.executionBindingHash,costsHash,routeSettlementHash:q.routeSettlementHash??null,
    executionAdapterVersion:version,binding:{...bound,binding_hash:bindingHash},bindingHash,transaction,
    authority,deploymentVerified:true,callerApproval,
    callerBalance:{owner,token,requiredInput,status:insufficient?'INSUFFICIENT':'SUFFICIENT',observedBalance,authority},
    opFees:{status:'UNKNOWN'},executorFee:{amount:'0',recipient:null},
    verified:false,ready:false,productionReady:false,independentExecutionVerified:false,
    requiresSignature:true,signed:false,submitted:false,
    blockers:['INDEPENDENT_EXECUTION_REQUIRED','OP_FEES_UNKNOWN','LIVE_STATE_CHECK_REQUIRED',
      ...(insufficient?['CALLER_BALANCE_REQUIRED']:[]),...(low?['CALLER_ALLOWANCE_REQUIRED']:[])]};
  const buildHash=await executionDigest(expected);
  registrationCheck(sameJson(build,{...expected,buildHash}));
  if(insufficient)throw Object.assign(new Error('Base 卖币余额不足，请补足后重新取价。'),{code:'BASE_BALANCE_REQUIRED'});
  return low?{bindingHash,executionAdapterVersion:version,approvalForMaximumInput:callerApproval,preparationHash:buildHash}:null;
}

export async function baseFundingApproval(build,q,chain){
  return Boolean(await baseFundingPlan(build,q,chain));
}

export async function lfjFundingPlan(build,q,chain){
  const {transaction:tx,binding:b,bindingHash,executionAdapterVersion:version,callerNativeBalance}=build;
  const pin=lfjExecutors.get(version),{from:owner,to:spender}=tx;
  const {sellToken:token,costsHash}=q.executionBinding,exactOut=q.kind==='EXACT_OUT';
  const requiredInput=q.consumedIn,block=q.snapshotRef.block;
  registrationCheck(pin && chain.ready===true && chain.chainKey===q.chainKey && q.chainKey==='evm:43114' &&
    block.chain_key===q.chainKey && evmHash(block.hash) && lfjApprovalAllowed(version,token,owner,spender) &&
    selectedQuoteMatches(q,owner,chain) && quoteVerificationMatches({kind:q.kind,verification:'FAST'},q) &&
    quoteFeesMatch({...q.executionBinding,kind:q.kind},q) && protocolBindingsMatch(q,chain) &&
    executionStepsMatch(q,chain,pin.pools.length) && await executionDigestsMatch(q) &&
    [bindingHash,q.planHash,q.quoteViewId].every(digestHex) && isAmount(callerNativeBalance) &&
    isAmount(requiredInput) && BigInt(requiredInput)<(1n<<128n));
  // These are quoted amounts only. A SKIPPED observation is not a swap simulation.
  const amounts={spent:requiredInput,received:q.grossBuyAmount,intermediateSurplus:b.intermediate_surplus};
  const call=registrationCall(build,false,amounts),{mixed,recipient,tokens}=call;
  registrationQuote(build,q,amounts,call);
  const route=q.routes[0],edges=exactOut?route.edges:route.path.edges;
  const forward=token===(mixed?lfjMixedTokens:lfjSingleTokens)[0];
  const pools=forward?pin.pools:[...pin.pools].reverse();
  registrationCheck(edges.length===pools.length && Object.keys(b.pool_state_hashes).length===pools.length &&
    edges.every((edge,i)=>{
      const v3=mixed && edge.pool_id===pin.pools[1];
      return edge.pool_id===pools[i] && digestHex(b.pool_state_hashes[edge.pool_id]) &&
        edge.protocol===(v3?'uniswap-v3':'lfj-lb-v21') && edge.zero_for_one===(v3?!forward:forward) &&
        edge.to===(i===edges.length-1?tokens[1]:lfjUsdc);
    }));
  const transaction={chain_key:q.chainKey,from:owner,to:spender,data:tx.data,value:'0'};
  const outputSurplus=exactOut?String(BigInt(q.grossBuyAmount)-BigInt(q.minBuyAmount)):'0';
  const bound={transaction,executor:{target:spender,code_sha256:pin.sha},
    allowance:{token,owner,spender,amount:requiredInput},pool_state_hashes:b.pool_state_hashes,
    min_output:q.minBuyAmount,max_input:requiredInput,expected_output:q.grossBuyAmount,output_surplus:outputSurplus,
    plan_hash:q.planHash,binding_hash:''};
  if(mixed){
    const settlement=q.routeSettlements[0];
    const mid=exactOut?settlement.hops[1].amountIn:settlement.amounts[1];
    const delivered=exactOut?settlement.hops[0].amountDelivered:mid;
    Object.assign(bound,{lfj_first:forward,mid_input:mid,mid_delivered:delivered,
      intermediate_surplus:exactOut?settlement.hops[0].intermediateSurplus:'0'});
  }else bound.exact_out=exactOut;
  registrationCheck(bindingHash===await executionDigest([version.slice(5),bound]));
  const {observedAllowance}=build.callerApproval,{observedBalance}=build.callerBalance;
  registrationCheck(isAmount(observedAllowance) && isAmount(observedBalance));
  const insufficient=BigInt(observedBalance)<BigInt(requiredInput),low=BigInt(observedAllowance)<BigInt(requiredInput);
  const authority='LATEST_BLOCK_RPC',latest=build.lfjSimulation.latest;
  registrationCheck((insufficient || low) && Number.isSafeInteger(latest.number) &&
    latest.number>=block.number_or_slot && evmHash(latest.hash) &&
    (latest.number===block.number_or_slot)===(latest.hash===block.hash));
  const callerApproval={status:low?'APPROVAL_REQUIRED':'SUFFICIENT',scope:'CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT',
    bindingHash,token,owner,spender,requiredInput,observedAllowance,authority,additionalApprovalNative:low?null:'0'};
  const expected={quoteId:q.quoteId,quoteKind:q.kind,quoteViewId:q.quoteViewId,snapshotRef:q.snapshotRef,planHash:q.planHash,
    executionBindingHash:q.executionBindingHash,costsHash,routeSettlementHash:q.routeSettlementHash??null,
    executionAdapterVersion:version,binding:{...bound,binding_hash:bindingHash},bindingHash,transaction,
    authority,deploymentVerified:true,callerApproval,callerNativeBalance,
    callerBalance:{owner,token,requiredInput,status:insufficient?'INSUFFICIENT':'SUFFICIENT',observedBalance,authority},
    lfjSimulation:{status:'SKIPPED',reason:'INSUFFICIENT_FUNDING',scope:'SINGLE_RPC_PINNED_LATEST',
      blockHash:latest.hash,quoteBlockHash:block.hash,spent:null,received:null,gasEstimate:null,
      latest:{number:latest.number,hash:latest.hash,isSnapshot:latest.hash===block.hash},nativeBalanceCoversBaseFee:null,
      ...(mixed?{intermediateSurplus:null}:{})},
    ...(mixed?{intermediateSurplus:q.intermediateSurplus??{},intermediateSurplusRecipient:owner,outputSurplus,recipient}:{}),
    executorFee:{amount:'0',recipient:null},verified:false,ready:false,productionReady:false,independentExecutionVerified:false,
    requiresSignature:true,signed:false,submitted:false,
    blockers:['INDEPENDENT_EXECUTION_REQUIRED','PRE_SUBMISSION_RECHECK_REQUIRED',
      ...(insufficient?['CALLER_BALANCE_REQUIRED']:[]),...(low?['CALLER_APPROVAL_REQUIRED']:[]),'NATIVE_FEES_UNVERIFIED']};
  const buildHash=await executionDigest(expected);
  registrationCheck(sameJson(build,{...expected,buildHash}));
  if(insufficient)throw Object.assign(new Error('Avalanche 卖币余额不足，请补足后重新取价。'),{code:'LFJ_BALANCE_REQUIRED'});
  return {bindingHash,executionAdapterVersion:version,approvalForMaximumInput:callerApproval,preparationHash:buildHash};
}

export async function lfjFundingApproval(build,q,chain){
  return Boolean(await lfjFundingPlan(build,q,chain));
}

function registrationTemplate(build,chainKey,quoteId,fees,quote){
  evmRegistrationRequest(chainKey,quoteId,fees);
  const base=chainKey==='evm:8453',tx=build?.transaction,b=build?.binding;
  const sim=base?build?.baseSimulation:build?.lfjSimulation;
  const estimate=base?build?.opFees?.estimate:build?.lfjFees;
  const block=build?.snapshotRef?.block;
  registrationCheck(build?.quoteId===quoteId && block?.chain_key===chainKey && evmHash(block.hash) &&
    tx?.chain_key===chainKey && tx.value==='0' && evmAddress(tx.from) && evmAddress(tx.to) && tx.from!==tx.to &&
    b?.executor?.target===tx.to && digestHex(b.executor.code_sha256) && sameJson(tx,b.transaction) &&
    digestHex(build.bindingHash) && b.binding_hash===build.bindingHash && digestHex(build.planHash) &&
    [build.executionBindingHash,build.costsHash,build.quoteViewId].every(digestHex) &&
    (build.routeSettlementHash===null || digestHex(build.routeSettlementHash)) &&
    b.plan_hash===build.planHash && build.deploymentVerified===true && build.requiresSignature===true &&
    [build.ready,build.productionReady,build.verified,build.independentExecutionVerified,build.signed,build.submitted].every(v=>v===false) &&
    !build.broadcast && !('signedTransaction' in build) && build.executorFee?.amount==='0' && build.executorFee.recipient===null &&
    sim?.status==='SUCCEEDED' && evmHash(sim.blockHash) && estimate && unsigned64(estimate.nonce));
  const a=b.allowance,p=build.callerApproval,c=build.callerBalance;
  registrationCheck(a?.owner===tx.from && a.spender===tx.to && a.amount===b.max_input &&
    [p,c].every(v=>v?.status==='SUFFICIENT' && v.owner===tx.from && v.token===a.token && v.requiredInput===a.amount) &&
    p.bindingHash===build.bindingHash && p.spender===tx.to && [p.observedAllowance,c.observedBalance].every(
      v=>isAmount(v) && isAmount(a.amount) && BigInt(v)>=BigInt(a.amount)));
  const call=registrationCall(build,base,sim);
  if(quote!==undefined) registrationQuote(build,quote,sim,call);
  const {recipient,expiresAtMs,tokens,mixed}=call;
  const {gasLimit,maxFeePerGas,maxPriorityFeePerGas}=fees;
  const unsignedTransaction=unsignedEvmWire({...tx,chain_id:base?8453:43114,nonce:estimate.nonce,
    gas_limit:gasLimit,max_fee_per_gas:maxFeePerGas,max_priority_fee_per_gas:maxPriorityFeePerGas});
  const e=estimate;
  registrationCheck(e.gasLimit===gasLimit && e.maxFeePerGas===maxFeePerGas && e.maxPriorityFeePerGas===maxPriorityFeePerGas &&
    e.unsignedTransaction===unsignedTransaction && [e.totalFee,e.baseFee,e.priorityFee].every(isAmount));
  const execution=BigInt(e.baseFee)+BigInt(e.priorityFee),reserve=BigInt(gasLimit)*BigInt(maxFeePerGas);
  registrationCheck(execution<=reserve);
  if(base){
    registrationCheck(build.authority==='FIXED_BLOCK_RPC' && sim.blockHash===block.hash && build.opFees.status==='ESTIMATED' &&
      [e.l1DataFee,e.operatorFee,e.nativeBalance,e.baseFeePerGas,e.priorityFeePerGas].every(isAmount) &&
      unsigned64(e.gasUnits) && BigInt(e.gasUnits)>0n && BigInt(e.gasUnits)<=BigInt(gasLimit) &&
      BigInt(e.priorityFeePerGas)<=BigInt(maxPriorityFeePerGas) &&
      BigInt(e.priorityFeePerGas)+BigInt(e.baseFeePerGas)<=BigInt(maxFeePerGas) &&
      BigInt(e.gasUnits)*BigInt(e.baseFeePerGas)===BigInt(e.baseFee) &&
      BigInt(e.gasUnits)*BigInt(e.priorityFeePerGas)===BigInt(e.priorityFee) &&
      execution+BigInt(e.l1DataFee)+BigInt(e.operatorFee)===BigInt(e.totalFee) &&
      e.nativeBalanceCoversEstimate===(BigInt(e.nativeBalance)>=BigInt(e.totalFee)));
  }else{
    registrationCheck(build.authority==='LATEST_BLOCK_RPC' && sim.scope==='SINGLE_RPC_PINNED_LATEST' &&
      sim.quoteBlockHash===block.hash && e.status==='ESTIMATED' && execution===BigInt(e.totalFee) &&
      e.maximumFunding===String(reserve) && e.nativeBalanceCoversMaximum===true &&
      isAmount(build.callerNativeBalance) && BigInt(build.callerNativeBalance)>=reserve);
  }
  const lines=[chainKey+' · '+build.quoteKind+' · '+build.executionAdapterVersion,
    '付款 '+tx.from,'执行器 '+tx.to,'收款 '+recipient,'交易 '+tokens.join(' → '),
    '模拟支出 '+sim.spent+' · 模拟到账 '+sim.received+'（代币最小单位）',
    '最高输入 '+b.max_input+' · 最低到账 '+b.min_output,
    '预估网络费 '+e.totalFee+' wei · nonce '+e.nonce,
    (base?'报价区块 ':'复查区块 ')+sim.blockHash,
    '执行器有效期至 '+new Date(expiresAtMs-1000).toISOString()+'（含该秒）'];
  if(mixed) lines.push('中间币退款 '+b.intermediate_surplus+'（最小单位）');
  if(base && !e.nativeBalanceCoversEstimate) lines.push('原生币余额不足以覆盖预估网络费');
  if(!base) lines.push('网络费最高预留 '+e.maximumFunding+' wei');
  const review={kind:build.quoteKind,spent:sim.spent,received:sim.received,maxInput:b.max_input,minOutput:b.min_output,
    nonce:e.nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas};
  if(base){
    Object.assign(review,{recipient,sellToken:tokens[0],buyToken:tokens[1],
      legs:call.legs});
  }else if(mixed){
    review.intermediateSurplus=b.intermediate_surplus;
    if(build.quoteKind==='EXACT_OUT') review.midInput=b.mid_input;
  }
  return {text:lines.join('\n'),unsignedTransaction,bindingHash:build.bindingHash,expiresAtMs,review};
}

export function evmRegistrationPreview(result,chainKey,quoteId,fees,quote){
  registrationCheck(result && result.signedEnvelope===undefined);
  return registrationTemplate(result,chainKey,quoteId,fees,quote);
}

// Keep only public amounts and identifiers after registration. A subsequent
// receipt can arrive long after the quote, provider or signed wire has gone.
export function evmRegistrationRecord(build,transactionHash){
  const {result,terms:{chainKey,quoteId,fees},quote,preview}=build;
  const checked=evmRegistrationPreview(result,chainKey,quoteId,fees,quote??undefined);
  registrationCheck(evmHash(transactionHash) && checked.bindingHash===preview.bindingHash &&
    checked.unsignedTransaction===preview.unsignedTransaction && sameJson(checked.review,preview.review));
  return {chainKey,transactionHash,bindingHash:checked.bindingHash,quoteId,
    status:'REGISTERED',revision:0,reorganizations:0,review:checked.review};
}

// All supported calls exceed 55 bytes. Compare the original nine RLP
// fields byte for byte before recovering the signer.
function registrationPayload(wire){
  registrationCheck(typeof wire==='string' && wire.length<=2050 && /^0x02f[89](?:[0-9a-f]{2})+$/.test(wire));
  const offset=wire[5]==='8'?8:10;
  const length=parseInt(wire.slice(6,offset),16);
  registrationCheck(length>55 && (length>255)===(offset===10) && wire.length===offset+2*length);
  return wire.slice(offset);
}

async function verifySignedEnvelope(unsigned,signed,transactionHash,payer){
  const payload=registrationPayload(unsigned),actual=registrationPayload(signed);
  registrationCheck(actual.startsWith(payload));
  let suffix=actual.slice(payload.length);
  registrationCheck(['80','01'].includes(suffix.slice(0,2)));
  const parity=suffix.slice(0,2)==='01'?1n:0n,scalars=[];
  suffix=suffix.slice(2);
  const order=0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;
  for(const limit of [order-1n,order/2n]){
    const tag=parseInt(suffix.slice(0,2),16);
    registrationCheck(tag>0 && tag<=160 && tag!==128);
    const size=tag<128?1:tag-128;
    if(tag>=128) suffix=suffix.slice(2);
    const value=suffix.slice(0,size*2);
    registrationCheck(value.length===size*2 && !value.startsWith('00') && (tag!==129 || parseInt(value,16)>=128) &&
      BigInt('0x'+value)<=limit);
    scalars.push(BigInt('0x'+value));
    suffix=suffix.slice(size*2);
  }
  registrationCheck(suffix==='');
  const [{keccak256},{verifyEvmSigner}]=await Promise.all([import('./keccak.js'),import('./evm-signer.js')]);
  registrationCheck(keccak256(signed)===transactionHash);
  verifyEvmSigner(unsigned,payer,parity,...scalars);
}

export async function verifyPreparedSigner(p,transactionHash,signedTransaction){
  registrationCheck(p?.ready===true && p.transaction?.type==='0x2' && evmHash(transactionHash));
  await verifySignedEnvelope(p.unsignedTransaction,signedTransaction,transactionHash,p.transaction.from);
  return true;
}

export function preparedReviewMatches(p,simulationReviewHash,response){
  return digestHex(simulationReviewHash) && sameJson(response,{
    quoteId:p.quoteId,apiPreparationHash:p.preparationHash,simulationReviewHash,productionReady:false,submitted:false
  });
}

export async function preparedSignatureRequest(p,transactionHash,signedTransaction,persistBinding=false,simulationReviewHash){
  const tx=p?.transaction;
  const payer=p?.executionAdapterVersion==='direct-v2/1'?p.caller:p?.binding?.transaction?.from;
  registrationCheck(evmAddress(payer) && payer===tx?.from && p.callerApproval?.owner===payer &&
    sameJson(p.requiredSigners,[payer]) && sameJson(tx.accessList,[]) &&
    p.unsignedTransaction===unsignedEvmWire({chain_id:tx.chainId,nonce:tx.nonce,gas_limit:tx.gas,
      max_fee_per_gas:tx.maxFeePerGas,max_priority_fee_per_gas:tx.maxPriorityFeePerGas,
      to:tx.to,value:tx.value,data:tx.data}));
  registrationCheck(simulationReviewHash===undefined || digestHex(simulationReviewHash));
  registrationCheck(typeof persistBinding==='boolean' && ((!persistBinding && simulationReviewHash===undefined) || (p.transaction.chainId==='0x38' &&
    p.transaction.to==='0x1b81d678ffb9c0263b24a97847620c99d213eb14' && p.binding?.context?.chain_key==='evm:56')));
  await verifyPreparedSigner(p,transactionHash,signedTransaction);
  return {transactionHash,signedTransaction,...(persistBinding?{persistBinding}:{}),
    ...(simulationReviewHash===undefined?{}:{simulationReviewHash})};
}

export function preparedSignatureMatches(p,transactionHash,response,registration=null,simulationReviewHash){
  if(simulationReviewHash!==undefined && (!digestHex(simulationReviewHash)||p?.transaction?.chainId!=='0x38')) return false;
  if(registration!==null && registration?.simulationReviewHash!==simulationReviewHash) return false;
  if(registration!==null && (!pancakeTrackingMatches(response?.tracking) ||
    response.tracking.transactionHash!==transactionHash || !response.tracking.registration ||
    !sameJson(response.tracking.registration,registration))) return false;
  return p?.ready===true && evmHash(transactionHash) && response!=null &&
    sameJson(response,{quoteId:p.quoteId,preparationHash:p.preparationHash,transactionHash,
      ...(registration?{tracking:response.tracking}:{}),...(simulationReviewHash===undefined?{}:{simulationReviewHash}),
      signer:p.transaction.from,signatureVerified:true,templateMatched:true,submitted:false,productionReady:false});
}

export async function evmRegistrationRequestSigned(result,chainKey,quoteId,fees,transactionHash,signedTransaction,persistBinding,quote){
  const preview=evmRegistrationPreview(result,chainKey,quoteId,fees,quote);
  registrationCheck(evmHash(transactionHash) && typeof persistBinding==='boolean');
  const params=evmRegistrationRequest(chainKey,quoteId,fees);
  await verifySignedEnvelope(preview.unsignedTransaction,signedTransaction,transactionHash,result.transaction.from);
  return {[chainKey==='evm:8453'?'checkBaseSigned':'checkLfjSigned']:{
    fees:params.checkBaseFees || params.checkLfjLatest,bindingHash:preview.bindingHash,transactionHash,signedTransaction,persistBinding}};
}

function baseCostMatches(c,limit,used,price,cap){
  if(!(c?.model_version==='xone-op-chain-cost/1' &&
    [c.execution_fee,c.l1_data_fee,c.operator_gas_limit_reserve,c.gross_charge,c.maximum_funding,c.upfront_charge,
      c.execution_gas_refund,c.operator_gas_refund,c.total_gas_refund,c.operator_fee,
      c.base_fee_to_vault,c.priority_fee_to_beneficiary].every(isAmount))) return false;
  const execution=used*price,data=BigInt(c.l1_data_fee);
  const operator=BigInt(c.operator_fee),reserve=BigInt(c.operator_gas_limit_reserve),refund=reserve-operator;
  // Jovian charges gas * 100 * u32 scalar + u64 constant. The same
  // parameters must explain both the used-gas charge and the limit reserve.
  const maxScalar=(1n<<32n)-1n,affordable=operator/(used*100n);
  const scalar=limit===used?(affordable>maxScalar?maxScalar:affordable):refund/((limit-used)*100n);
  const constant=operator-used*100n*scalar;
  const maximum=limit*cap+data+reserve;
  return scalar>=0n && scalar<=maxScalar && constant>=0n && constant<(1n<<64n) &&
    reserve===limit*100n*scalar+constant && c.effective_gas_price===String(price) &&
    BigInt(c.base_fee_to_vault)+BigInt(c.priority_fee_to_beneficiary)===execution &&
    BigInt(c.execution_fee)===execution && BigInt(c.gross_charge)===execution+data+operator &&
    BigInt(c.maximum_funding)===maximum && BigInt(c.upfront_charge)===limit*price+data+reserve &&
    BigInt(c.execution_gas_refund)===limit*price-execution && BigInt(c.operator_gas_refund)===refund &&
    BigInt(c.total_gas_refund)===limit*price-execution+refund;
}

function checkBaseSignedCost(f,e){
  const c=f?.cost;
  registrationCheck(evmHash(f?.depositHash) &&
    baseCostMatches(c,BigInt(e.gasLimit),BigInt(e.gasUnits),BigInt(e.baseFeePerGas)+BigInt(e.priorityFeePerGas),BigInt(e.maxFeePerGas)) &&
    c.base_fee_to_vault===e.baseFee && c.priority_fee_to_beneficiary===e.priorityFee && c.operator_fee===e.operatorFee &&
    f.nativeBalanceCoversMaximum===(BigInt(e.nativeBalance)>=BigInt(c.maximum_funding)));
}

export function evmRegistrationResult(verified,result,chainKey,quoteId,fees,transactionHash,persistBinding){
  const preview=evmRegistrationPreview(result,chainKey,quoteId,fees);
  const checked=registrationTemplate(verified,chainKey,quoteId,fees);
  const envelope=verified.signedEnvelope;
  registrationCheck(checked.bindingHash===preview.bindingHash && checked.unsignedTransaction===preview.unsignedTransaction &&
    sameJson(verified.binding,result.binding) && sameJson(verified.snapshotRef,result.snapshotRef) &&
    ['quoteKind','planHash','quoteViewId','executionBindingHash','costsHash','routeSettlementHash']
      .every(k=>verified[k]===result[k]) &&
    evmHash(transactionHash) && envelope?.transactionHash===transactionHash && envelope.signatureVerified===true &&
    envelope.templateMatched===true && typeof persistBinding==='boolean' &&
    envelope.bindingPersisted===(persistBinding?true:undefined));
  const lines=['核签通过 · '+(persistBinding?'已登记':'未登记')+' · 未广播','交易哈希 '+transactionHash,checked.text];
  if(chainKey==='evm:8453'){
    const f=envelope.fees,c=f?.cost;
    registrationCheck(envelope.feeModel==='JOVIAN' && envelope.feeStatus==='ESTIMATED' && envelope.feeAuthority===verified.authority &&
      sameJson(verified.opFees,result.opFees));
    checkBaseSignedCost(f,verified.opFees.estimate);
    lines.push('签名后预估网络费 '+c.gross_charge+' wei · 最高资金需求 '+c.maximum_funding+' wei',
      f.nativeBalanceCoversMaximum?'原生币余额覆盖最高需求':'原生币余额不足以覆盖最高需求');
  }else registrationCheck(envelope.scope==='LOCAL_TYPE_2_ENVELOPE');
  return lines.join('\n');
}

export const evmReceiptStates=Object.freeze({
  REGISTERED:'已登记，发送情况未知', NOT_OBSERVED:'节点未观察到交易', PENDING:'待打包',
  SUCCESS:'执行成功', REVERTED:'执行回滚'
});
const evmHash=value=>typeof value==='string' && value.startsWith('0x') &&
  digestHex(value.slice(2)) && BigInt(value)!==0n;

function validPancakeChecks(balances,witness,finality){
  return [balances,witness,finality].every(value=>typeof value==='boolean') && (!finality || witness);
}
export function pancakeReceiptRequest(transactionHash,checkBalances=false,checkWitness=false,checkFinality=false,persist=false){
  if (!evmHash(transactionHash)) throw new Error('请填写有效的小写交易哈希');
  if (!validPancakeChecks(checkBalances,checkWitness,checkFinality) || typeof persist!=='boolean')
    throw new Error('回执核对选项无效');
  const body={transactionHash};
  if(checkBalances) body.checkBalances=true;
  if(checkWitness) body.checkWitness=true;
  if(checkFinality) body.checkFinality=true;
  if(persist) body.persist=true;
  return body;
}

function fields(value,keys){
  return value && typeof value==='object' && !Array.isArray(value) && Object.keys(value).length===keys.length &&
    keys.every(k=>Object.hasOwn(value,k));
}
function pancakeMinimumGas(s){
  const exactIn=s.kind==='EXACT_IN';
  const amounts=exactIn?[s.inputLimit,s.outputLimit]:[s.outputLimit,s.inputLimit];
  const data=(exactIn?'0x414bf389':'0xdb3e2198')+
    [s.sellToken,s.buyToken,s.feeTier,s.recipient,s.deadline,...amounts,0].map(abiWord).join('');
  return intrinsicGas(data);
}
function pancakeSwapValid(s){
  if(!(fields(s,['kind','payer','recipient','pool','sellToken','buyToken','feeTier','inputLimit','outputLimit',
    'deadline','nonce','gasLimit','maxFeePerGas','maxPriorityFeePerGas']) &&
    ['EXACT_IN','EXACT_OUT'].includes(s.kind) && [s.payer,s.recipient,s.pool,s.sellToken,s.buyToken].every(evmAddress) &&
    s.sellToken!==s.buyToken && unsigned64(s.feeTier) && BigInt(s.feeTier)<1000000n &&
    [s.nonce,s.deadline,s.gasLimit].every(unsigned64) && s.deadline!=='0' && BigInt(s.nonce)<(1n<<64n)-1n &&
    [s.inputLimit,s.outputLimit,s.maxFeePerGas,s.maxPriorityFeePerGas].every(isAmount) &&
    [s.inputLimit,s.outputLimit].every(amount=>amount!=='0' && BigInt(amount)<(1n<<255n)) &&
    BigInt(s.maxPriorityFeePerGas)<=BigInt(s.maxFeePerGas) &&
    BigInt(s.maxFeePerGas)*BigInt(s.gasLimit)<(1n<<256n))) return false;
  const deployer='0x41ff9aa7e16b8b1a8a8dc4f0efacd93d02d071c9';
  const excluded=[s.pool,deployer,'0x1b81d678ffb9c0263b24a97847620c99d213eb14','0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865'];
  if(!([s.sellToken,s.buyToken,s.payer,s.recipient].every(a=>!excluded.includes(a)) &&
    [s.payer,s.recipient].every(a=>a!==s.sellToken && a!==s.buyToken))) return false;
  return BigInt(s.gasLimit)>=pancakeMinimumGas(s);
}
async function pancakePoolMatches(s){
  const deployer='0x41ff9aa7e16b8b1a8a8dc4f0efacd93d02d071c9';
  const {keccak256}=await import('./keccak.js');
  const salt=keccak256('0x'+[s.sellToken,s.buyToken].sort().map(abiWord).join('')+abiWord(s.feeTier));
  const poolHash=keccak256('0xff'+deployer.slice(2)+salt.slice(2)+
    '6ce8eb472fa82df5469c6ab6d485f17c3ad13c8cd7af59b3d4a8026c5ce0f7e2');
  return s.pool==='0x'+poolHash.slice(-40);
}
export async function pancakeRegisteredPoolsMatch(page){
  for(const row of page.items) if(row.registration && !await pancakePoolMatches(row.registration.swap)) return false;
  return true;
}

function pancakeRegistrationMatches(r){
  const reviewed=r!=null && Object.hasOwn(r,'simulationReviewHash');
  if(!fields(r,['quoteId','preparationHash','planHash','bindingHash','quotedInput','quotedOutput','swap',
    ...(reviewed?['simulationReviewHash']:[])]) || (reviewed && !digestHex(r.simulationReviewHash)) ||
    ![r.preparationHash,r.planHash,r.bindingHash].every(digestHex) ||
    typeof r.quoteId!=='string' || ![r.quotedInput,r.quotedOutput].every(isAmount) ||
    r.quotedInput==='0' || r.quotedOutput==='0' || !pancakeSwapValid(r.swap)) return false;
  return r.swap.kind==='EXACT_IN'?
    digestHex(r.quoteId) && r.quotedInput===r.swap.inputLimit && BigInt(r.quotedOutput)>=BigInt(r.swap.outputLimit):
    /^xo-[0-9a-f]{64}$/.test(r.quoteId) && r.quotedOutput===r.swap.outputLimit && BigInt(r.quotedInput)<=BigInt(r.swap.inputLimit);
}
function pancakeTrackingMatches(row,previous){
  const bound=row!=null && Object.hasOwn(row,'registration');
  if(!fields(row,['transactionHash','status','revision','reorganizations','checkBalances','checkWitness',
    'checkFinality','blockNumber','blockHash','coverage',...(bound?['registration']:[])]) || !evmHash(row.transactionHash) ||
    !validPancakeChecks(row.checkBalances,row.checkWitness,row.checkFinality) ||
    (bound && !pancakeRegistrationMatches(row.registration))) return false;
  if(previous?.registration && (!bound || !sameJson(row.registration,previous.registration))) return false;
  if(row.status==='REGISTERED'){
    return bound && !previous && row.revision===1 && row.reorganizations===0 && !row.checkBalances &&
      !row.checkWitness && !row.checkFinality && row.blockNumber===null && row.blockHash===null && row.coverage===null;
  }
  if(!observationMatches(row,previous) || (bound && row.revision<2)) return false;
  const mined=['SUCCESS','REVERTED'].includes(row.status);
  if(mined ? !unsigned64(row.blockNumber) || row.blockNumber==='0' || !evmHash(row.blockHash) || row.blockHash===bscGenesis :
    row.blockNumber!==null || row.blockHash!==null) return false;
  if(mined && row.checkFinality ? !['COVERED','NOT_COVERED'].includes(row.coverage) : row.coverage!==null) return false;
  if(!previous) return true;
  if(row.transactionHash!==previous.transactionHash ||
    ['checkBalances','checkWitness','checkFinality'].some(k=>previous[k] && !row[k])) return false;
  if(row.revision===previous.revision) return sameJson(row,previous);
  if(previous.coverage==='COVERED' && (row.coverage!=='COVERED' ||
    row.reorganizations!==previous.reorganizations)) return false;
  if(!previous.blockHash) return true;
  return previous.blockHash===row.blockHash ?
    row.blockNumber===previous.blockNumber && row.status===previous.status :
    row.reorganizations>previous.reorganizations;
}
export function pancakeTrackedPageMatches(page,{limit=4,after}={}){
  if(!fields(page,['items','nextAfter']) || !Array.isArray(page.items) || !Number.isInteger(limit) ||
    limit<1 || limit>16 || page.items.length>limit || (after!==undefined && !evmHash(after))) return false;
  let cursor=after || '';
  for(const row of page.items){
    if(!pancakeTrackingMatches(row) || row.transactionHash<=cursor) return false;
    cursor=row.transactionHash;
  }
  return page.nextAfter===null || (page.items.length===limit && page.nextAfter===cursor);
}

// Keep only public terms for a later comparison, even after quote expiry.
export function pancakeVerifiedTerms(quote,prepared,chain){
  const pools=evmPreparationPools(quote,chain);
  if (pools.length!==1 || pools[0].protocol!=='pancake-v3' || quote.chainKey!=='evm:56') return null;
  const pool=pools[0], tx=prepared.transaction, b=quote.executionBinding;
  return {kind:quote.kind,payer:tx.from,recipient:b.recipient,pool:pool.poolId,
    sellToken:b.sellToken,buyToken:b.buyToken,feeTier:String(pool.execution.evmRouter.feeNumerator),
    inputLimit:prepared.inputLimit,outputLimit:quote.minBuyAmount,deadline:String(Math.floor(b.expiresAtMs/1000)),
    nonce:String(BigInt(tx.nonce)),gasLimit:String(BigInt(tx.gas)),maxFeePerGas:String(BigInt(tx.maxFeePerGas)),
    maxPriorityFeePerGas:String(BigInt(tx.maxPriorityFeePerGas))};
}

export function pancakeRegistration(quote,prepared,chain,simulationReviewHash){
  const swap=pancakeVerifiedTerms(quote,prepared,chain);
  if(!swap || (simulationReviewHash!==undefined && !digestHex(simulationReviewHash))) return null;
  return {quoteId:quote.quoteId,preparationHash:prepared.preparationHash,planHash:quote.planHash,
    ...(simulationReviewHash===undefined?{}:{simulationReviewHash}),
    bindingHash:prepared.bindingHash,quotedInput:quote.consumedIn,quotedOutput:quote.grossBuyAmount,swap};
}

export async function pancakeReceiptText(result,hash,expected,checkBalances=false,checkWitness=false,checkFinality=false,
  persist=false,previous=null){
  function check(ok){
    if (!ok) throw new Error('Pancake V3 回执核对失败');
  }
  const mined=['SUCCESS','REVERTED'].includes(result?.status);
  const keys=['transactionHash','chainKey','status','authority','independentExecutionVerified','productionReady','swap','receipt'];
  if(checkBalances && mined) keys.push('balances');
  if(checkWitness) keys.push('witness');
  if(checkFinality && mined) keys.push('finality');
  if(persist) keys.push('tracking');
  check(typeof persist==='boolean' && validPancakeChecks(checkBalances,checkWitness,checkFinality) && fields(result,keys) &&
    evmHash(hash) && result.transactionHash===hash &&
    result.chainKey==='evm:56' && result.authority==='NODE_OBSERVATION' &&
    result.independentExecutionVerified===false && result.productionReady===false);
  const {status,swap:s,receipt:r}=result;
  check(['NOT_OBSERVED','PENDING','SUCCESS','REVERTED'].includes(status));
  if(checkWitness) check(fields(result.witness,['sources','matched']) &&
    result.witness.sources===2 && result.witness.matched===true);
  const source=checkWitness?'双节点观察一致':'单节点观察';
  const scope=checkFinality && mined?'仅核对节点标签，未独立验证最终性':'未验证最终性';
  const lines=['BSC · '+source+' · '+evmReceiptStates[status]+' · '+scope,'交易哈希 '+hash];
  if(previous) check(previous.transactionHash===hash && pancakeTrackingMatches(previous));
  if(persist){
    const t=result.tracking;
    check(pancakeTrackingMatches(t,previous) && t.transactionHash===hash && t.status===status &&
      t.checkBalances===checkBalances && t.checkWitness===checkWitness && t.checkFinality===checkFinality &&
      t.blockNumber===(r?.blockNumber??null) && t.blockHash===(r?.blockHash??null) &&
      t.coverage===(result.finality?.status??null));
    lines.push('已保存跟踪记录 · 版本 '+t.revision+' · 重组 '+t.reorganizations+' 次');
  }
  const registration=(persist?result.tracking:previous)?.registration;
  if(registration){
    check((!expected || sameJson(expected,registration.swap)) && await pancakePoolMatches(registration.swap));
    lines.push('登记报价 '+registration.quoteId,'计划哈希 '+registration.planHash,
      '准备哈希 '+registration.preparationHash,'绑定哈希 '+registration.bindingHash,
      '报价预计支付 '+registration.quotedInput+' · 预计收到 '+registration.quotedOutput+'（最小单位）');
    if(registration.simulationReviewHash) lines.push('模拟复查摘要 '+registration.simulationReviewHash);
    if(mined) lines.push('实际支付 '+r?.spent+' · 实际收到 '+r?.received+'（最小单位）');
  }
  if(checkBalances && !mined) lines.push('尚无打包回执，暂无法核对余额和授权。');
  if(checkFinality && !mined) lines.push('尚无打包回执，暂无法检查 finalized 覆盖。');
  if (status==='NOT_OBSERVED') {
    check(s===null && r===null);
    return lines.join('\n');
  }
  check(pancakeSwapValid(s) && (!expected || sameJson(s,expected)) &&
    (!registration || sameJson(s,registration.swap)) && await pancakePoolMatches(s));
  const exactIn=s.kind==='EXACT_IN',minimum=pancakeMinimumGas(s);
  lines.push('付款人 '+s.payer,'收款人 '+s.recipient,'交易池 '+s.pool,
    '卖出 '+s.sellToken,'买入 '+s.buyToken,
    (exactIn?'固定输入 ':'最高输入 ')+s.inputLimit+(exactIn?' · 最低输出 ':' · 固定输出 ')+s.outputLimit+'（最小单位）');
  if (status==='PENDING') {
    check(r===null);
    return lines.join('\n');
  }
  check(fields(r,['blockHash','blockNumber','gasUsed','effectiveGasPrice','networkFee','spent','received']) &&
    evmHash(r.blockHash) && r.blockHash!==bscGenesis && unsigned64(r.blockNumber) && r.blockNumber!=='0' && unsigned64(r.gasUsed) &&
    BigInt(r.gasUsed)>=minimum && BigInt(r.gasUsed)<=BigInt(s.gasLimit) &&
    [r.effectiveGasPrice,r.networkFee,r.spent,r.received].every(isAmount) &&
    BigInt(r.effectiveGasPrice)>=BigInt(s.maxPriorityFeePerGas) && BigInt(r.effectiveGasPrice)<=BigInt(s.maxFeePerGas) &&
    BigInt(r.effectiveGasPrice)*BigInt(r.gasUsed)===BigInt(r.networkFee));
  if (status==='SUCCESS') {
    check(r.spent!=='0' && BigInt(r.spent)<=BigInt(s.inputLimit) && BigInt(r.received)>=BigInt(s.outputLimit) &&
      BigInt(r.received)<(1n<<255n) &&
      (exactIn ? r.spent===s.inputLimit : r.received===s.outputLimit));
    lines.push('按事件核对 · 支付 '+r.spent+' · 收到 '+r.received+'（最小单位）');
  } else {
    check(r.spent==='0' && r.received==='0');
    lines.push('兑换已回滚，无代币收付。');
  }
  lines.push('Gas 用量 '+r.gasUsed+' · 有效单价 '+r.effectiveGasPrice+' wei/Gas',
    '网络费 '+r.networkFee+' wei','区块 '+r.blockNumber+' · '+r.blockHash);
  if(checkFinality){
    const f=result.finality;
    check(fields(f,['status','blockNumber','blockHash']) && unsigned64(f.blockNumber) && evmHash(f.blockHash) &&
      (f.blockNumber==='0')===(f.blockHash===bscGenesis));
    const distance=BigInt(f.blockNumber)-BigInt(r.blockNumber);
    check(distance>=-32n && distance<=32n && (distance===0n)===(f.blockHash===r.blockHash) &&
      f.status===(distance>=0n?'COVERED':'NOT_COVERED'));
    lines.push('双节点 finalized '+(distance>=0n?'已覆盖':'尚未覆盖')+'交易区块',
      '共同检查点 '+f.blockNumber+' · '+f.blockHash);
  }
  if(checkBalances){
    const b=result.balances;
    check(fields(b,['transactionIndex','afterPoint','before','after','allowanceBehavior']) &&
      unsigned64(b.transactionIndex) && ['BLOCK_END','NEXT_TRANSACTION'].includes(b.afterPoint));
    const {before,after,allowanceBehavior}=b;
    const labels={nonce:'付款人 nonce',native:'付款人 BNB（wei）',sell:'付款人卖出币',buy:'收款人买入币',
      poolSell:'池内卖出币',poolBuy:'池内买入币',routerSell:'Router 卖出币',routerBuy:'Router 买入币',allowance:'卖出币授权额度'};
    check([before,after].every(point=>fields(point,Object.keys(labels)) && unsigned64(point.nonce) &&
      Object.values(point).every(isAmount)));
    const delta=key=>BigInt(after[key])-BigInt(before[key]);
    const spent=BigInt(r.spent),received=BigInt(r.received);
    check(before.nonce===s.nonce && delta('nonce')===1n && delta('native')===-BigInt(r.networkFee) &&
      delta('sell')===-spent && delta('buy')===received && delta('poolSell')===spent &&
      delta('poolBuy')===-received && delta('routerSell')===0n && delta('routerBuy')===0n);
    let authorization;
    if(status==='REVERTED'){
      check(allowanceBehavior==='REVERTED_UNCHANGED' && delta('allowance')===0n);
      authorization='兑换回滚，授权不变';
    }else if(allowanceBehavior==='DECREMENTED'){
      check(delta('allowance')===-spent);
      authorization='授权按实付扣减';
    }else{
      check(allowanceBehavior==='UNLIMITED_UNCHANGED' && delta('allowance')===0n &&
        BigInt(before.allowance)===(1n<<256n)-1n);
      authorization='无限授权不变';
    }
    lines.push('余额和授权核对一致 · '+authorization,
      '交易索引 '+b.transactionIndex+' · 交易前 → '+(b.afterPoint==='BLOCK_END'?'区块末':'下一笔交易前'));
    for(const [key,label] of Object.entries(labels)) lines.push(label+' '+before[key]+' → '+after[key]);
  }
  return lines.join('\n');
}
const blockQuantity=value=>typeof value==='string' && /^0x(0|[1-9a-f][0-9a-f]{0,15})$/.test(value);
function trackedKeys(row){
  return evmHash(row?.transactionHash) && digestHex(row.bindingHash) &&
    typeof row.quoteId==='string' && digestHex(row.quoteId.replace(/^xo-/,''));
}
export function observationMatches(row,previous){
  if(typeof row?.status!=='string' || !Object.hasOwn(evmReceiptStates,row.status) ||
      !Number.isSafeInteger(row.revision) || !Number.isSafeInteger(row.reorganizations) ||
      row.reorganizations<0) return false;
  if(row.status==='REGISTERED') return !previous && row.revision===0 && row.reorganizations===0;
  if(row.revision<=row.reorganizations) return false;
  if(!previous) return true;
  const delta=row.revision-previous.revision, lost=row.reorganizations-previous.reorganizations;
  if(lost<0 || delta<lost) return false;
  if(delta===0) return row.status===previous.status;
  // Base and LFJ count a loss only when replacing or dropping an inclusion.
  // An unobserved intermediate revision may have included the transaction,
  // but that first inclusion cannot itself count as a loss.
  const wasIncluded=previous.status==='SUCCESS' || previous.status==='REVERTED';
  return wasIncluded ? row.status===previous.status || lost>0 : lost<delta;
}

export function evmTrackedPageMatches(page,{chainKey,limit=4,refresh=false,after}){
  if(!['evm:8453','evm:43114'].includes(chainKey) || page?.chainKey!==chainKey ||
      !Number.isInteger(limit) || limit<1 || limit>16 || !Array.isArray(page.items) ||
      page.items.length>limit || (after!==undefined && !evmHash(after))) return false;
  let cursor=after || '';
  for(const item of page.items){
    if(!trackedKeys(item) || item.transactionHash<=cursor || !observationMatches(item) ||
        ['binding','signedTransaction','transaction','settlement','fees','review','registrationReview']
          .some(key=>key in item || Object.hasOwn(item.refresh??{},key))) return false;
    const result=item.refresh;
    if(!refresh){
      if(result!==null) return false;
    }else if(result && Object.hasOwn(result,'error')){
      if(Object.keys(result).length!==1 || typeof result.error!=='string' || !/^[A-Z0-9_]{1,80}$/.test(result.error)) return false;
    }else if(!observationMatches(result,item)) return false;
    cursor=item.transactionHash;
  }
  // A quota or deadline stop resumes after the last attempted row, even
  // when the underlying snapshot would otherwise have no following page.
  if(page.stopped!==null) return refresh && ['RATE_LIMITED','SIMULATION_TIMEOUT'].includes(page.stopped) &&
    page.items.length>0 && page.items.length<limit && page.nextAfter===cursor;
  return page.nextAfter===null || (page.items.length===limit && page.nextAfter===cursor);
}

function requireReceipt(ok){
  if(!ok) throw new Error('节点回执与已登记交易或结算数据不一致');
}

// This endpoint rechecks the signed approval call, not the originating quote.
// Match all requested evidence before rendering any success or fee information.
function lfjApprovalTerms({nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas}){
  requireReceipt(unsigned64(nonce) && unsigned64(gasLimit) && BigInt(gasLimit)>=21000n &&
    [maxFeePerGas,maxPriorityFeePerGas].every(isAmount) &&
    BigInt(maxPriorityFeePerGas)<=BigInt(maxFeePerGas) && BigInt(gasLimit)*BigInt(maxFeePerGas)<1n<<256n);
  return {nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas};
}

export function lfjApprovalReceiptText(result,request,original=null){
  const {checkWitness,checkFinality,checkTokenProof,checkPending=false,...call}=request;
  const {status,settlement:s,blockHash,blockNumber,transactionIndex,
    receiptCommitment:c,finality:f,tokenProof:p}=result;
  const expected={...call,chainKey:'evm:43114',genesisHash:avalancheGenesis,status,blockHash,blockNumber,
    transactionIndex,authority:'NODE_OBSERVATION',submitted:false,broadcast:false,verified:false,finalized:false,
    settlement:s};
  const lines=[status+' · '+evmReceiptStates[status],'Avalanche · 授权交易 '+call.transactionHash];
  if(checkWitness){
    expected.witness={sources:2,matched:true};
    lines.push('Router 双节点复核一致');
  }
  if(checkPending)expected.pending=null;
  if(original){
    // The first pending observation belongs to this panel only. An unseen
    // second hash conveys neither a signed nonce nor a replacement.
    requireReceipt(checkPending && original.status==='PENDING' &&
      ['owner','token','spender','amount','executionAdapterVersion'].every(k=>original[k]===call[k]) &&
      Boolean(original.witness)===checkWitness);
    if(status!=='NOT_OBSERVED'){
      const terms=lfjApprovalTerms(result.pending??s);
      if(original.transactionHash===call.transactionHash){
        requireReceipt(sameJson(original.pending,terms));
      }else{
        requireReceipt(terms.nonce===original.pending.nonce &&
          (terms.maxFeePerGas!==original.pending.maxFeePerGas ||
           terms.maxPriorityFeePerGas!==original.pending.maxPriorityFeePerGas));
        lines.push('相同授权调用与 nonce，费率已变化。'+(status==='PENDING'?'仍待打包，无法确认替换。':''));
      }
    }
  }
  if(status==='PENDING'){
    requireReceipt(checkPending && !checkFinality && !checkTokenProof && s===null &&
      blockHash===null && blockNumber===null && transactionIndex===null);
    const terms=lfjApprovalTerms(result.pending);
    expected.pending=terms;
    requireReceipt(sameJson(result,expected));
    return [...lines,'Router 已核对签名 · nonce '+terms.nonce+' · Gas 上限 '+terms.gasLimit,
      '最高单价 '+terms.maxFeePerGas+' · 优先费上限 '+terms.maxPriorityFeePerGas+' wei/Gas',
      '尚无收录回执，不能确认授权生效。请勿重复提交。'].join('\n');
  }
  if(status==='NOT_OBSERVED'){
    requireReceipt(!checkFinality && !checkTokenProof && s===null && blockHash===null && blockNumber===null &&
      transactionIndex===null && sameJson(result,expected));
    return [...lines,checkPending?'节点未查到回执或待打包交易，不能断定交易已丢弃或替换。':
      '暂未查到授权回执，无法确认交易是否待打包。请稍后重查，勿重复提交。'].join('\n');
  }
  requireReceipt(['SUCCESS','REVERTED'].includes(status) && evmHash(blockHash) &&
    blockQuantity(blockNumber) && BigInt(blockNumber)>0n && blockQuantity(transactionIndex) &&
    BigInt(transactionIndex)<4096n && unsigned64(s.nonce) && unsigned64(s.gasUsed) && BigInt(s.gasUsed)>=21000n &&
    [s.effectiveGasPrice,s.fee,s.allowanceAfter].every(isAmount) &&
    BigInt(s.gasUsed)*BigInt(s.effectiveGasPrice)===BigInt(s.fee));
  expected.settlement={nonce:s.nonce,gasUsed:s.gasUsed,effectiveGasPrice:s.effectiveGasPrice,
    fee:s.fee,allowanceAfter:s.allowanceAfter};
  if(checkPending){
    Object.assign(expected.settlement,lfjApprovalTerms(s));
    requireReceipt(BigInt(s.gasUsed)<=BigInt(s.gasLimit) && BigInt(s.effectiveGasPrice)<=BigInt(s.maxFeePerGas));
    lines.push('Gas 上限 '+s.gasLimit+' · 最高单价 '+s.maxFeePerGas+' · 优先费上限 '+s.maxPriorityFeePerGas+' wei/Gas');
  }
  requireReceipt([c.windowStart,c.windowEnd,c.anchorNumber].every(blockQuantity) &&
    evmHash(c.anchorHash) && evmHash(c.receiptsRoot));
  const height=BigInt(blockNumber),anchor=BigInt(c.anchorNumber);
  requireReceipt(c.kind==='coreth'
    ? c.windowStart===blockNumber && c.windowEnd===blockNumber && c.anchorNumber===blockNumber && c.anchorHash===blockHash
    : c.kind==='coreth-sae' && BigInt(c.windowStart)<=height && height<=BigInt(c.windowEnd) &&
      BigInt(c.windowEnd)-BigInt(c.windowStart)<16n && BigInt(c.windowEnd)<anchor && anchor-height<=32n &&
      c.anchorHash!==blockHash);
  expected.receiptCommitment={kind:c.kind,windowStart:c.windowStart,windowEnd:c.windowEnd,
    anchorNumber:c.anchorNumber,anchorHash:c.anchorHash,receiptsRoot:c.receiptsRoot};
  lines.push('收录区块 '+height+' · '+blockHash+' · 交易索引 '+BigInt(transactionIndex),
    '回执锚点 '+anchor+' · '+c.anchorHash,'nonce '+s.nonce+' · 网络费 '+s.fee+' wei',
    '收录块末额度 '+s.allowanceAfter+'（卖币最小单位）');
  if(checkTokenProof){
    requireReceipt(c.windowEnd===blockNumber && evmHash(p.stateRoot));
    expected.tokenProof={blockHash,anchorHash:c.anchorHash,stateRoot:p.stateRoot,owner:call.owner,
      token:call.token,spender:call.spender,allowanceAfter:s.allowanceAfter};
    lines.push('Router 已核对 Coreth 额度存储证明');
  }
  if(checkFinality){
    requireReceipt(checkWitness && blockQuantity(f.commonNumber) && evmHash(f.commonHash) &&
      BigInt(f.commonNumber)>=anchor && BigInt(f.commonNumber)-anchor<=64n &&
      (anchor===BigInt(f.commonNumber))===(f.commonHash===c.anchorHash));
    expected.finality={anchorNumber:c.anchorNumber,anchorHash:c.anchorHash,commonNumber:f.commonNumber,
      commonHash:f.commonHash,finalizedTagCoversAnchor:true};
    lines.push('双节点 finalized 标签覆盖回执锚点 · 共同高度 '+BigInt(f.commonNumber));
  }
  requireReceipt(sameJson(result,expected));
  if(status==='SUCCESS' && s.allowanceAfter!==call.amount)lines.push('块末额度与本次授权金额不同，可能已被其他交易改变。');
  lines.push('以上为 Router 节点观测，未独立验证最终性。继续授权或兑换前请重新取价并复查实际额度。');
  return lines.join('\n');
}
function baseSettlementLines(s){
  const f=s.fees;
  requireReceipt(s.feeModel==='JOVIAN' && Number.isSafeInteger(s.gasUsed) && s.gasUsed>0 &&
    [s.sellToken,s.buyToken,s.recipient].every(evmAddress) && s.sellToken!==s.buyToken &&
    isAmount(s.unspentLimit) && f && [f.effective_gas_price,f.execution_fee,f.l1_data_fee,
      f.operator_fee,f.gross_charge,f.upfront_charge,f.total_gas_refund].every(isAmount));
  requireReceipt(BigInt(s.gasUsed)*BigInt(f.effective_gas_price)===BigInt(f.execution_fee) &&
    BigInt(f.execution_fee)+BigInt(f.l1_data_fee)+BigInt(f.operator_fee)===BigInt(f.gross_charge) &&
    BigInt(f.gross_charge)+BigInt(f.total_gas_refund)===BigInt(f.upfront_charge));
  return [
    '交易 '+s.sellToken+' → '+s.buyToken+' · 收款 '+s.recipient,
    '未使用输入额度 '+s.unspentLimit+'（最小单位）',
    '网络费 '+f.gross_charge+' wei · 执行费 '+f.execution_fee+' · L1 数据费 '+f.l1_data_fee+' · 运营费 '+f.operator_fee,
    '预扣费用退回 '+f.total_gas_refund+' wei'
  ];
}
function lfjSettlementLines(s){
  requireReceipt(unsigned64(s.gasUsed) && s.gasUsed!=='0' && unsigned64(s.nonce) &&
    [s.effectiveGasPrice,s.nativeFee,s.intermediateDelivered,s.intermediateSpent,s.intermediateSurplus].every(isAmount) &&
    BigInt(s.gasUsed)*BigInt(s.effectiveGasPrice)===BigInt(s.nativeFee) &&
    BigInt(s.intermediateSpent)+BigInt(s.intermediateSurplus)===BigInt(s.intermediateDelivered) &&
    (s.status!=='REVERTED' || s.intermediateDelivered==='0'));
  const lines=['网络费 '+s.nativeFee+' wei'];
  if(s.intermediateDelivered!=='0') lines.push('中间币交付 '+s.intermediateDelivered+
    ' · 第二跳支出 '+s.intermediateSpent+' · 中间币退款 '+s.intermediateSurplus+'（最小单位）');
  return lines;
}
function evmEvidenceLines(result,included,base){
  const {journal:j,witness,finality,receiptCommitment,stateProof,tokenProof}=result;
  const checks=[];
  requireReceipt(typeof j.checkWitness==='boolean' && typeof j.checkBalances==='boolean' &&
    [j.checkFinality,j.checkStateProof,j.checkTokenProof,j.checkAllowance,j.checkPoolBalances]
      .every(flag=>flag===undefined || typeof flag==='boolean') &&
    !(base ? j.checkAllowance : j.checkPoolBalances) &&
    (!(j.checkPoolBalances || j.checkAllowance || (base && j.checkWitness)) || j.checkBalances) &&
    Boolean(j.checkStateProof)===(stateProof!==undefined) && Boolean(j.checkTokenProof)===(tokenProof!==undefined));
  // The HTTP handler checks the tries. Keep its summaries tied to the same
  // inclusion block and state root, and on Avalanche the same Coreth anchor.
  if(j.checkStateProof){
    requireReceipt(included && j.checkBalances && stateProof?.blockHash===result.blockHash &&
      evmHash(stateProof.stateRoot));
    if(!base) requireReceipt(evmHash(receiptCommitment?.anchorHash) &&
      stateProof.anchorHash===receiptCommitment.anchorHash);
  }
  if(j.checkTokenProof){
    requireReceipt(j.checkStateProof && (!base || j.checkPoolBalances) &&
      tokenProof?.blockHash===result.blockHash && tokenProof.stateRoot===stateProof.stateRoot &&
      (base || tokenProof.anchorHash===receiptCommitment.anchorHash));
  }
  if(j.checkWitness){
    requireReceipt(witness?.matched===true && witness.sources===2);
    checks.push('双节点一致');
  }
  if(j.checkFinality){
    requireReceipt(included && j.checkWitness);
    if(base) requireReceipt(finality?.finalizedTagCoversReceipt===true &&
      evmHash(finality.blockHash) && blockQuantity(finality.blockNumber) &&
      BigInt(finality.blockNumber)>=BigInt(result.blockNumber));
    else requireReceipt(finality?.finalizedTagCoversAnchor===true &&
      evmHash(finality.commonHash) && blockQuantity(finality.commonNumber) &&
      evmHash(finality.anchorHash) && blockQuantity(finality.anchorNumber) &&
      finality.anchorHash===receiptCommitment?.anchorHash && finality.anchorNumber===receiptCommitment.anchorNumber &&
      BigInt(finality.commonNumber)>=BigInt(finality.anchorNumber));
    checks.push('双节点 finalized 检查点覆盖'+(base?'收录区块':'回执锚点'));
  }
  if(included){
    const balances=result.settlement.balances;
    for(const [flag,proof,label] of [
      [j.checkBalances,balances,'账户余额'],[j.checkPoolBalances,balances?.poolAudit,'池余额'],
      [j.checkAllowance,balances?.allowance,'授权额度'],[j.checkStateProof,result.stateProof,'状态证明'],
      [j.checkTokenProof,result.tokenProof,'代币证明']
    ]){
      if(!flag) continue;
      requireReceipt(proof && typeof proof==='object' && !Array.isArray(proof) && Object.keys(proof).length>0);
      checks.push(label);
    }
  }
  return ['节点观测 · 未声明最终确认或报价验证',...(checks.length?['已复核 '+checks.join('、')]:[])];
}

// A recovered receipt has no browser-side transaction template. Validate
// the journal's public projection before using it for any comparison.
function checkRegistrationReview(review,base){
  requireReceipt(review && typeof review==='object' && !Array.isArray(review));
  const exactOut=review.kind==='EXACT_OUT',mixed=Object.hasOwn(review,'intermediateSurplus');
  const amounts=['spent','received','maxInput','minOutput'];
  const fields=['kind',...amounts,'nonce','gasLimit','maxFeePerGas','maxPriorityFeePerGas'];
  if(base) fields.push('recipient','sellToken','buyToken','legs');
  else if(mixed){
    fields.push('intermediateSurplus');
    if(exactOut) fields.push('midInput');
  }
  requireReceipt(Object.keys(review).length===fields.length && fields.every(k=>Object.hasOwn(review,k)) &&
    (exactOut || review.kind==='EXACT_IN') && unsigned64(review.nonce) && BigInt(review.nonce)<maxU64 &&
    amounts.every(k=>isAmount(review[k]) && review[k]!=='0' && (base || BigInt(review[k])<(1n<<128n))) &&
    (base && exactOut ? BigInt(review.spent)<=BigInt(review.maxInput) : review.spent===review.maxInput) &&
    BigInt(review.received)>=BigInt(review.minOutput));
  evmRegistrationFees(review);
  if(base){
    const {sellToken,buyToken,recipient,legs}=review;
    requireReceipt((!exactOut || review.received===review.minOutput) && baseAccount(recipient) &&
      baseSplitTokens.includes(sellToken) && baseSplitTokens.includes(buyToken) &&
      sellToken!==buyToken && Array.isArray(legs) && (legs.length===1 || legs.length===2) &&
      legs.every(leg=>basePools.includes(leg?.pool) && Object.keys(leg).length===2 &&
        isAmount(leg.amount) && leg.amount!=='0' && BigInt(leg.amount)<(1n<<255n)) &&
      (legs.length===1 ? legs[0].pool===basePools[1] : legs[0].pool!==legs[1].pool) &&
      legs.reduce((sum,leg)=>sum+BigInt(leg.amount),0n)===BigInt(exactOut?review.received:review.spent));
  }else if(mixed){
    requireReceipt(exactOut ? isAmount(review.midInput) && review.midInput!=='0' &&
      isAmount(review.intermediateSurplus) && BigInt(review.midInput)+BigInt(review.intermediateSurplus)<(1n<<128n)
      : review.intermediateSurplus==='0');
  }
}

export function validateEvmRegistrationRecord(row){
  requireReceipt(['evm:8453','evm:43114'].includes(row?.chainKey) && trackedKeys(row) &&
    row.status==='REGISTERED' && observationMatches(row) && Object.keys(row).length===8);
  checkRegistrationReview(row.review,row.chainKey==='evm:8453');
}

function reconciliationLines(result,review,base){
  const {status,pending,settlement:s}=result;
  if(status==='PENDING'){
    requireReceipt(['nonce','gasLimit','maxFeePerGas','maxPriorityFeePerGas'].every(key=>pending[key]===review[key]));
    return ['待打包交易的 nonce 和 Gas 参数与签名一致'];
  }
  if(!s) return [];
  const limit=BigInt(review.gasLimit),cap=BigInt(review.maxFeePerGas),used=BigInt(s.gasUsed);
  const price=BigInt(base?s.fees.effective_gas_price:s.effectiveGasPrice);
  requireReceipt(used>=21000n && used<=limit && price<=cap);
  const success=status==='SUCCESS', exactOut=review.kind==='EXACT_OUT';
  if(base){
    // Base L1 data and operator fees change independently of the signed
    // execution price. Recompute with the inclusion charges, not the estimate.
    requireReceipt(baseCostMatches(s.fees,limit,used,price,cap) &&
      BigInt(s.fees.priority_fee_to_beneficiary)<=used*BigInt(review.maxPriorityFeePerGas) &&
      ['sellToken','buyToken','recipient'].every(key=>s[key]===review[key]) &&
      BigInt(s.unspentLimit)+BigInt(s.spent)===BigInt(review.maxInput) &&
      Array.isArray(s.legs) && s.legs.length===(success?review.legs.length:0));
    let spent=0n,received=0n;
    for(const [i,leg] of s.legs.entries()){
      requireReceipt(leg?.pool===review.legs[i].pool && leg[exactOut?'received':'spent']===review.legs[i].amount &&
        [leg.spent,leg.received].every(v=>isAmount(v) && v!=='0'));
      spent+=BigInt(leg.spent);
      received+=BigInt(leg.received);
    }
    requireReceipt(spent===BigInt(s.spent) && received===BigInt(s.received));
  }else{
    requireReceipt(s.nonce===review.nonce);
    if(success){
      requireReceipt(s.spent===review.maxInput);
      if(review.intermediateSurplus===undefined) requireReceipt(s.intermediateDelivered==='0');
      else requireReceipt(s.intermediateSpent!=='0' && s.intermediateSurplus===review.intermediateSurplus &&
        (!exactOut || (s.intermediateSpent===review.midInput && s.received===review.received)));
    }
  }
  if(!success) return [];
  requireReceipt(BigInt(s.spent)<=BigInt(review.maxInput) && BigInt(s.received)>=BigInt(review.minOutput));
  return ['预计支出 '+review.spent+' · 预计到账 '+review.received+'（代币最小单位）',
    '支出差额 '+(BigInt(s.spent)-BigInt(review.spent))+' · 到账差额 '+(BigInt(s.received)-BigInt(review.received))+
      '（实际减预计，代币最小单位）'];
}

export function evmReceiptText(result,chainKey,row){
  const base=chainKey==='evm:8453', j=result?.journal;
  const prior=row?.refresh?.status ? row.refresh : row;
  requireReceipt((base || chainKey==='evm:43114') && result?.chainKey===chainKey &&
    trackedKeys(row) && result.transactionHash===row.transactionHash && result.bindingHash===row.bindingHash &&
    result.quoteId===row.quoteId && evmHash(result.genesisHash) && result.authority==='NODE_OBSERVATION' &&
    result.bindingSource==='SIGNED_BUILD' && result.quoteVerified===false && result.finalized===false &&
    result.submitted===false && result.broadcast===false && result.verified===false &&
    j?.recovered===true && j.checkPending===true && observationMatches(prior) &&
    observationMatches({status:result.status,revision:j.revision,reorganizations:j.reorganizations},prior));
  const {status,settlement:s,pending:p}=result;
  const included=status==='SUCCESS' || status==='REVERTED';
  const lines=[evmReceiptStates[status]+' · '+chainKey,'版本 '+j.revision+' · 重组 '+j.reorganizations+' 次',
    '交易哈希 '+row.transactionHash,'报价 '+row.quoteId];
  if(included){
    requireReceipt(p===null && evmHash(result.blockHash) && blockQuantity(result.blockNumber) &&
      result.blockNumber!=='0x0' && blockQuantity(result.transactionIndex) && s?.status===status &&
      isAmount(s.spent) && isAmount(s.received) &&
      (status==='REVERTED' ? s.spent==='0' && s.received==='0' : s.spent!=='0' && s.received!=='0'));
    lines.push('收录区块 '+BigInt(result.blockNumber)+' · '+result.blockHash,
      '实际支出 '+s.spent+' · 实际到账 '+s.received+'（代币最小单位）',
      ...(base?baseSettlementLines(s):lfjSettlementLines(s)));
  }else{
    requireReceipt(s===null && result.blockHash===null && result.blockNumber===null && result.transactionIndex===null);
    if(status==='PENDING'){
      requireReceipt(unsigned64(p?.nonce) && unsigned64(p.gasLimit) && p.gasLimit!=='0' &&
        isAmount(p.maxFeePerGas) && isAmount(p.maxPriorityFeePerGas) && BigInt(p.maxFeePerGas)>=BigInt(p.maxPriorityFeePerGas));
      lines.push('nonce '+p.nonce+' · Gas 上限 '+p.gasLimit+' · 最高单价 '+p.maxFeePerGas+' wei');
    }else requireReceipt(p===null);
    lines.push('暂无收录回执，实际收付和费用未知');
  }
  const local=Object.hasOwn(row,'review'), recovered=Object.hasOwn(result,'registrationReview');
  if(local || recovered){
    if(local) requireReceipt(row.chainKey===chainKey && row.review);
    if(recovered){
      checkRegistrationReview(result.registrationReview,base);
      if(local) requireReceipt(sameJson(result.registrationReview,row.review));
    }
    const review=local?row.review:result.registrationReview;
    lines.push(local?'对账依据 · 本页核签预览':'对账依据 · Router 登记摘要',
      ...reconciliationLines(result,review,base));
  }
  return [...lines,...evmEvidenceLines(result,included,base)].join('\n');
}
const arbitrumScope = 'LOCAL_EVM_WITH_ARBITRUM_L1_ESTIMATE';
const pricedDebit = costs => costs.chainFeeCompleteness === arbitrumScope ?
  costs.estimatedPayerNetNativeDebit : costs.payerNetNativeDebit;

function arbitrumExecution(q) {
  const ranking = q.quality?.costRanking;
  if (!q.executionSelectionHash) return ranking?.selectedExecution;
  const alternatives = ranking?.sharedAlternativeComparisons;
  return [ranking?.sharedDagComparison, ranking?.sharedPrefixComparison, ranking?.sharedSuffixComparison,
    ...(Array.isArray(alternatives) ? alternatives : [])].find(c => c?.appliedToQuote === true &&
      c.candidateHash === ranking?.executionSelection?.candidateHash)?.shared?.execution;
}

function arbitrumEstimateMatches(q) {
  const costs = q.costs, proof = costs.arbitrumFeeEstimate, block = q.snapshotRef?.block;
  const anchor = proof?.anchor, execution = arbitrumExecution(q), local = execution?.costs;
  if (q.chainKey !== 'evm:42161' || !block || !anchor || !costs.nativeFunding?.payer ||
      costs.chainFeeCompleteness !== arbitrumScope || q.quality?.costRanking?.chainFeeCompleteness !== arbitrumScope ||
      proof.source !== 'ARBITRUM_NODE_INTERFACE_GAS_ESTIMATE_L1_COMPONENT_V1' ||
      !proof.configHash || proof.configHash !== q.economicPolicyHash || proof.bindingHash !== costs.bindingHash ||
      anchor.chain_key !== q.chainKey || anchor.block_hash !== block.hash || anchor.parent_hash !== block.parent_hash ||
      !isHeight(anchor.block_number) || anchor.block_number !== block.number_or_slot ||
      !Number.isSafeInteger(anchor.timestamp) || anchor.timestamp * 1000 !== block.timestamp_ms ||
      anchor.base_fee_per_gas !== proof.baseFee || costs.arbitrumFeeUnavailable != null ||
      ![proof.baseFee,proof.gasEstimateForL1,proof.l1BaseFeeEstimate].every(v => isAmount(v) && v !== '0') ||
      BigInt(proof.gasEstimateForL1) > maxU64 || execution?.bindingHash !== costs.bindingHash ||
      execution?.verification?.success !== true || execution.transaction?.from !== costs.nativeFunding.payer ||
      execution.transaction.chain_key !== q.chainKey || execution.transactionContext?.chain_id !== 42161 ||
      local?.chainFeeCompleteness !== arbitrumScope || !sameJson(proof,local.arbitrumFeeEstimate) ||
      !sameJson(local.nativeFunding,costs.nativeFunding) ||
      !['payerNetNativeDebit','nativeKnownSubtotal','l1DataNative','estimatedPayerNetNativeDebit'].every(
        key => isAmount(costs[key]) && costs[key] === local[key])) return false;
  const data = BigInt(proof.baseFee) * BigInt(proof.gasEstimateForL1);
  if (String(data) !== costs.l1DataNative ||
      String(data + BigInt(costs.payerNetNativeDebit)) !== costs.estimatedPayerNetNativeDebit) return false;
  const e = costs.transactionEconomics;
  if (!sameJson(e,local.transactionEconomics)) return false;
  if (e && (e.costBasis !== 'LOCAL_EVM_PAYER_NET_PLUS_ARBITRUM_L1_ESTIMATE' ||
      e.payerNetNativeDebit !== costs.estimatedPayerNetNativeDebit ||
      e.grossChainFeeNative !== String(data + BigInt(costs.nativeKnownSubtotal)))) return false;
  if (!q.feeAdjustedAmount) return true;
  const price = e?.[q.kind === 'EXACT_OUT' ? 'sellPrice' : 'buyPrice'];
  if (![price?.tokenAtoms,price?.nativeAtoms].every(v => isAmount(v) && v !== '0') ||
      !sameJson(price.anchor,{chain_key:q.chainKey,genesis_hash:anchor.genesis_hash,
        block_number:anchor.block_number,block_hash:block.hash,parent_hash:block.parent_hash,
        timestamp_ms:block.timestamp_ms})) return false;
  const n = BigInt(price.nativeAtoms);
  return String((BigInt(pricedDebit(costs))*BigInt(price.tokenAtoms)+n-1n)/n) === q.feeAdjustedAmount.feeAtoms;
}

// Rebuild the NodeInterface call from the selected local transaction, including
// the exact calldata and canonical source block used to estimate posting gas.
export async function arbitrumCommitmentMatches(q) {
  if (!arbitrumEstimateMatches(q)) return false;
  return await arbitrumRequestMatches(arbitrumExecution(q),q.costs) &&
    (!q.executionSelectionHash || q.quality.costRanking.executionSelection?.arbitrumFeeEstimateHash ===
      await executionDigest(q.costs.arbitrumFeeEstimate));
}

async function arbitrumRequestMatches({transaction:tx,transactionContext:ctx},costs) {
  const {estimateHash,...proof} = costs.arbitrumFeeEstimate;
  if (!/^0x[a-f0-9]{40}$/.test(tx.to) || typeof tx.data !== 'string' || tx.data.length > 262146 ||
      !/^0x(?:[a-fA-F0-9]{2})*$/.test(tx.data) || !isAmount(tx.value) || !isAmount(ctx.gas_price) ||
      !isHeight(ctx.nonce) || !isHeight(ctx.gas_limit) || BigInt(ctx.gas_limit) === 0n ||
      (ctx.max_priority_fee_per_gas != null && !isAmount(ctx.max_priority_fee_per_gas))) return false;
  const bytes = tx.data.slice(2);
  const word = n => n.toString(16).padStart(64,'0');
  const hex = n => '0x'+BigInt(n).toString(16);
  const call = {from:tx.from,to:'0x00000000000000000000000000000000000000c8',
    value:hex(tx.value),gas:hex(ctx.gas_limit),nonce:hex(ctx.nonce),
    data:'0x77d488a2'+tx.to.slice(2).padStart(64,'0')+word(0)+word(96)+word(bytes.length/2)+
      bytes.padEnd(Math.ceil(bytes.length/64)*64,'0')};
  if (ctx.max_priority_fee_per_gas == null) call.gasPrice = hex(ctx.gas_price);
  else {
    call.maxFeePerGas = hex(ctx.gas_price);
    call.maxPriorityFeePerGas = hex(ctx.max_priority_fee_per_gas);
  }
  const params = [call,{blockHash:proof.anchor.block_hash,requireCanonical:true}];
  return proof.requestHash === await executionDigest({method:'eth_call',params,transaction:tx,transactionContext:ctx}) &&
    estimateHash === await executionDigest([proof,costs.l1DataNative,pricedDebit(costs)]);
}

function feeSourceMatches(quote, source) {
  const snapshot = quote.snapshotRef, evidence = source?.snapshotRef;
  const sameFields = (a,b) => Object.keys(a).length === Object.keys(b).length &&
    Object.keys(a).every(key => Object.hasOwn(b,key) && a[key] === b[key]);
  if (!quote.planHash || !quote.quoteViewId || quote.planHash !== source?.planHash ||
      quote.quoteViewId !== source.quoteViewId || !snapshot?.block?.hash || !evidence?.block ||
      snapshot.block.chain_key !== quote.chainKey) return false;
  const {block, ...ref} = snapshot;
  const {block:otherBlock, ...otherRef} = evidence;
  return sameFields(block,otherBlock) && sameFields(ref,otherRef);
}

// For shared routes selectedExecution describes the ordered comparator, while
// executionSelection carries the binding of the execution actually quoted.
function sharedExecutionMatches(quote) {
  const costs = quote.costs;
  const source = costs.sourceEvidence;
  const choice = quote.quality?.costRanking?.executionSelection;
  const economics = costs.transactionEconomics;
  return !!choice && !!quote.executionSelectionHash &&
    quote.executionSelectionHash === costs.executionSelectionHash &&
    quote.executionSelectionHash === choice.selectionHash &&
    choice.kind === quote.routeKind && choice.basisPlanHash === quote.planHash &&
    choice.input === quote.consumedIn && choice.output === quote.grossBuyAmount &&
    choice.feeAtoms === costs.rankingObjective?.feeAtoms &&
    choice.objectiveAtoms === costs.rankingObjective?.signedAmountAtoms &&
    choice.payerNetNativeDebit === costs.payerNetNativeDebit &&
    costs.authority === 'PROVIDED_LOCAL_STATE' && source?.kind === 'SAME_SELECTED_SHARED_LOCAL_EXECUTION' &&
    feeSourceMatches(quote,source) &&
    !!source.candidateHash && source.candidateHash === choice.candidateHash &&
    !!source.sharedBasisPlanHash && source.sharedBasisPlanHash === choice.sharedBasisPlanHash &&
    costs.bindingHash === choice.bindingHash && costs.bindingHash === source.bindingHash &&
    costs.bindingHash === economics?.bindingHash && economics.payerNetNativeDebit === pricedDebit(costs) &&
    source.priceBookHash === choice.priceBookHash && source.publicationRevision === choice.publicationRevision;
}

function verifiedGasMatches(quote) {
  const {costs,verification} = quote;
  const source = costs.sourceEvidence;
  const fees = costs.feeBreakdown;
  return verification?.level === 'VERIFIED' && verification.success === true &&
    !!quote.planHash && verification.planHash === quote.planHash && source?.planHash === quote.planHash &&
    source.kind === 'CANONICAL_RPC_SIMULATED_EXECUTION' && /^[a-f0-9]{64}$/.test(source.nodeEvidenceHash) &&
    isAmount(costs.gasNative) && Array.isArray(fees) && fees.length === 1 &&
    fees[0]?.kind === 'EVM_EXECUTION' && fees[0].amountNative === costs.gasNative;
}

// Partial economic objectives may be negative (ExactIn) or wider than a
// transfer amount (ExactOut). Keep them separate from settlement amounts.
export function quoteFeesMatch(fields, quote) {
  const amount = quote.feeAdjustedAmount;
  const exactOut = fields.kind === 'EXACT_OUT';
  const net = exactOut ? quote.netSellAmountEstimate : quote.netBuyAmountEstimate;
  if (quote.kind !== fields.kind || net !== null || typeof quote.unavailableReason !== 'string' ||
      !quote.unavailableReason.trim()) return false;
  const costs = quote.costs;
  if (costs?.chainFeeCompleteness === arbitrumScope) {
    if (!arbitrumEstimateMatches(quote)) return false;
  } else if (costs?.arbitrumFeeEstimate != null || costs?.estimatedPayerNetNativeDebit != null ||
      (quote.chainKey === 'evm:42161' && (amount != null || costs?.l1DataNative != null))) return false;
  if (quote.chainKey?.startsWith('solana:')) {
    const price=quote.searchPolicyLimits?.solanaComputeUnitPriceMicroLamports;
    const bank=costs?.sourceEvidence?.feeBank;
    const total=costs?.networkFeeNative;
    if (price!==undefined && price!=='0' && (total!=null || amount!=null || costs?.sourceEvidence?.feeAtoms!=null)) {
      if (!bank || bank.networkFeeLamports!==total || costs.sourceEvidence.feeAtoms!==total) return false;
    }
    if (bank && !swapBudgetMatches(quote,bank,total)) return false;
  }
  if (costs?.chainFeeCompleteness === 'VERIFIED_EVM_EXECUTION_ONLY' && !verifiedGasMatches(quote)) return false;
  if (costs?.nativeFunding && (!fundingMatches(quote) ||
      (fields.caller && costs.nativeFunding.payer !== fields.caller))) return false;
  const objective = costs?.rankingObjective;
  if (amount === null) return !objective && costs?.quoteRankingApplied !== true &&
    quote.quality?.costRanking?.costAdjustmentApplied !== true;
  const source = costs?.sourceEvidence;
  const token = exactOut ? fields.sellToken : fields.buyToken;
  if (!amount || !token || amount.token !== token || quote.estimateOnly || typeof quote.chainKey !== 'string' ||
      quote.unavailableReason !== 'COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE' ||
      quote.executionSelectionHash !== costs?.executionSelectionHash ||
      !feeSourceMatches(quote,source) ||
      costs.deductedFromQuoteOutput !== false || costs.chainFeeCompleteness !== amount.chainFeeCompleteness ||
      typeof amount.rankingApplied !== 'boolean' || amount.rankingApplied !== costs.quoteRankingApplied ||
      amount.rankingApplied !== quote.quality?.costRanking?.costAdjustmentApplied ||
      !isAmount(amount.baseAtoms) || amount.baseAtoms !== (exactOut ? quote.consumedIn : quote.grossBuyAmount) ||
      !isAmount(amount.feeAtoms)) return false;
  const base = BigInt(amount.baseAtoms), fee = BigInt(amount.feeAtoms);
  if (amount.signedAmountAtoms !== String(exactOut ? base + fee : base - fee)) return false;
  if (amount.rankingApplied !== Boolean(objective)) return false;
  if (objective && (objective.token !== token || objective.signedAmountAtoms !== amount.signedAmountAtoms ||
      objective.feeAtoms !== amount.feeAtoms || objective.chainFeeCompleteness !== amount.chainFeeCompleteness)) return false;
  const at = amount.valuationTimestampMs;
  if (at !== null && (!Number.isSafeInteger(at) || at <= 0 || at > 8640000000000000)) return false;
  if (amount.chainFeeCompleteness === 'PREPARED_MESSAGE_SBF_NETWORK_FEE') {
    const price = source.tokenValuation;
    return quote.chainKey.startsWith('solana:') && costs.nativeUnit === 'LAMPORTS' &&
      source.feeAtoms === costs.networkFeeNative && isAmount(source.feeAtoms) &&
      source[exactOut ? 'sellToken' : 'buyToken'] === token &&
      (price ? at !== null && at === price.pricedAtMs && amount.feeAtoms === price.feeTokenAtoms
        : at === null && costs.tokenValuationStatus === 'NATIVE_UNIT_IDENTITY' && amount.feeAtoms === source.feeAtoms);
  }
  const economics = costs.transactionEconomics;
  return ['LOCAL_EVM_ONLY',arbitrumScope].includes(amount.chainFeeCompleteness) && quote.chainKey.startsWith('evm:') &&
    (quote.executionSelectionHash ? sharedExecutionMatches(quote) : source.kind === 'SAME_SELECTED_PLAN_LOCAL_EXECUTION') &&
    costs.chainKey === quote.chainKey && costs.nativeUnit === 'EVM_NATIVE_ATOMS' &&
    !!costs.bindingHash && costs.bindingHash === source.bindingHash && costs.bindingHash === economics?.bindingHash &&
    isAmount(costs.payerNetNativeDebit) && pricedDebit(costs) === economics.payerNetNativeDebit &&
    economics.actualInput === quote.consumedIn && economics.actualOutput === quote.grossBuyAmount &&
    economics[exactOut ? 'sellPrice' : 'buyPrice']?.token === token &&
    economics.deductedFromQuoteOutput === false && at !== null && economics.valuationTimestampMs === at &&
    economics[exactOut ? 'sellTokenFee' : 'buyTokenFee'] === amount.feeAtoms;
}

const netReasons = new Map([
  ['AMOUNT_ESTIMATE_ONLY','免地址估算未计入交易费用'],
  ['CHAIN_FEE_MODEL_NOT_IMPLEMENTED','当前链缺少适用的费用模型'],
  ['COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE','尚未覆盖全部交易费用'],
  ['AUTHORIZED_TOKEN_PRICE_UNAVAILABLE','缺少可信的目标币种价格'],
  ['SELECTED_EXECUTION_FEE_UNAVAILABLE','所选执行方案缺少费用证据'],
  ['ARBITRUM_L1_ESTIMATE_UNAVAILABLE','缺少同块 Arbitrum L1 数据费估算'],
  ['SOLANA_CANDIDATE_FEE_BANK_MOVED','Solana 计费快照已变更'],
]);

export function quoteFeeRows(quote) {
  const {feeAdjustedAmount: amount, costs, unavailableReason} = quote;
  const rows = [['完整净额', '不可用 · ' + (netReasons.get(unavailableReason) ?? unavailableReason)]];
  if (quote.chainKey === 'evm:42161' && costs?.executionModel === 'ARBITRUM_ONE_V3_LOCAL_EVM_ESTIMATE') {
    rows.push(['执行模型', 'Arbitrum One V3 本地 EVM 估算，尚未通过 Nitro 节点验证']);
  }
  if (costs?.chainFeeCompleteness === arbitrumScope && arbitrumEstimateMatches(quote)) {
    rows.push(['L1 数据费估算', costs.l1DataNative + ' wei'],
      ['本地执行净支出与 L1 数据费合计估算', costs.estimatedPayerNetNativeDebit + ' wei']);
  }
  if (costs?.nativeUnit === 'LAMPORTS' && isAmount(costs.networkFeeNative)) {
    rows.push(['消息网络费', costs.networkFeeNative + ' lamports']);
    const priority=solanaPriorityText(costs.sourceEvidence?.feeBank);
    if (priority) rows.push(['费用明细',priority]);
  } else if (costs?.chainFeeCompleteness === 'VERIFIED_EVM_EXECUTION_ONLY') {
    if (verifiedGasMatches(quote)) rows.push(['节点仿真执行费', costs.gasNative + ' wei']);
  } else if (!costs?.nativeFunding && costs?.nativeUnit === 'EVM_NATIVE_ATOMS' && isAmount(costs.payerNetNativeDebit)) {
    rows.push(['付款人网络费（本地仿真）', costs.payerNetNativeDebit + ' wei']);
  }
  if (amount) {
    const out = quote.kind === 'EXACT_OUT';
    const valuation = amount.valuationTimestampMs === null ? '原币同单位' : new Date(amount.valuationTimestampMs).toISOString();
    rows.push([out ? '计入网络费的输入估算' : '扣除网络费的输出估算',
      `${amount.baseAtoms} ${out ? '+' : '−'} ${amount.feeAtoms} = ${amount.signedAmountAtoms}（最小单位）`],
      ['计价币种与时间', `${amount.token} · ${valuation}`]);
    if (!costs.nativeFunding) rows.push(['报价排序依据', amount.rankingApplied ? '计入已折算的网络费' : '按毛额比较']);
  }
  return rows;
}

// The ordered optimizer's improvement belongs to its own winner. Compare
// the final shared selection only with a committed, locally executed single.
export function sharedSingleRouteRows(fields, q) {
  return evmComparisonRows(fields,q,false);
}

export async function orderedSingleRouteRows(fields,q) {
  const rows = await evmComparisonRows(fields,q,true);
  return rows.length && q.executionBinding && await executionDigestsMatch(q) ? rows : [];
}

async function orderedExecutionMatches(fields,q,execution,input,output,feeAtoms) {
  const costs = execution?.costs, economics = costs?.transactionEconomics;
  const out = q.kind === 'EXACT_OUT', key = out ? 'sellPrice' : 'buyPrice';
  const price = economics?.[key], ranking = q.quality.costRanking;
  if (!economics || execution.authority !== 'PROVIDED_LOCAL_STATE' ||
      execution.bindingHash !== economics.bindingHash || execution.quoteKind !== q.kind ||
      execution.verification?.success !== true || execution.outcome?.execution?.status !== 'SUCCESS' ||
      execution.outcome?.matches_plan !== true || execution.outcome.actual_input_consumed !== input ||
      execution.outcome.actual_buy_amount !== output || execution.transaction?.from !== fields.caller ||
      costs.scope !== 'DECLARED_LOCAL_EVM_TRANSACTION' || costs.chainFeeCompleteness !== q.costs.chainFeeCompleteness ||
      economics.actualInput !== input || economics.actualOutput !== output ||
      economics.recipient !== fields.recipient || economics.feePayer !== fields.caller ||
      economics.priceBookHash !== ranking.priceBookHash ||
      (economics.publicationRevision ?? 0) !== ranking.publicationRevision ||
      !sameJson(price,q.costs.transactionEconomics[key]) ||
      ![price?.nativeAtoms,price?.tokenAtoms].every(v=>isAmount(v) && v!=='0') ||
      !isAmount(pricedDebit(costs)) || economics.payerNetNativeDebit !== pricedDebit(costs)) return false;
  const n = BigInt(price.nativeAtoms);
  if (String((BigInt(pricedDebit(costs))*BigInt(price.tokenAtoms)+n-1n)/n) !== feeAtoms) return false;
  if (costs.chainFeeCompleteness === arbitrumScope) {
    return arbitrumCommitmentMatches({...q,costs,feeAdjustedAmount:{feeAtoms},
      quality:{costRanking:{...ranking,selectedExecution:execution}}});
  }
  return costs.chainFeeCompleteness==='LOCAL_EVM_ONLY';
}

async function evmComparisonRows(fields,q,ordered) {
  const comparison = ordered ? q.quality?.orderedSingleRouteComparison : q.quality?.sharedSingleRouteComparison;
  const ranking = q.quality?.costRanking;
  const choice = ordered ? ranking : ranking?.executionSelection;
  const amount = q.feeAdjustedAmount;
  if (!comparison?.singlePlan || !choice || !amount?.rankingApplied ||
      comparison.mode !== q.kind || comparison.quoteViewId !== q.quoteViewId ||
      comparison.requestHash !== q.requestHash ||
      comparison.token !== amount.token || comparison.selectedObjectiveAtoms !== amount.signedAmountAtoms ||
      comparison.priceBookHash !== choice.priceBookHash || comparison.publicationRevision !== choice.publicationRevision ||
      !quoteFeesMatch(fields,q)) return [];
  const source = q.costs.sourceEvidence;
  if (ordered) {
    const selected = ranking.selectedExecution;
    if (q.executionSelectionHash || ranking.executionSelection || !Array.isArray(q.routes) || q.routes.length<2 ||
        comparison.scope!=='EVALUATED_ORDERED_EVM_SINGLE_ROUTES' || comparison.selectedPlanHash!==q.planHash ||
        comparison.singlePlanHash===q.planHash || !selected || ranking.selectedPlanHash!==q.planHash ||
        ranking.scope!==(q.chainKey==='evm:42161'?'LOCAL_EVM_TRANSACTION_WITH_ARBITRUM_L1_ESTIMATE':
          'LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY') ||
        source.priceBookHash!==ranking.priceBookHash || source.publicationRevision!==ranking.publicationRevision ||
        source.bundleHash!==selected.bundleHash || source.workerHash!==selected.workerHash ||
        source.bindingHash!==selected.bindingHash ||
        !sameJson(ranking.candidateExecutions?.[q.planHash],selected) ||
        !sameJson(selected.costs?.transactionEconomics,q.costs.transactionEconomics) ||
        ranking.optimizer?.signed_objective_token_units!==amount.signedAmountAtoms ||
        ranking.optimizer?.selected_cost_token_units!==amount.feeAtoms ||
        await executionDigest(selected)!==comparison.selectedExecutionHash ||
        !await orderedExecutionMatches(fields,q,selected,q.consumedIn,q.grossBuyAmount,amount.feeAtoms)) return [];
  } else if (!q.executionSelectionHash || !['SHARED_PREFIX','SHARED_SUFFIX','SHARED_DAG'].includes(q.routeKind) ||
      choice.scope !== 'LOCAL_EVM_EXECUTION_FEES' || comparison.scope !== 'EVALUATED_LOCAL_EVM_SINGLE_ROUTES' ||
      comparison.selectionHash !== q.executionSelectionHash) return [];
  const {comparisonHash,...body} = comparison;
  const {plan_hash,...plan} = body.singlePlan;
  const context = {chain_key:q.chainKey, caller:fields.caller, recipient:fields.recipient,
    sell_token:fields.sellToken, buy_token:fields.buyToken, slippage_bps:fields.slippageBps,
    deadline_ms:q.validity?.expiresAtMs};
  if (comparisonHash !== (ordered ? source.orderedSingleRouteComparisonHash : source.sharedSingleRouteComparisonHash) ||
      plan_hash !== body.singlePlanHash || !sameJson(plan.context,context) ||
      !sameJson(plan.snapshot,q.snapshotRef) || plan.economic_policy_hash !== q.economicPolicyHash ||
      await executionDigest(body) !== comparisonHash || await executionDigest(plan) !== plan_hash) return [];

  const out = q.kind === 'EXACT_OUT';
  const routes = plan.allocation?.routes;
  const edges = out ? routes?.[0]?.edges : routes?.[0]?.path?.edges;
  const baseline = ranking.optimizer?.best_single_route;
  const single = ranking.candidateExecutions?.[plan_hash];
  const economics = single?.costs?.transactionEconomics;
  if (!Array.isArray(routes) || routes.length !== 1 || !Array.isArray(edges) || !edges.length ||
      !sameJson(edges.map(e=>e?.pool_id),body.pools) || !sameJson(baseline?.pools,body.pools) ||
      ![body.input,body.output,body.feeAtoms].every(isAmount) ||
      (out ? (!ordered && body.output !== q.buyAmount) || plan.allocation.input_budget !== q.inputBudget
           : body.input !== q.consumedIn || plan.allocation.refund !== '0') ||
      routes[0].amount_in !== body.input || routes[0].amount_out !== body.output ||
      single?.authority !== 'PROVIDED_LOCAL_STATE' || single.quoteKind !== q.kind ||
      single.verification?.success !== true || single.outcome?.matches_plan !== true ||
      single.outcome.actual_input_consumed !== body.input || single.outcome.actual_buy_amount !== body.output ||
      !digestHex(body.singleBindingHash) || single.bindingHash !== body.singleBindingHash ||
      economics?.bindingHash !== body.singleBindingHash || economics.priceBookHash !== body.priceBookHash ||
      economics.valuationTimestampMs !== amount.valuationTimestampMs ||
      economics.feePayer !== fields.caller || economics.recipient !== fields.recipient ||
      economics[out ? 'sellTokenFee' : 'buyTokenFee'] !== body.feeAtoms ||
      baseline?.cost_token_units !== body.feeAtoms || baseline.signed_objective_token_units !== body.objectiveAtoms ||
      await executionDigest(single) !== body.singleExecutionHash) return [];

  const fee = BigInt(body.feeAtoms);
  const singleNet = out ? BigInt(body.input) + fee : BigInt(body.output) - fee;
  const selected = BigInt(amount.signedAmountAtoms);
  const gain = out ? singleNet - selected : selected - singleNet;
  if (body.objectiveAtoms !== String(singleNet) || body.improvementAtoms !== String(gain)) return [];
  if (ordered && (gain<0n || baseline.selected_improvement_token_units!==String(gain) ||
      (out ? !isAmount(q.buyAmount) || !isAmount(q.inputBudget) || plan.allocation.target_output!==q.buyAmount ||
        plan.allocation.required_input!==body.input || BigInt(body.output)<BigInt(q.buyAmount) ||
        BigInt(body.input)>BigInt(q.inputBudget)
        : plan.allocation.sell_amount!==body.input || plan.allocation.gross_buy_amount!==body.output) ||
      single.bundleHash!==ranking.selectedExecution.bundleHash || single.workerHash!==ranking.selectedExecution.workerHash ||
      (q.chainKey==='evm:42161' && !sameJson(single.costs.arbitrumFeeEstimate?.anchor,q.costs.arbitrumFeeEstimate.anchor)) ||
      !await orderedExecutionMatches(fields,q,single,body.input,body.output,body.feeAtoms))) return [];
  if (ordered) {
    const scope = q.costs.chainFeeCompleteness===arbitrumScope ? '本地仿真，含 L1 数据费估计' : '本地仿真';
    return [
      [out?'本次已计价单路径最低含费输入':'本次已计价单路径最高扣费后输出',`${singleNet}（最小单位，${scope}）`],
      ['拆单与最佳单路径对比',gain===0n?'计入估计费用后持平':`计入估计费用后${out?'少付':'多收'} ${gain}（最小单位）`],
    ];
  }
  const change = out ? (gain > 0n ? '少付' : '多付') : (gain > 0n ? '多收' : '少收');
  return [
    [out ? '已评估单路线最低含费输入' : '已评估单路线最高扣费后输出',
      `${singleNet}（最小单位，本地仿真）`],
    ['共享方案与单路线对比', gain === 0n ? '计入网络费后持平'
      : `计入网络费后${change} ${gain > 0n ? gain : -gain}（最小单位）`],
  ];
}

// Amounts stay in native atoms throughout. Only the selected local execution has
// an opening balance requirement. Another candidate's balance is irrelevant.
function fundingMatches(quote) {
  const costs = quote.costs;
  const funding = costs.nativeFunding;
  const ranking = quote.quality?.costRanking;
  const execution = ranking?.selectedExecution;
  const binding = costs.bindingHash;
  const verified = costs.chainFeeCompleteness === 'VERIFIED_EVM_EXECUTION_ONLY';
  if (!/^[0-9a-f]{64}$/.test(binding) || !quote.planHash || !funding.payer ||
      quote.planHash !== ranking?.selectedPlanHash || funding.bindingHash !== binding ||
      costs.chainKey !== quote.chainKey || costs.nativeUnit !== 'EVM_NATIVE_ATOMS' ||
      (!verified && !['LOCAL_EVM_ONLY',arbitrumScope].includes(costs.chainFeeCompleteness))) return false;
  if (verified) {
    // Node execution gas replaces the local gas fields, while the opening
    // balance and payer debit still belong to the original local execution.
    const local = execution?.costs;
    if (!verifiedGasMatches(quote) || ranking.costAdjustmentApplied !== false ||
        local?.chainFeeCompleteness !== 'LOCAL_EVM_ONLY' || local.bindingHash !== binding ||
        local.payerNetNativeDebit !== costs.payerNetNativeDebit ||
        !local.nativeFunding || Object.keys(local.nativeFunding).length !== Object.keys(funding).length ||
        !Object.entries(funding).every(([key,value]) => local.nativeFunding[key] === value)) return false;
  }
  if (quote.executionSelectionHash || costs.executionSelectionHash || ranking.executionSelection) {
    if (!sharedExecutionMatches(quote) || costs.transactionEconomics.feePayer !== funding.payer) return false;
  } else if (quote.planHash !== costs.selectedPlanHash || execution?.bindingHash !== binding ||
      execution.verification?.success !== true || execution.authority !== 'PROVIDED_LOCAL_STATE' ||
      execution.transaction?.from !== funding.payer) return false;

  const native = funding.scope === 'DECLARED_NATIVE_VALUE_EVM_OPERATIONS';
  const principal = native ? funding.swapPrincipalNative : funding.wrappedPrincipalNative ?? '0';
  const fees = costs.payerNetNativeDebit;
  if (native ? (funding.wrappedPrincipalNative !== undefined || principal !== quote.consumedIn ||
      funding.networkFeeDebitNative !== fees) : funding.swapPrincipalNative !== undefined) return false;
  if (![principal, fees, funding.totalNetDebitNative, funding.minimumOpeningBalanceNative, funding.sourceBalanceNative].every(isAmount) ||
      BigInt(principal) + BigInt(fees) !== BigInt(funding.totalNetDebitNative) ||
      BigInt(funding.minimumOpeningBalanceNative) < BigInt(funding.totalNetDebitNative) ||
      BigInt(funding.sourceBalanceNative) < BigInt(funding.minimumOpeningBalanceNative)) return false;
  return true;
}

export function quoteFundingRows(quote) {
  const funding = quote.costs?.nativeFunding;
  if (!funding) return [];
  if (!fundingMatches(quote)) return [['资金估算', '所选路线的费用证据不一致']];
  const fees = quote.costs.payerNetNativeDebit;
  const label = quote.costs.chainFeeCompleteness === 'VERIFIED_EVM_EXECUTION_ONLY'
    ? '付款人网络费净支出（本地仿真，含执行费）' : '付款人网络费（本地仿真）';
  const rows = [[label, `${fees} wei`]];
  if (funding.swapPrincipalNative !== undefined) rows.push(['兑换本金', `${funding.swapPrincipalNative} wei`]);
  if (funding.wrappedPrincipalNative !== undefined) rows.push(['包装本金', `${funding.wrappedPrincipalNative} wei`]);
  const local = quote.chainKey === 'evm:42161' ? '（本地仿真，不含 L1）' : '';
  rows.push(['执行所需最低起始余额'+local, `${funding.minimumOpeningBalanceNative} wei`],
    ['付款人预计原币支出'+local, `${funding.totalNetDebitNative} wei`],
    ['报价排序依据', quote.quality.costRanking.costAdjustmentApplied ? '计入已折算的网络费' : '按毛额比较']);
  return rows;
}
