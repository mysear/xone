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
  ['SIMULATION_LIMIT', '成本模拟次数上限'],
  ['SIMULATION_DEADLINE', '成本模拟总时限'],
  ['SIMULATION_ATTEMPT_DEADLINE', '单次成本模拟超时'],
  ['PRICING_INTERRUPTED', '成本计价中断'],
  ['VERIFICATION_LIMIT', '方案验证次数上限'],
  ['VERIFICATION_DEADLINE', '方案验证超时'],
]);

export function quoteBudgetText(quality) {
  if (quality?.budgetExhausted !== true) return '';
  const search = quality.candidateSearch;
  const dropped = search?.candidateLimitDropped;
  const label = code => code === 'CANDIDATE_LIMIT' && Number.isSafeInteger(dropped) && dropped > 0
    ? `候选路线数量上限（截断 ${dropped} 条）` : budgetLabels.get(code) ?? code;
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

export function tridentBuildMatches(build, quote, caller) {
  const tx = build?.transaction;
  const boundTx = build?.binding?.transaction;
  const approval = build?.callerApproval;
  const block = quote?.snapshotRef?.block;
  return Boolean(block?.hash && build?.quoteId === quote.quoteId && build.quoteKind === quote.kind &&
    build.quoteViewId === quote.quoteViewId && build.planHash === quote.planHash &&
    build.snapshotRef?.block?.hash === block.hash &&
    /^[0-9a-f]{64}$/.test(build.bindingHash) && build.binding?.binding_hash === build.bindingHash &&
    tx?.chain_key === quote.chainKey && tx.from === caller && /^0x[0-9a-f]{40}$/.test(tx.to) &&
    /^0x(?:[0-9a-f]{2})+$/.test(tx.data) && tx.value === '0' &&
    boundTx?.chain_key === tx.chain_key && boundTx.from === tx.from && boundTx.to === tx.to &&
    boundTx.data === tx.data && boundTx.value === tx.value &&
    approval?.bindingHash === build.bindingHash && approval.owner === caller && approval.spender === tx.to);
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
  const bytes = await crypto.subtle.digest('SHA-256',new TextEncoder().encode(json));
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
  const maxHops=fields.constraints?.maxHops;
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
  if (!globalThis.crypto?.subtle) throw new Error('核对交易计划需要 HTTPS 或本机浏览器环境');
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

export function evmPreparedSimulationAvailable(quote,chain) {
  const pools=evmPreparationPools(quote,chain);
  return pools.length>0 && pools.every(p=>p.execution?.evmIndependentLocalSimulation===true);
}
export function evmPreparedEvidenceMatches(quote,preparation,evidence,unsignedHash) {
  const kind=quote?.kind||'EXACT_IN';
  const component=kind==='EXACT_OUT'?preparation?.component?.preparation:preparation?.component;
  const result=evidence?.preparedExecution;
  return Boolean(quote && preparation?.ready && result && /^[0-9a-f]{64}$/.test(unsignedHash)
    && evidence.quoteKind===kind && evidence.quoteId===quote.quoteId && evidence.planHash===quote.planHash
    && evidence.quoteViewId===quote.quoteViewId && preparation.quoteViewId===quote.quoteViewId
    && evidence.apiPreparationHash===preparation.preparationHash
    && evidence.rpcPreparationHash===preparation.rpcPreparation?.rpc_preparation_hash
    && result.preparation_hash===component?.preparation_hash && result.unsigned_transaction_hash===unsignedHash
    && (kind!=='EXACT_OUT'||result.exact_out_preparation_hash===preparation.component?.exact_out_preparation_hash)
    && evidence.verification?.success===true && evidence.verified===false
    && evidence.authority==='PROVIDED_LOCAL_STATE' && evidence.fees?.chainFeeCompleteness==='LOCAL_EVM_ONLY'
    && result.simulation?.verified===false && result.simulation?.matches_plan===true
    && result.simulation?.actual_input_consumed===preparation.requiredInput
    && result.simulation?.actual_buy_amount===quote.grossBuyAmount);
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
export function failedFeeText(receipt) {
  const f=receipt?.failureFee;
  if(!f) {
    if(receipt?.error?.code==='ONCHAIN_TRANSACTION_FAILED'&&receipt.state==='RECEIPT_PENDING')return ' · 失败交易网络费待核验';
    if(receipt?.error?.code==='ONCHAIN_TRANSACTION_FAILED'&&receipt.state==='SETTLEMENT_MISMATCH')return ' · 失败交易网络费不可用：费用或余额核验未通过';
    if(receipt?.state==='FAILED')return ' · 失败交易网络费不可用：尚无已核验费用记录';
    return '';
  }
  const amount=v=>typeof v==='string'&&/^(0|[1-9][0-9]*)$/.test(v)&&v.length<=20&&BigInt(v)<(1n<<64n);
  const hash=v=>typeof v==='string'&&/^[a-f0-9]{64}$/.test(v);
  const failure=f.onchainError?.InstructionError;
  const valid=['FAILED','RECEIPT_PENDING'].includes(receipt.state)&&receipt.confirmationStatus===(receipt.state==='FAILED'?'finalized':'confirmed')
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
  if(!valid)return ' · 失败交易网络费不可用：费用证据与当前失败回执不一致';
  return ` · RPC回执失败交易网络费 ${f.networkFeeNative} lamports（${receipt.state==='FAILED'?'已最终确认':'待最终确认'}） · 付款人SOL净变动 ${f.payerLamportDelta} lamports · 已报告余额回滚一致 · 留存租金押金 0 lamports · 失败收付不计为成交净额`;
}

const isAmount = value => typeof value === 'string' && /^(0|[1-9][0-9]{0,77})$/.test(value) && BigInt(value) < (1n << 256n);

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
    costs.bindingHash === economics?.bindingHash && economics.payerNetNativeDebit === costs.payerNetNativeDebit &&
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
  return amount.chainFeeCompleteness === 'LOCAL_EVM_ONLY' && quote.chainKey.startsWith('evm:') &&
    (quote.executionSelectionHash ? sharedExecutionMatches(quote) : source.kind === 'SAME_SELECTED_PLAN_LOCAL_EXECUTION') &&
    costs.chainKey === quote.chainKey && costs.nativeUnit === 'EVM_NATIVE_ATOMS' &&
    !!costs.bindingHash && costs.bindingHash === source.bindingHash && costs.bindingHash === economics?.bindingHash &&
    isAmount(costs.payerNetNativeDebit) && costs.payerNetNativeDebit === economics.payerNetNativeDebit &&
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
  ['SOLANA_CANDIDATE_FEE_BANK_MOVED','Solana 计费快照已变更'],
]);

export function quoteFeeRows(quote) {
  const {feeAdjustedAmount: amount, costs, unavailableReason} = quote;
  const rows = [['完整净额', '不可用 · ' + (netReasons.get(unavailableReason) ?? unavailableReason)]];
  if (costs?.nativeUnit === 'LAMPORTS' && isAmount(costs.networkFeeNative)) {
    rows.push(['消息网络费', costs.networkFeeNative + ' lamports']);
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
      (!verified && costs.chainFeeCompleteness !== 'LOCAL_EVM_ONLY')) return false;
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
  rows.push(['执行所需最低起始余额', `${funding.minimumOpeningBalanceNative} wei`],
    ['付款人预计原币支出', `${funding.totalNetDebitNative} wei`],
    ['报价排序依据', quote.quality.costRanking.costAdjustmentApplied ? '计入已折算的网络费' : '按毛额比较']);
  return rows;
}
