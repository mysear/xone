import {baseFundingApproval,lfjFundingApproval,lfjApprovalReceiptText,routerBalanceProofRequired,solanaIntermediatePlan,solanaReplayBinding,solanaReplayMatches,encodeSolanaIntent,decodeSolanaIntent,solanaIntentMatches,pinSolanaTerminal,decodeSolanaIntents,encodeSolanaIntents,solanaIntentLimit} from './model.js?v=solana-dispatch';
import {createWalletRegistry,connectWallet,signPreparedTransaction,walletConnectionMatches} from './wallet.js';
import {pancakeTrackedPageMatches, pancakeReceiptRequest, pancakeReceiptText, pancakeRegistration, pancakeRegisteredPoolsMatch, evmRegistrationRecord, observationMatches, evmRegistrationFees, evmRegistrationRequest, evmRegistrationPreview, evmRegistrationRequestSigned, evmRegistrationResult, evmTrackedPageMatches, evmReceiptText, evmReceiptStates, receiptStates as states, trackedPageMatches, receiptUpdateMatches, solanaReceiptSource, executionBindingMatches, executionBindingRows, headPolicy, encodeQuoteRequest, parseQuoteResponse, quoteFreshnessMatches, quoteFreshnessRows, quoteRequest, quoteStateMessage, quoteBudgetText, retryAfterSeconds, quoteVerificationMatches, quoteFeesMatch, quoteFeeRows, sharedSingleRouteRows, orderedSingleRouteRows, solanaSingleRouteRows, quoteFundingRows, positiveInteger, boundedInteger, minimumQuoteHops, routeView, v3BuildAvailable, v3BuildMatches,isOpV3Chain,v3SignedFeesMatch, tridentBuildAvailable, tridentBuildMatches, singleBuildAvailable, singleBuildMatches, encodeTransactionTemplate, estimateCandidatePools, poolQuoteModes, poolCombinationText, poolSnapshotPath, poolSnapshotMatches, snapshotView, snapshotHistoryGaps, snapshotTimestamp, protocolBindingsMatch, singlePreparationPool, solanaPreparationMatches, solanaPriorityText, solanaAtomicPreparationAvailable, solanaAtomicPreparationMatches, solanaAtomicSimulationAvailable, preparedReviewMatches, preparedSignatureRequest, preparedSignatureMatches, directV2PreparationPool, directV2PreparationMatches, evmPreparationPools, evmPreparationMatches, evmPreparedSimulationAvailable, evmPreparedEvidenceMatches, router02FailureText, evmFeeRequest, nativeEconomicsText, failedFeeText, escapeHtml as esc} from './model.js?v=solana-dispatch';
const $ = id => document.getElementById(id);
const params = new URLSearchParams(location.search);
const state = {metadata:{chains:[]}, optionsSeq:0, quoteSeq:0, prepareSeq:0, estimating:false, estimate:null, quote:null, preparation:null, transactionTemplate:null, independent:null, independentAbort:null, timer:null, debounce:null, optionsAbort:null, quoteAbort:null, prepareAbort:null};
const walletState={wallets:[],connection:null,unsubscribe:null,signed:null,receipt:null,receiptBase:null,receiptSeq:0,timer:null,submitting:false,signing:false};
const apiBase = $('apiBase');
const maxHopsInput = $('maxHops');
let preferredMaxHops = maxHopsInput.defaultValue;
// Site storage is optional. In particular a blocked write cannot decide
// whether a wallet submission was sent or whether to send it again.
function saveSession(key,value) {
  try {sessionStorage.setItem(key,value);} catch { /* Keep the in-memory state. */ }
}
let storedBase;
try {
  storedBase=localStorage.getItem('xone-api-base');
  localStorage.removeItem('xone-api-token');
} catch { /* Storage disabled. */ }
apiBase.value = params.get('api') || storedBase || 'http://127.0.0.1:8080';
function base() {
  const url = new URL(apiBase.value);
  if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || url.search || url.hash) throw new Error('Router 地址必须是 HTTP(S) 地址');
  return url.href.replace(/\/$/, '');
}
function restoreToken() {
  $('apiToken').value='';
  try { $('apiToken').value=sessionStorage.getItem(`xone-api-token:${base()}`) || ''; }
  catch { /* A new Router starts without a token if storage is unavailable. */ }
}
restoreToken();
function badge(id, text, kind='muted') { $(id).textContent=text; $(id).className=`badge ${kind}`; }
function error(message='') { $('error').textContent=message; }
function clearQuoteAmounts(amountChanged, maxSellChanged) {
  if (amountChanged) $('amount').value='';
  if (maxSellChanged) $('maxSell').value='';
}
function chain() {return state.metadata.chains.find(c => c.chainKey === $('chainKey').value);}
function fill(id, values, wanted=$(id).value) {
  $(id).replaceChildren(...values.map(v => new Option(typeof v==='string'?v:v.label, typeof v==='string'?v:v.value)));
  if ([...$(id).options].some(o=>o.value===wanted)) $(id).value=wanted;
}
function templateExpired(q) {
  // EVM calldata uses whole seconds, even when the quote has subsecond TTL.
  return Date.now()>=Math.floor(q.validity.expiresAtMs/1000)*1000;
}
function templateValidator(q) {
  if ($('v3LocalTemplate').checked) return v3BuildAvailable(q,chain())?v3BuildMatches:null;
  if (tridentBuildAvailable(q,chain())) return tridentBuildMatches;
  if (singleBuildAvailable(q,chain())) return singleBuildMatches;
  return null;
}
function resetPreparation(message='') {
  clearEvmApproval();
  clearDirectV2Review();
  $('directV2WalletReview').hidden=true;
  resetRouter02Review();
  clearPreparedVerification();
  ++state.prepareSeq;
  if(registration.pending && registration.pending===state.prepareAbort) clearRegistration('报价条件已变化，请重新取价。');
  state.prepareAbort?.abort();
  state.independentAbort?.abort();
  state.preparation=null;
  state.directV2=null;
  state.approvalFunding=null;
  state.baseFundingPending=false;
  state.transactionTemplate=null;
  $('downloadButton').textContent='下载待签名交易';
  state.independent=null;
  resetWalletSigning();
  $('downloadButton').disabled=true;
  $('independentButton').disabled=true;
  $('independentButton').textContent='独立本地模拟';
  $('v3WalletReview').hidden=true;
  clearV3Signed();
  $('v3SignedPanel').hidden=true;
  $('v3SignedRouter').textContent='';
  $('v3SignTerms').textContent='';
  setV3ReceiptHash(null);
  $('v3SaveReceipt').disabled=false;
  $('v3WalletStatus').textContent='';
  $('pancakeProofOption').hidden=true;
  $('pancakeSourceMode').value='local';
  $('preparation').textContent=message;
}
function invalidateExecution(message='') {
  invalidateCurrentRegistration();
  const hadQuote=Boolean(state.quote);
  state.quote=null;
  resetPreparation(message);
  if (hadQuote && state.estimate) renderQuote(state.estimate);
  if (hadQuote && !state.estimate) {
    $('result').className='empty';
    $('result').textContent='请计算兑换量或重新获取交易报价';
    $('resultHeading').textContent='兑换量估算';
  }
  modes();
  updateExecutionButton();
}
function invalidate(message='输入或状态已变化，请重新计算') {
  invalidateCurrentRegistration();
  $('stateNotice').textContent='';
  ++state.quoteSeq;
  state.quoteAbort?.abort();
  clearTimeout(state.debounce);
  state.estimating=false;
  state.estimate=null;
  state.quote=null;
  resetPreparation();
  updateExecutionButton();
  $('resultHeading').textContent='兑换量估算';
  $('result').className='empty'; $('result').textContent=message; $('quoteTime').textContent='—';
}
let retryAt=0;
function coolingDown() {
  return performance.now()<retryAt;
}
function renderCooldown() {
  const seconds=Math.ceil((retryAt-performance.now())/1000);
  const notice=$('retryNotice');
  notice.hidden=seconds<=0;
  notice.textContent=seconds>0 ? `Router 限流，请等待 ${seconds} 秒再试。不会自动重发本次请求。` : '';
}
function connectionKey() {return apiBase.value+'\n'+$('apiToken').value;}
let connectionRevision={key:connectionKey(),address:apiBase.value};
class QuoteStateError extends Error {}
class ReceiptJournalLimit extends Error {}
function receiptError(code) {
  return code==='RECEIPT_JOURNAL_LIMIT'
    ? '回执日志容量受限（RECEIPT_JOURNAL_LIMIT），请联系管理员并按原签名或交易哈希核查，勿重签或重发'
    : code;
}
async function request(path, {isCurrent, quoteChainKey, ...options}={}, keepRaw=false) {
  const connection=connectionRevision;
  // A text input can change before blur commits the new Router and its token.
  if (connection.key!==connectionKey()) throw new Error('请先确认 Router 地址和令牌');
  const token=$('apiToken').value.trim();
  const response=await fetch(`${base()}${path}`, {...options, redirect:'error', headers:{...(token?{Authorization:`Bearer ${token}`} : {}), ...(options.body?{'Content-Type':'application/json'}:{}), ...options.headers}});
  const raw=await response.text(); let body;
  try {body=(quoteChainKey || path==='/v1/quote-options') && response.ok ? parseQuoteResponse(raw) : JSON.parse(raw);} catch {
    if (response.status!==429) throw new Error(`Router 返回非 JSON 响应（HTTP ${response.status}）`);
  }
  if (response.status===429) {
    const seconds=retryAfterSeconds(response.headers.get('Retry-After'));
    if (!options.signal?.aborted && connection===connectionRevision && connection.key===connectionKey() &&
        (!isCurrent || isCurrent())) {
      retryAt=Math.max(retryAt,performance.now()+seconds*1000);
      clearTimeout(state.debounce);
      renderCooldown();
    }
    throw new Error(`Router 请求受限（${body?.error || 'HTTP 429'}），要求间隔 ${seconds} 秒。`);
  }
  if (response.status===503 && quoteChainKey) {
    const message=quoteStateMessage(quoteChainKey,body);
    if (message) throw new QuoteStateError(message);
  }
  if (!response.ok && body?.error==='RECEIPT_JOURNAL_LIMIT') throw new ReceiptJournalLimit(receiptError(body.error));
  if (!response.ok) throw new Error(body?.error || body?.message || `HTTP ${response.status}`);
  return keepRaw ? {body, raw} : body;
}
let poolSelection = null;
function closePoolSnapshot() {
  poolSelection?.controller.abort();
  poolSelection = null;
  $('poolSnapshot').hidden = true;
  $('poolSnapshotDetails').hidden = true;
  $('poolSnapshotDetails').open = false;
  for (const id of ['poolSnapshotStatus', 'poolSnapshotSummary', 'poolSnapshotJson']) $(id).textContent = '';
}
function selectedPoolIsCurrent() {
  const c = chain();
  const pool = c?.pools?.find(p => p.poolId === poolSelection.id);
  return poolSnapshotPath(c, pool) === poolSelection.path &&
    c.graphVersion === poolSelection.graphVersion && c.snapshotRef?.block?.hash === poolSelection.blockHash;
}
async function showPoolSnapshot(id) {
  const c = chain();
  const pool = c?.pools?.find(p => p.poolId === id);
  const path = poolSnapshotPath(c, pool);
  if (!path) return;
  closePoolSnapshot();
  const controller = new AbortController();
  poolSelection = {id, path, controller, graphVersion:c.graphVersion, blockHash:c.snapshotRef?.block?.hash};
  const current = () => poolSelection?.controller === controller && selectedPoolIsCurrent();
  const panel = $('poolSnapshot');
  panel.hidden = false;
  $('poolSnapshotStatus').textContent = '正在读取 ' + id;
  panel.scrollIntoView({block: 'nearest'});
  const timeout = setTimeout(() => controller.abort(new DOMException('池快照请求超时', 'TimeoutError')), 10000);
  try {
    const {body, raw} = await request(path, {signal: controller.signal, cache: 'no-store'}, true);
    if (!current()) return;
    if (!poolSnapshotMatches(body, c, pool)) throw new Error('快照与当前池视图不一致');
    $('poolSnapshotStatus').textContent = pool.protocol + ' · ' + id;
    $('poolSnapshotSummary').textContent = [
      snapshotView(body) + ' · ' + (body.available ? '可报价' : body.unavailableReason || '不可报价'),
      '区块哈希 ' + body.snapshotRef.block.hash,
      '池状态 SHA-256 ' + body.stateHash,
    ].join('\n');
    // Preserve the response verbatim, including u64 fields beyond JS safe integers.
    $('poolSnapshotJson').textContent = raw;
    $('poolSnapshotDetails').hidden = false;
  } catch (e) {
    if (current()) $('poolSnapshotStatus').textContent = '无法读取 ' + id + '（' + e.message + '）。请刷新链和池后重试。';
  } finally {
    clearTimeout(timeout);
  }
}
$('poolTable').addEventListener('click', event => {
  const button = event.target.closest('button[data-pool-id]');
  if (button) showPoolSnapshot(button.dataset.poolId);
});
$('poolSnapshotClose').addEventListener('click', closePoolSnapshot);
for (const input of [apiBase, $('apiToken')]) input.addEventListener('input', closePoolSnapshot);
$('poolSnapshotCopy').addEventListener('click', async () => {
  const selection = poolSelection;
  if (!selection || !selectedPoolIsCurrent() || $('poolSnapshotDetails').hidden) return;
  let result = '已复制完整响应';
  try {
    await navigator.clipboard.writeText($('poolSnapshotJson').textContent);
  } catch {
    result = '复制失败，请手动选择下方 JSON';
  }
  if (selection === poolSelection) $('poolSnapshotStatus').textContent = selection.id + ' · ' + result;
});
function renderPools() {
  const c=chain(); const pools=c?.pools || [];
  if (poolSelection && !selectedPoolIsCurrent()) closePoolSnapshot();
  const snapshotButton = pool => poolSnapshotPath(c, pool)
    ? `<button type="button" class="secondary" data-pool-id="${esc(pool.poolId)}" aria-controls="poolSnapshot" aria-label="查看 ${esc(pool.poolId)} 快照">查看快照</button>`
    : '—';
  $('poolHeading').textContent=c?`${c.chainKey} 已发布池`:'Router 已发布池';
  $('poolCount').hidden=!c;
  $('poolCount').textContent=`${pools.filter(pool=>pool.available).length} / ${pools.length} 个可报价`;
  $('chainSnapshot').hidden=!c?.snapshotRef?.block;
  $('chainSnapshot').textContent=c?.snapshotRef?.block
    ? `池图快照 ${snapshotView(c)} · 链上时间 ${snapshotTimestamp(c.snapshotRef) ?? '未提供'}`
    : '';
  $('chainVersion').textContent=c?`图版本：${c.graphVersion ?? '—'} · View：${c.viewId ?? '—'} · 协议：${(c.protocols||[]).join(', ')||'—'}`:'';
  const modesCell = pool => {
    const combination = poolCombinationText(pool, c.chainKey);
    return esc(poolQuoteModes(pool)) + (combination ? `<br><small>${esc(combination)}</small>` : '');
  };
  const executionLabel = pool => {
    const e=pool.execution;
    if (pool.available && e?.directV2Preparation===true) {
      return e.evmPreparation?'可准备待签名交易（原路由器或 DirectV2）':'可准备待签名交易（DirectV2 单池）';
    }
    if (e?.preparation || e?.evmPreparation) return '可准备待签名交易';
    return e?.v3LocalBuild?(isOpV3Chain(c.chainKey)?'可构建 V3 历史回放模板':'可本地模拟 V3 交易模板'):pool.capabilities?.executionBlocker||'执行未接入';
  };
  $('poolTable').innerHTML=pools.length?`<table><thead><tr><th>协议</th><th>池快照</th><th>Adapter</th><th>协议视图 / 能力</th><th>Token0</th><th>Token1</th><th>报价模式</th><th>状态</th><th>Pool</th></tr></thead><tbody>${pools.map(p=>`<tr><td>${esc(p.protocol)}</td><td>${snapshotButton(p)}</td><td>${esc(p.adapterVersion)}</td><td>${esc(p.protocolViewId||'—')}<br>${esc(p.capabilities?.modelVersion||'—')}<br>${esc(executionLabel(p))}</td><td>${esc(p.token0)}</td><td>${esc(p.token1)}</td><td>${modesCell(p)}</td><td>${esc(p.available?'可用':p.unavailableReason||'不可用')}</td><td>${esc(p.poolId)}</td></tr>`).join('')}</tbody></table>`:'<p class="muted">当前链没有已发布池。</p>';
}
function modes() {
  const evm=chain()?.chainKey?.startsWith('evm:')===true;
  $('executionAddressHint').textContent=evm
    ? '调用方和收款方都须填写非零小写 EVM 地址（0x 加 40 位十六进制字符）。'
    : '获取交易报价时填写调用方和收款方。';
  const atomic=solanaAtomicPreparationAvailable(state.quote||state.estimate,chain());
  const v3=$('v3LocalTemplate');
  const showV3=evm && $('quoteVerification').value==='FAST' && chain().pools?.some(p=>p.available && p.execution?.v3LocalBuild);
  v3.closest('label').hidden=!showV3;
  $('v3TemplateHint').textContent=isOpV3Chain(chain()?.chainKey)?
    '构建 Uniswap V3 历史回放模板（签名前仅预留费用，签名后本地模拟，不广播）':
    ['evm:137','evm:43114'].includes(chain()?.chainKey)?
    '构建 Uniswap V3 交易模板（仅模拟上海升级 EVM 的部分功能，未验证主网结算）':
    '本地模拟并构建 Uniswap V3 交易模板（使用服务端模拟费率，可选钱包签名，默认不广播）';
  if (!showV3) v3.checked=false;
  $('evmFeeOptions').hidden=!evm || v3.checked;
  const direct=$('directV2Choice');
  const dual=evm && !v3.checked && chain().pools?.some(p=>p.available &&
    p.execution?.directV2Preparation===true && p.execution.evmPreparation===true &&
    [p.token0,p.token1].includes($('sellToken').value) && [p.token0,p.token1].includes($('buyToken').value));
  direct.closest('label').hidden=!dual;
  if(!dual) direct.checked=false;
  for(const id of ['sourceAccount','destinationAccount','createDestinationAta','wrapSourceSol','refundWrappedSource','unwrapDestinationSol','simulatePreparation']) $(id).closest('label').hidden=evm||atomic;
  document.querySelector('.wallet-panel').hidden=evm;
  const c=chain(); const exactOut=(c?.pools||[]).some(p=>p.available && (p.quoteModes||[]).includes('EXACT_OUT'));
  const exactOption=$('quoteKind').querySelector('option[value="EXACT_OUT"]'); exactOption.disabled=!exactOut;
  if (!exactOut && $('quoteKind').value==='EXACT_OUT') $('quoteKind').value='EXACT_IN';
  const displayed=state.quote||state.estimate;
  const preparedPool=singlePreparationPool(displayed,c);
  const executionPools=displayed?(preparedPool?[preparedPool]:[]):(c?.pools||[]).filter(p=>p.available&&(p.directions||[]).some(d=>d.sellToken===$('sellToken').value&&d.buyToken===$('buyToken').value));
  const wrapAllowed=$('sellToken').value==='So11111111111111111111111111111111111111112' && executionPools.some(p=>p.execution?.wrapSourceSol);
  $('wrapSourceSol').disabled=!wrapAllowed;if(!wrapAllowed)$('wrapSourceSol').checked=false;
  const createAllowed=$('buyToken').value!=='native:solana:sol' && executionPools.some(p=>p.execution?.createDestinationAta);$('createDestinationAta').disabled=!createAllowed;if(!createAllowed)$('createDestinationAta').checked=false;
  const refundAllowed=wrapAllowed && $('wrapSourceSol').checked && !$('sourceAccount').value.trim();
  $('refundWrappedSource').disabled=!refundAllowed;if(!refundAllowed)$('refundWrappedSource').checked=false;
  const unwrapAllowed=$('buyToken').value==='So11111111111111111111111111111111111111112' && executionPools.some(p=>p.execution?.unwrapDestinationSol) && $('caller').value.trim()!=='' && $('caller').value.trim()===$('recipient').value.trim() && !$('destinationAccount').value.trim() && !$('createDestinationAta').checked;
  $('unwrapDestinationSol').disabled=!unwrapAllowed;if(!unwrapAllowed)$('unwrapDestinationSol').checked=false;

  const exact=$('quoteKind').value==='EXACT_OUT';
  $('amountText').textContent=exact?'目标买入数量（最小单位整数）':'卖出数量（最小单位整数）';
  $('maxSellLabel').classList.toggle('hidden',!exact);
  $('maxSell').required=exact;
}
function tokens() {
  const c=chain(); fill('sellToken',c?.tokens||[]); fill('buyToken',c?.tokens||[]);
  if ($('sellToken').value===$('buyToken').value && $('buyToken').options.length>1) $('buyToken').selectedIndex=1;
  modes(); renderPools(); badge('stateBadge',c?.ready?'可报价':'未就绪',c?.ready?'ok':'bad');
  $('calculateButton').disabled=!c?.ready;
  const hopLimit=state.metadata.limits?.maxHops;
  maxHopsInput.disabled=!c?.ready;
  if (maxHopsInput.max!==(hopLimit?.toString() ?? '')) {
    maxHopsInput.max=hopLimit?.toString() ?? '';
    maxHopsInput.value=hopLimit && Number(preferredMaxHops)>hopLimit ? String(hopLimit) : preferredMaxHops;
  }
  $('hopLimit').textContent=c?.ready ? `Router 允许 1–${hopLimit} 跳` : '';
}
function schedule() {
  clearTimeout(state.debounce);
  if (coolingDown()) return;
  if (!$('autoQuote').checked || !chain()?.ready || !/^[0-9]+$/.test($('amount').value) || /^0+$/.test($('amount').value)) return;
  state.debounce=setTimeout(()=>{
    if (!coolingDown() && connectionKey()===connectionRevision.key) $('quoteForm').requestSubmit();
  },700);
}
function v3Capabilities(metadata) {
  return encodeTransactionTemplate((metadata?.pools??[])
    .filter(pool=>pool.available && pool.execution?.v3LocalBuild)
    .map(pool=>[pool.poolId,pool.transactionBuildEndpoint,pool.quoteModes,pool.estimateOnlyQuoteModes,pool.execution.v3LocalBuild,
      pool.execution.v3SignedCheck,pool.execution.localSimulationModel??null]));
}
function directV2Capabilities(metadata) {
  return encodeTransactionTemplate((metadata?.pools??[])
    .filter(p=>p.available && p.execution?.directV2Preparation)
    .map(p=>[p.poolId,p.protocol,p.token0,p.token1,p.execution.evmPreparation,
      p.execution.directV2PreparationEndpoint,p.execution.directV2Router]));
}
async function loadOptions(silent=false) {
  if (connectionRevision.key!==connectionKey()) return;
  if (silent && (state.optionsLoading || coolingDown())) return;
  state.optionsLoading=true;
  const seq=++state.optionsSeq; state.optionsAbort?.abort(); state.optionsAbort=new AbortController();
  const controller=state.optionsAbort;
  const timeout=setTimeout(()=>controller.abort(new DOMException("Router 连接超时","TimeoutError")),10000);
  if (!silent) badge('healthBadge','连接中…');
  try {
    const old=chain(); const oldId=old?.viewId; const selected=$('chainKey').value;
    const address=base(), credential=$('apiToken').value;
    const data=await request('/v1/quote-options',{signal:controller.signal});
    if (seq!==state.optionsSeq || address!==base() || credential!==$('apiToken').value) return;
    if (!Array.isArray(data.chains)) throw new Error('元数据响应缺少 chains');
    if (!Number.isSafeInteger(data.limits?.maxHops) || data.limits.maxHops<1) throw new Error('Router 返回的最大跳数无效');
    state.metadata=data;
    fill('chainKey',data.chains.map(c=>({
      value:c.chainKey,
      label:`${c.chainKey} · ${c.pools?.length ?? 0} 个池${c.ready?'':'（未就绪）'}`,
    })),$('chainKey').value);
    const next=chain();
    const chainChanged=selected!==next?.chainKey;
    // A backend can revoke local execution without changing the pool view.
    // Compare before tokens() resets hidden controls, and cancel any pending quote.
    const v3Changed=$('v3LocalTemplate').checked && v3Capabilities(old)!==v3Capabilities(next);
    const changed=v3Changed || directV2Capabilities(old)!==directV2Capabilities(next) ||
      oldId!==next?.viewId || chainChanged || old?.ready!==next?.ready || !protocolBindingsMatch(state.estimate,next) || !protocolBindingsMatch(state.quote,next);
    const oldSell=$('sellToken').value, oldBuy=$('buyToken').value, oldHops=maxHopsInput.value;
    const oldKind=$('quoteKind').value;
    tokens(); badge('healthBadge','已连接','ok');
    const sellChanged=oldSell!==$('sellToken').value;
    const buyChanged=oldBuy!==$('buyToken').value;
    const kindChanged=oldKind!==$('quoteKind').value;
    clearQuoteAmounts(
      chainChanged || kindChanged || (oldKind==='EXACT_OUT' ? buyChanged : sellChanged),
      chainChanged || kindChanged || sellChanged,
    );
    if (changed || sellChanged || buyChanged || kindChanged || oldHops!==maxHopsInput.value) {invalidate('报价条件已更新，请重新计算'); schedule();}
    if (!next?.ready) invalidate('当前链未就绪，等待解析状态恢复');
    try {localStorage.setItem('xone-api-base', address);} catch { /* Storage disabled. */ }
    saveSession(`xone-api-token:${address}`, credential);
    const pageUrl = new URL(location.href);
    if (pageUrl.searchParams.has('api') && pageUrl.searchParams.get('api') !== address) {
      pageUrl.searchParams.set('api', address);
      history.replaceState(history.state, '', pageUrl);
    }
    resumeReceipt();
    refreshWalletActions();
  } catch (e) {
    if (seq!==state.optionsSeq || e.name==='AbortError') return;
    badge('healthBadge','连接失败','bad'); badge('stateBadge','状态不可确认','bad');
    state.metadata={chains:[]}; tokens(); invalidate('连接失败，旧报价已撤销'); error(e.message);
  } finally {clearTimeout(timeout);if(seq===state.optionsSeq)state.optionsLoading=false;}
}
function makeRequest() {
  if (!chain()?.ready) throw new Error('当前链没有可报价状态');
  if ($('sellToken').value===$('buyToken').value) throw new Error('买卖币种不能相同');
  const exact=$('quoteKind').value==='EXACT_OUT';
  const body={chainKey:$('chainKey').value,kind:exact?'EXACT_OUT':'EXACT_IN',sellToken:$('sellToken').value,buyToken:$('buyToken').value,slippageBps:boundedInteger($('slippageBps').value,0,10000,'滑点'),verification:'FAST',constraints:{maxHops:boundedInteger(maxHopsInput.value,1,state.metadata.limits.maxHops,'最大跳数')}};
  const ageLimit=$('maxAgeBlocks').value.trim();
  if (ageLimit) body.statePolicy=headPolicy(ageLimit);
  if (exact) {body.buyAmount=positiveInteger($('amount').value,'目标买入数量');body.maxSellAmount=positiveInteger($('maxSell').value,'最大卖出数量');}
  else body.sellAmount=positiveInteger($('amount').value,'卖出数量');
  return body;
}
function evmFees() {
  return evmFeeRequest($('evmGasLimit').value,$('evmMaxFee').value,$('evmPriorityFee').value,$('evmFeeBudget').value);
}
function preparedEvmFields(){
  return {...makeRequest(),caller:$('caller').value.trim(),recipient:$('recipient').value.trim(),
    verification:$('quoteVerification').value};
}
function useDirectV2(q) {
  const pool=q && directV2PreparationPool(q,chain());
  return Boolean(pool && (!pool.execution.evmPreparation || $('directV2Choice').checked));
}
async function checkDirectV2(p,q) {
  if (!useDirectV2(q) || !await directV2PreparationMatches(p,q,preparedEvmFields(),chain(),evmFees())) {
    throw new Error('DirectV2 交易准备与当前报价、账户或费用不一致');
  }
  validateQuoteView(q);
  if (templateExpired(q)) throw new Error('DirectV2 交易已过期，请重新检查');
}
function directV2Text(p) {
  const op=p.opFees;
  const summary=p.ready?'核验通过，可下载待签名交易':'准备受阻 · '+p.blockers.join(', ')+'。请核实余额和授权后重新准备';
  const fees=op
    ? '执行费预留 '+op.execution_reserve+' wei · L1 数据费估算 '+op.l1_data_fee+' wei（预留上限 '+op.l1_fee_upper_bound+' wei） · 运营商费用 '+op.operator_fee+' wei'
    : p.executor.chain_key==='evm:56'?'仅预留执行费':'L1 数据费和运营商费用尚未取得';
  return [
    'DirectV2 · '+summary+' · 未签名、未广播',
    p.executor.chain_key+' · 固定块 '+p.snapshotRef.block.number_or_slot+' · 执行器 '+p.executor.target,
    '付款人 '+p.caller+' · 收款人 '+p.recipient,
    '成交时扣款 '+p.requiredInput+' · 预计到账 '+p.grossBuyAmount+' · 未用预算 '+p.unusedInputBudget+'（代币最小单位）',
    '已授权 '+p.callerApproval.observedAllowance+' · 所需授权 '+p.callerApproval.requiredInput+
      (p.allowancePolicy.mode==='PRESERVE_MAX'?' · 最大授权保持不变，有限授权逐笔扣减':' · 授权逐笔扣减'),
    fees+' · 当前预留 '+p.maxNetworkFee+' wei',
    '仅核对节点预检结果，尚未独立验证执行和实际链上费用。'
  ].join('\n');
}
async function checkPreparation(prepared,q) {
  if (q.chainKey.startsWith('solana:')) {
    if (!await solanaPreparationMatches(prepared,q,$('caller').value.trim())) {
      throw new Error('Solana 交易准备、费用或指令与报价不一致');
    }
    validateQuoteView(q);
    return;
  }
  if (!await evmPreparationMatches(prepared,q,preparedEvmFields(),chain(),evmFees())) {
    throw new Error('EVM交易准备与当前报价、账户或费用不一致');
  }
  validateQuoteView(q);
  if (templateExpired(q)) throw new Error('EVM交易已过期，请重新检查');
}
function preparationAvailable(q=state.quote) {
  return Boolean(q&&(directV2PreparationPool(q,chain()) || evmPreparationPools(q,chain()).length ||
    solanaAtomicPreparationAvailable(q,chain()) || singlePreparationPool(q,chain())?.execution?.preparation));
}
function updateExecutionButton() {
  const button=$('prepareButton');
  button.disabled=state.estimating || !chain()?.ready || state.baseFundingPending || Boolean(approvalReview?.v3 || approvalReview?.funding);
  const approvalButton=$('v3ApprovalQuote');
  approvalButton.hidden=!$('v3LocalTemplate').checked || !routerBalanceProofRequired(chain()?.chainKey) ||
    $('quoteVerification').value!=='FAST' || Boolean(state.transactionTemplate);
  approvalButton.disabled=button.disabled || approvalButton.hidden;
  const baseApproval=$('baseApprovalQuote');
  baseApproval.hidden=chain()?.chainKey!=='evm:8453' || $('quoteVerification').value!=='FAST' ||
    $('v3LocalTemplate').checked || $('directV2Choice').checked ||
    !chain().pools?.some(p=>p.available && p.protocol==='aerodrome-slipstream-context' &&
      [p.token0,p.token1].includes($('sellToken').value) && [p.token0,p.token1].includes($('buyToken').value));
  baseApproval.disabled=button.disabled || baseApproval.hidden;
  const quote=state.quote||state.estimate;
  button.textContent=$('v3LocalTemplate').checked?(isOpV3Chain(quote?.chainKey)?'构建 V3 历史回放模板':'模拟并构建 V3 模板'):useDirectV2(quote)?'准备 DirectV2 交易':templateValidator(quote)?'构建交易模板':
    preparationAvailable(quote)?'检查执行账户':'获取交易报价';
}
function showQuoteStateFailure(message) {
  // A request can have a tighter freshness limit than the chain metadata.
  invalidate('没有可用报价');
  modes();
  error('');
  $('stateNotice').textContent=message;
  badge('stateBadge','报价状态不可用','bad');
}
async function fetchQuote(fields, controller) {
  const {path,body}=quoteRequest(fields);
  const timeout=setTimeout(()=>controller.abort(),35000);
  try {
    const quote=await request(path,{
      method:'POST',body:encodeQuoteRequest(body),signal:controller.signal,quoteChainKey:fields.chainKey
    });
    if (!quoteVerificationMatches(fields,quote)) throw new Error('报价类型或验证证据与请求不一致');
    if (!quoteFreshnessMatches(fields,quote)) throw new Error('快照年龄、链头观测或有效范围与请求不一致');
    if (!quoteFeesMatch(fields,quote)) throw new Error('报价费用、计价币种或金额与当前方案不一致');
    if (!await executionBindingMatches(fields,quote,chain())) throw new Error('交易计划与请求、执行顺序或费用不一致');
    controller.signal.throwIfAborted();
    return quote;
  } catch (e) {
    if (e.message==='QUOTE_HEAD_UNAVAILABLE') throw new Error('无法核对解析节点的链头（QUOTE_HEAD_UNAVAILABLE），请稍后重试。');
    if (e.message==='BUDGET_EXHAUSTED') throw new Error('报价计算超时（BUDGET_EXHAUSTED），未获得完整报价，请重新计算。');
    if (e.message==='TRAVERSAL_BUDGET_EXHAUSTED') throw new Error('报价达到池状态遍历上限（TRAVERSAL_BUDGET_EXHAUSTED），未能完成本次兑换量计算。');
    throw e;
  } finally {
    clearTimeout(timeout);
  }
}
function validateQuoteView(q) {
  if (q.quoteViewId!==chain()?.viewId || q.chainKey!==$('chainKey').value || !protocolBindingsMatch(q,chain())) {
    throw new Error('报价状态已更新，请重新计算');
  }
}
function renderQuote(q, comparisonRows=[]) {
  badge('stateBadge',q.quality?.budgetExhausted===true?'报价成功，搜索受预算限制':'报价成功','ok');
  const routes=q.routes||[];
  const routeHeading=q.executionSelectionHash?'共享池执行步骤':'本次报价路线';
  const routeCount=q.executionSelectionHash?'步':'条';
  const details=[['快照',snapshotView(q)],['图版本',q.graphVersion],['协议视图',Object.values(q.protocolViewIds||{}).join(' / ')||'—'],['额外到账',q.outputSurplus],['未用输入预算',q.unusedInputBudget],['退款',q.refund]];
  details.push(...quoteFreshnessRows(q),...quoteFeeRows(q),...comparisonRows);
  const history = snapshotHistoryGaps(q);
  if (history) details.push(['快照记录的历史缺口', history]);
  const intermediateSurplus = Object.entries(q.intermediateSurplus || {});
  if (intermediateSurplus.length) {
    details.push(['中间币种余量（最小单位）',
      intermediateSurplus.map(([token, amount]) => `${token}：${amount}`).join(' / ')]);
  }
  const candidates = estimateCandidatePools(q, chain());
  if (candidates.length) {
    details.push(['已保留路线中的池', candidates.map(([protocol, count]) => `${protocol}（${count} 个）`).join(' / ')]);
  }
  const quality = q.quality;
  if (Array.isArray(quality?.candidateScope)) {
    const excluded = Object.keys(quality.excludedPools || {}).length;
    const exclusions = excluded ? ` · 排除 ${excluded} 个池` : '';
    details.push(['候选池范围', `${quality.candidateScope.length} 个池${exclusions}`]);
  }
  const boundObjective = q.kind === 'EXACT_OUT' ? 'REQUIRED_INPUT_LOWER_BOUND' : 'GROSS_OUTPUT_UPPER_BOUND';
  const boundLabel = q.kind === 'EXACT_OUT' ? '所需卖出数量下界' : '买入总量上界';
  for (const [scope, bound] of [
    ['当前快照可报价图', quality?.graphObjectiveBound],
    ['已保留候选路线', quality?.objectiveBound],
  ]) {
    if (bound?.objective === boundObjective && typeof bound.limitAtoms === 'string' &&
        typeof bound.gapAtoms === 'string' && /^\d+$/.test(bound.limitAtoms) && /^\d+$/.test(bound.gapAtoms)) {
      details.push([`${scope}的${boundLabel}（最小单位）`,
        `${bound.limitAtoms} · 与本次报价相差 ${bound.gapAtoms}`]);
    }
  }
  const baseline = quality?.singleRouteBaseline;
  if (baseline?.scope === 'EVALUATED_FEASIBLE_SINGLE_ROUTES_ON_QUOTE_SNAPSHOT') {
    const amount = q.kind === 'EXACT_OUT' ? baseline.requiredSellAmount : baseline.grossBuyAmount;
    if (typeof amount === 'string' && /^\d+$/.test(amount)) {
      details.push([q.kind === 'EXACT_OUT' ? '已评估单路线的最少卖出量（最小单位）'
        : '已评估单路线的最多买入量（最小单位）', amount]);
    }
  }
  const allocation = quality?.allocationSearch;
  const budget=quoteBudgetText(quality);
  if (budget) details.push(['搜索截断', budget]);
  if (Number.isSafeInteger(allocation?.evaluations) && Number.isSafeInteger(allocation.maxEvaluations)) {
    const counts = [
      ['整单', allocation.singleRouteEvaluations],
      ['网格外分片', allocation.offGridEvaluations ?? 0],
    ];
    const independent = allocation.independentGridEvaluations;
    const grid = allocation.gridRefinementEvaluations;
    if (Number.isSafeInteger(independent) && Number.isSafeInteger(grid) && independent > 0 && independent <= grid) {
      counts.splice(1, 0, ['独立池网格', independent], ['其他网格内评估', grid - independent]);
    } else {
      counts.splice(1, 0, ['网格内评估', grid]);
    }
    const breakdown = counts.every(([, count]) => Number.isSafeInteger(count))
      ? `（${counts.map(([label, count]) => `${label} ${count}`).join('，')}）`
      : '';
    details.push(['分配评估次数', `${allocation.evaluations} / ${allocation.maxEvaluations}${breakdown}`]);
    if (Number.isSafeInteger(allocation.unattemptedSingleRoutes) && allocation.unattemptedSingleRoutes > 0) {
      details.push(['未尝试的单路线', allocation.unattemptedSingleRoutes]);
    }
  }
  if (!q.estimateOnly) details.push(['Quote ID',q.quoteId],['计划哈希',q.planHash],...executionBindingRows(q),['最小到账',q.minBuyAmount],['验证',q.verification?.level],...quoteFundingRows(q));
  $('resultHeading').textContent=q.estimateOnly?'兑换量估算':'交易报价';
  $('result').className='';
  $('result').innerHTML=`<div class="metric-grid"><div class="metric"><span>${q.estimateOnly?'预计买入数量':'买入数量'}（最小单位）</span><strong data-testid="buy-amount">${esc(q.grossBuyAmount||q.buyAmount||'—')}</strong></div><div class="metric"><span>${q.estimateOnly?'预计卖出数量':'报价消耗输入'}（最小单位）</span><strong data-testid="sell-amount">${esc(q.requiredSellAmount||q.consumedIn||'—')}</strong></div></div><h3>${routeHeading}（${routes.length} ${routeCount}）</h3>${routes.map((r,i)=>{const settlement=q.routeSettlements?.find(entry=>entry.routeIndex===i);
    const v=routeView(r,settlement);
    const trace=v.settlements?.map(({amount,unit,surplus})=>`${esc(amount)}${surplus? `（另余 ${esc(surplus)}）`:''} ${unit==='bentobox-share'?'BentoBox 份额':'最小单位'}`).join(' → ');
    return `<div class="route"><strong>#${i+1} ${esc(v.protocols.join(' / '))}</strong><br><small>${esc(v.tokens.join(' → '))}<br>Pool: ${esc(v.pools.join(' → '))}<br>input ${esc(v.input)} · output ${esc(v.output)}${trace?`<br>逐跳金额：${trace}`:''}</small></div>`;}).join('')}<div class="details">${details.map(([k,v])=>`<div><b>${esc(k)}：</b>${esc(v??'—')}</div>`).join('')}</div>`;
}
$('quoteForm').addEventListener('submit',async event=>{
  event.preventDefault();
  if (coolingDown()) return;
  invalidate('计算中…'); error(''); const seq=state.quoteSeq;
  state.estimating=true;
  updateExecutionButton();
  try {
    const body=makeRequest(); state.quoteAbort=new AbortController();
    const started=performance.now();
    const q=await fetchQuote(body,state.quoteAbort);
    if (seq!==state.quoteSeq) return;
    validateQuoteView(q);
    if(q.estimateOnly!==true)throw new Error('Router 未返回兑换量估算');
    state.estimate=q;
    modes();
    renderQuote(q);
    $('quoteTime').textContent=`${Math.round(performance.now()-started)} ms`;
  } catch(e) {
    if (seq!==state.quoteSeq) return;
    if (e instanceof QuoteStateError) return showQuoteStateFailure(e.message);
    let message=e.name==='AbortError'?'计算超时':e.message;
    if (e.message==='EXACT_OUT_MAX_INPUT') {
      message='当前搜索范围内，达到目标买入量所需的卖出量超过输入上限。';
    } else if (e.message==='NO_ROUTE') {
      const hops=Number(maxHopsInput.value);
      const kind=$('quoteKind').value;
      const limit=state.metadata.limits.maxHops;
      const minimum=minimumQuoteHops(chain()?.pools||[], $('sellToken').value, $('buyToken').value, kind, limit);
      if (minimum===null) {
        message=kind==='EXACT_OUT'
          ? '当前池图没有支持这对币种和方向的固定输出路线。可试用 ExactIn（固定输入）。'
          : '当前池图没有支持这对币种和方向的固定输入路线。';
      } else if (minimum>hops) {
        message=`当前币对至少需要 ${minimum} 跳，可把最大跳数设为 ${minimum} 后重试。`;
      } else if (kind==='EXACT_OUT') {
        message='当前路线无法满足目标买入数量。请核对目标买入数量和最大卖出数量。';
      } else {
        message='当前路线无法按这个卖出数量报价。请按当前卖出币种的最小单位填写数量。方向互换后，相同整数可能代表不同数量的币。';
      }
    }
    error(message);
    $('result').textContent='没有可用估算';
    badge('stateBadge','报价失败','bad');
  }
  finally {if(seq===state.quoteSeq){state.estimating=false;updateExecutionButton();}}
});
async function prepareTrade(reviewFees=false,approvalOnly=null){
  if (coolingDown() || approvalReview?.v3 || approvalReview?.funding) return;
  const requestedV3=$('v3LocalTemplate').checked;
  if(approvalOnly==='v3' && (!requestedV3 || $('v3ApprovalQuote').disabled || $('v3ApprovalQuote').hidden))return;
  if(approvalOnly==='base'){
    if($('baseApprovalQuote').disabled || $('baseApprovalQuote').hidden) return;
    if(!registrationRouter() || connectionRevision.key!==connectionKey()){
      $('preparation').textContent='请先确认 HTTPS 或本机回环地址的 HTTP Router。';
      return;
    }
    if(registration.pending || registration.signing || registration.broadcast){
      $('preparation').textContent='请先完成或取消外部钱包核签。';
      return;
    }
    clearRegistration();
  }
  const requestedDirect=$('directV2Choice').checked;
  clearTimeout(state.debounce);
  $('stateNotice').textContent='';
  invalidateExecution('正在获取交易报价…');
  const seq=state.quoteSeq, prepSeq=state.prepareSeq;
  const controller=new AbortController();
  state.prepareAbort=controller;
  const checkBase=approvalOnly==='base' || (reviewFees && reg('Chain').value==='evm:8453');
  state.baseFundingPending=checkBase;
  const current=()=>seq===state.quoteSeq && prepSeq===state.prepareSeq;
  const preparing=()=>current() && (!reviewFees || registration.pending===controller);
  if(reviewFees){
    registration.pending=controller;
    registrationControls();
    reg('Status').textContent='正在获取新的交易报价…';
  }
  $('prepareButton').disabled=true;
  $('v3ApprovalQuote').disabled=true;
  $('baseApprovalQuote').disabled=true;
  try {
    const caller=$('caller').value.trim(), recipient=$('recipient').value.trim();
    const body={...makeRequest(),caller,recipient,verification:$('quoteVerification').value};
    const q=await fetchQuote(body,controller);
    const comparisonRows=q.chainKey.startsWith('solana:')
      ? await solanaSingleRouteRows(body,q) : q.executionSelectionHash
        ? await sharedSingleRouteRows(body,q) : await orderedSingleRouteRows(body,q);
    if (!preparing()) return;
    validateQuoteView(q);
    if(q.estimateOnly || !q.quoteId || !q.planHash || !(q.validity?.expiresAtMs>Date.now())) {
      throw new Error('交易报价已失效，请重新获取');
    }
    state.quote=q;
    modes();
    renderQuote(q,comparisonRows);
    let funding;
    if(checkBase){
      if(q.chainKey!=='evm:8453' || templateExpired(q)) throw new Error('Base 交易报价已过期或网络不一致，请重新取价。');
      $('preparation').textContent='正在核对 Base 报价区块的卖币余额和授权…';
      if(reviewFees) reg('Status').textContent=$('preparation').textContent;
      funding=await request('/v1/quotes/'+encodeURIComponent(q.quoteId)+'/build',{
        method:'POST',body:JSON.stringify({checkBaseFunding:true}),signal:controller.signal,quoteChainKey:q.chainKey,
        isCurrent:preparing
      });
      if(!preparing() || state.quote!==q) return;
      const required=await baseFundingApproval(funding,q,chain());
      if(!preparing() || state.quote!==q) return;
      validateQuoteView(q);
      if(templateExpired(q)) throw new Error('Base 交易报价已过期，请重新取价。');
      if(required){
        offerFundingApproval(funding);
        if(reviewFees){
          registration.pending=null;
          registrationControls();
          reg('Status').textContent='Base 卖币授权不足，未复查费用。请在上方复查授权，核对授权回执后重新取价。';
          $('evmApprovalCheck').focus();
        }
        return;
      }
      if(!reviewFees){
        $('preparation').textContent='报价区块的卖币余额和授权额度充足。请在 EVM 外部钱包核签面板重新取价并复查费用。';
        return;
      }
      state.baseFundingPending=false;
    }
    if(reviewFees){
      registration.pending=null;
      registrationControls();
      reg('Quote').value=q.quoteId;
      $('preparation').textContent='已获取交易报价，请在 EVM 外部钱包核签面板复查。';
      await registrationAction(false,{funding,lfjPreflight:q.chainKey==='evm:43114'});
      return;
    }
    if (!requestedV3 && (requestedDirect || useDirectV2(q))) {
      if (!useDirectV2(q)) throw new Error('当前报价路线不支持 DirectV2 单池交易准备。');
      $('preparation').textContent='正在核对 DirectV2 交易、授权和费用…';
      const direct=await request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/prepare-direct-v2`,{
        method:'POST',body:JSON.stringify(evmFees()),signal:controller.signal,quoteChainKey:q.chainKey
      });
      if (!current() || state.quote!==q) return;
      await checkDirectV2(direct,q);
      if (!current() || state.quote!==q) return;
      // Keep DirectV2 separate from registration and simulation worker state.
      $('preparation').textContent=directV2Text(direct);
      state.directV2=direct;
      offerEvmApproval(direct);
      $('downloadButton').disabled=!direct.ready;
      $('directV2WalletReview').hidden=!direct.ready;
      const layouts=directV2PreparationPool(q,chain()).execution.directV2Router.tokenStorageLayouts;
      const missingLayout=direct.ready && (!layouts?.[q.executionBinding.sellToken] || !layouts?.[q.executionBinding.buyToken]);
      $('directV2WalletCheck').disabled=!direct.ready || missingLayout;
      if(missingLayout) $('directV2WalletStatus').textContent='缺少代币存储布局，无法核验资金证明。仅可下载待签名交易，页面不提供钱包签名。';
      return;
    }
    const validateTemplate=templateValidator(q);
    if (requestedV3 && validateTemplate!==v3BuildMatches) throw new Error('本地模拟要求所有路线均使用同一工厂的标准 Uniswap V3 SwapRouter。');
    if(approvalOnly){
      if(!routerBalanceProofRequired(q.chainKey) || validateTemplate!==v3BuildMatches || templateExpired(q))
        throw new Error('请重新获取 Ethereum 或本地链 31337 的标准 V3 交易报价。');
      $('evmApprovalLegend').textContent='V3 卖币授权 · 构建模板前复查';
      $('evmApprovalStatus').textContent='付款人 '+q.executionBinding.caller+' · 卖币 '+q.executionBinding.sellToken+
        ' · 所需 '+(q.kind==='EXACT_OUT'?q.maxSellAmount:q.consumedIn)+'（卖币最小单位）。尚未模拟兑换或预留网络费。';
      $('evmApprovalPanel').hidden=false;
      $('evmApprovalCheck').disabled=false;
      $('preparation').textContent='已获取交易报价，请用钱包节点复查授权。';
      return;
    }
    if (validateTemplate) {
      const localV3=validateTemplate===v3BuildMatches;
      $('preparation').textContent=localV3 && !isOpV3Chain(q.chainKey)?'正在本地模拟 V3 交易并核对模板…':'正在构建交易模板并核对报价区块…';
      const template=await request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/build`,{
        method:'POST',body:localV3?JSON.stringify({checkV3LocalSimulation:true}):'{}',signal:controller.signal,quoteChainKey:q.chainKey
      });
      if (!current()) return;
      const matches=await validateTemplate(template,q,caller.toLowerCase(),chain());
      if (!current() || state.quote!==q) return;
      validateQuoteView(q);
      if (templateExpired(q)) throw new Error('QUOTE_EXPIRED');
      if (!matches || validateTemplate!==templateValidator(q)) throw new Error('交易模板与当前报价不一致');
      state.transactionTemplate=template;
      $('downloadButton').textContent='下载交易模板';
      $('downloadButton').disabled=false;
      if (localV3) {
        const reserve=template.preSignatureFeeReserve;
        const feeLimit=reserve?
          `L1 数据费上限 ${reserve.maximumL1DataFeeNative} wei · 运营费上限 ${reserve.maximumOperatorFeeNative} wei · 总费用预留 ${reserve.maximumTotalFeeNative} wei`:
          '另需核实链上附加费用';
        $('v3WalletReview').hidden=false;
        const router=v3SignedRouter(template);
        if(router){
          $('v3SignedRouter').textContent=router;
          const {transaction:tx,transactionContext:ctx,approvalForMaximumInput:approval}=template;
          const {caller,recipient,sellToken,buyToken}=q.executionBinding;
          const cap=BigInt(ctx.gas_price)*BigInt(ctx.gas_limit);
          const tip=ctx.max_priority_fee_per_gas==null?'':' · 优先费上限 '+ctx.max_priority_fee_per_gas+' wei/Gas';
          $('v3SignTerms').textContent=`网络 ${q.chainKey} · 付款人 ${caller} · 收款人 ${recipient} · 目标 ${tx.to} · 最高支出 ${approval.requiredInput}（${sellToken}） · 最低到账 ${q.minBuyAmount}（${buyToken}），均为最小单位 · nonce ${ctx.nonce} · Gas 上限 ${ctx.gas_limit} · 最高单价 ${ctx.gas_price} wei/Gas${tip} · Gas 费上限 ${cap} wei（${feeLimit}） · 截止 ${new Date(Math.floor(q.validity.expiresAtMs/1000)*1000).toISOString()}`;
          $('v3SignedPanel').hidden=false;
          $('v3SignedPanel').disabled=false;
        }
        $('independentButton').textContent='发送交易到钱包节点只读复核';
        $('independentButton').disabled=false;
        const {transaction,approvalForMaximumInput,routeLimits,fees,costs}=template;
        if(routerBalanceProofRequired(q.chainKey)){
          $('evmApprovalLegend').textContent='V3 卖币授权 · 可选钱包复查';
          $('evmApprovalStatus').textContent='本地模拟未核对钱包当前授权。授权对象 '+transaction.to+
            ' · 所需 '+approvalForMaximumInput.requiredInput+'（卖币最小单位）。额度不足时可单独准备授权。';
          $('evmApprovalPanel').hidden=false;
          $('evmApprovalCheck').disabled=false;
        }
        const limits=routeLimits.map((leg,i)=>`路线 ${i+1} 最高扣款 ${leg.maxInput}、最低到账 ${leg.minOutput}`).join(' · ');
        if(reserve){
          $('preparation').textContent=`V3 历史回放模板 · 未签名、未模拟、未广播 · 区块 ${template.sourceAnchor.block_number} → ${template.executionEnvironment.block_number} · 执行器 ${transaction.to} · 授权待核对 · ${limits}（最小单位） · 执行费上限 ${reserve.maximumExecutionFeeNative} wei · ${feeLimit}。签名后按历史区块复算，实际链费可能变化。`;
          return;
        }
        const posting=costs.l1DataNative==null?'':` · L1 数据费估计 ${costs.l1DataNative} wei`;
        $('preparation').textContent=`V3 本地模拟通过 · 未签名、未广播 · 区块 ${template.snapshotRef.block.number_or_slot} · 执行器 ${transaction.to} · 收款方 ${q.executionBinding.recipient} · 本地授权覆盖最高扣款 ${approvalForMaximumInput.requiredInput} · ${limits}（最小单位） · 执行费 ${fees.evmFeeWei} wei${posting} · 仅基于提供的本地状态，仍需核验实时状态和完整链费。`;
        if(template.sourceAnchor) $('preparation').textContent+=' 此链仅按上海升级 EVM 子集回放，未验证主网部署和结算。';
        return;
      }
      const edges=q.routes[0].path?.edges ?? q.routes[0].edges;
      $('independentButton').disabled=validateTemplate!==tridentBuildMatches || !edges.every(edge=>chain().pools.some(pool=>
        pool.poolId===edge.pool_id && pool.execution?.evmIndependentLocalSimulation===true));
      const approval=template.callerApproval;
      const {gasEstimate,simulation}=template.nodeObservation||{};
      const approvalText=!approval?'原生币支付，无需代币授权':approval.status==='SUFFICIENT'?'授权覆盖输入上限':
        approval.status==='APPROVAL_REQUIRED'?`需要授权 ${approval.requiredInput} 最小单位给 ${approval.spender}`:'授权状态待确认';
      const refundText=template.nativeRefund?` · 未用原生币退回 ${template.nativeRefund.recipient}`:'';
      const simulationText=simulation?` · 模拟扣款 ${simulation.spent}，到账 ${simulation.received}（最小单位）`:'';
      const gasText=gasEstimate?` · Gas 估算 ${gasEstimate.gasUnits}，基础费估算 ${gasEstimate.estimatedBaseFee} 原生最小单位`:'';
      $('preparation').textContent=`交易模板可下载 · 区块 ${template.snapshotRef.block.number_or_slot} · 执行器 ${template.transaction.to} · 最高扣款 ${approval?.requiredInput??template.transaction.value} 最小单位 · ${approvalText}${refundText} · 执行器不另收费${simulationText}${gasText}`;
      return;
    }
    if (!preparationAvailable(q)) {
      $('preparation').textContent='当前报价路线尚未提供执行准备能力。';
      return;
    }
    $('preparation').textContent='正在核对账户…';
    let payload={createDestinationAta:$('createDestinationAta').checked,simulate:$('simulatePreparation').checked,wrapSourceSol:$('wrapSourceSol').checked,refundWrappedSource:$('refundWrappedSource').checked,unwrapDestinationSol:$('unwrapDestinationSol').checked}; if ($('sourceAccount').value.trim()) payload.sourceTokenAccount=$('sourceAccount').value.trim(); if ($('destinationAccount').value.trim()) payload.destinationTokenAccount=$('destinationAccount').value.trim();
    const evm=evmPreparationPools(q,chain()).length>0;
    const atomic=solanaAtomicPreparationAvailable(q,chain());
    if(evm) payload=evmFees();
    else if(atomic) payload={};
    const prepared=await request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/${evm?'prepare-evm':'prepare'}`,{
      method:'POST',body:JSON.stringify(payload),signal:controller.signal,quoteChainKey:q.chainKey
    });
    if (!current()) return;
    if (evm || prepared.ready) {
      await checkPreparation(prepared,q);
      if (!current() || state.quote!==q) return;
    }
    if (Date.now()>=q.validity.expiresAtMs) throw new Error('QUOTE_EXPIRED');
    if (atomic && prepared.ready && !solanaAtomicPreparationMatches(prepared,q,caller)) {
      throw new Error('Solana 交易准备结果与当前报价路线不一致');
    }
    state.preparation=prepared; $('downloadButton').disabled=!prepared.ready;refreshWalletActions();
    $('independentButton').disabled=!prepared.ready || (atomic
      ? !solanaAtomicSimulationAvailable(q,chain())
      : singlePreparationPool(q,chain())?.execution?.independentLocalSimulation!==true);
    if(evm) {
      offerEvmApproval(prepared);
      $('independentButton').disabled=!prepared.ready||!evmPreparedSimulationAvailable(q,chain());
      const pools=evmPreparationPools(q,chain());
      if(prepared.ready && prepared.executionAdapterVersion==='uniswap-v2-router02/1.1.0-beta.0' && !templateExpired(q)){
        $('router02WalletReview').hidden=false;
        $('router02WalletCheck').disabled=false;
      }
      $('pancakeProofOption').hidden=$('independentButton').disabled||q.chainKey!=='evm:56'||
        pools.length!==1||pools[0].protocol!=='pancake-v3';
      if (!$('pancakeProofOption').hidden) {
        const execution=pools[0].execution,select=$('pancakeSourceMode');
        for (const option of select.options) {
          if (option.value==='discovery') {
            option.textContent=execution.pancakePreparedCodeRequired===true
              ?'使用交易准备时核验的合约代码，自动补齐存储槽':'刷新执行环境与状态，自动补齐存储槽';
            option.disabled=execution.pancakeBlockContextRefresh!==true||execution.pancakeStorageDiscovery!==true;
          } else {
            option.disabled=execution.pancakeStorageDiscoveryRequired===true||
              (option.value==='context'?execution.pancakeBlockContextRefresh!==true:execution.evmIndependentLocalSimulation!==true);
          }
        }
        select.value=[...select.options].find(option=>!option.disabled)?.value??'';
      }
      const router=registrationRouter();
      if(prepared.ready && router && !templateExpired(q) && connectionRevision.key===connectionKey()){
        $('preparedRouter').textContent=`Router ${router} · ${q.chainKey} · 付款人 ${prepared.transaction.from}`;
        $('preparedRegisterOption').hidden=!pancakeRegistration(q,prepared,chain());
        $('preparedWallet').hidden=$('preparedRegisterOption').hidden;
        if(!$('router02WalletReview').hidden){
          const b=q.executionBinding,tx=prepared.transaction;
          $('router02SignPanel').hidden=false;
          $('router02SignTerms').textContent=`${q.kind} · 合约 ${tx.to} · 收款人 ${b.recipient} · `+
            `最高扣款 ${prepared.inputLimit}（${b.sellToken}） · 最低到账 ${q.minBuyAmount}（${b.buyToken}），均为最小单位 · `+
            `nonce ${BigInt(tx.nonce)} · Gas 上限 ${BigInt(tx.gas)} · 最高单价 ${BigInt(tx.maxFeePerGas)} wei/Gas · `+
            `优先费上限 ${BigInt(tx.maxPriorityFeePerGas)} wei/Gas · Gas 费用预留上限 ${prepared.maxNetworkFee} wei · 完整链费未核实 · `+
            `截止 ${new Date(Math.floor(q.validity.expiresAtMs/1000)*1000).toISOString()}`;
        }
        $('preparedVerify').hidden=false;
        preparedControls();
      }
      $('preparation').textContent=evmPreparationText(prepared);
      return;
    }
    const wrapText=prepared.wrapLamports && prepared.wrapLamports!=='0'?` · SOL包装 ${prepared.wrapLamports} lamports${prepared.sourceWsolRetained?' · 预计剩余 '+prepared.expectedResidualWsol+' WSOL最小单位，余额仍保留为WSOL':' · 未用资金通过本次临时账户关闭转回SOL'}`:'';
    const tokenFeeText=prepared.destinationTokenProgram==='TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb'?` · Token2022转账费 ${prepared.expectedDestinationTransferFee} 最小单位 · 收款账户 ${prepared.destinationAccountSize} 字节`:'';
    const intermediateFees=(prepared.routeLegs||[]).filter(leg=>leg.orcaTwoHop==='SECOND' && /^[1-9][0-9]*$/.test(leg.inputTransferFee||''));
    const intermediateFeeText=intermediateFees.length?` · Orca 两跳中间转账费 ${intermediateFees.map(leg=>`${leg.sellToken} ${leg.inputTransferFee}`).join(' / ')}（各代币最小单位）`:'';
    const prefundText=prepared.accountCreation&&prepared.destinationPrefundedLamports&&prepared.destinationPrefundedLamports!=='0'?` · 收款地址已有 ${prepared.destinationPrefundedLamports} lamports，本次只补足 ${prepared.destinationRentLamports??prepared.rentLamports} lamports 租金`:'';
    const sourcePrefundText=prepared.sourceAccountCreation&&prepared.sourcePrefundedLamports&&prepared.sourcePrefundedLamports!=='0'?` · 输入地址已有 ${prepared.sourcePrefundedLamports} lamports，本次只补足 ${prepared.sourceRentLamports} lamports 租金`:'';
    const nativeText=prepared.sourceNativeSol||prepared.destinationNativeSol?` · 原生SOL${prepared.sourceNativeSol?'付款':'收款'} · 交易金额与网络费分别结算 · 预计用户SOL净变动 ${prepared.expectedPayerLamportDelta} lamports`:'';
    const closeText=prepared.temporaryWsolAccount?` · 临时账户关闭转回 ${prepared.expectedNativeRefundLamports} lamports（含退租 ${prepared.rentRefundLamports}） · 预计payer SOL净变动 ${prepared.expectedPayerLamportDelta} lamports`:'';
    const priority=solanaPriorityText(prepared);
    $('preparation').textContent=prepared.ready?`账户检查通过 · 观察 slot ${prepared.observedSlot} · 交易费 ${prepared.feeLamports} lamports${priority?' · '+priority:''} · 创建租金 ${prepared.rentLamports||0} lamports${wrapText}${closeText}${tokenFeeText}${intermediateFeeText}${nativeText}${prefundText}${sourcePrefundText}${prepared.sourceAccountCreation?' · 已加入输入WSOL账户创建指令':''}${prepared.accountCreation?' · 已加入收款 ATA 创建指令':''}${prepared.simulation?.success?' · RPC模拟到账 '+prepared.simulation.actualOutput+(prepared.unwrapDestinationSol||prepared.destinationNativeSol?' lamports SOL':''):''} · 待签名，生产独立验证仍未完成`:`账户准备未满足：${(prepared.blockers||[]).join(', ')}。目标账户：${prepared.destinationTokenAccount}`;
  } catch(e) {
    if (preparing()) {
      // The quote request has finished. Invalidation must not treat its
      // specific error as cancellation by new form input.
      if(reviewFees){
        registration.pending=null;
        registrationControls();
      }
      if (e instanceof QuoteStateError) {
        if(reviewFees) reg('Status').textContent=e.message;
        return showQuoteStateFailure(e.message);
      }
      let message=e.name==='AbortError'?'获取交易报价超时':e.message;
      if (e.message==='PREPARATION_ANCESTRY_LIMIT') {
        return invalidateExecution('账户区块与报价区块相隔超过 32 条父链接，请重新获取交易报价。');
      }
      if (e.message==='PREPARATION_EVM_FEE_BUDGET' && useDirectV2(state.quote) && state.quote.chainKey!=='evm:56') {
        message='网络费预算不足（PREPARATION_EVM_FEE_BUDGET）。请核对执行费、L1 数据费上限和运营商费用后重新准备。';
      } else if (e.message==='EXACT_OUT_MAX_INPUT') {
        message='当前搜索范围内，达到目标买入量所需的卖出量超过输入上限。';
      } else if (e.message==='NO_ROUTE') {
        const pools = chain()?.pools || [];
        const sell = $('sellToken').value, buy = $('buyToken').value;
        const kind = $('quoteKind').value, limit = Number(maxHopsInput.value);
        const estimateHops = minimumQuoteHops(pools, sell, buy, kind, limit);
        const fundedHops = minimumQuoteHops(pools, sell, buy, kind, limit, {funded: true});
        if (estimateHops !== null && fundedHops === null) {
          message = '当前币对在所选跳数内仅支持免地址估算。';
        }
      }
      if(reviewFees) reg('Status').textContent=message;
      if (/QUOTE_|PROGRAM_CHANGED/.test(message)) invalidateExecution(message);
      else $('preparation').textContent=message;
    }
  } finally {
    if (current()) {
      state.baseFundingPending=false;
      updateExecutionButton();
    }
  }
}
$('prepareButton').addEventListener('click',()=>prepareTrade());
$('v3ApprovalQuote').addEventListener('click',()=>prepareTrade(false,'v3'));
$('baseApprovalQuote').addEventListener('click',()=>prepareTrade(false,'base'));
let preparedPending=null,preparedWallet=null,router02Signing=null,pancakeSigned=null;
function preparedReviewMode(){
  const mode=$('pancakeSourceMode').value;
  return !$('pancakeProofOption').hidden && ['context','discovery'].includes(mode)?mode:null;
}
function preparedControls(){
  const connected=!!preparedWallet?.account;
  $('preparedWalletConnect').disabled=!!preparedPending && !preparedWallet?.pending;
  $('preparedWalletConnect').textContent=preparedWallet?'断开 BSC 钱包':'连接 BSC 钱包';
  const trust=$('preparedWalletTrust');
  const mode=preparedReviewMode(),review=$('preparedWalletReview');
  const needsSimulation=mode && !state.independent?.simulationReviewHash;
  review.hidden=!mode;
  review.textContent=!mode?'':needsSimulation
    ?'当前模式要求先通过独立本地模拟，再确认钱包签名。'
    :'签名前和钱包返回后都会复核模拟所用的下一块及 Router 模拟摘要。通过后才会提交签名原文核验。';
  const manual=$('preparedManualReview');
  manual.hidden=!mode;
  manual.textContent=!mode?'':needsSimulation
    ?'当前模式需要先通过独立本地模拟，才能手动核签。'
    :'手动核签会先向 Router 复查模拟摘要。不会连接钱包节点，请自行复核下一块和最新账户状态。';
  $('preparedTrust').disabled=!!preparedPending || !!needsSimulation;
  if($('preparedTrust').disabled){
    $('preparedTrust').checked=false;
    $('preparedCheck').disabled=true;
  }
  trust.disabled=!!preparedPending || !connected || !!needsSimulation || !!$('preparedHash').value || !!$('preparedWire').value;
  if(trust.disabled) trust.checked=false;
  $('preparedWalletSign').disabled=trust.disabled || !trust.checked;
  $('preparedWalletSign').textContent=$('preparedRegister').checked?'钱包签名、核签并登记':'钱包签名并核签';
  const approval=$('router02SignTrust');
  approval.disabled=$('router02SignPanel').hidden || !!preparedPending || !!router02Signing ||
    !state.independent || !!$('preparedHash').value || !!$('preparedWire').value;
  if(approval.disabled) approval.checked=false;
  $('router02Sign').disabled=approval.disabled || !approval.checked;
  $('router02SignCancel').disabled=!router02Signing;
  $('router02SignedDownload').disabled=!router02Signing?.wire || !!router02Signing.downloading || !!preparedPending;
  $('router02ReceiptDownload').disabled=$('router02SignedDownload').disabled;
  const consent=$('router02BroadcastConsent');
  $('router02BroadcastPanel').hidden=!router02Signing?.broadcastAllowed;
  consent.disabled=$('router02BroadcastPanel').hidden || $('router02SignedDownload').disabled;
  if(consent.disabled) consent.checked=false;
  $('router02Broadcast').disabled=consent.disabled || !consent.checked;
  $('router02SignCancel').textContent=router02Signing?.broadcasting?'停止等待并清除原文':'取消并清除原文';
  const confirm=$('pancakeBroadcastConsent');
  $('pancakeBroadcastPanel').hidden=!pancakeSigned;
  confirm.disabled=!pancakeSigned || !!preparedPending;
  if(confirm.disabled) confirm.checked=false;
  $('pancakeBroadcast').disabled=confirm.disabled || !confirm.checked;
  $('pancakeBroadcastCancel').textContent=pancakeSigned?.sending?'停止等待并清除原文':'取消并清除原文';
}
function disconnectPreparedWallet(message=''){
  discardPancakeSignature();
  const wallet=preparedWallet;
  preparedWallet=null;
  if(wallet?.changed){
    for(const event of walletEvents){
      try{wallet.provider.removeListener(event,wallet.changed);}
      catch{ /* Old provider callbacks check wallet identity before doing anything. */ }
    }
  }
  if(wallet?.pending && wallet.pending===preparedPending){
    preparedPending.abort();
    preparedPending=null;
    $('preparedStatus').textContent='钱包操作已取消。如已请求登记，请读取跟踪首页复查。';
    clearPreparedInputs();
  }
  $('preparedWalletStatus').textContent=message;
  preparedControls();
}
$('preparedWalletConnect').addEventListener('click',async()=>{
  const q=state.quote,p=state.preparation;
  if($('preparedWallet').hidden || !$('preparedVerify').open) return;
  if(preparedWallet) return disconnectPreparedWallet('已断开本页的钱包连接。');
  if(preparedPending || !q || !p?.ready || templateExpired(q) || !registrationRouter()) return;
  const wallet={};
  preparedWallet=wallet;
  $('preparedWalletStatus').textContent='正在连接钱包…';
  preparedControls();
  try{
    const provider=window.ethereum;
    if(!window.isSecureContext || !provider?.request || !provider.on || !provider.removeListener)
      throw new Error();
    const {connectPancakeWallet,signPancakeTransaction}=await import('./evm-wallet.js?v=v3-block-receipts');
    if(preparedWallet!==wallet) return;
    const {account,chainKey}=await connectPancakeWallet(provider);
    if(preparedWallet!==wallet) return;
    if(chainKey!=='evm:56' || account!==p.transaction.from || provider!==window.ethereum || templateExpired(q))
      return disconnectPreparedWallet('请连接 BSC 网络和当前报价的付款账户，并检查报价有效期。');
    const changed=()=>{
      if(preparedWallet===wallet) disconnectPreparedWallet('钱包账户、网络或连接已变化，请重新连接。');
    };
    Object.assign(wallet,{provider,account,signPancakeTransaction,changed});
    for(const event of walletEvents){
      provider.on(event,changed);
      if(preparedWallet!==wallet) return;
    }
    $('preparedWalletStatus').textContent='BSC · '+account+'\n收款人 '+q.executionBinding.recipient+
      '\n最高扣款 '+p.inputLimit+' · 最低到账 '+q.minBuyAmount+'（各币最小单位）'+
      '\n最高网络费 '+p.maxNetworkFee+' wei';
    preparedControls();
  }catch{
    if(preparedWallet===wallet) disconnectPreparedWallet('连接失败，请检查安全连接和 BSC 钱包，或使用手动核签。');
  }
});
$('preparedWalletTrust').addEventListener('change',preparedControls);
function clearPreparedVerification(){
  discardRouter02Signature();
  $('router02SignPanel').hidden=true;
  $('router02SignTerms').textContent='';
  preparedPending?.abort();
  preparedPending=null;
  disconnectPreparedWallet();
  $('preparedWallet').hidden=true;
  $('preparedVerify').hidden=true;
  $('preparedRegisterOption').hidden=true;
  $('preparedVerify').open=false;
  $('preparedStatus').textContent='';
  $('preparedRouter').textContent='';
  clearPreparedInputs();
}
function clearPreparedInputs(){
  $('preparedWire').value=$('preparedHash').value='';
  $('preparedRegister').checked=false;
  $('preparedCheck').textContent='仅核验签名';
  $('preparedTrust').checked=false;
  $('preparedWalletTrust').checked=false;
  $('router02SignTrust').checked=false;
  preparedControls();
  $('preparedCheck').disabled=true;
  for(const id of ['preparedWire','preparedHash','preparedRegister']) $(id).disabled=!!preparedPending;
}
for(const id of ['preparedHash','preparedWire','preparedRegister']){
  $(id).addEventListener('input',()=>{
    discardPancakeSignature();
    discardRouter02Signature();
    $('preparedWalletTrust').checked=false;
    preparedControls();
    $('preparedCheck').textContent=$('preparedRegister').checked?'核签并登记':'仅核验签名';
    $('preparedTrust').checked=false;
    $('preparedCheck').disabled=true;
    $('preparedStatus').textContent='';
  });
}
$('preparedTrust').addEventListener('change',()=>{
  $('preparedCheck').disabled=$('preparedTrust').disabled || !$('preparedTrust').checked ||
    !$('preparedHash').value || !$('preparedWire').value;
});
for(const id of ['apiBase','apiToken']) $(id).addEventListener('input',clearPreparedVerification);
window.addEventListener('pagehide',clearPreparedVerification);
$('preparedVerify').addEventListener('toggle',()=>{
  if(!$('preparedVerify').open){
    discardRouter02Signature();
    disconnectPreparedWallet();
    cancelManualVerification();
    clearPreparedInputs();
  }
});
function discardRouter02Signature(message=''){
  const item=router02Signing;
  $('router02ReceiptDigest').textContent='';
  $('router02SignTrust').checked=false;
  if(!item) return;
  router02Signing=null;
  item.wire='';
  item.controller.abort();
  for(const event of walletEvents){
    try{item.provider.removeListener(event,item.listener(event));}
    catch{ /* Old callbacks check the active operation before acting. */ }
  }
  $('preparedStatus').textContent=item.broadcasting
    ?'已停止等待并清除原文。交易可能已发送，无法撤回。请按原交易哈希 '+item.hash+' 复查，勿重发。'
    :message;
  if(preparedPending===item.controller){
    preparedPending=null;
    clearPreparedInputs();
  }else preparedControls();
}
$('router02SignTrust').addEventListener('change',preparedControls);
$('router02SignCancel').addEventListener('click',()=>discardRouter02Signature('钱包操作已取消，已清除下载内容。'));
$('router02Sign').addEventListener('click',async()=>{
  const p=state.preparation,q=state.quote,evidence=state.independent;
  const panel=$('preparedVerify'),status=$('preparedStatus'),connection=connectionRevision;
  if(!p?.ready || !q || !evidence || panel.hidden || !panel.open || $('router02SignPanel').hidden ||
      preparedPending || router02Signing || !$('router02SignTrust').checked || $('router02Sign').disabled) return;
  const provider=window.ethereum,router=registrationRouter(),controller=new AbortController();
  $('router02SignTrust').checked=false;
  preparedControls();
  if(!window.isSecureContext || !provider?.request || !provider.on || !provider.removeListener ||
      !router || coolingDown() || templateExpired(q)){
    status.textContent='请检查安全连接、Router、报价期限和浏览器钱包后重试。';
    return;
  }
  const current=()=>router02Signing===item && provider===window.ethereum && !controller.signal.aborted &&
    state.preparation===p && state.quote===q && evidence===state.independent && panel.open && !panel.hidden &&
    !templateExpired(q) && connection===connectionRevision && connection.key===connectionKey() &&
    registrationRouter()===router && q.quoteViewId===chain()?.viewId;
  const changed=()=>{
    if(router02Signing===item) discardRouter02Signature('钱包状态已变化，已取消核签并清除下载内容。');
  };
  // Connecting may announce the requested account before eth_requestAccounts resolves.
  const accountChanged=accounts=>{
    if(!Array.isArray(accounts) || typeof accounts[0]!=='string' ||
        accounts[0].toLowerCase()!==p.transaction.from) changed();
  };
  const listener=event=>event==='accountsChanged'?accountChanged:changed;
  const item={provider,controller,current,listener};
  router02Signing=item;
  preparedPending=controller;
  clearPreparedInputs();
  status.textContent='正在复核交易并请求钱包仅签名…';
  let sent=false;
  try{
    for(const event of walletEvents){
      provider.on(event,listener(event));
      if(!current()) throw new Error();
    }
    await checkPreparation(p,q);
    const {signRouter02Wallet}=await import('./evm-wallet.js?v=router02-receipt');
    if(!current()) throw new Error();
    const {transactionHash:hash,signedTransaction:wire}=await signRouter02Wallet(
      provider,p,q,preparedEvmFields(),chain(),evmFees(),current);
    if(!current()) throw new Error();
    await checkPreparation(p,q);
    const body=await preparedSignatureRequest(p,hash,wire);
    if(!current() || coolingDown()) throw new Error();
    status.textContent='正在向已确认的 Router 发送签名原文核验…';
    sent=true;
    const response=await request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/preparations/${encodeURIComponent(p.preparationHash)}/verify-evm`,{
      isCurrent:current,signal:AbortSignal.any([controller.signal,AbortSignal.timeout(10000)]),
      method:'POST',body:JSON.stringify(body),cache:'no-store',credentials:'omit',referrerPolicy:'no-referrer'
    });
    if(!current() || !preparedSignatureMatches(p,hash,response)) throw new Error();
    await checkPreparation(p,q);
    const {router02BroadcastAllowed}=await import('./router02-policy.js');
    if(!current()) throw new Error();
    item.broadcastAllowed=router02BroadcastAllowed(p,q,chain());
    Object.assign(item,{wire,hash,caller:p.transaction.from,network:p.transaction.chainId});
    preparedPending=null;
    clearPreparedInputs();
    status.textContent=`签名和交易模板一致 · 交易哈希 ${hash} · 未登记、未广播，生产资格未开放。`;
  }catch{
    if(router02Signing===item) discardRouter02Signature(sent?
      '钱包复核、签名或核验未通过。若已发送，Router 可能已收到签名原文。':
      '钱包复核、签名或核验未通过，未发送签名原文。');
  }
});
$('router02BroadcastConsent').addEventListener('change',preparedControls);
$('router02Broadcast').addEventListener('click',async()=>{
  const item=router02Signing,consent=$('router02BroadcastConsent').checked;
  if(!item?.wire || !item.broadcastAllowed || !consent || preparedPending || item.downloading ||
      $('router02BroadcastPanel').hidden || $('router02Broadcast').disabled) return;
  if(!item.current()) return discardRouter02Signature('交易状态已变化，请重新复查。');
  item.broadcasting=true;
  preparedPending=item.controller;
  clearPreparedInputs();
  $('preparedStatus').textContent='正在复查已核签交易，复查通过后向钱包节点提交一次…';
  try{
    const p=state.preparation,q=state.quote;
    await checkPreparation(p,q);
    const {broadcastRouter02Wallet}=await import('./evm-wallet.js?v=router02-receipt');
    if(!item.current()) throw new Error();
    const result=await broadcastRouter02Wallet(item.provider,p,q,preparedEvmFields(),chain(),evmFees(),
      item.current,consent,item.hash,item.wire);
    if(router02Signing!==item) return;
    item.broadcasting=false;
    const outcome=result.status==='SUBMITTED'?'SUBMITTED · 钱包节点已接收，待核账':'UNKNOWN · 广播结果未知';
    discardRouter02Signature(outcome+' · 交易哈希 '+item.hash+'。请在 Router02 外部交易核账中选择本地记录，勿重发。');
    $('router02ReceiptDigest').textContent=result.digest;
  }catch{
    if(router02Signing===item){
      item.broadcasting=false;
      discardRouter02Signature('广播未确认。请核对钱包和本地记录，按原交易哈希 '+item.hash+' 复查，勿重发。');
    }
  }finally{
    loadBroadcastHistory('router02');
  }
});
async function downloadRouter02(receipt){
  const item=router02Signing;
  if(!item?.wire || item.downloading || preparedPending) return;
  item.downloading=true;
  preparedControls();
  let timer;
  try{
    if(!item.current()) throw new Error();
    const [accounts,network]=await Promise.race([
      Promise.all(['eth_accounts','eth_chainId'].map(method=>item.provider.request({method,params:[]}))),
      new Promise((_,reject)=>{timer=setTimeout(()=>reject(new Error()),5000);})
    ]);
    if(!item.current() || !Array.isArray(accounts) || accounts[0]?.toLowerCase()!==item.caller ||
        network?.toLowerCase()!==item.network) throw new Error();
    let blob;
    if(receipt){
      const {router02ReviewPackage}=await import('./evm-wallet.js?v=router02-receipt');
      if(!item.current()) throw new Error();
      const pack=await router02ReviewPackage(state.preparation,state.quote,preparedEvmFields(),chain(),evmFees(),item.hash);
      blob=new Blob([encodeTransactionTemplate(pack)],{type:'application/json'});
      if(blob.size>receiptLimit) throw new Error();
      const digest=await receiptDigest(await blob.arrayBuffer());
      if(!item.current()) throw new Error();
      $('router02ReceiptDigest').textContent=digest;
    }else{
      const {verifyPreparedSigner}=await import('./model.js?v=solana-dispatch');
      if(!item.current()) throw new Error();
      await verifyPreparedSigner(state.preparation,item.hash,item.wire);
      if(!item.current()) throw new Error();
      blob=new Blob([item.wire],{type:'text/plain'});
    }
    const a=document.createElement('a');
    const url=URL.createObjectURL(blob);
    a.href=url;
    a.download=receipt?'xone-router02-receipt-'+item.hash+'.json':'xone-router02-'+item.hash+'.txt';
    if(!receipt) discardRouter02Signature($('preparedStatus').textContent);
    try{a.click();}finally{setTimeout(()=>URL.revokeObjectURL(url),1000);}
  }catch{
    if(router02Signing===item) discardRouter02Signature('无法确认钱包和交易状态，已清除下载内容。');
  }finally{
    clearTimeout(timer);
    if(router02Signing===item){
      item.downloading=false;
      preparedControls();
    }
  }
}
$('router02SignedDownload').addEventListener('click',()=>downloadRouter02(false));
$('router02ReceiptDownload').addEventListener('click',()=>downloadRouter02(true));
function cancelManualVerification(){
  if(!preparedPending) return;
  preparedPending.abort();
  preparedPending=null;
  $('preparedStatus').textContent='手动核签已取消。如已请求登记，请读取跟踪首页复查。';
}
$('preparedCheck').addEventListener('click',()=>verifyPrepared(null));
$('preparedWalletSign').addEventListener('click',()=>{
  if(preparedWallet?.account && !$('preparedWalletSign').disabled) verifyPrepared(preparedWallet);
});
async function verifyPrepared(wallet){
  const q=state.quote,p=state.preparation,panel=$('preparedVerify'),status=$('preparedStatus');
  const trust=$(wallet?'preparedWalletTrust':'preparedTrust');
  if(!q || !p?.ready || panel.hidden || !panel.open || preparedPending || !trust.checked || trust.disabled) return;
  discardPancakeSignature();
  const connection=connectionRevision,controller=new AbortController();
  const mode=preparedReviewMode(),evidence=state.independent;
  if(mode && !evidence?.simulationReviewHash) return;
  const reviewHash=mode?evidence.simulationReviewHash:undefined;
  const current=()=>preparedPending===controller && connection===connectionRevision &&
    connection.key===connectionKey() && q===state.quote && p===state.preparation && !controller.signal.aborted &&
    panel.open && mode===preparedReviewMode() && ((!mode && !wallet) || evidence===state.independent) &&
    (!wallet || (preparedWallet===wallet && window.ethereum===wallet.provider));
  const reviewSimulation=body=>request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/preparations/${encodeURIComponent(p.preparationHash)}/review-evm`,
    {isCurrent:current,signal:controller.signal,method:'POST',body:JSON.stringify(body)});
  let hash=$('preparedHash').value,wire=$('preparedWire').value;
  const register=$('preparedRegister').checked;
  if(register && $('preparedRegisterOption').hidden) return;
  if(wallet) wallet.pending=controller;
  preparedPending=controller;
  clearPreparedInputs();
  let signing=!!wallet,reviewing=false,sent=false;
  status.textContent=wallet?'正在复查钱包节点和请求仅签名…':'正在核对当前交易…';
  try{
    await checkPreparation(p,q);
    if(!current()) return;
    const registration=pancakeRegistration(q,p,chain(),reviewHash);
    if((wallet || register || mode) && !registration) throw new Error();
    if(wallet){
      if(!registrationRouter()) throw new Error();
      const simulation=mode?{mode,evidence}:null;
      const signed=await wallet.signPancakeTransaction(wallet.provider,
        {prepared:p,quote:q,chain:chain(),fields:preparedEvmFields(),fees:evmFees(),simulation},current,
        reviewSimulation);
      if(!current()) return;
      await checkPreparation(p,q);
      if(!current()) return;
      if(signed.simulationReviewHash!==reviewHash) throw new Error();
      hash=signed.transactionHash;
      wire=signed.signedTransaction;
      signing=false;
      status.textContent='正在本地核对交易哈希和签名人…';
    }
    const body=await preparedSignatureRequest(p,hash,wire,register,reviewHash);
    if(!current()) return;
    if(templateExpired(q) || !registrationRouter()) throw new Error();
    if(!wallet && mode){
      reviewing=true;
      status.textContent='正在复查 Router 模拟摘要，尚未发送签名原文…';
      const review=await reviewSimulation({simulationReviewHash:reviewHash});
      if(!current()) return;
      if(!preparedReviewMatches(p,reviewHash,review)) throw new Error();
      await checkPreparation(p,q);
      if(!current()) return;
      reviewing=false;
    }
    status.textContent='正在提交当前 Router 核签…';
    sent=true;
    const response=await request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/preparations/${encodeURIComponent(p.preparationHash)}/verify-evm`,
      {isCurrent:current,signal:controller.signal,method:'POST',body:JSON.stringify(body)});
    if(!current()) return;
    await checkPreparation(p,q);
    if(!current()) return;
    if(!preparedSignatureMatches(p,hash,response,register?registration:null,reviewHash)) throw new Error();
    if(wallet && register && mode && response.tracking.status==='REGISTERED'){
      const allowed=await import('./pancake-policy.js').then(
        policy=>policy.pancakeBroadcastAllowed(p,q,chain()),()=>false);
      if(!current()) return;
      if(allowed && !templateExpired(q)){
        const build={prepared:p,quote:q,chain:chain(),fields:preparedEvmFields(),fees:evmFees(),simulation:{mode,evidence}};
        pancakeSigned={wallet,build,hash,wire,response,controller,reviewSimulation,
          valid:()=>connection===connectionRevision && connection.key===connectionKey() &&
            wallet===preparedWallet && wallet.provider===window.ethereum && !controller.signal.aborted &&
            panel.open && !panel.hidden && q===state.quote && p===state.preparation &&
            mode===preparedReviewMode() && evidence===state.independent &&
            q.quoteViewId===chain()?.viewId && !templateExpired(q) && !!registrationRouter()};
      }
    }
    if(registration){
      pancakeVerified={hash,terms:registration.swap,tracking:response.tracking};
      if(register) resetPancakeHistory();
      $('pancakeUseVerified').hidden=false;
    }
    const outcome=register?'已登记，可读取跟踪首页复查':'本次未登记';
    status.textContent=`签名和交易模板一致 · 付款人 ${response.signer} · 交易哈希 ${hash} · ${outcome} · 未广播。`;
  }catch{
    // Never render a remote error that could echo the signed transaction.
    if(current()) status.textContent=reviewing?'模拟复查未通过，未发送签名原文。请重新模拟并确认。':
      signing && mode?'钱包预检、模拟复查或签名未完成，未发送签名原文。请重新取价并核对模拟结果。':
      signing?'钱包预检或签名未完成，未发送签名原文。请检查账户、网络、授权和余额，或使用手动核签。':
      !sent?'本地核签未通过，未发送签名原文。请核对哈希、签名账户、交易原文和报价有效期。':
      register?'核签或登记结果未确认，请检查交易信息和日志配置，并读取跟踪首页复查。':
      '核签未通过，请核对哈希、签名账户、交易原文和报价有效期。';
  }finally{
    wire='';
    if(preparedPending===controller){
      if(wallet && window.ethereum!==wallet.provider) disconnectPreparedWallet('钱包已变化，请重新连接。');
      if(wallet) wallet.pending=null;
      preparedPending=null;
      clearPreparedInputs();
      if(templateExpired(q)) invalidateExecution('交易报价已过期，请重新检查');
    }
  }
}

function discardPancakeSignature(message){
  const item=pancakeSigned;
  if(!item) return;
  pancakeSigned=null;
  item.wire='';
  item.controller.abort();
  if(preparedPending===item.controller){
    preparedPending=null;
    item.wallet.pending=null;
    clearPreparedInputs();
  }else preparedControls();
  $('preparedStatus').textContent=message || (item.sending
    ?'已停止等待。交易可能已发送，请按原哈希复查，勿重发。'
    :'已清除已登记交易的签名原文。')+' · 交易哈希 '+item.hash;
}
$('pancakeBroadcastConsent').addEventListener('change',preparedControls);
$('pancakeBroadcastCancel').addEventListener('click',()=>discardPancakeSignature());
$('pancakeBroadcast').addEventListener('click',async()=>{
  const item=pancakeSigned,consent=$('pancakeBroadcastConsent').checked;
  if(!item?.wire || !consent || preparedPending || $('pancakeBroadcastPanel').hidden ||
      $('pancakeBroadcast').disabled) return;
  if(!item.valid() || coolingDown()) return discardPancakeSignature();
  preparedPending=item.wallet.pending=item.controller;
  item.sending=true;
  clearPreparedInputs();
  $('preparedStatus').textContent='正在复查已登记交易，复查通过后向钱包节点提交一次…';
  const current=()=>pancakeSigned===item && preparedPending===item.controller && item.valid();
  try{
    await checkPreparation(item.build.prepared,item.build.quote);
    const {broadcastPancakeWallet}=await import('./evm-wallet.js?v=v3-block-receipts');
    if(!current()) throw new Error();
    const result=await broadcastPancakeWallet(item.wallet.provider,item.build,current,consent,
      item.hash,item.wire,item.response,item.reviewSimulation);
    if(item!==pancakeSigned) return;
    const outcome=result.status==='SUBMITTED'?'SUBMITTED · 钱包节点已接收，待核账':'UNKNOWN · 广播结果未知';
    discardPancakeSignature(outcome+' · 交易哈希 '+item.hash+'。请在 BSC 回执中按原哈希复查，勿重发。');
  }catch{
    if(item===pancakeSigned) discardPancakeSignature('广播未确认，请按原交易哈希 '+item.hash+' 复查，勿重发。');
  }finally{
    loadBroadcastHistory('pancake');
  }
});

function evmPreparationText(prepared){
  const limits=`预计输入 ${prepared.requiredInput} · 最高扣款 ${prepared.inputLimit} 最小单位 · 授权对象 ${prepared.callerApproval.spender}`;
  return prepared.ready?`EVM账户检查通过 · 固定块 ${prepared.snapshotRef.block.number_or_slot} · ${limits} · 最高网络费预留 ${prepared.maxNetworkFee} wei · nonce ${BigInt(prepared.transaction.nonce)} · 可下载待签名交易。链特定费用与生产资格仍待验证。`:`EVM资金条件未满足：${prepared.blockers.join(', ')}。\n${limits}。授权或余额改变后请重新准备。`;
}
function resetPancakeReview(){
  discardPancakeSignature();
  if(preparedWallet?.pending) disconnectPreparedWallet('模拟条件已变化，请重新连接并确认。');
  cancelManualVerification();
  clearPreparedInputs();
}
$('pancakeSourceMode').addEventListener('change',()=>{
  if ($('pancakeProofOption').hidden) return;
  state.independentAbort?.abort();
  state.independent=null;
  resetPancakeReview();
  $('independentButton').disabled=false;
  $('preparation').textContent='模拟模式已变化，请重新运行独立本地模拟。';
});
let approvalReview=null;
function clearEvmApproval(){
  const old=approvalReview;
  approvalReview=null;
  if(old) for(const event of walletEvents){
    try{old.provider.removeListener(event,old.listener(event));}
    catch{ /* A detached review cannot enable a download. */ }
  }
  $('evmApprovalPanel').hidden=true;
  $('evmApprovalLfjNotice').hidden=true;
  $('evmApprovalStatus').textContent='';
  $('evmApprovalCheck').disabled=true;
  $('evmApprovalConsent').checked=false;
  $('evmApprovalConsent').disabled=true;
  $('evmApprovalDownload').disabled=true;
}
function offerFundingApproval(funding){
  state.approvalFunding=funding;
  const a=funding.callerApproval,lfj=funding.transaction.chain_key==='evm:43114';
  $('evmApprovalLegend').textContent=(lfj?'Avalanche LFJ':'Base')+' 卖币授权不足 · 独立授权调用';
  $('evmApprovalStatus').textContent='卖币合约 '+a.token+' · 授权对象 '+a.spender+' · 已授权 '+a.observedAllowance+
    ' · 所需 '+a.requiredInput+'（卖币最小单位）。请复查钱包最新状态。';
  $('evmApprovalLfjNotice').hidden=!lfj;
  $('evmApprovalPanel').hidden=false;
  $('evmApprovalCheck').disabled=false;
  $('preparation').textContent='已检查'+(lfj?'节点最新区块':'报价区块')+'的资金，尚未模拟兑换或估算网络费。';
}
function offerEvmApproval(p){
  if(p.ready!==false || p.blockers.length!==1 || p.blockers[0]!=='EVM_APPROVAL_REQUIRED') return;
  $('evmApprovalLegend').textContent='卖币授权不足 · 独立授权调用';
  $('evmApprovalPanel').hidden=false;
  $('evmApprovalCheck').disabled=false;
  $('evmApprovalStatus').textContent='授权对象 '+p.callerApproval.spender+' · 已授权 '+p.callerApproval.observedAllowance+
    ' · 所需 '+p.callerApproval.requiredInput+'（卖币最小单位）。已有非零额度时本次只能归零。';
}
function cancelEvmApproval(){
  if(approvalReview) invalidateExecution('钱包、连接或交易条件已变化，请重新取价并复查授权。');
}
function approvalTerms({blockHash,blockNumber,...terms}){
  return {head:{hash:blockHash,number:blockNumber},binding:encodeTransactionTemplate(terms)};
}
for(const id of ['apiBase','apiToken']) $(id).addEventListener('input',cancelEvmApproval);
window.addEventListener('pagehide',cancelEvmApproval);
$('evmApprovalCheck').addEventListener('click',async()=>{
  const quote=state.quote,template=state.transactionTemplate,connection=connectionRevision;
  const funding=state.approvalFunding,prepared=funding??template??state.directV2??state.preparation;
  if(!quote || $('evmApprovalPanel').hidden || $('evmApprovalCheck').disabled) return;
  const v3=Boolean(template) || !prepared;
  if(v3 && (!routerBalanceProofRequired(quote.chainKey) || templateValidator(quote)!==v3BuildMatches ||
    (template && $('independentButton').disabled) || v3Download || v3ReceiptHash)) return;
  const provider=window.ethereum;
  if(!window.isSecureContext || !provider?.request || !provider.on || !provider.removeListener){
    $('evmApprovalStatus').textContent='请在安全连接下使用支持账户和网络变更通知的浏览器钱包。';
    return;
  }
  const current=()=>approvalReview===review && provider===window.ethereum && connection===connectionRevision &&
    connection.key===connectionKey() && quote===state.quote && prepared===(state.approvalFunding??state.transactionTemplate??state.directV2??state.preparation) &&
    (!v3 || templateValidator(quote)===v3BuildMatches) &&
    (!(v3 || funding) || (quote.executionBinding.caller===$('caller').value.trim().toLowerCase() &&
      quote.executionBinding.recipient===$('recipient').value.trim().toLowerCase())) &&
    quote.quoteViewId===chain()?.viewId && !templateExpired(quote) && !$('evmApprovalPanel').hidden;
  const changed=()=>{if(approvalReview===review) cancelEvmApproval();};
  // A connection prompt may announce the selected payer. Only allow that
  // first matching notification while the explicit request is outstanding.
  let connecting=false;
  const wallet={async request(req){
    if(req.method!=='eth_requestAccounts') return provider.request(req);
    connecting=true;
    try{return await provider.request(req);}
    finally{connecting=false;}
  }};
  const accountChanged=accounts=>{
    if(connecting && Array.isArray(accounts) && typeof accounts[0]==='string' &&
      accounts[0].toLowerCase()===quote.executionBinding.caller) connecting=false;
    else changed();
  };
  const listener=event=>(v3 || funding) && event==='accountsChanged'?accountChanged:changed;
  const review={provider,current,changed,listener,v3,funding:Boolean(funding)};
  approvalReview=review;
  if(v3 || funding) updateExecutionButton();
  if(v3){
    clearV3Signed();
    $('v3SignedPanel').disabled=true;
    $('independentButton').disabled=true;
    $('v3SaveReceipt').disabled=true;
    $('downloadButton').disabled=true;
    $('v3WalletStatus').textContent='';
  }
  $('evmApprovalCheck').disabled=true;
  $('evmApprovalStatus').textContent='正在核对钱包、合约和当前授权，并只读模拟授权调用…';
  try{
    for(const event of walletEvents) provider.on(event,listener(event));
    const module=(v3 || funding)?await import('./evm-wallet.js?v=base-wallet-proofs'):await import('./evm-approval.js');
    const reviewFunding=quote.chainKey==='evm:43114'?module.reviewLfjApproval:module.reviewBaseApproval;
    review.check=async()=>{
      if(!current()) throw new Error();
      validateQuoteView(quote);
      const prior=review.terms?.head;
      const result=funding?await reviewFunding(wallet,funding,quote,chain(),current,prior):
        template?await module.reviewV3Approval(wallet,template,quote,chain(),current,prior):
        v3?await module.reviewV3QuoteApproval(wallet,quote,chain(),current,prior):
        await module.reviewEvmApproval(provider,{prepared,quote,fields:preparedEvmFields(),chain:chain(),fees:evmFees()},current,prior);
      if(!current()) throw new Error();
      validateQuoteView(quote);
      return result;
    };
    const result=await review.check();
    if(!current()) return changed();
    if(funding && result===null){
      invalidateExecution('本次复查的授权额度充足。请在 EVM 外部钱包核签面板重新取价并复查费用。');
      return;
    }
    if(v3 && result===null){
      clearEvmApproval();
      updateExecutionButton();
      if(!template){
        $('preparation').textContent='本次复查的授权额度充足，无需下载授权调用。请模拟并构建 V3 模板以核对兑换和费用。';
        return;
      }
      $('v3SignedPanel').disabled=false;
      $('independentButton').disabled=false;
      $('v3SaveReceipt').disabled=false;
      $('downloadButton').disabled=false;
      $('v3WalletStatus').textContent='本次复查的授权额度充足，无需下载授权调用。兑换前仍需复核交易。';
      return;
    }
    review.terms=approvalTerms(result);
    const {chainKey,owner,token,spender,observedAllowance,requiredInput,amount,action,blockNumber,blockHash}=result;
    $('evmApprovalStatus').textContent=[
      chainKey+' · 付款人 '+owner,'卖币合约 '+token,'授权对象 '+spender,
      '现有额度 '+observedAllowance+' · 所需 '+requiredInput+' · 本次设置为 '+amount+'（卖币最小单位）',
      action==='RESET'?'本次仅归零。确认归零后重新取价，才能准备新的限额授权。':'本次仅授予所需额度。确认授权后重新取价，再准备兑换。',
      '只读复查区块 '+blockNumber+' · '+blockHash,
      '授权交易另计网络费。请在外部钱包重新核对合约、额度、nonce 和费用。'
    ].join('\n');
    $('evmApprovalConsent').disabled=false;
  }catch{
    if(approvalReview===review) invalidateExecution('授权复查未通过，请检查钱包、额度和报价有效期后重新取价。');
  }
});
$('evmApprovalConsent').addEventListener('change',()=>{
  $('evmApprovalDownload').disabled=!approvalReview?.terms || !approvalReview.current() ||
    $('evmApprovalConsent').disabled || !$('evmApprovalConsent').checked;
});
$('evmApprovalDownload').addEventListener('click',async()=>{
  const review=approvalReview,consent=$('evmApprovalConsent');
  if(!review?.terms || $('evmApprovalDownload').disabled || consent.disabled || !consent.checked) return;
  consent.disabled=true;
  $('evmApprovalDownload').disabled=true;
  try{
    const result=await review.check();
    // A second successful preflight may advance the head. The quote anchor,
    // approval calldata and every other term must remain exactly as reviewed.
    if(!result || !review.current() || !consent.checked || approvalTerms(result).binding!==review.terms.binding) return review.changed();
    const url=URL.createObjectURL(new Blob([encodeTransactionTemplate(result)],{type:'application/json'}));
    const link=document.createElement('a');
    link.href=url;
    link.download='xone-approval-'+result.quoteId+'.json';
    link.click();
    setTimeout(()=>URL.revokeObjectURL(url),1000);
    invalidateExecution('已下载未签名授权调用，未发送。请在外部钱包核对，等待'+
      (result.action==='RESET'?'归零确认后重新取价并准备限额授权。':'授权确认后重新取价并准备兑换。'));
  }catch{
    if(approvalReview===review) invalidateExecution('授权复查或下载失败，请重新取价并核对授权。');
  }
});

let directV2Review=null;
function clearDirectV2Review(message=''){
  const old=directV2Review;
  directV2Review=null;
  if(old) for(const event of walletEvents){
    try{old.provider.removeListener(event,old.listener(event));}
    catch{ /* Old callbacks are bound to the invalidated review. */ }
  }
  $('directV2WalletCheck').disabled=!state.directV2?.ready;
  $('directV2WalletStatus').textContent=message;
  $('directV2Cancel').hidden=true;
  $('directV2Terms').textContent='';
  $('directV2Consent').checked=false;
  $('directV2Consent').disabled=true;
  $('directV2Sign').disabled=true;
  $('directV2SignPanel').hidden=true;
  $('directV2BroadcastPanel').hidden=true;
  $('directV2BroadcastConsent').checked=false;
  $('directV2BroadcastConsent').disabled=true;
  $('directV2Broadcast').disabled=true;
}
function cancelDirectV2(){
  if(directV2Review) clearDirectV2Review(directV2Review.broadcasting
    ?'已停止等待。请拒绝钱包中的待确认请求。已发送的交易无法撤销，请查看本地核账记录，勿重复提交。'
    :'已取消本次操作。如钱包仍在等待确认，请在钱包中拒绝请求。');
}
for(const id of ['apiBase','apiToken']) $(id).addEventListener('input',cancelDirectV2);
window.addEventListener('pagehide',cancelDirectV2);
$('directV2Cancel').addEventListener('click',cancelDirectV2);
$('directV2WalletCheck').addEventListener('click',async()=>{
  const q=state.quote,p=state.directV2,provider=window.ethereum,connection=connectionRevision;
  if(!q || !p?.ready || $('directV2WalletReview').hidden || $('directV2WalletCheck').disabled) return;
  clearDirectV2Review();
  if(templateExpired(q)) return invalidateExecution('交易报价已过期，请重新检查');
  if(!window.isSecureContext || !provider?.request || !provider.on || !provider.removeListener){
    $('directV2WalletStatus').textContent='请在安全连接下使用支持网络和账户变更通知的浏览器钱包。';
    return;
  }
  const current=()=>directV2Review===review && window.ethereum===provider && state.directV2===p &&
    state.quote===q && connectionRevision===connection && connectionKey()===connection.key &&
    !$('directV2WalletReview').hidden && q.quoteViewId===chain()?.viewId && useDirectV2(q) && !templateExpired(q);
  const changed=()=>{
    if(directV2Review===review) clearDirectV2Review('钱包或报价状态已变化，请重新复查。');
  };
  // Connecting for signing may announce the requested account.
  const accountsChanged=accounts=>{
    if(!review.signing || !Array.isArray(accounts) || typeof accounts[0]!=='string' ||
        accounts[0].toLowerCase()!==p.transaction.from) changed();
  };
  const review={q,p,provider,current,changed,listener:event=>event==='accountsChanged'?accountsChanged:changed};
  directV2Review=review;
  $('directV2WalletCheck').disabled=true;
  $('directV2Cancel').hidden=false;
  $('directV2WalletStatus').textContent='正在用钱包节点只读复查 DirectV2…';
  try{
    for(const event of walletEvents){
      provider.on(event,review.listener(event));
      if(!current()) throw new Error();
    }
    await checkDirectV2(p,q);
    const {verifyDirectV2Wallet}=await import('./evm-wallet.js?v=direct-v2-allowance');
    if(!current()) throw new Error();
    const result=await verifyDirectV2Wallet(provider,p,q,preparedEvmFields(),chain(),evmFees(),current);
    await checkDirectV2(p,q);
    const {directV2BroadcastAllowed}=await import('./direct-v2-policy.js');
    if(!current()) throw new Error();
    $('directV2WalletStatus').textContent=`钱包节点复查通过 · 区块 ${result.number} · ${result.hash}。模拟结果不能证明实际成交。未签名、未广播。`;
    $('directV2Terms').textContent=[
      q.chainKey+' · 执行器 '+p.transaction.to,
      '付款人 '+p.caller+' · 收款人 '+p.recipient,
      '卖出 '+p.requiredInput+' × '+p.fundingObservation.sell_token,
      '买入 '+p.grossBuyAmount+' × '+q.executionBinding.buyToken+'（最小单位）',
      '网络费预算 '+p.feeContext.max_network_fee+' wei · nonce '+p.feeContext.nonce,
      '报价截止 '+new Date(p.deadlineMs).toISOString()
    ].join('\n');
    review.passed=true;
    $('directV2WalletCheck').disabled=false;
    $('directV2Consent').disabled=false;
    $('directV2SignPanel').hidden=false;
    if(directV2BroadcastAllowed(p,q,chain())){
      $('directV2BroadcastPanel').hidden=false;
      $('directV2BroadcastConsent').disabled=false;
    }
  }catch{
    if(directV2Review===review) clearDirectV2Review('钱包节点复查未通过，请检查网络、授权、余额和费用后重试。');
  }
});
$('directV2Consent').addEventListener('change',()=>{
  const review=directV2Review;
  $('directV2BroadcastConsent').checked=false;
  $('directV2Broadcast').disabled=true;
  $('directV2Sign').disabled=!review?.passed || !review.current() || !$('directV2Consent').checked;
});
$('directV2BroadcastConsent').addEventListener('change',()=>{
  const review=directV2Review;
  $('directV2Consent').checked=false;
  $('directV2Sign').disabled=true;
  $('directV2Broadcast').disabled=!review?.passed || !review.current() ||
    $('directV2BroadcastPanel').hidden || !$('directV2BroadcastConsent').checked;
});
let directV2Archive=null;
$('directV2ReviewDownload').addEventListener('click',()=>{
  if(!directV2Archive) return;
  const link=document.createElement('a');
  link.download='xone-direct-v2-receipt-'+directV2Archive.hash+'.json';
  const url=URL.createObjectURL(directV2Archive.blob);
  try{link.href=url;link.click();}
  finally{setTimeout(()=>URL.revokeObjectURL(url),1000);}
});
function beginDirectV2Signing(review){
  directV2Archive=null;
  $('directV2Archive').hidden=true;
  $('directV2ReviewDownload').disabled=true;
  $('directV2ReviewDigest').textContent='';
  $('directV2ReviewHash').textContent='';
  review.passed=false;
  review.signing=true;
  $('directV2WalletCheck').disabled=true;
  $('directV2Consent').checked=false;
  $('directV2Consent').disabled=true;
  $('directV2Sign').disabled=true;
  $('directV2BroadcastConsent').checked=false;
  $('directV2BroadcastConsent').disabled=true;
  $('directV2Broadcast').disabled=true;
}
function offerDirectV2Archive(blob,hash,digest){
  directV2Archive={blob,hash};
  $('directV2ReviewHash').textContent='交易哈希 '+hash;
  $('directV2ReviewDigest').textContent=digest;
  $('directV2ReviewDownload').disabled=false;
  $('directV2Archive').hidden=false;
}
$('directV2Sign').addEventListener('click',async()=>{
  const review=directV2Review;
  if(!review?.passed || $('directV2SignPanel').hidden || !$('directV2Consent').checked || $('directV2Sign').disabled) return;
  const {provider,p,q,current}=review;
  if(!current()) return review.changed();
  beginDirectV2Signing(review);
  $('directV2WalletStatus').textContent='正在复核交易并请求钱包仅签名…';
  try{
    await checkDirectV2(p,q);
    const {signDirectV2Wallet,directV2ReviewPackage}=await import('./evm-wallet.js?v=direct-v2-allowance');
    if(!current()) throw new Error();
    const signed=await signDirectV2Wallet(provider,p,q,preparedEvmFields(),chain(),evmFees(),current);
    if(!current()) throw new Error();
    const pack=await directV2ReviewPackage(p,q,preparedEvmFields(),chain(),evmFees(),signed.transactionHash);
    const blob=new Blob([encodeTransactionTemplate(pack)],{type:'application/json'});
    if(blob.size>receiptLimit) throw new Error();
    const digest=await receiptDigest(await blob.arrayBuffer());
    await checkDirectV2(p,q);
    if(!current()) throw new Error();
    const link=document.createElement('a');
    link.download='xone-direct-v2-'+signed.transactionHash+'.txt';
    const url=URL.createObjectURL(new Blob([signed.signedTransaction],{type:'text/plain'}));
    try{link.href=url;link.click();}
    finally{setTimeout(()=>URL.revokeObjectURL(url),1000);}
    if(directV2Review!==review || !current()) return;
    clearDirectV2Review(`签名核验通过 · 已请求下载 · 交易哈希 ${signed.transactionHash}。未上传、未广播，请妥善保管签名文件。`);
    offerDirectV2Archive(blob,signed.transactionHash,digest);
  }catch{
    if(directV2Review===review) clearDirectV2Review('钱包复查、仅签名或签名核验未通过。请检查账户和钱包支持情况后重新复查。');
  }
});

$('directV2Broadcast').addEventListener('click',async()=>{
  const review=directV2Review,consent=$('directV2BroadcastConsent').checked;
  if(!review?.passed || $('directV2BroadcastPanel').hidden || !consent || $('directV2Broadcast').disabled) return;
  const {provider,p,q,current}=review;
  if(!current()) return review.changed();
  beginDirectV2Signing(review);
  review.broadcasting=true;
  $('directV2WalletStatus').textContent='正在复查交易，钱包签名通过后将向钱包节点提交一次…';
  try{
    await checkDirectV2(p,q);
    const {broadcastDirectV2Wallet}=await import('./evm-wallet.js?v=direct-v2-allowance');
    if(!current()) throw new Error();
    const result=await broadcastDirectV2Wallet(provider,p,q,preparedEvmFields(),chain(),evmFees(),current,consent);
    if(directV2Review!==review) return;
    const {transactionHash,archive,digest,status}=result;
    const outcome=status==='SUBMITTED'?'SUBMITTED · 钱包节点已接收，待核账':'UNKNOWN · 广播结果未知';
    clearDirectV2Review(`${outcome} · 交易哈希 ${transactionHash}。请在 DirectV2 外部交易核账中选择本地记录，勿重复提交。`);
    offerDirectV2Archive(new Blob([encodeTransactionTemplate(archive)],{type:'application/json'}),transactionHash,digest);
  }catch{
    if(directV2Review===review) clearDirectV2Review('广播未确认。请检查本地提交记录及钱包。如已有记录，请按原交易哈希复查，勿重复提交。');
  }finally{
    loadBroadcastHistory('directV2');
  }
});

let router02Review=null;
function resetRouter02Review(){
  router02Review?.detach();
  router02Review=null;
  $('router02WalletReview').hidden=true;
  $('router02WalletCheck').disabled=true;
  $('router02WalletStatus').textContent='';
}
window.addEventListener('pagehide',()=>router02Review?.changed());
$('router02WalletCheck').addEventListener('click',async()=>{
  const button=$('router02WalletCheck'),status=$('router02WalletStatus');
  const q=state.quote,p=state.preparation;
  if(button.disabled || $('router02WalletReview').hidden || !q || !p?.ready) return;
  if(templateExpired(q)) return invalidateExecution('交易报价已过期，请重新检查');
  router02Review?.detach();
  const provider=window.ethereum,connection=connectionRevision;
  const changed=()=>{
    if(router02Review!==review) return;
    review.detach();
    router02Review=null;
    status.textContent='钱包状态已变化，请重新复核。';
    button.disabled=false;
  };
  const review={provider,changed,detach(){
    if(provider?.on && provider.removeListener) for(const event of walletEvents){
      try{provider.removeListener(event,changed);}
      catch{ /* A stale event cannot affect a newer review. */ }
    }
  }};
  router02Review=review;
  const current=()=>router02Review===review && state.quote===q && state.preparation===p &&
    provider===window.ethereum && connection===connectionRevision && connection.key===connectionKey() &&
    q.quoteViewId===chain()?.viewId && !templateExpired(q);
  button.disabled=true;
  status.textContent='正在向钱包节点只读复核 Router02 交易…';
  let passed=false;
  try{
    if(!window.isSecureContext || typeof provider?.request!=='function'){
      status.textContent='未检测到钱包节点，请在安全连接下使用浏览器钱包。';
      return;
    }
    if(provider.on && provider.removeListener) for(const event of walletEvents) provider.on(event,changed);
    const {verifyRouter02Wallet}=await import('./evm-wallet.js?v=router02-wallet');
    if(!current()) throw new Error();
    validateQuoteView(q);
    const result=await verifyRouter02Wallet(provider,p,q,preparedEvmFields(),chain(),evmFees(),current);
    if(!current()) throw new Error();
    validateQuoteView(q);
    status.textContent=`钱包节点只读复核通过 · 区块 ${result.number} · ${result.hash} · 模拟返回输入 ${result.spent} · 模拟返回输出 ${result.received}（最小单位） · 未核对交易后余额，未签名、未广播，生产资格未开放。`;
    passed=true;
  }catch{
    if(router02Review===review) status.textContent='钱包节点只读复核失败，请核对网络、余额、授权和交易限额。';
  }finally{
    if(router02Review===review){
      if(!passed){
        review.detach();
        router02Review=null;
      }
      button.disabled=false;
      if(templateExpired(q)) invalidateExecution('交易报价已过期，请重新检查');
    }
  }
});

function v3SignedRouter(template){
  if(!window.isSecureContext || connectionRevision.key!==connectionKey()) return null;
  const pools=new Set(chain().pools.filter(p=>p.execution?.v3SignedCheck===true).map(p=>p.poolId));
  return template.legs.every(leg=>leg.hops.every(hop=>pools.has(hop.pool_id)))?registrationRouter():null;
}
// The receipt binding survives one-time wire retrieval, but not a new
// signature attempt or template. Never put the wire in the archive.
let v3ReceiptHash=null;
function setV3ReceiptHash(hash){
  v3ReceiptHash=hash;
  $('v3ReceiptDigest').textContent='';
  $('v3SaveReceipt').textContent=hash?'下载已绑定交易哈希的 V3 核账包':'下载 V3 核账包（未绑定交易哈希）';
}
let v3Download=null;
function v3BroadcastControls(){
  const item=v3Download,consent=$('v3BroadcastConsent');
  $('v3BroadcastPanel').hidden=!item?.allowed;
  consent.disabled=!item?.allowed || !!item.broadcasting || $('v3SignedDownload').disabled;
  if(consent.disabled) consent.checked=false;
  $('v3Broadcast').disabled=consent.disabled || !consent.checked;
  $('v3BroadcastCancel').textContent=item?.broadcasting?'停止等待并清除原文':'取消并清除原文';
}
function discardV3Download(){
  const item=v3Download;
  v3Download=null;
  $('v3SignedDownload').disabled=true;
  v3BroadcastControls();
  if(item){
    if(item.broadcasting){
      $('v3SignedPanel').disabled=false;
      $('independentButton').disabled=!state.transactionTemplate;
      $('v3WalletStatus').textContent='已停止等待，交易可能已发送。请按原交易哈希 '+item.transactionHash+' 复查，勿重发。';
    }
    item.wire='';
    item.detach();
  }
}
$('v3BroadcastConsent').addEventListener('change',v3BroadcastControls);
$('v3BroadcastCancel').addEventListener('click',()=>{
  if(!v3Download) return;
  if(!v3Download.broadcasting) $('v3WalletStatus').textContent='已取消本次操作并清除原文。';
  discardV3Download();
});
$('v3Broadcast').addEventListener('click',async()=>{
  const item=v3Download,consent=$('v3BroadcastConsent').checked;
  if(!item?.allowed || !item.wire || item.broadcasting || !consent ||
    $('v3BroadcastPanel').hidden || $('v3Broadcast').disabled || $('v3SignedDownload').disabled) return;
  const current=()=>v3Download===item && item.current() && v3ReceiptHash===item.transactionHash;
  if(!current()){
    discardV3Download();
    $('v3WalletStatus').textContent='交易状态已变化，已清除原文。';
    return;
  }
  const template=state.transactionTemplate,q=state.quote;
  item.broadcasting=true;
  $('independentButton').disabled=true;
  $('v3SignedPanel').disabled=true;
  $('v3SignedDownload').disabled=true;
  v3BroadcastControls();
  $('v3WalletStatus').textContent='正在复查已核签交易，复查通过后向钱包节点提交一次…';
  try{
    const {broadcastV3Wallet}=await import('./evm-wallet.js?v=v3-chain-scope');
    if(!current()) throw new Error();
    validateQuoteView(q);
    const result=await broadcastV3Wallet(item.provider,template,q,v3ReceiptChain(chain(),q,template),
      current,consent,item.transactionHash,item.wire);
    if(v3Download!==item) return;
    discardV3Download();
    const outcome=result.status==='SUBMITTED'?'SUBMITTED · 钱包节点已接收，待核账':'UNKNOWN · 广播结果未知';
    $('v3WalletStatus').textContent=outcome+' · 交易哈希 '+item.transactionHash+'。请在 V3 外部交易核账中选择本地记录，勿重发。';
    $('v3ReceiptDigest').textContent=result.digest;
  }catch{
    if(v3Download===item){
      discardV3Download();
      $('v3WalletStatus').textContent='广播未确认。请按原交易哈希 '+item.transactionHash+' 复查，勿重发。';
    }
  }finally{
    loadBroadcastHistory('v3');
  }
});
function clearV3Signed(){
  discardV3Download();
  $('v3WalletTrust').checked=false;
  $('v3WalletSign').disabled=true;
  $('v3SignedWire').value='';
  $('v3SignedTrust').checked=false;
  $('v3SignedCheck').disabled=true;
}
$('v3SignedWire').addEventListener('input',()=>{
  discardV3Download();
  $('v3WalletTrust').checked=false;
  $('v3WalletSign').disabled=true;
  $('v3SignedTrust').checked=false;
  $('v3SignedCheck').disabled=true;
});
$('v3SignedTrust').addEventListener('change',()=>{
  $('v3SignedCheck').disabled=!$('v3SignedTrust').checked || !$('v3SignedWire').value;
});
$('v3WalletTrust').addEventListener('change',()=>{
  const approved=$('v3WalletTrust').checked;
  clearV3Signed();
  $('v3WalletTrust').checked=approved;
  $('v3WalletSign').disabled=!approved;
});
$('v3WalletSign').addEventListener('click',()=>{
  if(!$('v3SignedPanel').hidden && !$('v3SignedPanel').disabled && $('v3WalletTrust').checked &&
    state.quote && state.transactionTemplate) reviewV3Template(state.quote,state.transactionTemplate,'wallet');
});
$('v3SignedDownload').addEventListener('click',async()=>{
  const item=v3Download;
  if(!item || $('v3SignedDownload').disabled) return;
  $('v3SignedDownload').disabled=true;
  v3BroadcastControls();
  let timer;
  try{
    if(!item.current()) throw new Error();
    const [accounts,network]=await Promise.race([
      Promise.all(['eth_accounts','eth_chainId'].map(method=>item.provider.request({method,params:[]}))),
      new Promise((_,reject)=>{timer=setTimeout(()=>reject(new Error()),5000);})
    ]);
    const {checkedV3Wire}=await import('./evm-wallet.js?v=v3-chain-scope');
    if(item!==v3Download || !item.current() || !Array.isArray(accounts) ||
        accounts[0]?.toLowerCase()!==item.caller || typeof network!=='string' ||
        network.toLowerCase()!==item.network ||
        checkedV3Wire(state.transactionTemplate,item.wire)!==item.transactionHash) throw new Error();
    const a=document.createElement('a');
    const url=URL.createObjectURL(new Blob([item.wire],{type:'text/plain'}));
    a.href=url;a.download='xone-v3-'+item.transactionHash+'.txt';
    discardV3Download();
    try{a.click();}finally{setTimeout(()=>URL.revokeObjectURL(url),1000);}
  }catch{
    if(item===v3Download){
      discardV3Download();
      $('v3WalletStatus').textContent='无法确认当前钱包或交易状态，已清除下载内容。';
    }
  }finally{clearTimeout(timer);}
});
$('v3SignedCheck').addEventListener('click',()=>{
  if(!$('v3SignedPanel').hidden && !$('v3SignedPanel').disabled && $('v3SignedTrust').checked &&
    state.quote && state.transactionTemplate) reviewV3Template(state.quote,state.transactionTemplate,true);
});
for(const input of [apiBase,$('apiToken')]) input.addEventListener('input',()=>{
  if(!$('v3SignedPanel').hidden) invalidateExecution('Router 连接信息已变化，请重新获取交易报价');
});
window.addEventListener('pagehide',()=>{
  if(!$('v3SignedPanel').hidden) invalidateExecution('请重新获取交易报价');
});

// Each external signature check starts a new pinned read. A previous read
// never authorizes sending bytes to the Router.
async function reviewV3Template(q,template,signed=false){
  const button=$('independentButton'),status=$('v3WalletStatus');
  if(button.disabled || $('v3WalletReview').hidden) return;
  if(templateExpired(q)) return invalidateExecution('交易模板已过期，请重新检查');
  const wallet=signed==='wallet';
  let wire=signed && !wallet?$('v3SignedWire').value.toLowerCase():'';
  const router=$('v3SignedRouter').textContent,connection=connectionRevision;
  clearV3Signed();
  if(signed){
    // Once a swap signature can leave this page, require a fresh quote
    // before preparing an approval with a separate wallet nonce.
    clearEvmApproval();
    setV3ReceiptHash(null);
    $('v3SaveReceipt').disabled=true;
  }
  $('v3SignedPanel').disabled=true;
  const controller=new AbortController();
  state.independentAbort?.abort();
  state.independentAbort=controller;
  const current=()=>!controller.signal.aborted && state.quote===q && state.transactionTemplate===template;
  let provider;
  const walletChange=new AbortController();
  const onChange=()=>{
    walletChange.abort();
    if(v3Download?.current===checkCurrent){
      const sending=v3Download.broadcasting;
      discardV3Download();
      if(!sending) status.textContent='钱包状态已变化，已清除下载内容。';
    }
  };
  // A first connection can announce the requested account. Any different
  // account, chain change or disconnect invalidates this signing operation.
  const accountChanged=accounts=>{
    if(!wallet || !Array.isArray(accounts) || typeof accounts[0]!=='string' ||
        accounts[0].toLowerCase()!==template.transaction.from) onChange();
  };
  const listener=event=>event==='accountsChanged'?accountChanged:onChange;
  const detach=()=>{
    if(provider?.on && provider.removeListener){
      for(const event of walletEvents){
        try{provider.removeListener(event,listener(event));}
        catch{ /* An obsolete listener can only invalidate its own read. */ }
      }
    }
  };
  const checkCurrent=()=>current() && !walletChange.signal.aborted && window.ethereum===provider && !templateExpired(q) &&
    templateValidator(q)===v3BuildMatches && q.quoteViewId===chain()?.viewId &&
    (!signed || (router && connection===connectionRevision && router===v3SignedRouter(template))) &&
    template.transaction.from===$('caller').value.trim().toLowerCase();
  button.disabled=true;
  $('evmApprovalCheck').disabled=true;
  status.textContent=wallet?'请在钱包确认连接，复核通过后仅请求签名…':'正在向钱包节点只读复核交易…';
  try{
    if(signed && (coolingDown() || !router || router!==v3SignedRouter(template) ||
        (!wallet && (wire.length>262146 || !/^0x(?:[a-f0-9]{2})+$/.test(wire))))) throw new Error();
    provider=window.ethereum;
    if(!window.isSecureContext || typeof provider?.request!=='function'){
      status.textContent='未检测到钱包节点，请在安全连接下使用浏览器钱包。';
      return;
    }
    validateQuoteView(q);
    if(provider.on && provider.removeListener){
      for(const event of walletEvents) provider.on(event,listener(event));
    }
    const {verifyV3WalletTemplate,signV3Template,checkedV3Wire}=await import('./evm-wallet.js?v=v3-chain-scope');
    if(!checkCurrent()) throw new Error('交易条件已变化');
    const block=wallet?await signV3Template(provider,template,q,chain(),checkCurrent):
      await verifyV3WalletTemplate(provider,template,q,chain(),checkCurrent);
    if(!checkCurrent()) throw new Error('交易条件已变化');
    validateQuoteView(q);
    if(signed){
      if(wallet) wire=block.signedTransaction;
      const transactionHash=checkedV3Wire(template,wire),buildHash=template.buildHash;
      const op=isOpV3Chain(q.chainKey);
      if(wallet && block.transactionHash!==transactionHash) throw new Error();
      if(!checkCurrent() || coolingDown()) throw new Error();
      status.textContent='正在向已确认的 Router 发送签名原文核验…';
      const signal=AbortSignal.any([controller.signal,walletChange.signal,AbortSignal.timeout(10000)]);
      const pending=request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/build`,{
        method:'POST',signal,isCurrent:checkCurrent,cache:'no-store',credentials:'omit',
        referrerPolicy:'no-referrer',quoteChainKey:q.chainKey,
        body:JSON.stringify({checkV3LocalSimulation:true,checkV3Signed:{buildHash,transactionHash,signedTransaction:wire}})
      });
      if(!op) wire='';
      const reply=await pending;
      const expected={quoteId:q.quoteId,buildHash,transactionHash,caller:template.transaction.from,
        signatureVerified:true,submitted:false,ready:false,productionReady:false};
      if(op){
        if(!await v3SignedFeesMatch(template,reply?.opFees,wire)) throw new Error();
        wire='';
        expected.opFees=reply.opFees;
      }
      if(!checkCurrent() || !reply || Object.keys(reply).length!==Object.keys(expected).length ||
          !Object.entries(expected).every(([key,value])=>reply[key]===value)) throw new Error();
      validateQuoteView(q);
      if(wallet){
        // A deployment without the optional policy still supports sign-only export.
        const allowed=!op && await import('./v3-policy.js').then(
          policy=>policy.v3BroadcastAllowed(template,q,v3ReceiptChain(chain(),q,template)),()=>false);
        if(!checkCurrent()) throw new Error();
        v3Download={wire:block.signedTransaction,transactionHash,provider,current:checkCurrent,detach,allowed,
          caller:template.transaction.from,network:'0x'+BigInt(template.transactionContext.chain_id).toString(16)};
        $('v3SignedDownload').disabled=false;
        v3BroadcastControls();
      }
      setV3ReceiptHash(transactionHash);
      const f=reply.opFees;
      const detail=op?`历史模拟执行费 ${f.evmFeeWei} wei · L1 数据费 ${f.l1DataFeeWei} wei · 运营费 ${f.operatorFeeWei} wei · 合计 ${f.totalChargedWei} wei · 付款人净扣款 ${f.payerNetDebitWei} wei`:'完整链费仍需核实';
      status.textContent=`签名核验通过 · 交易哈希 ${transactionHash} · 钱包复核区块 ${block.number} · 未广播，${detail}。`;
      return;
    }
    status.textContent=`钱包节点只读复核通过 · 区块 ${block.number} · ${block.hash} · 仅适用于该区块，未签名、未广播，完整链费仍需核实。`;
  }catch{
    if(current()) status.textContent=signed?'签名核验失败，请检查交易内容、网络和权限。发送后即使核验失败，Router 也可能已收到原文。':
      '钱包节点只读复核失败，请检查网络、节点支持、交易限额和资金条件。下载文件仅为本地模板。';
  }finally{
    wire='';
    if(v3Download?.current!==checkCurrent) detach();
    if(current()){
      if(templateExpired(q)) invalidateExecution('交易模板已过期，请重新检查');
      else{
        button.disabled=false;
        if(!$('evmApprovalPanel').hidden) $('evmApprovalCheck').disabled=false;
        $('v3SignedPanel').disabled=false;
        $('v3SaveReceipt').disabled=false;
      }
    }
  }
}
$('independentButton').addEventListener('click',async()=>{
  if (coolingDown()) return;
  const q=state.quote,p=state.preparation,template=state.transactionTemplate;
  const seq=state.quoteSeq,preparationSeq=state.prepareSeq;
  if(q && template && !$('v3WalletReview').hidden) return reviewV3Template(q,template);
  if(!q||(!template&&!p?.ready)||(template&&!tridentBuildAvailable(q,chain())))return;
  const sourceMode=()=>$('pancakeProofOption').hidden?'local':$('pancakeSourceMode').value;
  const mode=sourceMode();
  const discovery=mode==='discovery',context=mode==='context'||discovery;
  const proof=mode!=='local',refresh=mode==='refresh'||context,header=mode==='header'||refresh;
  if (!$('pancakeProofOption').hidden && $('pancakeSourceMode').selectedOptions[0]?.disabled!==false) return;
  const controller=new AbortController();
  const current=()=>seq===state.quoteSeq&&preparationSeq===state.prepareSeq&&
    !controller.signal.aborted&&mode===sourceMode();
  if(Date.now()>=q.validity.expiresAtMs){invalidateExecution('交易报价已过期，请重新检查');return;}
  state.independentAbort?.abort();state.independentAbort=controller;state.independent=null;resetWalletSigning();$('independentButton').disabled=true;
  if(!$('router02SignPanel').hidden){
    discardRouter02Signature();
    preparedControls();
  }
  if (!$('pancakeProofOption').hidden) resetPancakeReview();
  if (q.chainKey?.startsWith('evm:')) $('preparation').textContent=proof?'正在核对账户和存储证明并模拟交易…':'正在模拟交易…';
  try{
    if(template){
      if(templateExpired(q)){invalidateExecution('交易模板已过期，请重新检查');return;}
      const evidence=await request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/simulate`,{
        method:'POST',body:JSON.stringify({checkTridentSourceState:true}),signal:state.independentAbort.signal,quoteChainKey:q.chainKey
      });
      if(!current()||state.transactionTemplate!==template)return;
      if(templateExpired(q)){invalidateExecution('交易模板已过期，请重新检查');return;}
      validateQuoteView(q);
      const tx=evidence.transaction, expected=template.transaction;
      if(evidence.quoteId!==q.quoteId||evidence.quoteKind!==q.kind||evidence.bindingHash!==template.bindingHash||
        evidence.quoteViewId!==q.quoteViewId||evidence.planHash!==q.planHash||
        evidence.snapshotRef?.block?.hash!==q.snapshotRef.block.hash||
        tx?.chain_key!==expected.chain_key||tx.from!==expected.from||tx.to!==expected.to||
        tx.data!==expected.data||tx.value!==expected.value||
        evidence.sourceAccountProofs?.blockHash!==q.snapshotRef.block.hash) {
        throw new Error('本地模拟证据与当前交易模板不一致');
      }
      if(evidence.verification?.success!==true || evidence.outcome?.actual_input_consumed!==q.consumedIn ||
          evidence.outcome?.actual_buy_amount!==q.grossBuyAmount)throw new Error('本地执行结果与报价不一致');
      $('preparation').textContent=`账户证明检查与本地执行通过 · 实际输入 ${evidence.outcome.actual_input_consumed} · 到账 ${evidence.outcome.actual_buy_amount}（最小单位） · 本地执行费 ${evidence.fees.evmFeeWei} wei`;
      return;
    }
    const evm=q.chainKey?.startsWith('evm:');
    try {
      await checkPreparation(p,q);
    } catch (e) {
      if (current() && state.preparation===p) invalidateExecution(e.message);
      return;
    }
    if (!current() || state.preparation!==p) return;
    const evidence=await request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/preparations/${encodeURIComponent(p.preparationHash)}/${evm?'simulate-evm':'simulate-independent'}`,{
      method:'POST',signal:controller.signal,quoteChainKey:q.chainKey,
      body:proof?JSON.stringify({checkPancakeSourceState:true,checkPancakeSourceHeader:header||undefined,
        refreshPancakeSourceState:refresh||undefined,refreshPancakeBlockContext:context||undefined,
        discoverPancakeStorage:discovery||undefined}):undefined
    });
    if(!current()||state.preparation!==p)return;
    if(evm) {
      if(!/^0x(?:[0-9a-f]{2})+$/i.test(p.unsignedTransaction))throw new Error('待签名交易格式无效');
      const bytes=Uint8Array.from(p.unsignedTransaction.slice(2).match(/../g),value=>Number.parseInt(value,16));
      const unsignedHash=Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',bytes)),value=>value.toString(16).padStart(2,'0')).join('');
      const matches=await evmPreparedEvidenceMatches(q,p,evidence,unsignedHash,proof,header,refresh,context,discovery,chain());
      const failure=!matches && !proof ? await router02FailureText(q,p,evidence,unsignedHash) : '';
      if(!current()||state.preparation!==p)return;
      if(templateExpired(q)){invalidateExecution('EVM交易已过期，请重新检查');return;}
      validateQuoteView(q);
      if(failure){
        $('preparation').textContent=failure;
        return;
      }
      if(!matches)throw new Error('独立模拟证据与当前EVM交易不一致');
      state.independent=evidence;
      preparedControls();
      if (!$('pancakeProofOption').hidden) {
        const summary=evidence.sourceAccountProofs;
        const source=header?'Router 已核对报价区块头哈希，未验证共识和最终性':'未独立验证区块头';
        $('preparation').textContent=proof
          ?`已按 RPC 返回的状态根核对 ${summary.accounts} 个账户和 ${summary.storageSlots} 个存储槽，${source}`
          :'未请求 RPC 状态证明';
        if(refresh) $('preparation').textContent+=' · 已用证明刷新本次模拟状态，报价区块不变';
        if(context) $('preparation').textContent+=` · 已核对下一块 ${summary.executionContext.blockNumber} 的区块头，仅按上海规则投影模拟`;
        if(discovery) $('preparation').textContent+=` · 自动补齐并验证了 ${summary.storageDiscovery.addedSlots} 个存储槽`;
        if(summary?.preparedCode) $('preparation').textContent+=' · 已使用交易准备时核验的 5 份合约代码';
      } else {
        $('preparation').textContent=evmPreparationText(p);
      }
      $('preparation').textContent+=` · 本地EVM独立执行通过，实际输入 ${evidence.outcome.actual_input_consumed} / 到账 ${evidence.outcome.actual_buy_amount}，执行费 ${evidence.fees.evmFeeWei} wei（基于本地状态，生产资格未开放）`;
      return;
    }
    if(evidence.preparationHash!==p.preparationHash||evidence.planHash!==q.planHash||evidence.quoteViewId!==q.quoteViewId||evidence.success!==true)throw new Error('独立模拟证据与当前交易不一致');
    state.independent=evidence;refreshWalletActions();$('preparation').textContent+=` · 独立本地SBF模拟通过，实际输入 ${evidence.actualInput} / 到账 ${evidence.actualOutput}，CU ${evidence.unitsConsumed}，证据 ${evidence.evidenceHash}（${evidence.accountSource==='PREPARATION_RPC_CAPTURE'?'RPC账户快照，非历史银行证明':'受控银行'}，生产资格未开放）`;
    $('preparation').textContent+=nativeEconomicsText(evidence,{chainKey:q.chainKey,preparationHash:p.preparationHash});
  }catch(e){if(current()&&e.name!=='AbortError'){$('preparation').textContent=`独立模拟失败：${e.message}`;state.independent=null;}}
  finally{if(current())$('independentButton').disabled=false;}
});
// Retain only the quoted pools and protocol views. Do not export unrelated
// discovery data, current form fields or any connection configuration.
function v3ReceiptChain(view,q,template){
  const ids=new Set(template.legs.flatMap(leg=>leg.hops.map(hop=>hop.pool_id)));
  const {chainKey,viewId,snapshotRef}=view;
  const protocolViews=view.protocolViews.filter(p=>Object.hasOwn(q.protocolViewIds,p.protocol+'@'+p.adapterVersion));
  const pools=view.pools.filter(p=>ids.has(p.poolId)).map(p=>({
    poolId:p.poolId,protocol:p.protocol,token0:p.token0,token1:p.token1,available:p.available,
    adapterVersion:p.adapterVersion,protocolViewId:p.protocolViewId,
    transactionBuildEndpoint:p.transactionBuildEndpoint,quoteModes:p.quoteModes,
    estimateOnlyQuoteModes:p.estimateOnlyQuoteModes??[],execution:{v3LocalBuild:p.execution.v3LocalBuild,
      ...(p.execution.localSimulationModel?{localSimulationModel:p.execution.localSimulationModel}:{})}
  }));
  return {chainKey,viewId,snapshotRef,protocolViews,pools};
}

const receiptLimit=8*1024*1024;
async function receiptDigest(bytes){
  const digest=await crypto.subtle.digest('SHA-256',bytes);
  return Array.from(new Uint8Array(digest),b=>b.toString(16).padStart(2,'0')).join('');
}
$('v3SaveReceipt').addEventListener('click',async()=>{
  const template=state.transactionTemplate,q=state.quote;
  if(!template || !q || $('v3WalletReview').hidden || $('v3SaveReceipt').disabled) return;
  const transactionHash=v3ReceiptHash,review=state.independentAbort;
  const current=()=>template===state.transactionTemplate && q===state.quote &&
    !approvalReview && review===state.independentAbort && transactionHash===v3ReceiptHash;
  try{
    const view=v3ReceiptChain(chain(),q,template);
    if(!await v3BuildMatches(template,q,$('caller').value.trim().toLowerCase(),view)) throw new Error();
    if(!current()) return;
    const archive={template,quote:q,chain:view};
    if(transactionHash) archive.transactionHash=transactionHash;
    const blob=new Blob([encodeTransactionTemplate(archive)],{type:'application/json'});
    if(blob.size>receiptLimit) throw new Error();
    const digest=await receiptDigest(await blob.arrayBuffer());
    if(!current()) return;
    $('v3ReceiptDigest').textContent=digest;
    const a=document.createElement('a');
    const url=URL.createObjectURL(blob);
    a.href=url;a.download='xone-v3-receipt-'+(transactionHash||template.buildHash)+'.json';a.click();
    setTimeout(()=>URL.revokeObjectURL(url),1000);
  }catch{
    if(current()) $('v3WalletStatus').textContent='无法保存核账包，请检查报价和模板。';
  }
});

// This transport never shares the Router's authorization headers or stored settings.
function witnessUrl(prefix){
  const raw=$(prefix+'WitnessUrl').value.trim();
  if(!/^https?:\/\/[^/]/i.test(raw) || raw.length>2048 || /[\s\\?#@]/.test(raw)) throw new Error();
  const url=new URL(raw);
  const local=host=>['localhost','127.0.0.1','[::1]'].includes(host);
  if(url.username || url.password || (url.protocol!=='https:' &&
    !(url.protocol==='http:' && local(location.hostname) && local(url.hostname)))) throw new Error();
  return url;
}

function witnessOptions(prefix){
  return {url:witnessUrl(prefix),previous:witnessPoint(prefix+'Previous'),replacementPoint:witnessPoint(prefix+'Replacement')};
}

function witnessPoint(prefix){
  const blockNumber=$(prefix+'Number').value.trim(),blockHash=$(prefix+'Hash').value.trim().toLowerCase();
  if(!blockNumber && !blockHash) return null;
  if(!/^[1-9]\d{0,19}$/.test(blockNumber) || BigInt(blockNumber)>=(1n<<64n) ||
    !/^0x[0-9a-f]{64}$/.test(blockHash) || !BigInt(blockHash)) throw new Error();
  return {blockNumber,blockHash};
}

function receiptWitness(url,signal){
  const allowed=new Set(['eth_chainId','eth_getBlockByNumber','eth_getBlockByHash','eth_getTransactionReceipt',
    'eth_getTransactionByHash','eth_getTransactionByBlockHashAndIndex','eth_getBlockReceipts',
    'eth_call','eth_getCode','eth_getBalance','eth_getTransactionCount','eth_getProof']);
  let sequence=0,budget=32*1024*1024;
  return {async request({method,params=[]}){
    if(!allowed.has(method) || signal.aborted) throw new Error();
    const id=++sequence;
    const response=await fetch(url,{
      method:'POST',headers:{'Content-Type':'application/json'},credentials:'omit',redirect:'error',
      referrerPolicy:'no-referrer',cache:'no-store',signal,
      body:JSON.stringify({jsonrpc:'2.0',id,method,params})
    });
    if(!response.ok || Number(response.headers.get('content-length'))>budget) throw new Error();
    const reader=response.body.getReader(),decoder=new TextDecoder('utf-8',{fatal:true});
    let raw='';
    while(true){
      const {done,value}=await reader.read();
      if(done) break;
      budget-=value.byteLength;
      if(budget<0) throw new Error();
      raw+=decoder.decode(value,{stream:true});
    }
    const data=JSON.parse(raw+decoder.decode());
    if(data?.jsonrpc!=='2.0' || data.id!==id || Object.hasOwn(data,'error')===Object.hasOwn(data,'result'))
      throw new Error();
    if(Object.hasOwn(data,'result')) return data.result;
    const {code,message}=data.error;
    if(!Number.isInteger(code) || typeof message!=='string') throw new Error();
    // Only expose known negative-control responses, never provider diagnostics.
    const known=/^(unknown block|header not found|block not found)$/i.test(message.trim());
    throw Object.assign(new Error(known?message.trim():''),{code});
  }};
}

function pendingSummary(result,witness){
  const source=witness?'双节点':'钱包节点';
  if(result.replacement){
    const {transactionHash,blockNumber,blockHash}=result.replacement;
    const detail=' · '+source+'暂无原交易回执。已核验同一付款人和 nonce 的另一笔签名交易 '+transactionHash+
      ' · 区块 '+blockNumber+' · '+blockHash+'。未独立验证最终性，不能据此认定原交易成交。请核对钱包记录，避免重复提交。';
    const r=result.replacementReceipt;
    if(!r)return detail;
    const direct=r.originalMaxNetworkFee!==undefined,v3=r.originalGasBudgetWei!==undefined;
    const fees=direct?' · 替换交易执行费 '+r.executionFeeWei+' wei · L1 数据费 '+r.l1FeeWei+
      ' wei · 运营费 '+r.operatorFeeWei+' wei · 网络费合计 '+r.feeWei+' wei · 原网络费上限 '+r.originalMaxNetworkFee+
      ' wei'+(BigInt(r.feeWei)>BigInt(r.originalMaxNetworkFee)?'（实际网络费超出原网络费上限）':''):
      ' · 替换交易执行费 '+r.feeWei+' wei';
    const budget=v3?' · 原执行费上限 '+r.originalGasBudgetWei+' wei'+
      (BigInt(r.feeWei)>BigInt(r.originalGasBudgetWei)?'（实际执行费超出原执行费上限）':'')+
      (r.payerNetDebitWei===undefined?'':' · 付款人净扣款 '+r.payerNetDebitWei+' wei'):'';
    const terms=r.gasPrice!==undefined && v3?' · Gas 单价 '+r.gasPrice+' wei':
      ' · 每 Gas 费用上限 '+r.maxFeePerGas+' wei · 优先费上限 '+r.maxPriorityFeePerGas+' wei';
    return detail+'\n以下仅为调整费用后的替换交易结果。替换交易 '+r.status+
      (r.status==='SUCCESS'?' 执行成功':' 已回滚，仍会扣除执行费')+
      ' · 输入上限 '+r.inputLimit+' · 实耗 '+r.spent+' · 实收 '+r.received+
      '（各自代币最小单位）'+(v3?' · 本笔输入上限的未使用额度 '+r.unusedInput:'')+
      ' · 收录块末剩余授权 '+(direct?r.remainingAllowance:r.allowanceAfter)+'（卖币最小单位）'+
      (direct?' · 池外转出手续费 '+r.poolFee+'（卖币最小单位）':'')+
      fees+budget+terms+(witness?'\n替换交易 '+r.coverage+coverageSummary(r,true):'');
  }
  const detail=result.observation==='SEEN_PENDING'?'已查到匹配的待打包交易':
    result.observation==='NONCE_CONSUMED'?'未查到该交易，付款人的链上 nonce 已超过本笔 nonce。无法确认交易是否被替换或成交':
      '未查到该交易，无法确认是否已提交';
  return ' · '+source+'暂无回执，'+detail+'。请先核对钱包记录并稍后重查，避免重复提交。';
}

function witnessSummary(result){
  const prior=result.prior==='UNCHANGED'?'所填原区块哈希与规范链一致':result.prior==='ORPHANED'
    ?'所填原区块哈希与规范链不符，'+(result.status==='PENDING'?'当前暂无回执':'交易当前已收录'):'';
  const detail=prior?' · '+prior+'（无法证明历史收录）':'';
  if(result.status==='PENDING') return detail+pendingSummary(result,true);
  return detail+coverageSummary(result,false);
}

function coverageSummary(result,replacement){
  const target=replacement?'替换交易区块':'交易区块';
  const point=result.checkpoint.number+' · '+result.checkpoint.hash;
  if(result.coverage==='HEIGHT_ONLY'){
    const hint=replacement?' · 共同检查点 '+point+' · ':'可填写更接近收录块的可信检查点。';
    return ' · 双节点 finalized 高度已达收录高度，但距离超过 128 块，未验证连续区块链接。'+hint+'未独立验证最终性。';
  }
  if(result.ancestry){
    const {source,links}=result.ancestry;
    const origin=source==='TRUSTED'?'已匹配外部可信检查点，最终性取决于所选来源':'双节点 finalized 标签已覆盖'+target;
    const path=links===0?'检查点即收录块':'已核对从收录块至检查点的 '+links+' 个连续父块链接';
    return ' · '+origin+' · 检查点 '+point+' · '+path+' · 未独立验证最终性。';
  }
  return ' · 双节点 finalized 标签'+(result.coverage==='COVERED'?'已':'尚未')+'覆盖'+target+
    ' · 共同检查点 '+point+' · 未独立验证最终性。';
}

function settlementSummary(r,b,direct=false){
  const allowance=r.allowanceAfter===undefined?'':' · 卖币授权（最小单位） · 父块末 '+r.allowanceBefore+' · 收录块末 '+r.allowanceAfter;
  return ' · 区块 '+r.blockNumber+' · '+r.blockHash+' · 块内交易索引 '+r.transactionIndex+'（从 0 开始，共 '+r.transactionCount+' 笔）'+
    ' · 付款人 '+b.caller+' 实付 '+r.spent+'（'+b.sellToken+
    '），'+(allowance?'本笔输入上限的':'')+'未使用额度 '+r.unusedInput+' · 收款人 '+b.recipient+' 实收 '+r.received+'（'+b.buyToken+
    '），均为最小单位'+allowance+' · '+(direct?'网络费合计':'回执 Gas 费')+' '+r.feeWei+' wei';
}

function approvalReceiptText(r){
  const label={SUCCESS:'授权交易成功',REVERTED:'授权交易回滚',PENDING:'待打包',
    UNSEEN:'节点未观察到交易',REORGED:'原收录已失效'};
  const lines=[r.status+' · '+label[r.status],r.chainKey+' · 原授权交易哈希 '+r.transactionHash];
  if(r.witness){
    lines.push('双节点复核一致 · 共同观测区块 '+r.headNumber+' · '+r.headHash);
  }
  if(r.reorg) lines.push('原收录发生变化，可能出现重组。请重新核对。');
  if(r.replacementOrphaned) lines.push('此前记录的替换区块哈希已与规范链不符，已重新回查近期区块。');
  const mined=r.status==='SUCCESS'||r.status==='REVERTED';
  if(!mined){
    if(r.pendingNonce!==undefined) lines.push('已核验待打包交易的签名 · nonce '+r.pendingNonce);
    if(r.accountNonce!==undefined){
      if(!r.witness) lines.push('观测区块 '+r.headNumber+' · '+r.headHash);
      lines.push('付款账户当前 nonce '+r.accountNonce);
      if(r.replacement){
        lines.push('已核验同一付款人的同 nonce 替换交易 '+r.replacement.transactionHash,
          '替换交易收录区块 '+r.replacement.blockNumber+' · '+r.replacement.blockHash);
        if(r.replacementMatches===false) lines.push('替换交易与文件中的授权调用不同，需另行核对其用途。');
      }else if(r.nonceConsumed) lines.push('原 nonce 已消耗，本次回查未能确认替换交易。');
      else lines.push('观测区块中原 nonce 尚未消耗。');
    }
    if(!r.replacementReceipt) lines.push('尚无法确认授权结果，请稍后重查，勿重复提交。');
  }
  const receipt=mined?r:r.replacementReceipt;
  if(receipt){
    if(mined) lines.push('收录区块 '+receipt.blockNumber+' · '+receipt.blockHash);
    else lines.push('原交易仍未见，以下结果仅对应与文件授权调用相同的替换交易。勿重复提交。',
      '替换交易 '+receipt.status+' · '+label[receipt.status]);
    const target=mined?'收录区块':'替换交易收录区块';
    if(r.checkpoint) lines.push('共同 finalized 高度 '+r.checkpoint.number+' · '+r.checkpoint.hash,
      r.coverage==='COVERED'?'COVERED · 两个节点均已覆盖'+target+'。':'NOT_COVERED · 尚未共同覆盖'+target+'，请稍后重查。');
    lines.push('执行费 '+receipt.executionFeeWei+' wei（Gas '+receipt.gasUsed+' × '+receipt.effectiveGasPrice+' wei）');
    if(r.chainKey==='evm:8453'||r.chainKey==='evm:10')
      lines.push('L1 数据费 '+receipt.l1FeeWei+' wei · 运营商费用 '+receipt.operatorFeeWei+' wei · 网络费合计 '+receipt.feeWei+' wei');
    lines.push('收录块末额度 '+receipt.blockAllowance+(r.witness?' · 共同观测额度 ':' · 当前额度 ')+receipt.currentAllowance+'（卖币最小单位）');
    if(!r.witness) lines.push('额度观测区块 '+receipt.headNumber+' · '+receipt.headHash);
    if(receipt.allowanceChanged) lines.push('观测额度与本次授权目标不一致，请核对同块及后续操作。');
    if(receipt.status==='REVERTED') lines.push('本次调用未设置额度，执行费仍会扣除。');
  }
  lines.push((r.witness?'双节点一致不能证明独立故障域或主网最终性。':'单节点结果不能证明最终性。')+
    '继续授权或兑换前请重新取价并复查实际额度。');
  return lines.join('\n');
}

function bindApprovalReceipt(){
  const panel=$('evmApprovalReceipt'),file=$('evmApprovalReceiptFile'),hash=$('evmApprovalReceiptHash');
  const terms=$('evmApprovalReceiptTerms'),status=$('evmApprovalReceiptStatus');
  const consent=$('evmApprovalReceiptConsent'),button=$('evmApprovalReceiptCheck');
  const dual=$('evmApprovalReceiptWitnessEnabled'),url=$('evmApprovalReceiptWitnessUrl');
  const finalized=$('evmApprovalReceiptFinalized'),options=$('evmApprovalReceiptWitnessOptions');
  const height=$('evmApprovalReceiptReplacementNumber'),blockHash=$('evmApprovalReceiptReplacementHash');
  const consentText=$('evmApprovalReceiptConsentText'),singleText=consentText.textContent;
  const lfj=$('evmApprovalReceiptLfj'),peer=$('evmApprovalReceiptLfjWitness');
  const coverage=$('evmApprovalReceiptLfjFinality'),proof=$('evmApprovalReceiptLfjProof');
  const pending=$('evmApprovalReceiptLfjPending'),replacement=$('evmApprovalReceiptLfjReplacement');
  const prior=$('evmApprovalReceiptLfjPrior');
  let original=null,lastInclusion=null;
  let source=null,active=null,previous=null,approved=null;
  const txHash=()=>hash.value.trim().toLowerCase();
  const viaRouter=()=>source?.pkg?.chainKey==='evm:43114';
  const checks=()=>({checkWitness:peer.checked,checkFinality:coverage.checked,checkTokenProof:proof.checked,
    checkPending:pending.checked});
  const otherHash=()=>replacement.value.trim().toLowerCase();
  function clearOriginal(){
    original=lastInclusion=null;
    replacement.value=prior.textContent='';
    replacement.disabled=true;
  }
  function hasOriginal(){
    return original && original.item===source && original.connection===connectionRevision &&
      original.result.transactionHash===txHash() && Boolean(original.result.witness)===peer.checked && pending.checked;
  }
  function routerReady(){
    return window.isSecureContext && connectionRevision.key===connectionKey() && registrationRouter();
  }
  function controls(){
    height.disabled=blockHash.disabled=!dual.checked || previous?.pendingNonce===undefined;
    if(height.disabled) height.value=blockHash.value='';
    if(!hasOriginal())clearOriginal();
    const other=otherHash();
    consent.disabled=!!active || !source?.pkg || (viaRouter()?!routerReady():dual.checked && !url.value.trim()) ||
      (other && (other===txHash() || !/^0x[0-9a-f]{64}$/.test(other) || !BigInt(other))) ||
      !/^0x[0-9a-f]{64}$/.test(txHash()) || !BigInt(txHash());
    button.disabled=consent.disabled || !consent.checked;
  }
  function reset(message=''){
    const old=active;
    active=null;
    if(old){
      clearTimeout(old.timer);
      old.controller.abort();
      if(old.provider)for(const event of walletEvents){
        try{old.provider.removeListener(event,old.cancel);}catch{ /* Detached callbacks check identity. */ }
      }
    }
    status.textContent=message;
    approved=null;
    consent.checked=false;
    controls();
  }
  function witnessChanged(){
    const remote=viaRouter();
    lfj.hidden=!remote;
    $('evmApprovalReceiptLocalInfo').hidden=$('evmApprovalReceiptLocalWitness').hidden=remote;
    options.hidden=remote || !dual.checked;
    if(remote){
      dual.checked=finalized.checked=false;
      url.value='';
      if(coverage.checked)peer.checked=true;
      peer.disabled=coverage.checked;
      if(!hasOriginal())clearOriginal();
      const address=routerReady();
      consentText.textContent=address
        ? '我同意向管理员 Router '+address+' 发送交易哈希、付款人、卖币合约、授权对象、金额、执行器版本和检查选项。'+
          (otherHash()?'先复查原交易，仍待打包或未见时查询替换哈希并复查两笔结果。额度证明和 finalized 检查仅用于替换交易。':'')+
          '仅只读核账，不上传原文件、不签名、不广播。'
        : '请使用安全连接并确认 HTTPS 或本机 Router 地址和管理员令牌。';
      reset();
      return;
    }
    peer.disabled=peer.checked=coverage.checked=proof.checked=pending.checked=false;
    if(!dual.checked){
      url.value='';
      finalized.checked=false;
    }
    consentText.textContent=dual.checked
      ?'我已核对文件条款和第二节点地址，同意向两个节点查询原交易和替换交易、相关地址、额度和账户 nonce，并按需回查区块。仅只读核账，不连接账户、不签名、不广播。'
      :singleText;
    reset();
  }
  for(const input of [dual,url,finalized,height,blockHash]) input.addEventListener('input',witnessChanged);
  for(const field of [peer,coverage,proof,pending,replacement])field.addEventListener('input',witnessChanged);
  for(const field of [apiBase,$('apiToken')]){
    field.addEventListener('input',()=>{if(viaRouter()){clearOriginal();witnessChanged();}});
    field.addEventListener('change',()=>{if(viaRouter()){clearOriginal();queueMicrotask(witnessChanged);}});
  }
  function clear(){
    file.value=hash.value=terms.textContent='';
    source=previous=null;
    dual.checked=false;
    witnessChanged();
  }
  $('evmApprovalReceiptClear').addEventListener('click',clear);
  panel.addEventListener('toggle',()=>{if(!panel.open) clear();});
  window.addEventListener('pagehide',clear);
  hash.addEventListener('input',()=>{previous=null;clearOriginal();if(viaRouter())witnessChanged();else reset();});
  consent.addEventListener('change',()=>{
    approved=consent.checked && viaRouter()?{connection:connectionRevision,id:txHash(),checks:checks(),other:otherHash(),original}:null;
    controls();
  });
  file.addEventListener('input',async()=>{
    const item={file:file.files[0]};
    source=item;
    previous=null;
    terms.textContent='';
    witnessChanged();
    if(!item.file) return;
    try{
      if(item.file.size>65536) throw new Error();
      const {validateApprovalPackage,reviewApprovalReceipt,reviewApprovalWitness,lfjApprovalReceiptRequest}=await import('./evm-approval-receipt.js');
      const bytes=await item.file.arrayBuffer();
      if(source!==item) return;
      const pkg=validateApprovalPackage(parseQuoteResponse(new TextDecoder('utf-8',{fatal:true}).decode(bytes)));
      item.pkg=pkg;
      item.review=reviewApprovalReceipt;
      item.witness=reviewApprovalWitness;
      item.request=lfjApprovalReceiptRequest;
      terms.textContent=['文件条款（尚未核账） · '+pkg.chainKey+' · '+(pkg.action==='RESET'?'归零':'限额授权'),
        '付款人 '+pkg.owner,'卖币合约 '+pkg.token,'授权对象 '+pkg.spender,
        '本次设置为 '+pkg.amount+'（卖币最小单位）'].join('\n');
      witnessChanged();
    }catch{
      if(source===item) reset('核账未通过。请选择不超过 64 KiB 的原始未签名授权调用 JSON。');
    }
  });
  async function routerReview(){
    const item=source,approval=approved;
    const current=()=>approval && approved===approval && panel.open && consent.checked && item===source &&
      item.file===file.files[0] && approval.connection===connectionRevision && routerReady() &&
      approval.id===txHash() && JSON.stringify(approval.checks)===JSON.stringify(checks()) &&
      approval.other===otherHash() && original===approval.original && (!approval.other || hasOriginal());
    if(!current())return reset('核账条件已变化，请重新确认。');
    const attempt={controller:new AbortController()};
    active=attempt;
    controls();
    status.textContent='正在通过 Router 复查 Avalanche 授权回执…';
    attempt.timer=setTimeout(()=>{
      if(active===attempt)reset('查询超时，请稍后复查。勿重复提交。');
    },65000);
    try{
      const read=async(id,flags)=>{
        if(!current())throw new Error();
        const body=item.request(item.pkg,id,flags);
        const result=await request('/v1/transactions/lfj/approval-receipt',{
          method:'POST',body:JSON.stringify(body),signal:attempt.controller.signal,isCurrent:current
        });
        if(!current())throw new Error();
        return {result,text:lfjApprovalReceiptText(result,body,original?.result)};
      };
      const {id,other,checks:flags}=approval;
      const firstFlags=other?{...flags,checkFinality:false,checkTokenProof:false}:flags;
      const first=await read(id,firstFlags);
      if(!current())return;
      if(first.result.settlement){
        clearOriginal();
        witnessChanged();
        return reset(first.text+(other?'\n原交易已收录，未查询替换哈希。请按原哈希重新核对所需证明。':''));
      }
      if(!other){
        if(first.result.status==='PENDING'){
          original={item,connection:approval.connection,result:first.result};
          replacement.disabled=false;
          prior.textContent='已验签原待打包交易 '+id+' · nonce '+first.result.pending.nonce;
        }
        return reset(first.text);
      }
      const second=await read(other,flags);
      // A transaction can be mined or disappear between independent lookups.
      // Never combine a stale original with a newer candidate receipt.
      const recheck=async(observed,key,options)=>{
        const again=await read(key,options);
        const expected={...observed.result};
        const prior=expected.finality,next=again.result.finality;
        // Both reads validated the proof. Only the common finalized head may advance.
        if(prior && next && BigInt(next.commonNumber)>BigInt(prior.commonNumber) &&
          next.commonHash!==prior.commonHash){
          expected.finality={...prior,commonNumber:next.commonNumber,commonHash:next.commonHash};
        }
        if(encodeTransactionTemplate(expected)!==encodeTransactionTemplate(again.result))throw new Error();
        return again;
      };
      await recheck(first,id,firstFlags);
      const latest=await recheck(second,other,flags);
      if(!current())return;
      if(lastInclusion?.transactionHash===other && lastInclusion.blockHash!==latest.result.blockHash){
        clearOriginal();
        witnessChanged();
        return reset('替换交易收录发生变化，已清除对照记录。请重新核账，勿重复提交。');
      }
      if(latest.result.settlement)lastInclusion=latest.result;
      reset('原交易\n'+first.text+'\n调费替换候选\n'+latest.text);
    }catch{
      if(active===attempt)reset('Avalanche 核账未通过。请检查 Router 管理员权限、交易哈希和节点证明支持。未降低核验要求，勿重复提交。');
    }
  }
  button.addEventListener('click',async()=>{
    if(!panel.open || active || button.disabled || !consent.checked) return;
    if(viaRouter())return routerReview();
    const provider=window.ethereum,item=source,id=txHash();
    if(!window.isSecureContext || !provider?.request || !provider.on || !provider.removeListener)
      return reset('核账未通过。请使用提供钱包节点的安全浏览器连接。');
    const enabled=dual.checked,endpoint=url.value,coverage=finalized.checked;
    const pointNumber=height.value,pointHash=blockHash.value;
    let witness,replacementPoint;
    if(enabled){
      try{witness=witnessUrl('evmApprovalReceipt');}
      catch{return reset('核账未通过。请填写无凭据、查询参数和片段的公共 HTTPS RPC 地址。');}
      try{replacementPoint=witnessPoint('evmApprovalReceiptReplacement');}
      catch{return reset('核账未通过。请同时填写替换交易的十进制区块高度和区块哈希，或将两项留空。');}
    }
    const attempt={provider,controller:new AbortController(),cancel:()=>{
      if(active===attempt) reset('核账未通过。钱包或查询条件已变化，请重新核账。');
    }};
    active=attempt;
    const current=()=>active===attempt && panel.open && provider===window.ethereum &&
      source===item && item.file===file.files[0] && id===txHash() && enabled===dual.checked &&
      endpoint===url.value && coverage===finalized.checked && pointNumber===height.value && pointHash===blockHash.value;
    controls();
    status.textContent=enabled?'正在通过两个节点核对授权交易与链上额度…':'正在核对授权交易与链上额度…';
    attempt.timer=setTimeout(()=>{
      if(active===attempt) reset('核账未通过。查询超时，请稍后重查。');
    },30000);
    try{
      for(const event of walletEvents){
        provider.on(event,attempt.cancel);
        if(!current()) return attempt.cancel();
      }
      const result=enabled
        ?await item.witness(provider,receiptWitness(witness,attempt.controller.signal),item.pkg,id,current,previous,coverage,replacementPoint)
        :await item.review(provider,item.pkg,id,current,previous);
      if(!current()) return attempt.cancel();
      // Keep the original verified object. Inclusion history takes precedence
      // over a later pending observation when checking a possible reorg.
      if(result.status==='SUCCESS'||result.status==='REVERTED'||result.pendingNonce!==undefined) previous=result;
      reset(approvalReceiptText(result));
    }catch{
      if(active===attempt) reset(enabled
        ?'双节点核账未通过。请核对网络、节点支持和区块跨度，稍后重查。未采用单节点结果，勿重复提交。'
        :'核账未通过。请检查交易哈希、文件、钱包网络与历史查询支持，勿重复提交。');
    }
  });
  return ()=>{if(active?.provider && active.provider!==window.ethereum) active.cancel();};
}
const watchApprovalReceipt=bindApprovalReceipt();

function bindReceiptReview(prefix){
  let active=null;
  const direct=prefix==='directV2';
  const button=$(prefix+'ReceiptCheck'),status=$(prefix+'ReceiptStatus');
  function reset(message=''){
    const review=active;
    active=null;
    $(prefix+'WitnessOptions').hidden=!$(prefix+'WitnessEnabled').checked;
    if(review){
      clearTimeout(review.timer);
      review.controller.abort();
      for(const event of walletEvents){
        try{review.provider.removeListener(event,review.changed);}catch{ /* Inactive callbacks ignore subsequent events. */ }
      }
    }
    button.disabled=false;
    status.textContent=message;
  }
  const inputs=['ExpectedHash','ReceiptHash','ReceiptFile','WitnessEnabled','WitnessUrl','PreviousNumber','PreviousHash',
    'ReplacementNumber','ReplacementHash'];
  if(direct) inputs.push('TrustedNumber','TrustedHash');
  for(const field of inputs){
    $(prefix+field).addEventListener('input',()=>reset());
  }
  button.addEventListener('click',async()=>{
    reset();
    const file=$(prefix+'ReceiptFile').files[0];
    const expected=$(prefix+'ExpectedHash').value.trim().toLowerCase();
    const hash=$(prefix+'ReceiptHash').value.trim().toLowerCase();
    if(!file || file.size>receiptLimit || !/^[0-9a-f]{64}$/.test(expected) || !/^0x[0-9a-f]{64}$/.test(hash) || !BigInt(hash)){
      status.textContent='核账未通过。请提供不超过 8 MiB 的核账包、64 位文件摘要和 0x 开头的交易哈希。';
      return;
    }
    const provider=window.ethereum;
    if(!window.isSecureContext || !provider?.request || !provider.on || !provider.removeListener){
      status.textContent='核账未通过。请使用提供钱包节点的安全浏览器连接。';
      return;
    }
    let options;
    if($(prefix+'WitnessEnabled').checked){
      try{options=witnessOptions(prefix);}
      catch{
        status.textContent='核账未通过。请填写无凭据、查询参数和片段的公共 HTTPS RPC 地址。原区块高度和哈希需成对填写。替换交易的区块高度和哈希也需成对填写。';
        return;
      }
      if(direct){
        try{options.trusted=witnessPoint('directV2Trusted');}
        catch{
          status.textContent='核账未通过。请成对填写可信检查点的十进制高度和 0x 开头的区块哈希。';
          return;
        }
        if(options.trusted && options.replacementPoint){
          status.textContent='核账未通过。复查替换交易时请清空原交易的可信检查点。';
          return;
        }
      }
    }
    const review={provider,controller:new AbortController(),changed:()=>{
      if(active===review) reset('核账未通过。钱包状态已变化，请重新核账。');
    }};
    active=review;
    const current=()=>active===review && provider===window.ethereum;
    review.timer=setTimeout(()=>{
      if(active===review) reset('核账未通过。查询超时，请稍后重查，避免重复提交。');
    },20000);
    button.disabled=true;
    status.textContent='正在核对核账包与原文件摘要…';
    let matched=false;
    try{
      for(const event of walletEvents){
        provider.on(event,review.changed);
        if(!current()) throw new Error();
      }
      const bytes=await file.arrayBuffer();
      if(await receiptDigest(bytes)!==expected || !current()) throw new Error();
      const pack=parseQuoteResponse(new TextDecoder('utf-8',{fatal:true}).decode(bytes));
      if(pack.transactionHash!==hash) throw new Error();
      const {reviewRouter02WalletReceipt,reviewRouter02Witness,reviewDirectV2WalletReceipt,reviewDirectV2Witness}=
        await import('./evm-wallet.js?v=direct-v2-allowance');
      if(!current()) throw new Error();
      matched=true;
      status.textContent=options?'正在向两个节点核账并检查 finalized 标签…':'正在向钱包节点查询回执与历史状态…';
      const inspect=direct?reviewDirectV2WalletReceipt:reviewRouter02WalletReceipt;
      const witness=direct?reviewDirectV2Witness:reviewRouter02Witness;
      const r=options
        ?await witness(provider,receiptWitness(options.url,review.controller.signal),pack,hash,current,options.previous,
          ...(direct?[options.trusted]:[]),options.replacementPoint)
        :await inspect(provider,pack,hash,current);
      if(!current()) throw new Error();
      const summary=pack.quote.chainKey+' · '+hash+' · '+r.status;
      status.textContent=r.status==='PENDING'
        ?summary+(options?witnessSummary(r):pendingSummary(r,false))
        :summary+(r.status==='SUCCESS'?' 执行成功':' 交易已回滚')+settlementSummary(r,pack.quote.executionBinding,direct)+
          (direct?' · 剩余授权 '+r.remainingAllowance+' · 池外转出手续费 '+r.poolFee+'（卖币最小单位）'+
            (pack.quote.chainKey==='evm:56' && r.status==='SUCCESS'?'，BSC Pancake 手续费留在池内，未计入池外转出额。':'')+
            ' · 执行费 '+r.executionFeeWei+' wei · L1 数据费 '+r.l1FeeWei+' wei · 运营费 '+r.operatorFeeWei+' wei':'')+
          (direct?' · 交易根 '+r.transactionsRoot+' · 收据根 '+r.receiptsRoot+
            ' · 父块状态根 '+r.parentStateRoot+' · 收录块状态根 '+r.stateRoot+
            ' · 付款人原生余额与 nonce、代币余额及授权已验证。':'')+
          (direct && r.attributesTransactionHash?' · L1 属性交易 '+r.attributesTransactionHash+
            ' · 来源哈希 '+r.attributesSourceHash:'')+
          (options?witnessSummary(r):' · 尚未确认最终性。');
    }catch{
      if(active===review) reset(!matched?'核账未通过。请核对核账包、原文件摘要和交易哈希。':
        options?.replacementPoint?'双节点核账未通过。请核对替换交易的收录区块高度和区块哈希，并确认两节点可提供一致的历史证明。避免重复提交。':
        options?.trusted?'双节点核账未通过。请核对两节点的收录与 finalized 状态、可信检查点及其与收录块的距离（最多 128 块）。避免重复提交。':
        options?'双节点核账未通过。请确认节点支持跨域和历史查询，且提供一致的区块和交易状态。请稍后重查，避免重复提交。':
        '核账未通过。请检查交易模板、钱包网络、区块回执和历史余额，稍后重查，避免重复提交。');
    }finally{
      clearTimeout(review.timer);
      review.controller.abort();
      if(active===review){
        if(!current()) review.changed();
        else button.disabled=false;
      }
    }
  });
  window.addEventListener('pagehide',()=>reset());
  return ()=>{
    if(active && active.provider!==window.ethereum) active.changed();
  };
}
const watchRouter02Receipt=bindReceiptReview('router02');
const watchDirectV2Receipt=bindReceiptReview('directV2');

function restoreBroadcastArchive(prefix,{archive,transactionHash,digest}){
  if(prefix==='pancake'){
    changePancakeHash();
    pancakeHash.value=transactionHash;
    pancakePrevious=archive.registrationResponse.tracking;
    pancakeVerified={hash:transactionHash,terms:pancakePrevious.registration.swap,tracking:pancakePrevious};
    $('pancakeUseVerified').hidden=false;
    pancakeResult.textContent='已载入本地登记信息。请对照另存的交易哈希和当前 Router，按需选择检查项后查询回执。';
    return;
  }
  const transfer=new DataTransfer();
  const name=prefix==='directV2'?'direct-v2':prefix;
  const file=new File([encodeTransactionTemplate(archive)],'xone-'+name+'-receipt-'+transactionHash+'.json',
    {type:'application/json'});
  transfer.items.add(file);
  const input=$(prefix+'ReceiptFile');
  input.files=transfer.files;
  input.dispatchEvent(new Event('input'));
  $(prefix+'ExpectedHash').value=digest;
  $(prefix==='v3'?'v3TransactionHash':prefix+'ReceiptHash').value=transactionHash;
  $(prefix+'ReceiptStatus').textContent='已载入本地核账包。请对照另存的交易哈希与摘要，核对网络、原收录区块和见证选项后点击只读核账。';
}
const broadcastHistorySeq={directV2:0,router02:0,v3:0,pancake:0,evm:0};
async function loadBroadcastHistory(prefix){
  const registered=prefix==='evm';
  const seq=++broadcastHistorySeq[prefix],section=$(registered?'evmHistoryLocal':prefix+'BroadcastHistory');
  section.replaceChildren();
  section.hidden=true;
  try{
    if(!Object.keys(localStorage).some(key=>key.startsWith('xone:direct-v2:broadcast:v1:'))) return;
    const wallet=await import('./evm-wallet.js?v=direct-v2-allowance');
    const history=await wallet[prefix+'BroadcastHistory']();
    const records=registered?history.filter(record=>record.archive.row.chainKey===evmChain.value):history;
    if(seq!==broadcastHistorySeq[prefix] || !records.length) return;
    const title=document.createElement('p');
    title.textContent=registered?'此浏览器的提交记录。请确认当前 Router 是登记时的可信地址。点击交易哈希查询并保存回执，提交状态不代表实际成交。':
      '此浏览器的提交记录。点击载入核账包，提交状态不代表实际成交。';
    section.append(title);
    for(const record of records){
      const button=document.createElement('button');
      button.type='button';
      button.className='secondary details';
      const chainKey=registered?record.archive.row.chainKey:record.archive.quote.chainKey;
      button.textContent=`${chainKey} · ${record.status} · ${record.transactionHash}`;
      if(registered){
        button.disabled=Boolean(evmHistory.pending);
        button.addEventListener('click',()=>{
          if(button.isConnected && chainKey===evmChain.value && registrationRouter())
            queryEvmHistory(evmHistory.cursors,true,record.archive.row);
        });
      }else button.addEventListener('click',()=>restoreBroadcastArchive(prefix,record));
      section.append(button);
    }
    section.hidden=false;
  }catch{
    if(seq!==broadcastHistorySeq[prefix]) return;
    section.textContent='无法读取本地提交记录，请使用另存的核账包或在钱包中核对交易，勿重复提交。';
    section.hidden=false;
  }
}
function refreshBroadcastHistory(){
  for(const prefix of Object.keys(broadcastHistorySeq)) loadBroadcastHistory(prefix);
}
window.addEventListener('storage',event=>{
  if(!event.key || event.key.startsWith('xone:direct-v2:broadcast:v1:')) refreshBroadcastHistory();
});
refreshBroadcastHistory();

let v3ReceiptSeq=0,v3ReceiptAbort;
const v3Check=$('v3ReceiptCheck'),v3Status=$('v3ReceiptStatus');
function resetV3Receipt(){
  ++v3ReceiptSeq;
  v3ReceiptAbort?.abort();
  $('v3WitnessOptions').hidden=!$('v3WitnessEnabled').checked;
  v3Check.disabled=false;
  v3Status.textContent='';
}
for(const id of ['v3ExpectedHash','v3TransactionHash','v3ReceiptFile','v3WitnessEnabled','v3WitnessUrl',
  'v3PreviousNumber','v3PreviousHash','v3ReplacementNumber','v3ReplacementHash']) $(id).addEventListener('input',resetV3Receipt);
v3Check.addEventListener('click',async()=>{
  const file=$('v3ReceiptFile').files[0];
  const expected=$('v3ExpectedHash').value.trim().toLowerCase();
  const supplied=$('v3TransactionHash').value.trim().toLowerCase();
  if(!file || file.size>receiptLimit || !/^[0-9a-f]{64}$/.test(expected)){
    v3Status.textContent='请提供不超过 8 MiB 的核账包和 64 位文件摘要。';
    return;
  }
  let options;
  if($('v3WitnessEnabled').checked){
    try{options=witnessOptions('v3');}
    catch{
      v3Status.textContent='请填写无凭据、查询参数和片段的公共 HTTPS RPC 地址。原区块高度和哈希需成对填写。替换交易的区块高度和哈希也需成对填写。';
      return;
    }
  }
  const seq=++v3ReceiptSeq,provider=window.ethereum;
  const controller=new AbortController();
  v3ReceiptAbort=controller;
  const timer=setTimeout(()=>controller.abort(),20000);
  let validated=false;
  const onChange=()=>controller.abort();
  const current=()=>seq===v3ReceiptSeq && !controller.signal.aborted && window.ethereum===provider;
  v3Check.disabled=true;
  v3Status.textContent='正在核对核账包与原文件摘要…';
  try{
    const bytes=await file.arrayBuffer();
    if(await receiptDigest(bytes)!==expected) throw new Error();
    if(!current()) throw new Error();
    const archive=parseQuoteResponse(new TextDecoder('utf-8',{fatal:true}).decode(bytes));
    const {template,quote,chain:view}=archive;
    const hash=Object.hasOwn(archive,'transactionHash')?archive.transactionHash:supplied;
    if(typeof hash!=='string' || !/^0x[0-9a-f]{64}$/.test(hash) || !BigInt(hash) || (supplied && supplied!==hash)){
      v3Status.textContent='交易哈希缺失、无效或与核账包不符。请核对 0x 开头的交易哈希。';
      return;
    }
    if(!await v3BuildMatches(template,quote,template.transaction.from,view)) throw new Error();
    validated=true;
    if(!current()) throw new Error();
    if(!window.isSecureContext || typeof provider?.request!=='function'){
      v3Status.textContent='请使用提供钱包节点的安全浏览器连接。';
      return;
    }
    if(provider.on && provider.removeListener) for(const event of walletEvents) provider.on(event,onChange);
    v3Status.textContent=options?'正在向两个节点核账并检查 finalized 标签…':'正在向钱包节点查询回执与历史状态…';
    const {reviewV3Receipt,reviewV3Witness}=await import('./evm-wallet.js?v=v3-chain-scope');
    if(!current()) throw new Error();
    const r=options
      ?await reviewV3Witness(provider,receiptWitness(options.url,controller.signal),template,quote,view,hash,current,
        options.previous,options.replacementPoint)
      :await reviewV3Receipt(provider,template,quote,view,hash,current);
    if(!current()) throw new Error();
    const b=quote.executionBinding;
    const summary=quote.chainKey+' · '+hash;
    v3Status.textContent=r.status==='PENDING'
      ? summary+' · 原交易 PENDING'+(options?witnessSummary(r):pendingSummary(r,false))
      : summary+' · '+(r.status==='SUCCESS'?'执行成功':'交易已回滚')+
        settlementSummary(r,b,isOpV3Chain(quote.chainKey))+
        (r.payerNetDebitWei!=null && r.payerNetDebitWei!==r.feeWei?` · 付款人净扣款 ${r.payerNetDebitWei} wei`:'')+
        (isOpV3Chain(quote.chainKey)?` · 执行费 ${r.executionFeeWei} wei · L1 数据费 ${r.l1FeeWei} wei · 运营费 ${r.operatorFeeWei} wei`:'')+
        (options?witnessSummary(r):' · 尚未确认最终性。');
  }catch{
    if(seq===v3ReceiptSeq) v3Status.textContent=!validated?'核账包无效或与原文件摘要不符。':
      options?.replacementPoint?'双节点核账失败，请核对替换交易的收录区块高度和区块哈希，并确认两节点可提供一致的历史证明。避免重复提交。':
      options?'双节点核账失败，请检查节点是否可用、支持跨域与历史查询，且提供一致的区块和交易状态。请稍后重查，避免重复提交。':
      '核账失败，请核对网络、历史状态和区块回执是否完整，以及余额变化能否归因。请稍后重查，避免重复提交。';
  }finally{
    clearTimeout(timer);
    controller.abort();
    if(provider?.on && provider.removeListener) for(const event of walletEvents){
      try{provider.removeListener(event,onChange);}catch{ /* Listener only affects this review. */ }
    }
    if(seq===v3ReceiptSeq) v3Check.disabled=false;
  }
});
$('downloadButton').addEventListener('click',async()=>{
  const template=state.transactionTemplate,q=state.quote,direct=state.directV2;
  const prepared=direct??state.preparation;
  const current=()=>state.quote===q && (direct?state.directV2:state.preparation)===prepared;
  if ((!prepared?.ready && !template) || !q) return;
  const evm=!template && q.chainKey.startsWith('evm:');
  if (!template) {
    try {
      if (direct) await checkDirectV2(direct,q);
      else await checkPreparation(prepared,q);
      if (!current()) return;
    } catch (e) {
      if (current()) invalidateExecution(e.message);
      return;
    }
  }
  if (template) {
    try {
      const validateTemplate=templateValidator(q);
      const ok=validateTemplate && await validateTemplate(template,q,$('caller').value.trim().toLowerCase(),chain());
      if (state.quote!==q || state.transactionTemplate!==template || approvalReview) return;
      validateQuoteView(q);
      if (!ok || validateTemplate!==templateValidator(q)) throw new Error('交易模板与当前报价不一致');
    } catch (e) {
      if (state.quote===q && state.transactionTemplate===template) invalidateExecution(e.message);
      return;
    }
  }
  if (template||evm?templateExpired(q):Date.now()>=q.validity.expiresAtMs) {invalidateExecution('交易报价已过期，请重新检查'); return;}
  const payload=encodeTransactionTemplate(template??prepared);
  const url=URL.createObjectURL(new Blob([payload],{type:'application/json'}));
  const a=document.createElement('a');
  a.href=url;a.download=`xone-${template?'template':'unsigned'}-${q.quoteId}.json`;a.click();setTimeout(()=>URL.revokeObjectURL(url),1000);
});
$('chainKey').addEventListener('change',()=>{
  if(walletState.connection || walletState.connecting){
    disconnectWallet();
    $('walletStatus').textContent='网络已改变，请重新连接钱包。';
  }
  $('v3LocalTemplate').checked=false;
  $('directV2Choice').checked=false;
  clearQuoteAmounts(true, true);
  error('');
  invalidate();
  tokens();
  schedule();
});
maxHopsInput.addEventListener('input',()=>{preferredMaxHops=maxHopsInput.value;});
for (const id of ['sellToken','buyToken','quoteKind','amount','maxSell','slippageBps','maxHops','maxAgeBlocks']) $(id).addEventListener('input',()=>{
  const amountToken=$('quoteKind').value==='EXACT_OUT'?'buyToken':'sellToken';
  const amountChanged=id===amountToken || id==='quoteKind';
  const maxSellChanged=id==='sellToken' || id==='quoteKind';
  if (id==='quoteKind') {
    error('');
  } else if ((amountChanged && $('amount').value) || (maxSellChanged && $('maxSell').value)) {
    error('币种已变更，请按新币种的最小单位填写数量。交换买卖方向可使用 ⇄。');
  }
  clearQuoteAmounts(amountChanged, maxSellChanged);
  if (id==='amount' || id==='maxSell') error('');
  invalidate();
  modes();
  schedule();
});
for (const id of ['caller','recipient']) $(id).addEventListener('input',()=>invalidateExecution('交易地址已变化，请重新检查'));
$('quoteVerification').addEventListener('change',()=>invalidateExecution('验证方式已变化，请重新获取交易报价'));
$('v3LocalTemplate').addEventListener('change',()=>invalidateExecution('模拟方式已变化，请重新获取交易报价'));
$('directV2Choice').addEventListener('change',()=>invalidateExecution('执行器已变化，请重新获取交易报价'));
for (const id of ['sourceAccount','destinationAccount','createDestinationAta','simulatePreparation','wrapSourceSol','refundWrappedSource','unwrapDestinationSol','evmGasLimit','evmMaxFee','evmPriorityFee','evmFeeBudget']) $(id).addEventListener('input',()=>{
  modes();
  resetPreparation('执行准备参数已变化，请重新检查');
  updateExecutionButton();
});
$('flipButton').addEventListener('click',()=>{
  const sell=$('sellToken').value;
  const buy=$('buyToken').value;
  if (!sell || !buy || sell===buy) return;
  const exactOut=$('quoteKind').value==='EXACT_OUT';
  const reverseAmount=(state.quote||state.estimate)?.grossBuyAmount??'';
  $('sellToken').value=buy;
  $('buyToken').value=sell;
  if (reverseAmount) $('quoteKind').value='EXACT_IN';
  $('amount').value=reverseAmount;
  $('maxSell').value='';
  error('');
  let message='方向已切换，请输入新卖出币种的数量（最小单位整数）';
  if (reverseAmount) message='方向已切换，按正向预计到账量固定卖出数量';
  else if (exactOut) message='方向已切换，请输入目标买入数量和最大卖出数量';
  invalidate(message);
  if (chain()?.ready) badge('stateBadge','可报价','ok');
  modes();
  if (!reverseAmount) $('amount').focus();
  schedule();
});
$('refreshButton').addEventListener('click',()=>loadOptions());
$('autoQuote').addEventListener('change',()=>{$('autoQuote').checked?schedule():clearTimeout(state.debounce);});
function connectionChanged() {
  if(apiBase.value!==connectionRevision.address) restoreToken();
  const next=connectionKey();
  if (next===connectionRevision.key) return;
  connectionRevision={key:next,address:apiBase.value};
  retryAt=0;
  renderCooldown();
  error('');
  clearReceiptContext();
  resetHistory();
  resetEvmHistory();
  clearPancakeReceipt();
  clearRegistration();
  state.optionsAbort?.abort();
  invalidate();
  state.metadata={chains:[]};
  tokens();
  loadOptions();
}
apiBase.addEventListener('change',connectionChanged);
$('apiToken').addEventListener('change',connectionChanged);
// Poll metadata every ten seconds and check quote expiry every second.
let nextPoll=Date.now()+10000;
state.timer=setInterval(()=>{
  const now=Date.now();
  if(approvalReview && !approvalReview.current()) cancelEvmApproval();
  if(directV2Review && !directV2Review.current()) directV2Review.changed();
  if(router02Review && router02Review.provider!==window.ethereum) router02Review.changed();
  watchApprovalReceipt();
  watchRouter02Receipt();
  watchDirectV2Receipt();
  if(router02Signing && !router02Signing.current()) discardRouter02Signature();
  if(pancakeSigned && !pancakeSigned.valid()) discardPancakeSignature();
  if (!$('retryNotice').hidden) renderCooldown();
  if (now>=nextPoll) {
    nextPoll=now+10000;
    if ($('autoRefresh').checked&&!document.hidden) loadOptions(true);
  }
  if(walletState.signed) refreshWalletActions();
  if (state.quote && (now>=state.quote.validity.expiresAtMs ||
      ((!$('preparedVerify').hidden || !$('router02WalletReview').hidden || state.transactionTemplate || state.directV2 || state.approvalFunding) && templateExpired(state.quote)))) invalidateExecution('交易报价已过期，请重新检查');
},1000);
function resetWalletSigning(){
  if(walletState.signed) $('walletStatus').textContent='本次签名已从页面清除。';
  walletState.signed=null;$('confirmSubmission').checked=false;$('confirmSubmission').disabled=true;$('walletSign').disabled=true;$('walletSubmit').disabled=true;
}
function submissionAvailable(){
  const edges=(state.quote?.routes||[]).flatMap(route=>route.path?.edges||route.edges||[]);
  return edges.length>0 && edges.every(edge=>(chain()?.pools||[]).some(pool=>
    pool.poolId===edge.pool_id && pool.protocol===edge.protocol && pool.execution?.walletSubmission===true));
}
function selectedWallet(){
  return walletState.wallets[$('walletSelect').selectedIndex];
}
function walletSigningReady(){
  const {quote:q,preparation:p,independent:e}=state,connection=walletState.connection;
  const caller=$('caller').value.trim();
  return Boolean(!walletState.recoveryBlocked && connection && connection.wallet===selectedWallet() && q?.chainKey.startsWith('solana:') &&
    connectionRevision.key===connectionKey() && q.chainKey===$('chainKey').value && q.quoteViewId===chain()?.viewId &&
    q.executionBinding?.caller===caller && walletConnectionMatches(connection,q.chainKey,caller) &&
    p?.ready===true && p.preparationHash!==walletState.capacityBlockedPreparation &&
    e?.success===true && p.quoteId===q.quoteId && e.quoteId===q.quoteId &&
    e.preparationHash===p.preparationHash && e.planHash===q.planHash && e.quoteViewId===q.quoteViewId &&
    Date.now()<q.validity.expiresAtMs && submissionAvailable());
}
function refreshWalletActions(){
  const valid=walletSigningReady(),signed=walletState.signed;
  if(signed && (!valid || !signed.isCurrent())) resetWalletSigning();
  $('walletSign').disabled=!valid||walletState.signing||walletState.submitting;
  $('confirmSubmission').disabled=!walletState.signed||walletState.signing||walletState.submitting;
  $('walletSubmit').disabled=$('confirmSubmission').disabled||!$('confirmSubmission').checked;
}
let walletConnectSeq=0;
function disconnectWallet(){
  ++walletConnectSeq;
  walletState.connecting=false;
  const unsubscribe=walletState.unsubscribe;
  walletState.connection=null;
  walletState.unsubscribe=null;
  resetWalletSigning();
  unsubscribe?.();
}
function renderWallets(wallets){
  const wanted=selectedWallet();
  walletState.wallets=wallets;
  $('walletSelect').replaceChildren(...(wallets.length?wallets.map((wallet,i)=>new Option(String(wallet.name||'Wallet').slice(0,128),String(i))):[new Option('未发现钱包','')]));
  if(wallets.includes(wanted)) $('walletSelect').selectedIndex=wallets.indexOf(wanted);
  else if(wanted){
    disconnectWallet();
    $('walletStatus').textContent='钱包已断开，请重新连接';
  }
  $('walletConnect').disabled=!wallets.length;
}
createWalletRegistry(window,renderWallets);
$('walletSelect').addEventListener('change',()=>{disconnectWallet();$('walletStatus').textContent='钱包已改变，请重新连接';});
$('walletConnect').addEventListener('click',async()=>{
  disconnectWallet();
  const seq=walletConnectSeq,wallet=selectedWallet(),key=$('chainKey').value;
  const current=()=>walletConnectSeq===seq && selectedWallet()===wallet && $('chainKey').value===key;
  walletState.connecting=true;
  $('walletStatus').textContent='正在连接钱包…';
  try{
    const connection=await connectWallet(wallet,key);
    if(!current())return;
    walletState.connection=connection;
    const changed=$('caller').value.trim()!==connection.account.address;$('caller').value=connection.account.address;if(changed)invalidateExecution('钱包调用方已改变，请重新检查');
    walletState.unsubscribe=wallet.features['standard:events']?.on('change',()=>{
      if(walletState.connection!==connection)return;
      disconnectWallet();
      invalidateExecution('钱包账户或链已改变，请重新连接并检查');
      $('walletStatus').textContent='钱包状态已改变';
    });
    $('walletStatus').textContent=`已连接 ${wallet.name} · ${connection.account.address} · ${connection.chain}`;refreshWalletActions();
  }catch{if(current()){disconnectWallet();$('walletStatus').textContent='钱包连接失败，请检查账户、网络和签名能力。';}}
  finally{if(seq===walletConnectSeq) walletState.connecting=false;}
});
$('walletSign').addEventListener('click',async()=>{
  if(coolingDown() || walletState.signing || walletState.submitting)return;
  resetWalletSigning();
  if(!walletSigningReady())return;
  const q=state.quote,p=state.preparation,evidence=state.independent,connection=walletState.connection,seq=state.quoteSeq,preparationSeq=state.prepareSeq;
  const router=connectionRevision,{quoteId,planHash,quoteViewId}=q,{expiresAtMs}=q.validity;
  const {preparationHash,unsignedTransaction}=p,{evidenceHash}=evidence;
  const selected=()=>seq===state.quoteSeq && preparationSeq===state.prepareSeq && connectionRevision===router &&
    state.quote===q && state.independent===evidence && walletState.connection===connection && state.preparation===p;
  const isCurrent=()=>selected() && walletSigningReady() && q.quoteId===quoteId && q.planHash===planHash &&
    q.quoteViewId===quoteViewId && q.validity.expiresAtMs===expiresAtMs && p.preparationHash===preparationHash &&
    p.unsignedTransaction===unsignedTransaction && evidence.evidenceHash===evidenceHash;
  walletState.signing=true;
  const pending='正在核对交易与钱包签名…';
  $('walletStatus').textContent=pending;
  try{
    await checkPreparation(p,q);
    if(!isCurrent() || coolingDown()) return;
    const intermediates=solanaIntermediatePlan(p);
    const signed=await signPreparedTransaction(connection,{chainKey:q.chainKey,caller:$('caller').value.trim(),quoteId,planHash,quoteViewId,expiresAtMs},p,evidence,isCurrent);
    if(!isCurrent() || coolingDown()) return;
    // Never echo an upstream error body from a request containing the signed wire.
    const verified=await request(`/v1/quotes/${encodeURIComponent(quoteId)}/preparations/${encodeURIComponent(preparationHash)}/verify-signature`,{
      isCurrent,method:'POST',signal:AbortSignal.timeout(30000),body:JSON.stringify({signedTransaction:signed.signedTransaction,evidenceHash})
    }).catch(()=>{throw new Error('Router 核签未完成，请检查连接和交易有效期。');});
    if(!isCurrent())return;
    if(verified?.signed!==true || verified.submitted!==false ||
        ['signature','transactionSha256','messageSha256','preparationHash','evidenceHash'].some(k=>verified[k]!==signed[k]))
      throw new Error('签名校验结果与当前交易不一致');
    const replayBinding=await solanaReplayBinding(evidence,signed);
    if(!isCurrent())return;
    const {caller,recipient,sellToken,buyToken}=q.executionBinding;
    const intent={signature:signed.signature,chainKey:q.chainKey,quoteId,caller,recipient,sellToken,buyToken,
      transactionSha256:signed.transactionSha256,preparationHash,evidenceHash,replayBinding};
    const address=base();
    const raw=await encodeSolanaIntent(address,intent,intermediates,{preparation:p,quote:q});
    const {commitment}=await decodeSolanaIntent(address,raw);
    if(!isCurrent())return;
    walletState.signed={...signed,isCurrent,plan:{intent,intermediates,commitment,raw}};
    $('walletStatus').textContent=`签名和消息字节校验通过，尚未广播 · ${signed.signature}`;
  }catch(e){if(selected()){$('walletStatus').textContent=`签名未完成：${e.message}`;}}
  finally{
    if($('walletStatus').textContent===pending) $('walletStatus').textContent='签名已中止，请重新检查报价和钱包。';
    walletState.signing=false;
    refreshWalletActions();
  }
});
$('confirmSubmission').addEventListener('change',refreshWalletActions);
// Keep only compact commitments across Router switches, even if storage is disabled.
const unsavedReceipts=new Map();
function recoveryNotice(text=''){
  $('receiptRecovery').textContent=text;
  $('receiptRecovery').hidden=!text;
}
let receiptSession=null;
function updateStorageNotice(){
  const notice=$('receiptStorageNotice');
  const hidden=!unsavedReceipts.has(receiptSession?.address);
  if(notice.hidden===hidden)return;
  notice.hidden=hidden;
  notice.textContent=notice.hidden?'':'最新核对记录仅在本页保留，重载后可能丢失。';
}
function localSubmission(signature){
  return receiptSession?.locals.find(local=>local.intent.signature===signature);
}
function showLocalSignatures(){
  updateStorageNotice();
  const locals=receiptSession?.locals??[],select=$('receiptLocalSelect');
  select.replaceChildren(...locals.map(({intent:{signature}},i)=>
    new Option((i===0?'最近提交':'第 '+(i+1)+' 笔')+' · '+signature,signature)));
  $('receiptLocalPanel').hidden=!locals.length;
  $('receiptLocalCount').textContent=`当前 Router 已保留 ${locals.length} / ${solanaIntentLimit} 笔，最新提交在前。`+
    (locals.length===solanaIntentLimit?'再提交新签名将移除最早一笔的本机核对记录，请先保存签名。':'');
}
async function readSubmissions(address){
  let raw=unsavedReceipts.get(address);
  if(raw===undefined){
    try{raw=sessionStorage.getItem(`xone-last-transaction:${address}`);}
    catch{recoveryNotice('会话存储不可用，无法恢复上次签名。');}
  }
  return {address,raw,locals:raw==null?[]:await decodeSolanaIntents(address,raw)};
}
// All pins and new submissions replace the entire session in one write.
// Never overwrite storage after an independent modification or failed read.
function persistSubmissions(previous,locals,raw){
  const {address}=previous,key=`xone-last-transaction:${address}`;
  let saved=false;
  try{
    if(!unsavedReceipts.has(address) && previous.raw!==undefined && sessionStorage.getItem(key)===previous.raw){
      sessionStorage.setItem(key,raw);
      saved=true;
    }
  }catch{ /* Preserve all commitments in memory if session storage fails. */ }
  if(!saved)unsavedReceipts.set(address,raw);
  receiptSession={address,raw,locals};
  updateStorageNotice();
}
function submissionNotice(signature,verified=true){
  const local=localSubmission(signature);
  if(!local)return recoveryNotice();
  recoveryNotice(!local.commitment?'旧版记录仅保存了签名，无法核对原签名意图。':
    (verified?'已核对本次签名意图':'等待核对本次签名意图'));
}
// A whole page is one observation. Stage all local pin upgrades, including
// those for unselected signatures, before publishing any of them.
async function bindSubmissions(receipts,current){
  if(!current())return false;
  const session=receiptSession;
  const updates=new Map();
  for(const next of receipts){
    const local=localSubmission(next.signature);
    if(!local)continue;
    if(!await solanaIntentMatches(local,next))return false;
    const pin=await pinSolanaTerminal(session.address,local,next);
    if(!current() || session!==receiptSession || !matchesSelectedOrSubmitted(next))return false;
    updates.set(local,{...local,...pin,observed:next});
  }
  if(!updates.size)return current();
  const locals=session.locals.map(local=>updates.get(local)??local);
  const changed=locals.some((local,i)=>local.raw!==session.locals[i].raw);
  const raw=changed?await encodeSolanaIntents(session.address,locals):session.raw;
  if(!current() || session!==receiptSession)return false;
  if(changed)persistSubmissions(session,locals,raw);
  else receiptSession={...session,locals};
  return true;
}
function matchesWalletReceipt(prior,next){
  const local=localSubmission(next?.signature);
  if(local && !receiptUpdateMatches(local.observed??local.intent,next,local.intermediates))return false;
  return !prior || receiptUpdateMatches(prior,next);
}
function matchesSelectedOrSubmitted(receipt){
  const current=walletState.receipt;
  return matchesWalletReceipt(current?.signature===receipt.signature?current:null,receipt);
}
function canVerifyBlock(receipt){
  return walletState.historical && ['FINALIZED','FAILED'].includes(receipt?.state) &&
    Boolean(receipt.witness && !receipt.witness.block);
}
function showReceipt(receipt){
  walletState.receipt=receipt;
  $('receiptVerifyBlock').hidden=!canVerifyBlock(receipt);
  submissionNotice(receipt.signature);
  $('receiptRefresh').disabled=false;
  if(!walletState.historical && receipt.signed===true && !walletState.signed && !walletState.signing)
    $('walletStatus').textContent=receipt.localSendSkipped?'本 Router 未发送，请按原签名查询，勿重复发送。':
      '该签名已有发送记录，执行状态见下方回执。';
  const settlement=!receipt.failureFee&&['CONFIRMED','FINALIZED'].includes(receipt.state)?receipt.settlement:null;
  $('transactionReceipt').textContent=`${states[receipt.state]||receipt.state} · ${receipt.chainKey}${receipt.sellToken&&receipt.buyToken?' · 交易 '+receipt.sellToken+' → '+receipt.buyToken:''}${receipt.quoteId?' · 回执报价 '+receipt.quoteId:''} · 收款 ${receipt.recipient} · 签名 ${receipt.signature}${settlement?.verified?' · 实际输入 '+settlement.actualInput+' / 到账 '+settlement.actualOutput+' · 费用 '+settlement.feeLamports+' lamports'+(settlement.actualPersistentRentLamports!==undefined?' · 实际账户租金 '+settlement.actualPersistentRentLamports+' lamports':'')+(settlement.payerLamportDelta!==undefined?' · 用户SOL净变动 '+settlement.payerLamportDelta+' lamports':''):''}${receipt.error?' · '+(receipt.error.code||JSON.stringify(receipt.error)):''}`;
  if(settlement?.verified&&!receipt.failureFee&&['CONFIRMED','FINALIZED'].includes(receipt.state))$('transactionReceipt').textContent+=nativeEconomicsText(settlement,receipt,true);
  $('transactionReceipt').textContent+=failedFeeText(receipt)+solanaReceiptSource(receipt);
  for(const row of settlement?.intermediateAccounts??[])
    $('transactionReceipt').textContent+=` · 中间账户 ${row.address} · 代币 ${row.mint} · 余额净增 ${row.creditedTokenAmount}（不计入最终到账） · 留存租金 ${row.rentDepositNative} lamports`;
  const replay=receipt.feePreflight?.signedSimulation;
  if(replay) $('transactionReceipt').textContent+=
    ` · 签名后本地 SBF 复算 · 输入 ${replay.actualInput} / 输出 ${replay.actualOutput} · 费用 ${replay.feeLamports} lamports · CU ${replay.unitsConsumed}（模拟结果，生产资格未开放）`;
  if(walletState.historical) $('transactionReceipt').prepend('历史回执 · ');
}
function clearReceiptContext(){
  receiptSession=null;
  showLocalSignatures();
  walletState.recoveryBlocked=false;
  recoveryNotice();
  journalView.single?.abort();
  journalView.single=null;
  walletState.historical=false;
  $('receiptVerifyBlock').hidden=true;
  ++walletState.receiptSeq;clearTimeout(walletState.timer);walletState.receipt=null;walletState.receiptBase=null;$('receiptRefresh').disabled=true;
  $('transactionReceipt').textContent='当前 Router 暂无已提交交易回执。';
  const connection=walletState.connection;
  $('walletStatus').textContent=connection?`已连接 ${connection.wallet.name} · ${connection.account.address} · ${connection.chain}`:'先完成独立模拟，再由钱包用户确认签名。';
}
async function refreshReceipt(automatic=false,verifyBlock=false){
  const receipt=walletState.receipt;
  if(!receipt?.signature || (walletState.historical && historyBusy()))return;
  if(verifyBlock && (!canVerifyBlock(receipt) || connectionRevision.key!==connectionKey() ||
      walletState.receiptBase!==base()))return;
  const address=base(),seq=++walletState.receiptSeq;clearTimeout(walletState.timer);
  const current=()=>seq===walletState.receiptSeq&&walletState.receiptBase===address&&walletState.receipt?.signature===receipt.signature&&connectionRevision.key===connectionKey();
  if (automatic && coolingDown()) {
    // Defer an existing read-only poll. Failed requests never schedule a retry.
    walletState.timer=setTimeout(()=>{if(current())refreshReceipt(true);},Math.min(60000,Math.ceil(retryAt-performance.now())));
    return;
  }
  // A selected journal record has one writer at a time, including page refresh.
  const single=walletState.historical ? new AbortController() : null;
  const timeout=single && setTimeout(()=>single.abort(),65000);
  if(single){journalView.single=single;historyControls();}
  try{
    const suffix=verifyBlock?'?verifyBlock=true':'';
    const next=await request(`/v1/transactions/${encodeURIComponent(receipt.signature)}${suffix}`,{isCurrent:current,signal:single?.signal});
    if(!current()||base()!==address)return;
    if(verifyBlock && !next?.witness?.block)throw new Error('未取得双源区块见证');
    if(!matchesWalletReceipt(receipt,next) || !await solanaReplayMatches(next,receipt.replayBinding) ||
        !await bindSubmissions([next],()=>current() && !single?.signal.aborted))
      throw new Error('回执与所选交易不一致');
    if(!current()||base()!==address)return;
    showReceipt(next);
    if(single){
      const selected=$('historyItems').querySelector('[aria-pressed="true"]');
      if(selected){
        journalView.rows.set(next.signature,next);
        selected.parentElement.replaceWith(historyRow({receipt:next},address,true));
        historyStatus('已更新所选回执');
      }
    }
    if(!walletState.historical && !['FINALIZED','FAILED','EXPIRED','SETTLEMENT_MISMATCH'].includes(next.state)){walletState.timer=setTimeout(()=>{if(current())refreshReceipt(true);},2000);}
  }catch(e){
    if(!current())return;
    if(e instanceof ReceiptJournalLimit && receipt.preparationHash &&
        receipt.preparationHash===state.preparation?.preparationHash){
      walletState.capacityBlockedPreparation=receipt.preparationHash;
      refreshWalletActions();
    }
    if(receipt.state){
      showReceipt(receipt);
      $('transactionReceipt').prepend(`回执查询未完成（${e.message}），保留上次结果 · `);
    }else{
      $('transactionReceipt').textContent=`回执查询未完成：${e.message} · 签名 ${receipt.signature}。可手动刷新；不会重复广播。`;
    }
  }finally{
    clearTimeout(timeout);
    if(single && journalView.single===single){journalView.single=null;historyControls();}
  }
}
$('receiptRefresh').addEventListener('click',()=>refreshReceipt());
$('receiptVerifyBlock').addEventListener('click',()=>refreshReceipt(false,true));

// The server journal belongs to the administrator, not the connected wallet.
// Keep the current page in memory and leave the last submitted signature alone.
const journalView={cursors:[],next:null,pending:null,single:null,rows:new Map()};
function historyBusy(){return Boolean(journalView.pending || journalView.single || walletState.submitting ||
  walletState.receiptBase===null || walletState.recoveryBlocked);}
function historyControls(){
  const busy=historyBusy();
  $('receiptLocalOpen').disabled=busy;
  $('receiptLocalSelect').disabled=busy;
  if(walletState.historical) $('receiptRefresh').disabled=busy;
  $('receiptVerifyBlock').disabled=busy;
  $('historyLoad').disabled=busy;
  $('historyPrev').disabled=busy || journalView.cursors.length<2;
  $('historyNext').disabled=busy || !journalView.next;
  $('historyRefresh').disabled=busy || !journalView.cursors.length;
  for(const button of $('historyItems').querySelectorAll('button')) button.disabled=busy;
}
function resetHistory(){
  journalView.pending?.abort();
  journalView.pending=null;
  journalView.cursors=[];
  journalView.rows.clear();
  journalView.next=null;
  $('historyItems').replaceChildren();
  $('historyStatus').textContent='点击查询首页，读取当前 Router 的本地记录。';
  historyControls();
}
function isSelected(receipt){
  return walletState.historical && walletState.receipt.signature===receipt.signature &&
    walletState.receipt.chainKey===receipt.chainKey;
}
function showHistorical({receipt,error}){
  showReceipt(receipt);
  if(error) $('transactionReceipt').prepend(`刷新失败（${receiptError(error)}），显示本地快照 · `);
}
function historyStatus(message){
  const list=$('historyItems');
  const failed=list.querySelectorAll('li[data-failed]').length;
  const count=list.childElementCount;
  $('historyStatus').textContent=`第 ${journalView.cursors.length} 页 · ${count ? count+' 笔记录' : '暂无记录'} · ${message}`+
    (failed?` · ${failed} 笔刷新失败，保留原记录`:'');
}
function historyAddress(text){
  return text.length>12 ? text.slice(0,6)+'…'+text.slice(-6) : text;
}
function historyRow(item,address,refreshed){
  const {receipt,error}=item;
  const li=document.createElement('li'), info=document.createElement('span');
  const date=new Date(receipt.updatedAtMs).toLocaleString('zh-CN',{hour12:false});
  const source=error ? `刷新失败（${receiptError(error)}），显示本地快照` :
    refreshed && !['FINALIZED','FAILED','SETTLEMENT_MISMATCH'].includes(receipt.state) ? '已复查' : '日志记录';
  if(error) li.dataset.failed=error;
  const stateLabel=document.createElement('strong');
  stateLabel.textContent=states[receipt.state]+solanaReceiptSource(receipt);
  info.append(stateLabel,` · ${source}`,
    document.createElement('br'),`更新于 ${date}`,
    document.createElement('br'),`交易 ${historyAddress(receipt.sellToken)} → ${historyAddress(receipt.buyToken)}`,
    document.createElement('br'),`收款 ${historyAddress(receipt.recipient)}`,
    document.createElement('br'),`签名 ${receipt.signature}`);
  const button=document.createElement('button');
  button.type='button';
  button.className='history-open secondary';
  button.textContent='查看回执';
  button.setAttribute('aria-pressed',String(Boolean(isSelected(receipt))));
  button.addEventListener('click',()=>{
    if(historyBusy() || connectionRevision.key!==connectionKey() || !li.isConnected) return;
    if(!matchesSelectedOrSubmitted(receipt)){
      historyStatus('回执与当前记录不一致，请重新查询');
      return;
    }
    ++walletState.receiptSeq;
    clearTimeout(walletState.timer);
    walletState.receiptBase=address;
    walletState.historical=true;
    $('historyItems').querySelector('[aria-pressed="true"]')?.setAttribute('aria-pressed','false');
    button.setAttribute('aria-pressed','true');
    showHistorical(item);
    $('transactionReceipt').scrollIntoView({block:'nearest'});
  });
  li.append(info,button);
  return li;
}
async function loadHistory(cursors,refresh=false){
  if(historyBusy() || !cursors.length || connectionRevision.key!==connectionKey()) return;
  const status=$('historyStatus'), chainKey=$('historyChain').value.trim();
  if(coolingDown()){status.textContent='Router 正在限流，请稍后重试。';return;}
  if(!/^solana:[a-zA-Z0-9._-]+$/.test(chainKey)){status.textContent='请输入有效的 Solana 链标识。';return;}
  const controller=new AbortController(), connection=connectionRevision;
  const current=()=>journalView.pending===controller && connection===connectionRevision && connection.key===connectionKey();
  journalView.pending=controller;
  historyControls();
  status.textContent=refresh?'正在逐笔复查…':'正在读取日志…';
  const timeout=setTimeout(()=>controller.abort(),65000);
  try{
    const address=base();
    const params={chainKey,activeOnly:!$('historyAll').checked,limit:5,refresh,after:cursors.at(-1)};
    const page=await request('/v1/transactions/solana/tracked',{
      method:'POST',body:JSON.stringify(params),signal:controller.signal,isCurrent:current
    });
    if(!current()) return;
    if(!trackedPageMatches(page,params) ||
        !(await Promise.all(page.items.map(({receipt})=>solanaReplayMatches(receipt)))).every(Boolean))
      throw new Error('回执列表与查询条件不一致');
    if(!current())return;
    for(const {receipt} of page.items){
      const prior=journalView.rows.get(receipt.signature);
      if(prior && !receiptUpdateMatches(prior,receipt)) throw new Error('回执与上次记录不一致');
      if(!matchesSelectedOrSubmitted(receipt))
        throw new Error('回执与当前记录不一致');
    }
    if(!await bindSubmissions(page.items.map(item=>item.receipt),()=>current() && !controller.signal.aborted))
      throw new Error('回执与当前记录不一致');
    if(!current())return;
    const selected=page.items.find(item=>isSelected(item.receipt));
    if(selected) showHistorical(selected);
    $('historyItems').replaceChildren(...page.items.map(item=>historyRow(item,address,refresh)));
    journalView.rows=new Map(page.items.map(({receipt})=>[receipt.signature,receipt]));
    journalView.cursors=cursors;
    journalView.next=page.nextAfter;
    historyStatus(refresh?'复查完成':'本地快照');
  }catch(e){
    if(current()) status.textContent=`查询失败（${e.name==='AbortError'?'超时':e.message}）`+
      (journalView.cursors.length?'，仍显示上次查询结果。':'');
  }finally{
    clearTimeout(timeout);
    if(journalView.pending===controller){journalView.pending=null;historyControls();}
  }
}
$('historyChain').addEventListener('input',resetHistory);
$('historyAll').addEventListener('change',resetHistory);
$('historyLoad').addEventListener('click',()=>loadHistory([undefined]));
$('historyRefresh').addEventListener('click',()=>loadHistory(journalView.cursors,true));
$('historyNext').addEventListener('click',()=>loadHistory([...journalView.cursors,journalView.next]));
$('historyPrev').addEventListener('click',()=>loadHistory(journalView.cursors.slice(0,-1)));

function blockRecovery(){
  walletState.recoveryBlocked=true;
  refreshWalletActions();
  $('receiptRefresh').disabled=true;
  recoveryNotice('恢复记录损坏或与当前 Router 不一致，已停止回执查询。请通过钱包核对交易，勿重复发送。');
  $('transactionReceipt').textContent='无法核对上次提交。';
  historyControls();
}

function selectSubmission(local,historical){
  ++walletState.receiptSeq;
  clearTimeout(walletState.timer);
  walletState.receipt=local.observed??local.intent;
  walletState.historical=historical;
  $('historyItems').querySelector('[aria-pressed="true"]')?.setAttribute('aria-pressed','false');
  $('receiptLocalSelect').value=local.intent.signature;
  $('receiptVerifyBlock').hidden=true;
  $('receiptRefresh').disabled=false;
  submissionNotice(local.intent.signature,false);
  $('transactionReceipt').textContent='正在查询 · 签名 '+local.intent.signature;
}
$('receiptLocalOpen').addEventListener('click',()=>{
  if(historyBusy() || connectionRevision.key!==connectionKey() || receiptSession?.address!==base())return;
  const local=localSubmission($('receiptLocalSelect').value);
  if(!local)return;
  selectSubmission(local,true);
  refreshReceipt();
});

async function resumeReceipt(){
  const address=base();
  if(walletState.receiptBase===address)return;
  clearReceiptContext();
  walletState.receiptBase=address;
  const seq=walletState.receiptSeq;
  const current=()=>seq===walletState.receiptSeq && connectionRevision.key===connectionKey();
  walletState.recoveryBlocked=true;
  historyControls();
  try{
    const session=await readSubmissions(address);
    if(!current())return;
    receiptSession=session;
    walletState.recoveryBlocked=false;
    refreshWalletActions();
    showLocalSignatures();
    historyControls();
    if(!session.locals.length)return;
    selectSubmission(session.locals[0],false);
    refreshReceipt(true);
  }catch{
    if(current())blockRecovery();
  }
}
$('walletSubmit').addEventListener('click',async()=>{
  if (coolingDown()) return;
  const connection=connectionRevision;
  const q=state.quote,p=state.preparation,signed=walletState.signed,address=base();
  if(!q||!p||!signed||!$('confirmSubmission').checked||walletState.signing||walletState.submitting)return;
  if(Date.now()>=q.validity.expiresAtMs){invalidateExecution('交易报价已过期，请重新检查');return;}
  if(!signed.isCurrent()){
    resetWalletSigning();
    $('walletStatus').textContent='钱包、交易或模拟证据已变化，请重新检查。';
    return;
  }
  // Consume the confirmation once, even if the Router changes mid-request.
  resetWalletSigning();
  walletState.submitting=true;
  refreshWalletActions();
  journalView.single?.abort();
  journalView.single=null;
  resetHistory();
  ++walletState.receiptSeq;
  clearTimeout(walletState.timer);
  walletState.historical=false;
  $('receiptVerifyBlock').hidden=true;
  walletState.receipt=null;
  walletState.receiptBase=address;
  $('receiptRefresh').disabled=true;
  $('transactionReceipt').textContent=`正在提交 · 签名 ${signed.signature}`;
  const {intent}=signed.plan;
  const current=()=>connection===connectionRevision && connection.key===connectionKey();
  let attempted=false;
  try{
    const previous=receiptSession??await readSubmissions(address);
    if(!current())return;
    if(previous.address!==address)throw new Error();
    const existing=previous.locals.find(item=>item.intent.signature===signed.signature);
    if(existing){
      receiptSession=previous;
      showLocalSignatures();
      selectSubmission(existing,true);
      $('transactionReceipt').textContent='本机已记录该签名，请查询原交易，勿重复提交。';
      return;
    }
    const locals=[signed.plan,...previous.locals.slice(0,solanaIntentLimit-1)];
    const raw=await encodeSolanaIntents(address,locals);
    if(!current())return;
    if(!signed.isCurrent() || coolingDown()){
      $('transactionReceipt').textContent='交易条件已变化或 Router 正在限流，本次未提交。请重新检查。';
      return;
    }
    persistSubmissions(previous,locals,raw);
    showLocalSignatures();
    submissionNotice(signed.signature,false);
    attempted=true;
    const receipt=await request(`/v1/quotes/${encodeURIComponent(q.quoteId)}/preparations/${encodeURIComponent(p.preparationHash)}/submit`,{
      method:'POST',signal:AbortSignal.timeout(65000),body:JSON.stringify({signedTransaction:signed.signedTransaction,evidenceHash:signed.evidenceHash,confirm:true})
    }).catch(error=>{
      if(error instanceof ReceiptJournalLimit)throw error;
      throw new Error('未收到有效的 Router 提交响应');
    });
    if(!current())return;
    if(!matchesWalletReceipt(intent,receipt) || !await solanaReplayMatches(receipt,intent.replayBinding) ||
        !await bindSubmissions([receipt],current))
      throw new Error('回执与提交交易不一致');
    if(!current())return;
    resetWalletSigning();
    showReceipt(receipt);
    await refreshReceipt(true);
  }catch(e){
    if(current()){
      if(!attempted){blockRecovery();return;}
      walletState.receipt=intent;
      if(e instanceof ReceiptJournalLimit)walletState.capacityBlockedPreparation=p.preparationHash;
      $('transactionReceipt').textContent=`发送结果待查询：${e.message} · 签名 ${signed.signature}，不会自动重复广播`;
      $('receiptRefresh').disabled=false;
      resetWalletSigning();
    }
  }finally{walletState.submitting=false;refreshWalletActions();historyControls();}
});

// This panel follows externally signed builds only. Keep its cursor and node
// observations separate from both the current quote and the Solana wallet.
let pancakeVerified=null,pancakePending=null;
const pancakeHash=$('pancakeHash'),pancakeResult=$('pancakeResult'),pancakeLookup=$('pancakeLookup');
const pancakeBalances=$('pancakeBalances');
const pancakeWitness=$('pancakeWitness'),pancakeFinality=$('pancakeFinality');
const pancakePersist=$('pancakePersist'),pancakeItems=$('pancakeItems'),pancakeHistoryStatus=$('pancakeHistoryStatus');
let pancakePagePending=null,pancakeNextAfter=null,pancakePrevious=null;
function resetPancakeHistory(){
  pancakePagePending?.abort();
  pancakePagePending=null;
  pancakeNextAfter=null;
  pancakeItems.replaceChildren();
  pancakeHistoryStatus.textContent='';
  $('pancakeLoad').disabled=false;
  $('pancakeNext').disabled=true;
}
function pancakeRow(row){
  const li=document.createElement('li'),info=document.createElement('span'),button=document.createElement('button');
  const coverage=row.coverage===null?'':row.coverage==='COVERED'?' · finalized 已覆盖':' · finalized 尚未覆盖';
  info.append(evmReceiptStates[row.status],row.blockNumber?' · 区块 '+row.blockNumber:'',coverage,
    document.createElement('br'),'版本 '+row.revision+' · 重组 '+row.reorganizations+' 次',
    document.createElement('br'),row.transactionHash);
  if(row.registration) info.append(document.createElement('br'),'登记报价 '+row.registration.quoteId,
    document.createElement('br'),'预计支付 '+row.registration.quotedInput+' · 预计收到 '+row.registration.quotedOutput);
  if(row.registration?.simulationReviewHash) info.append(document.createElement('br'),'模拟复查摘要 '+row.registration.simulationReviewHash);
  button.type='button';
  button.className='history-open secondary';
  button.textContent='带入复查';
  button.addEventListener('click',()=>{
    if(!li.isConnected || connectionRevision.key!==connectionKey()) return;
    cancelPancakeLookup();
    pancakePrevious=row;
    pancakeHash.value=row.transactionHash;
    pancakeBalances.checked=row.checkBalances;
    pancakeWitness.checked=row.checkWitness;
    pancakeFinality.checked=row.checkFinality;
    syncPancakeFinality();
    pancakePersist.checked=false;
    syncPancakePersist();
    pancakeLookup.focus();
  });
  li.append(info,button);
  return li;
}
async function loadPancakeHistory(after){
  const connection=connectionRevision;
  if(pancakePagePending || connection.key!==connectionKey()) return;
  resetPancakeHistory();
  const controller=new AbortController(),body={limit:4};
  if(after) body.after=after;
  const current=()=>pancakePagePending===controller && connectionRevision===connection && connection.key===connectionKey();
  pancakePagePending=controller;
  $('pancakeLoad').disabled=true;
  pancakeHistoryStatus.textContent='正在读取跟踪日志…';
  try{
    const page=await request('/v1/transactions/pancake-v3/tracked',{
      method:'POST',body:JSON.stringify(body),signal:controller.signal,isCurrent:current
    });
    if(!current()) return;
    if(!pancakeTrackedPageMatches(page,body) || !await pancakeRegisteredPoolsMatch(page)) throw new Error('跟踪日志响应无效');
    if(!current()) return;
    pancakeNextAfter=page.nextAfter;
    pancakeItems.replaceChildren(...page.items.map(pancakeRow));
    pancakeHistoryStatus.textContent=page.items.length?
      '本页 '+page.items.length+' 笔日志快照，未查询节点。带入后请核对选项，再手动查询。':'暂无跟踪记录。';
  }catch{
    if(current()) pancakeHistoryStatus.textContent='读取跟踪记录失败，请检查管理权限和 Router 日志配置。';
  }finally{
    if(pancakePagePending===controller){
      pancakePagePending=null;
      $('pancakeLoad').disabled=false;
      $('pancakeNext').disabled=!pancakeNextAfter;
    }
  }
}
$('pancakeLoad').addEventListener('click',()=>loadPancakeHistory());
$('pancakeNext').addEventListener('click',()=>loadPancakeHistory(pancakeNextAfter));
function syncPancakePersist(){
  pancakeLookup.textContent=pancakePersist.checked?'查询并保存':'查询回执';
}
function changePancakeHash(){
  cancelPancakeLookup();
  pancakePrevious=null;
  pancakePersist.checked=false;
  syncPancakePersist();
}
function syncPancakeFinality(){
  pancakeFinality.disabled=!pancakeWitness.checked;
  if(pancakeFinality.disabled) pancakeFinality.checked=false;
}
function cancelPancakeLookup(){
  pancakePending?.abort();
  pancakePending=null;
  pancakeLookup.disabled=false;
  pancakeResult.textContent='';
}
function clearPancakeReceipt(){
  resetPancakeHistory();
  changePancakeHash();
  pancakeVerified=null;
  pancakeHash.value='';
  pancakeBalances.checked=false;
  pancakeWitness.checked=false;
  syncPancakeFinality();
  $('pancakeUseVerified').hidden=true;
}
for(const id of ['apiBase','apiToken']) $(id).addEventListener('input',clearPancakeReceipt);
window.addEventListener('pagehide',clearPancakeReceipt);
pancakeHash.addEventListener('input',changePancakeHash);
pancakePersist.addEventListener('change',()=>{
  cancelPancakeLookup();
  syncPancakePersist();
});
pancakeBalances.addEventListener('change',cancelPancakeLookup);
pancakeWitness.addEventListener('change',()=>{
  syncPancakeFinality();
  cancelPancakeLookup();
});
pancakeFinality.addEventListener('change',cancelPancakeLookup);
$('pancakeUseVerified').addEventListener('click',()=>{
  if(!pancakeVerified) return;
  changePancakeHash();
  pancakeHash.value=pancakeVerified.hash;
  pancakePrevious=pancakeVerified.tracking??null;
});
pancakeLookup.addEventListener('click',async()=>{
  const connection=connectionRevision,hash=pancakeHash.value,checkBalances=pancakeBalances.checked;
  const checkWitness=pancakeWitness.checked,checkFinality=pancakeFinality.checked,persist=pancakePersist.checked;
  if(pancakePending || connection.key!==connectionKey()) return;
  let body;
  try{body=pancakeReceiptRequest(hash,checkBalances,checkWitness,checkFinality,persist);}
  catch(error){pancakeResult.textContent=error.message;return;}
  if(persist && pancakePrevious && ['checkBalances','checkWitness','checkFinality'].some(k=>pancakePrevious[k] && !body[k])){
    pancakeResult.textContent='保存时须保留已有检查项。若只想查询，请取消保存。';
    return;
  }
  const controller=new AbortController();
  const current=()=>pancakePending===controller && connection===connectionRevision &&
    connection.key===connectionKey() && pancakeHash.value===hash && pancakeBalances.checked===checkBalances &&
    pancakeWitness.checked===checkWitness && pancakeFinality.checked===checkFinality && pancakePersist.checked===persist;
  pancakePending=controller;
  pancakeLookup.disabled=true;
  pancakeResult.textContent='正在查询 BSC 节点…';
  try{
    const result=await request('/v1/transactions/pancake-v3/receipt',{
      method:'POST',body:JSON.stringify(body),signal:controller.signal,isCurrent:current
    });
    if(!current()) return;
    const text=await pancakeReceiptText(result,hash,pancakeVerified?.hash===hash?pancakeVerified.terms:null,
      checkBalances,checkWitness,checkFinality,persist,pancakePrevious);
    if(!current()) return;
    if(persist){
      if(result.tracking.revision!==pancakePrevious?.revision) resetPancakeHistory();
      pancakePrevious=result.tracking;
    }
    pancakeResult.textContent=text;
  }catch{
    if(current()) pancakeResult.textContent=persist?'查询或核对失败，保存结果未确认。请检查日志配置和已有检查项，重新读取跟踪记录。':
      '回执查询或核对失败，请检查管理权限、交易哈希和节点状态。';
  }finally{
    if(pancakePending===controller){
      pancakePending=null;
      pancakeLookup.disabled=false;
    }
  }
});

const evmHistory={cursors:[],page:null,pending:null};
const evmChain=$('evmHistoryChain'), evmStatus=$('evmHistoryStatus'), evmDetail=$('evmHistoryReceipt');
const evmItems=$('evmHistoryItems'), evmChecks=$('evmHistoryChecks');
function evmControls(){
  const busy=Boolean(evmHistory.pending);
  const {page,cursors}=evmHistory;
  evmChecks.disabled=busy;
  $('evmRegReceipt').disabled=busy;
  $('evmHistoryLoad').disabled=busy;
  $('evmHistoryRefresh').disabled=busy || !page;
  $('evmHistoryPrev').disabled=busy || cursors.length<2;
  $('evmHistoryNext').disabled=busy || !page?.nextAfter;
  $('evmHistoryContinue').hidden=!page?.stopped;
  $('evmHistoryContinue').disabled=busy || !page?.stopped;
  for(const button of evmItems.querySelectorAll('button')) button.disabled=busy;
  for(const button of $('evmHistoryLocal').querySelectorAll('button')) button.disabled=busy;
}
function resetEvmHistory(){
  loadBroadcastHistory('evm');
  evmHistory.pending?.abort();
  evmHistory.pending=null;
  evmHistory.page=null;
  evmHistory.cursors=[];
  evmDetail.textContent='';
  evmStatus.textContent='查询首页可查看已登记的交易。';
  evmItems.replaceChildren();
  for(const input of evmChecks.querySelectorAll('input')){
    input.checked=false;
    input.disabled=input.name==='checkAllowance' && evmChain.value!=='evm:43114' ||
      input.name==='checkPoolBalances' && evmChain.value!=='evm:8453';
    input.closest('label').hidden=input.disabled;
  }
  evmControls();
}
function evmSummary(observation){
  return `${evmReceiptStates[observation.status]} · 版本 ${observation.revision} · 重组 ${observation.reorganizations} 次`;
}
function evmRow(row){
  const li=document.createElement('li'), info=document.createElement('span');
  const label=document.createElement('strong');
  label.textContent='日志 · '+evmSummary(row);
  info.append(label);
  if(row.refresh){
    const message=row.refresh.error ? `复查失败（${receiptError(row.refresh.error)}），保留日志记录` : '本次观察 · '+evmSummary(row.refresh);
    info.append(document.createElement('br'),message);
  }
  info.append(document.createElement('br'),'交易 '+row.transactionHash);
  const button=document.createElement('button');
  button.type='button';
  button.className='evm-history-open secondary';
  button.textContent='核对回执';
  button.addEventListener('click',()=>{
    if(li.isConnected) queryEvmHistory(evmHistory.cursors,true,row);
  });
  li.append(info,button);
  return li;
}
function renderEvmHistory(message){
  const {page,cursors}=evmHistory;
  if(!page){evmStatus.textContent=message;return;}
  evmItems.replaceChildren(...page.items.map(evmRow));
  const failed=page.items.filter(item=>item.refresh?.error).length;
  evmStatus.textContent=`第 ${cursors.length} 页 · ${page.items.length} 笔记录 · ${message}`+
    (failed?` · ${failed} 笔复查失败`:'')+
    (page.stopped?` · 本批已暂停（${page.stopped}），可从下一笔继续刷新。`:'');
}
async function queryEvmHistory(cursors,refresh=false,row=null){
  const chainKey=evmChain.value, connection=connectionRevision;
  const tracked=registration.receipt;
  const direct=row && row===tracked?.row;
  if(evmHistory.pending || (!row && !cursors.length) || connection.key!==connectionKey()) return;
  if(direct && (tracked.connection!==connection || chainKey!==row.chainKey || reg('Chain').value!==chainKey)) return;
  if(coolingDown()){evmStatus.textContent='Router 正在限流，请稍后重试。';return;}
  const route=chainKey==='evm:8453' ? 'base-split' : chainKey==='evm:43114' ? 'lfj' : null;
  if(!route) return;
  const checks={};
  if(refresh){
    for(const input of evmChecks.querySelectorAll('input:checked:enabled')) checks[input.name]=true;
  }
  const params=row ? {
    transactionHash:row.transactionHash,bindingHash:row.bindingHash,persist:true,checkPending:true,...checks
  } : {chainKey,limit:4,after:cursors.at(-1),refresh};
  if(!row && Object.keys(checks).length) params.checks=checks;
  const controller=new AbortController();
  const current=()=>evmHistory.pending===controller && connection===connectionRevision &&
    connection.key===connectionKey() && chainKey===evmChain.value;
  evmHistory.pending=controller;
  if(direct) tracked.pending=controller;
  evmControls();
  evmDetail.textContent='';
  evmStatus.textContent=row?'正在核对回执…':refresh?'正在逐笔复查…':'正在读取日志…';
  const timeout=setTimeout(()=>controller.abort(),65000);
  try{
    const path=row ? route+'/receipt' : 'evm/tracked';
    const result=await request('/v1/transactions/'+path,{
      method:'POST',body:JSON.stringify(params),signal:controller.signal,isCurrent:current
    });
    if(!current()) return;
    const registered=tracked===registration.receipt && tracked?.row.chainKey===chainKey ? tracked.row : null;
    if(row){
      // A list read may have observed a later revision than the shortcut.
      // Check both records before advancing either one.
      const matched=registered?.transactionHash===row.transactionHash ? registered : null;
      const listed=evmHistory.page?.items.find(item=>item.transactionHash===row.transactionHash);
      if(listed && listed!==row) evmReceiptText(result,chainKey,listed);
      if(matched && matched!==row) evmReceiptText(result,chainKey,row);
      const detail=evmReceiptText(result,chainKey,matched || row);
      if(Object.keys(checks).some(key=>result.journal[key]!==true))
        throw new Error('回执未包含所选检查要求');
      const {revision,reorganizations}=result.journal;
      row.refresh={status:result.status,revision,reorganizations};
      if(matched) matched.refresh=row.refresh;
      if(listed) listed.refresh=row.refresh;
      renderEvmHistory(direct?'已核对本笔交易':'已核对所选交易');
      evmDetail.textContent=detail;
      evmDetail.scrollIntoView({block:'nearest'});
    }else{
      if(!evmTrackedPageMatches(result,params)) throw new Error('交易列表与查询条件不一致');
      // Carry the latest observed revision across pages and history-chain changes.
      const item=registered && result.items.find(entry=>entry.transactionHash===registered.transactionHash);
      if(item){
        const latest=item.refresh?.status ? item.refresh : item;
        if(item.quoteId!==registered.quoteId || item.bindingHash!==registered.bindingHash ||
            (registered.refresh && !observationMatches(latest,registered.refresh)))
          throw new Error('登记交易的绑定或版本与上次核对结果不一致');
        if(latest.status!=='REGISTERED'){
          const {status,revision,reorganizations}=latest;
          registered.refresh={status,revision,reorganizations};
        }
      }
      evmHistory.page=result;
      evmHistory.cursors=cursors;
      renderEvmHistory(refresh?'已返回复查结果':'本地快照');
    }
  }catch(e){
    if(!current()) return;
    const reason=e.name==='AbortError'?'超时':e.message;
    if(row){
      renderEvmHistory(direct?'本笔核对失败，请重试':'单笔核对失败，保留上次结果');
      evmDetail.textContent=`交易 ${row.transactionHash} 核对失败（${reason}）`;
    }else{
      evmStatus.textContent=`查询失败（${reason}）`+(evmHistory.page?'，仍显示上次查询结果。':'');
    }
  }finally{
    clearTimeout(timeout);
    if(direct && tracked.pending===controller) tracked.pending=null;
    if(evmHistory.pending===controller){evmHistory.pending=null;evmControls();}
  }
}
evmChain.addEventListener('change',resetEvmHistory);
$('evmHistoryLoad').addEventListener('click',()=>queryEvmHistory([undefined]));
$('evmHistoryRefresh').addEventListener('click',()=>queryEvmHistory(evmHistory.cursors,true));
$('evmHistoryPrev').addEventListener('click',()=>queryEvmHistory(evmHistory.cursors.slice(0,-1)));
for(const id of ['evmHistoryNext','evmHistoryContinue']){
  $(id).addEventListener('click',()=>{
    const next=evmHistory.page?.nextAfter;
    if(next) queryEvmHistory([...evmHistory.cursors,next],id==='evmHistoryContinue');
  });
}
// Keep a wallet signature only for this handoff. Public receipt terms outlive it.
const reg=id=>$('evmReg'+id);
const registration={pending:null,build:null,quote:null,expiry:null,signing:null,receipt:null,
  signed:null,broadcast:null};
let evmWallet=null;
function walletMatches(build){
  return Boolean(evmWallet?.account && build?.quote && build.quote===state.quote &&
    evmWallet.account===build.result.transaction.from && evmWallet.chainKey===build.terms.chainKey &&
    Date.now()<build.expiresAtMs);
}
function registrationControls(){
  const item=registration.broadcast,consent=reg('BroadcastConsent');
  reg('BroadcastPanel').hidden=!item;
  consent.disabled=!item || item.sending;
  if(consent.disabled) consent.checked=false;
  reg('Broadcast').disabled=consent.disabled || !consent.checked;
  reg('BroadcastCancel').textContent=item?.sending?'停止等待并清除原文':'取消并清除原文';
  const busy=Boolean(registration.pending || registration.signing || item), ready=Boolean(registration.build) && !busy;
  reg('Connect').disabled=Boolean(registration.pending || (evmWallet && !evmWallet.account));
  reg('Connect').textContent=evmWallet?.account?'断开 EVM 钱包':'连接 EVM 钱包';
  reg('Sign').disabled=!ready || !walletMatches(registration.build);
  if(evmWallet?.account){
    const mismatch=registration.build?.quote && !walletMatches(registration.build);
    reg('Wallet').textContent=evmWallet.chainKey+' · '+evmWallet.account+
      (mismatch?'\n请连接与当前报价付款人和网络一致的钱包。':'');
  }
  reg('Build').disabled=busy;
  reg('Fetch').disabled=busy;
  for(const id of ['Download','Hash','Wire','Persist']) reg(id).disabled=!ready;
  reg('Trust').disabled=!ready || !reg('Hash').value.trim() || !reg('Wire').value;
  reg('Verify').disabled=reg('Trust').disabled || !reg('Trust').checked;
  reg('Verify').textContent=reg('Persist').checked?'核签并登记':'仅核签';
}
function discardRegistrationBroadcast(message){
  const item=registration.broadcast;
  if(!item) return;
  clearTimeout(item.expiry);
  item.wire='';
  registration.broadcast=null;
  reg('Status').textContent=message || (item.sending?'已停止等待，提交可能已发出，请核对回执，勿重发。':'已清除原文。')+
    ' 交易哈希 '+item.hash;
  registrationControls();
}
function resetRegistrationSignature(){
  registration.signed=null;
  discardRegistrationBroadcast();
  registration.signing=null;
  reg('Hash').value='';
  reg('Wire').value='';
  reg('Trust').checked=false;
  reg('Persist').checked=false;
}
function clearRegistration(message=''){
  if(registration.broadcast?.sending)
    message+=' 已停止等待，交易可能已提交，请按原哈希 '+registration.broadcast.hash+' 核对回执，勿重发。';
  const pending=registration.receipt?.pending;
  if(pending && pending===evmHistory.pending){
    pending.abort();
    evmHistory.pending=null;
    evmControls();
    renderEvmHistory('已取消本笔回执核对。');
  }
  registration.receipt=null;
  reg('Receipt').hidden=true;
  const uncertain=registration.pending && registration.build && reg('Persist').checked;
  if(registration.pending && registration.pending===state.prepareAbort){
    $('preparation').textContent='交易报价请求已取消。';
  }
  registration.pending?.abort();
  clearTimeout(registration.expiry);
  registration.pending=null;
  registration.build=null;
  registration.quote=null;
  resetRegistrationSignature();
  reg('Preview').textContent='';
  reg('Address').textContent='';
  reg('Status').textContent=uncertain
    ? message+' 登记请求可能已送达，请到原 Router 的登记列表核对。' : message;
  reg('History').hidden=true;
  registrationControls();
}
function invalidateCurrentRegistration(){
  discardRegistrationBroadcast();
  if(registration.quote) clearRegistration('当前交易报价已失效，请重新取价。');
}
function registrationRouter(){
  try{
    const address=base(), url=new URL(address);
    if(url.protocol==='https:' || ['127.0.0.1','[::1]','localhost'].includes(url.hostname)) return address;
  }catch{ /* An incomplete Router address is never a valid destination. */ }
  return null;
}
function registrationTerms(){
  return {
    chainKey:reg('Chain').value, quoteId:reg('Quote').value.trim(),
    fees:{gasLimit:reg('Gas').value.trim(),maxFeePerGas:reg('MaxFee').value.trim(),
      maxPriorityFeePerGas:reg('Priority').value.trim()}
  };
}
function registrationCurrent(build){
  if(!build || registration.pending) return false;
  if(build.connection!==connectionRevision || build.connection.key!==connectionKey() ||
      JSON.stringify(registrationTerms())!==JSON.stringify(build.terms)){
    clearRegistration('交易条件已变化，请重新复查。');
    return false;
  }
  if(Date.now()>=build.expiresAtMs){
    clearRegistration('交易已过期，请重新取价。');
    return false;
  }
  return true;
}
reg('Current').addEventListener('click',()=>{
  clearRegistration();
  const q=state.quote;
  if(!q?.quoteId || q.estimateOnly || !['evm:8453','evm:43114'].includes(q.chainKey) ||
     !Number.isSafeInteger(q.validity?.expiresAtMs) || templateExpired(q)){
    reg('Status').textContent='请先获取有效的 Base 或 Avalanche 交易报价。';
    return;
  }
  if(reg('Chain').value!==q.chainKey){
    for(const id of ['Gas','MaxFee','Priority']) reg(id).value='';
  }
  reg('Chain').value=q.chainKey;
  reg('Quote').value=q.quoteId;
  registration.quote=q;
});
for(const id of ['Quote','Gas','MaxFee','Priority','Chain','apiBase','apiToken']){
  const field=id.startsWith('api')?$(id):reg(id);
  field.addEventListener('input',()=>{
    if(state.approvalFunding) invalidateExecution('交易条件已变化，请重新获取报价并复查授权。');
    clearRegistration();
  });
}
for(const id of ['Hash','Wire','Persist']){
  reg(id).addEventListener('input',()=>{
    if(id!=='Persist') registration.signed=null;
    if(registration.signing) resetRegistrationSignature();
    reg('Trust').checked=false;
    reg('Status').textContent='';
    reg('History').hidden=true;
    registrationControls();
  });
}
reg('Trust').addEventListener('change',registrationControls);
$('evmRegistration').addEventListener('toggle',()=>{
  if(!$('evmRegistration').open){
    discardRegistrationBroadcast();
    if(registration.signing || registration.signed){
      resetRegistrationSignature();
      registrationControls();
    }
  }
});
const walletEvents=['accountsChanged','chainChanged','disconnect'];
function disconnectEvmWallet(message){
  const wallet=evmWallet;
  evmWallet=null;
  reg('Wallet').textContent=message;
  // A denied connection must not erase an independent manual handoff.
  if(wallet?.account) clearRegistration();
  if(wallet?.changed){
    for(const event of walletEvents){
      try{wallet.provider.removeListener(event,wallet.changed);}
      catch{ /* Detached wallets cannot affect a later connection. */ }
    }
  }
}
window.addEventListener('pagehide',()=>{
  if(!evmWallet?.account) clearRegistration();
  disconnectEvmWallet('未连接。');
});
reg('Connect').addEventListener('click',async()=>{
  if(registration.pending) return;
  if(evmWallet){
    disconnectEvmWallet('已断开本页的钱包连接。');
    return;
  }
  const wallet={};
  evmWallet=wallet;
  reg('Wallet').textContent='正在连接钱包…';
  registrationControls();
  try{
    const provider=window.ethereum;
    if(!window.isSecureContext || !provider?.request || !provider.on || !provider.removeListener){
      evmWallet=null;
      reg('Wallet').textContent='请在安全页面连接浏览器钱包，或使用手动签名。';
      return;
    }
    const {connectEvmWallet,signEvmTransaction}=await import('./evm-wallet.js?v=base-wallet-proofs');
    if(evmWallet!==wallet) return;
    const {account,chainKey}=await connectEvmWallet(provider);
    if(evmWallet!==wallet) return;
    const changed=()=>{
      if(evmWallet===wallet) disconnectEvmWallet('钱包账户、网络或连接已变化，请重新连接并复查交易。');
    };
    Object.assign(wallet,{provider,signEvmTransaction,changed});
    for(const event of walletEvents){
      provider.on(event,changed);
      if(evmWallet!==wallet) return;
    }
    if(window.ethereum!==provider){changed();return;}
    Object.assign(wallet,{account,chainKey});
  }catch{
    if(evmWallet===wallet) disconnectEvmWallet('连接失败，请确认钱包已授权并选择 Base 或 Avalanche。也可使用手动签名。');
  }finally{
    registrationControls();
  }
});
reg('Sign').addEventListener('click',async()=>{
  const build=registration.build,wallet=evmWallet;
  if(registration.signing || !registrationCurrent(build) || !walletMatches(build)) return;
  resetRegistrationSignature();
  const attempt={};
  registration.signing=attempt;
  registrationControls();
  reg('Status').textContent='正在通过钱包节点只读复查交易，复查通过后请在钱包中核对并确认仅签名…';
  const current=()=>{
    if(registration.signing!==attempt || registration.build!==build || evmWallet!==wallet) return false;
    if(window.ethereum!==wallet.provider){wallet.changed();return false;}
    return registrationCurrent(build) && walletMatches(build);
  };
  try{
    const signed=await wallet.signEvmTransaction(wallet.provider,build,current);
    if(!current()) return;
    registration.signed={wallet,hash:signed.transactionHash};
    reg('Hash').value=signed.transactionHash;
    reg('Wire').value=signed.signedTransaction;
    reg('Trust').checked=false;
    reg('Status').textContent='钱包复查区块 '+signed.blockNumber+' · '+signed.blockHash+
      '\n钱包已返回签名，尚未发送给 Router。请核对交易和 Router 地址后确认。';
  }catch{
    if(registration.signing===attempt) reg('Status').textContent='钱包复查或签名未完成，未发送签名原文。请核对网络、账户、余额及钱包支持情况，重新取价后再试。';
  }finally{
    if(registration.signing===attempt){
      registration.signing=null;
      registrationControls();
    }
  }
});
reg('Download').addEventListener('click',()=>{
  const build=registration.build;
  if(!registrationCurrent(build)) return;
  const url=URL.createObjectURL(new Blob([build.preview.unsignedTransaction],{type:'text/plain'}));
  const link=document.createElement('a');
  link.href=url;
  link.download='xone-unsigned-'+build.terms.quoteId+'.txt';
  link.click();
  setTimeout(()=>URL.revokeObjectURL(url),1000);
});
function openRegisteredHistory(){
  const tracked=registration.receipt;
  if(!tracked || tracked.connection!==connectionRevision || connectionRevision.key!==connectionKey() ||
    tracked.row.chainKey!==reg('Chain').value) return null;
  if(evmChain.value!==tracked.row.chainKey){
    evmChain.value=tracked.row.chainKey;
    resetEvmHistory();
  }
  $('evmHistory').open=true;
  return tracked.row;
}
reg('History').addEventListener('click',()=>{
  if(openRegisteredHistory()) $('evmHistoryLoad').focus();
});
reg('Receipt').addEventListener('click',()=>{
  const row=openRegisteredHistory();
  if(row) queryEvmHistory(evmHistory.cursors,true,row);
});

function broadcastCurrent(item){
  const {build,wallet}=item;
  return registration.broadcast===item && $('evmRegistration').open && wallet===evmWallet &&
    wallet.provider===window.ethereum && walletMatches(build) && !templateExpired(build.quote) &&
    build.connection===connectionRevision && build.connection.key===connectionKey() &&
    JSON.stringify(build.terms)===JSON.stringify(registrationTerms());
}
reg('BroadcastConsent').addEventListener('change',registrationControls);
reg('BroadcastCancel').addEventListener('click',()=>discardRegistrationBroadcast());
reg('Broadcast').addEventListener('click',async()=>{
  const item=registration.broadcast,consent=reg('BroadcastConsent').checked;
  if(!item?.wire || item.sending || !consent || reg('Broadcast').disabled || reg('BroadcastPanel').hidden) return;
  const current=()=>broadcastCurrent(item);
  if(!current()) return discardRegistrationBroadcast();
  item.sending=true;
  registrationControls();
  reg('Status').textContent='正在复查已登记交易，复查通过后向钱包节点提交一次…';
  try{
    const {broadcastEvmWallet}=await import('./evm-wallet.js?v=base-wallet-proofs');
    if(!current()) throw new Error();
    const record=await broadcastEvmWallet(item.wallet.provider,item.build,current,consent,
      item.hash,item.wire,item.response);
    if(registration.broadcast!==item) return;
    const status=record.status==='SUBMITTED'?'SUBMITTED · 钱包节点已接收，待核账':'UNKNOWN · 广播结果未知';
    discardRegistrationBroadcast(status+' · 交易哈希 '+item.hash+'。请核对回执，勿重发。');
  }catch{
    if(registration.broadcast===item)
      discardRegistrationBroadcast('广播未确认，请按原交易哈希 '+item.hash+' 复查，勿重发。');
  }finally{
    loadBroadcastHistory('evm');
  }
});

async function registrationAction(verify,{funding,lfjPreflight=false}={}){
  if(state.baseFundingPending || state.approvalFunding){
    reg('Status').textContent='正在检查卖币授权，请完成复查后重新获取交易报价。';
    return;
  }
  if(registration.pending || registration.signing || registration.broadcast || connectionKey()!==connectionRevision.key) return;
  if(coolingDown()){reg('Status').textContent='Router 正在限流，请稍后重试。';return;}
  if(!verify) clearRegistration();
  const build=registration.build, connection=connectionRevision;
  const terms=registrationTerms(), {chainKey,quoteId,fees}=terms;
  const hash=reg('Hash').value.trim(), persist=reg('Persist').checked;
  if(verify && (!registrationCurrent(build) || !reg('Trust').checked || !$('evmRegistration').open)) return;
  const controller=new AbortController();
  const current=()=>registration.pending===controller && connection===connectionRevision &&
    connection.key===connectionKey() && JSON.stringify(terms)===JSON.stringify(registrationTerms());
  const timeout=setTimeout(()=>controller.abort(),65000);
  let sent=false;
  try{
    const address=registrationRouter();
    if(!address){
      clearRegistration('仅支持 HTTPS 或本机回环地址的 HTTP Router。');
      return;
    }
    const quote=state.quote?.quoteId===quoteId ? state.quote : null;
    if(verify && quote!==registration.quote){
      clearRegistration('当前交易报价已变化，请重新复查。');
      return;
    }
    if((lfjPreflight && (!quote || chainKey!=='evm:43114')) ||
       (quote && (quote.chainKey!==chainKey || templateExpired(quote)))){
      clearRegistration('当前交易报价已过期或网络不一致，请重新取价。');
      return;
    }
    registration.quote=quote;
    registration.pending=controller;
    reg('History').hidden=true;
    let body,wire,allowed=false;
    if(verify){
      wire=reg('Wire').value;
      registrationControls();
      reg('Status').textContent='正在本地核对交易哈希和签名人…';
      if(persist && registration.signed?.hash===hash && walletMatches(build)){
        allowed=await import('./registration-policy.js').then(
          policy=>policy.evmBroadcastAllowed(build.result,quote),()=>false);
        if(!current()) return;
      }
      body=await evmRegistrationRequestSigned(build.result,chainKey,quoteId,fees,hash,wire,persist,quote??undefined);
      if(!current()) return;
      if(controller.signal.aborted || !$('evmRegistration').open || registration.build!==build ||
          (state.quote?.quoteId===quoteId ? state.quote : null)!==quote || registrationRouter()!==address ||
          Date.now()>=build.expiresAtMs || (quote && templateExpired(quote)) ||
          !reg('Trust').checked || reg('Persist').checked!==persist ||
          reg('Wire').value!==wire || reg('Hash').value.trim()!==hash){
        reg('Status').textContent='核签条件已变化或过期，未发送签名原文。请重新复查。';
        return;
      }
    }else{
      body=evmRegistrationRequest(chainKey,quoteId,fees);
      // Only a fresh, locally bound quote may expose the authorization path.
      if(lfjPreflight) body={checkLfjPreflight:body.checkLfjLatest};
    }
    reg('Wire').value='';
    reg('Trust').checked=false;
    registrationControls();
    reg('Status').textContent=verify?'正在核验外部签名…':'正在复查交易和费用…';
    sent=true;
    const result=await request('/v1/quotes/'+encodeURIComponent(quoteId)+'/build',{
      method:'POST',body:JSON.stringify(body),signal:controller.signal,isCurrent:current,
      quoteChainKey:funding || lfjPreflight?chainKey:undefined
    });
    if(!current()) return;
    if(verify && Date.now()>=build.expiresAtMs){
      clearRegistration('交易已过期，请重新取价。');
      return;
    }
    if(verify){
      const text=evmRegistrationResult(result,build.result,chainKey,quoteId,fees,hash,persist);
      const row=persist?evmRegistrationRecord(build,hash):null;
      const signed=registration.signed;
      registration.pending=null;
      clearRegistration(text);
      if(row){
        registration.receipt={row,connection,pending:null};
        reg('Receipt').hidden=false;
        reg('History').hidden=false;
        if(allowed && signed?.hash===hash &&
            (chainKey!=='evm:8453' || result.signedEnvelope.fees.nativeBalanceCoversMaximum===true)){
          const item={wallet:signed.wallet,build,hash,wire,response:result,sending:false};
          registration.broadcast=item;
          if(!broadcastCurrent(item)) return discardRegistrationBroadcast();
          item.expiry=setTimeout(()=>{
            if(registration.broadcast===item) discardRegistrationBroadcast();
          },Math.min(2147483647,build.expiresAtMs-Date.now(),Math.floor(quote.validity.expiresAtMs/1000)*1000-Date.now()));
          registrationControls();
        }
      }
      return;
    }
    if(lfjPreflight){
      const skipped=result.lfjSimulation?.status==='SKIPPED';
      if(skipped){
        try{
          if(!await lfjFundingApproval(result,quote,chain())) throw new Error();
        }catch(error){
          if(!current()) return;
          const message=error?.code==='LFJ_BALANCE_REQUIRED'?'Avalanche 卖币余额不足，请补足余额后重新取价。':
            '无法确认 Avalanche 资金检查结果，请重新取价。';
          clearRegistration(message);
          $('preparation').textContent=message;
          return;
        }
      }
      if(!current()) return;
      if(state.quote!==quote || templateExpired(quote)){
        clearRegistration('Avalanche 交易报价已变化或过期，请重新取价。');
        return;
      }
      validateQuoteView(quote);
      if(skipped){
        offerFundingApproval(result);
        reg('Status').textContent='Avalanche 卖币授权不足，未复查费用。请在上方复查授权，在外部钱包确认授权回执后重新取价。';
        $('evmApprovalCheck').focus();
        return;
      }
    }
    // Both observations must describe the same call and funds at the same fixed block.
    if(funding && ['quoteId','quoteKind','quoteViewId','snapshotRef','planHash','executionBindingHash',
      'costsHash','routeSettlementHash','executionAdapterVersion','binding','bindingHash','transaction',
      'callerApproval','callerBalance'].some(key=>
        encodeTransactionTemplate(result[key])!==encodeTransactionTemplate(funding[key]))){
      clearRegistration('费用复查与 Base 资金检查不一致，请重新取价。');
      return;
    }
    if(funding && templateExpired(quote)){
      clearRegistration('Base 交易报价已过期，请重新取价。');
      return;
    }
    const preview=evmRegistrationPreview(result,chainKey,quoteId,fees,quote??undefined);
    if(quote && (result.planHash!==quote.planHash || result.executionBindingHash!==quote.executionBindingHash ||
        result.snapshotRef?.block?.hash!==quote.snapshotRef?.block?.hash)){
      clearRegistration('构建结果与当前报价不一致，请重新取价。');
      return;
    }
    const expiresAtMs=Math.min(preview.expiresAtMs,quote?.validity.expiresAtMs??Infinity);
    if(!Number.isSafeInteger(expiresAtMs) || expiresAtMs<=Date.now()){
      clearRegistration('交易已过期，请重新取价。');
      return;
    }
    registration.build={result,terms,connection,preview,expiresAtMs,quote};
    registration.expiry=setTimeout(()=>clearRegistration('交易已过期，请重新取价。'),
      Math.min(2147483647,expiresAtMs-Date.now()));
    const scope=quote?'已对照当前交易报价。':
      '没有对应的本地交易报价，仅按 Router 返回的模板核验。请对照原始报价核对付款人、收款人、币种和收付金额。';
    reg('Preview').textContent=scope+'\n'+preview.text+'\n交易截止时间 '+new Date(expiresAtMs).toLocaleString('zh-CN',{hour12:false});
    reg('Address').textContent='核验 Router '+address;
    reg('Status').textContent='请在外部钱包核对未签名交易。';
  }catch{
    if(!current()) return;
    reg('Status').textContent=!sent
      ? (verify?'本地核签未通过，未发送签名原文。交易哈希、签名人或已签名交易与模板不符，请核对。':'请核对交易报价 ID、网络和 Gas 费用参数。')
      : verify ? '请求失败或无法确认核签结果。'+(persist?'请先在交易列表核对是否已登记。':'')
        : '无法确认交易与费用，请核对报价有效期、网络、余额与授权。';
  }finally{
    clearTimeout(timeout);
    if(registration.pending===controller){
      registration.pending=null;
      registration.signed=null;
      reg('Wire').value='';
      reg('Trust').checked=false;
      registrationControls();
    }
  }
}
reg('Fetch').addEventListener('click',()=>{
  if(registration.pending || registration.signing) return;
  if(coolingDown()){reg('Status').textContent='Router 正在限流，请稍后重试。';return;}
  if($('prepareButton').disabled){
    reg('Status').textContent='请等待报价网络就绪和当前请求完成。';
    return;
  }
  if(connectionRevision.key!==connectionKey() || !registrationRouter()){
    reg('Status').textContent='请先确认 HTTPS 或本机回环地址的 HTTP Router。';
    return;
  }
  if(reg('Chain').value!==$('chainKey').value){
    reg('Status').textContent='交易网络须与报价网络一致。';
    return;
  }
  try{
    evmRegistrationFees(registrationTerms().fees);
  }catch(e){
    reg('Status').textContent=e.message;
    return;
  }
  clearRegistration();
  reg('Quote').value='';
  prepareTrade(true);
});
reg('Build').addEventListener('click',()=>registrationAction(false));
reg('Verify').addEventListener('click',()=>registrationAction(true));
resetEvmHistory();
loadOptions();
