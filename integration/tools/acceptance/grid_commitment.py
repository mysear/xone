"""Rebuild the ordered FAST commitments in fixed EVM and local Bank grids.

The caller independently checks the source snapshot, pool identities and VM
amounts. Hash consistency alone does not prove the origin of those inputs.
"""
from hashlib import sha256
import json
from pathlib import Path
import re

from joint_quote_window import (BOUNDED_SEARCH_LIMITS, CONNECTED_RETENTION, REQUEST_BUDGET_LIMITS,
                                SUPPLEMENT_LIMITS, SUPPLEMENT_POLICY,
                                SHARED_V2_RETENTION, audit_bounded_search, digest)


def _hash(value):
    data = json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False, allow_nan=False)
    return sha256(data.encode()).hexdigest()


def _require(condition, reason):
    if not condition:
        raise ValueError('grid commitment: ' + reason)


class FixedReplayPolicy:
    """Rebuild launch_grid::replay_config for one complete fixed replay."""

    def __init__(self):
        path = Path(__file__).resolve().parents[3] / 'dex-router/config/config-test.yaml'
        raw = json.loads(path.read_bytes())
        self.policy = {key: raw[key] for key in ('routing', 'simulation', 'chains')}
        self.policy['routing']['max_state_age_ms'] = 315_360_000_000
        self.timeout = raw['api']['quote_timeout_ms']
        self.includes_timeout = None

    def route_pin(self, quote):
        # Restore only the policy field of the original route fingerprint.
        # Plan, request and search commitments still use the actual policy.
        chain = quote['chainKey']
        timeout = quote['searchPolicyLimits']['quoteTimeoutMs']
        _require(type(timeout) is int and timeout == self.timeout == 1500, 'fixed replay timeout')
        policy = self.policy.copy()
        index = 1 if chain.startswith('solana:') else 0
        policy['chains'] = self.policy['chains'].copy()
        policy['chains'][index] = dict(policy['chains'][index], key=chain)
        legacy = _hash(policy)
        current = _hash(dict(policy, api=dict(quote_timeout_ms=self.timeout)))
        observed = quote['economicPolicyHash']
        _require(observed in (legacy, current), 'unknown fixed economic policy')
        if self.includes_timeout is None:
            self.includes_timeout = observed == current
        _require(self.includes_timeout == (observed == current), 'mixed fixed economic policies')
        return legacy


def _amount(value, bits):
    _require(isinstance(value, str) and re.fullmatch('[1-9][0-9]{0,77}', value)
             and int(value) < 1 << bits, 'invalid token amount')
    return int(value)


# Canonical /192 search limits, excluding policyVersion. Later revisions add
# only the fields checked separately below. The live single-pool process uses
# one hop, one split and 10000 ms, the offline grids use 3, 4 and 1500 ms.
GRID_LIMITS = '78e86a6f99703ca89bac35c267a25c1b89cd09f5bfe628597655bd1bd1c10371'
PROCESS_LIMITS = '3cfbc4797cca5e507f9328d23ea541bb1b9171486794d02e94ff7e0b5867a0bd'
# Fixed Base two-pool replay uses two splits, twenty parts and 30,000 ms.
BASE_SPLIT_LIMITS = 'bbd27d082a403b2d46287c45613e5939b5977c89d9a367903f6ef19dc23fe2bc'
BASE_LIMITED_LIMITS = 'ab13d28ac1f5156959f85fd322555051a9f8c29a0e4ae0177eddf5c03196f988'


def verify_search_policy(req, q, *, profile='grid'):
    """Check the fixed search policy even on address-free estimates lacking a request hash."""
    fingerprints = dict(grid=GRID_LIMITS, process=PROCESS_LIMITS, solana=PROCESS_LIMITS, solana_joint=PROCESS_LIMITS,
                        base_split=BASE_SPLIT_LIMITS, base_limited=BASE_LIMITED_LIMITS)
    _require(profile in fingerprints, 'unknown search profile')
    if profile in ('solana', 'solana_joint'):
        _require(req['chainKey'] == q['chainKey'] == 'solana:mainnet-beta', 'Solana archive chain')
    _require(req['kind'] in ('EXACT_IN', 'EXACT_OUT') and q['kind'] == req['kind'], 'quote direction')
    limits = q['searchPolicyLimits']
    version = limits['policyVersion']
    _require(version in {f'quote-search-policy/{i}' for i in range(192, 224)}, 'search version')
    revision = int(version.split('/')[1])
    _require(digest(limits.get('supplement')) == digest(SUPPLEMENT_LIMITS) if version == SUPPLEMENT_POLICY
             else 'supplement' not in limits, 'supplement limits')
    if revision == 223:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V47', 'REVERSE_TOKEN_BEAM_V72'
    elif revision >= 219:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V46', 'REVERSE_TOKEN_BEAM_V71'
    elif revision >= 216:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V45', 'REVERSE_TOKEN_BEAM_V70'
    elif revision >= 212:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V44', 'REVERSE_TOKEN_BEAM_V69'
    elif revision == 211:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V43', 'REVERSE_TOKEN_BEAM_V68'
    elif revision >= 208:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V42', 'REVERSE_TOKEN_BEAM_V67'
    elif revision >= 203:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V41', 'REVERSE_TOKEN_BEAM_V66'
    elif revision == 202:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V40', 'REVERSE_TOKEN_BEAM_V65'
    elif revision == 201:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V39', 'REVERSE_TOKEN_BEAM_V64'
    elif revision >= 198:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V38', 'REVERSE_TOKEN_BEAM_V63'
    elif revision >= 196:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V37', 'REVERSE_TOKEN_BEAM_V62'
    else:
        forward, reverse = 'FORWARD_TOKEN_BEAM_V36', 'REVERSE_TOKEN_BEAM_V61'
    strategy = reverse if req['kind'] == 'EXACT_OUT' else forward
    base = dict(limits)
    del base['policyVersion']
    if profile == 'solana_joint':
        # The shared Router uses a shorter deadline. Normalize the fingerprint
        # copy only, keeping the actual limits for the policy hash below.
        _require(type(base.get('quoteTimeoutMs')) is int and base['quoteTimeoutMs'] == 1500,
                 'joint Solana timeout')
        base['quoteTimeoutMs'] = 10000
    audit_bounded_search(q)
    if revision >= 219:
        for key in REQUEST_BUDGET_LIMITS:
            del base[key]
    if revision >= 223:
        del base['supplement']
    # /219 also shipped with input-ordered ExactOut pricing. Normalize only
    # the fixed-profile copy, so the original V39 limits still bind the hash.
    if revision >= 219 and base.get('splitEvaluationPolicy') == 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39':
        base['splitEvaluationPolicy'] = 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38'
    if revision >= 217:
        del base['sharedV2BranchTripleSeed']
    if revision >= 216:
        del base['sharedPairReserveSeeds']
    if revision >= 215:
        del base['sharedTripleReserveSeeds']
    if revision >= 214:
        del base['sharedTripleNeighborhood']
    if revision >= 213:
        del base['exactInSharedTripleRefinement']
    if revision >= 211:
        del base['minIntermediateDegree']
    if revision >= 210:
        for key in BOUNDED_SEARCH_LIMITS:
            del base[key]
    if revision >= 207:
        seeds = limits.get('sharedCurveSeeds')
        _require(isinstance(seeds, dict) and _hash(seeds.get('maxProposalsPerPair')) == _hash(8),
                 'sharedCurveSeeds')
        base['sharedCurveSeeds'] = dict(seeds, maxProposalsPerPair=4)
    if revision >= 203:
        expected = ('BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_TAILS_AND_GRID_EDGES' if revision >= 208
                    else 'BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_AND_TAILS')
        _require(limits.get('candidatePairProbePolicy') == expected, 'candidatePairProbePolicy')
        # Restore only this checked field for the /192 fingerprint. The
        # request commitment below still uses the actual, unmodified limits.
        base['candidatePairProbePolicy'] = 'BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_AND_GAPS'
    rounding = dict(scope='INDEPENDENT_SINGLE_HOP_UNISWAP_V3_PANCAKE_V3_PAIR',
                    policy='ACTIVE_LIQUIDITY_INPUT_FEE_BOUNDARIES_WITH_ORDERED_REPLAY',
                    maxBoundariesPerPair=4, maxProposalsPerPair=2)
    if revision >= 205:
        rounding.update(centerPolicy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND',
                        maxActiveCentersPerPair=1)
    for first, key, expected in (
        (192, 'sharedV2DagIntegerSearch', dict(maxOrderAtoms=32, maxReplays=64)),
        (193, 'sharedV2DagRefinement', dict(maxReplays=32, policy=(
            'CURVE_SEEDED_ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS' if revision >= 199 else
            'ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS'))),
        (194, 'sharedV2BranchSearch', dict(maxEvaluations=256, largeBranchParts=32)),
        (196, 'finalCandidateRetentionPolicy',
         SHARED_V2_RETENTION if revision >= 212 else
         CONNECTED_RETENTION if revision == 211 else
         'FULL_COST_WHEN_COMPARABLE_WITH_GROSS_AND_SPLIT_FALLBACK' if revision >= 209 else
         'KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_BEST_FUNDABLE_FULL_DIRECT' if revision >= 198 else
         'KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_MISSING_FULL_DIRECT'),
        (197, 'singleRouteCostSeedOrder', 'BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER'),
        (200, 'v3FeeRounding', rounding),
        (204, 'baseMixedV3Split', dict(scope='BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR',
                                     policy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY',
                                     maxLegs=32, maxPairs=32, maxBoundariesPerPair=4,
                                     maxProposalsPerPair=2)),
        (206, 'v3ActiveRouteSplit', dict(
            scope='INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR',
            policy='ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND',
            maxRoutes=32, maxProposalsPerSubset=2)),
        (207, 'v3ActiveSharedSplit', dict(
            scope='SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3',
            policy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND',
            maxPairs=4, maxProposalsPerPair=4)),
    ):
        _require(_hash(limits.get(key)) == _hash(expected) if revision >= first else key not in limits, key)
        if first > 192:
            base.pop(key, None)
    _require(_hash(base) == fingerprints[profile], 'fixed search limits')
    candidate = q['quality']['candidateSearch']
    hops = (req.get('constraints') or {}).get('maxHops', limits['maxHops'])
    effective = {key: limits[key] for key in ('maxCandidates', 'maxExpansions', 'maxPoolsPerHop')}
    effective.update(maxHops=hops, maxCandidateEvaluations=limits['maxExpansions'],
                     maxPathEvaluations=limits['maxExpansions'],
                     probeParts=1 if limits['maxSplits'] == 1 else limits['splitParts'])
    _require(type(hops) is int and 0 < hops <= limits['maxHops']
             and _hash(q['quality']['quoteTimeoutMs']) == _hash(limits['quoteTimeoutMs'])
             and _hash({k: candidate[k] for k in effective}) == _hash(effective),
             'effective search limits')
    policy = q['economicPolicyHash']
    search = _hash(dict(version=version, economicPolicyHash=policy, limits=limits,
                        exactInStrategy=forward, exactOutStrategy=reverse))
    _require(candidate['strategy'] == strategy and q['searchPolicyHash'] == search, 'search policy')
    return search


def _request_hash(req, q, out, profile):
    search = verify_search_policy(req, q, profile=profile)
    engine = 'xone-router-exact-out/0.1' if out else 'xone-router/0.1'
    _require(q['engineVersion'] == engine, 'quote engine')
    # Serde emits a null constraints field even when the wire request omitted it.
    normalized = dict(req)
    normalized.setdefault('constraints', None)
    if normalized.get('statePolicy') is None:
        normalized.pop('statePolicy', None)
    identity = _hash(dict(request=normalized, view_id=q['quoteViewId'], policy=q['economicPolicyHash'],
                          engine=engine, candidate_search=q['quality']['candidateSearch']['strategy'],
                          search_policy_hash=search))
    _require(q['requestHash'] == identity, 'request hash')
    return identity


def _route(req, q, out, bits):
    route, = q['routes']
    path = route if out else route['path']
    tokens, edges = path['tokens'], path['edges']
    _require(isinstance(edges, list) and 1 <= len(edges) <= 2 and len(tokens) == len(edges) + 1
             and tokens[0] == req['sellToken'] and tokens[-1] == req['buyToken']
             and len(set(tokens)) == len(tokens) and route['amount_in'] == path['amount_in'] == q['consumedIn']
             and route['amount_out'] == path['amount_out'] == q['grossBuyAmount'], 'route endpoints')
    adapters = {}
    for profile, view in q['protocolViewIds'].items():
        protocol, adapter = profile.split('@')
        _require(protocol and adapter and protocol not in adapters and re.fullmatch('[0-9a-f]{64}', view),
                 'protocol view')
        adapters[protocol] = (adapter, view)
    steps, protocols, pools = [], [], []
    for i, edge in enumerate(edges):
        protocol, pool = edge['protocol'], edge['pool_id']
        _require(pool and pool not in pools and type(edge['zero_for_one']) is bool
                 and edge.get('from_token', tokens[i]) == tokens[i] and edge['to'] == tokens[i+1],
                 'route order')
        adapter, view = adapters[protocol]
        if protocol not in protocols:
            protocols.append(protocol)
        pools.append(pool)
        steps.append(dict(routeIndex=0, hopIndex=i, poolId=pool, protocol=protocol,
                          adapterVersion=adapter, protocolViewId=view))
    _require(set(protocols) == set(adapters), 'unexpected protocol view')
    if not out and len(edges) == 1:
        _require('routeSettlements' not in q and 'routeSettlementHash' not in q, 'unexpected settlement')
        return steps, protocols, pools, None

    # ExactIn intermediate amounts are independently checked against the native
    # replay by the Bank verifier. The plan itself commits only the endpoints.
    amounts = route['amounts'] if out else q['routeSettlements'][0]['amounts']
    _require(isinstance(amounts, list) and len(amounts) == len(tokens)
             and amounts[0] == q['consumedIn'] and amounts[-1] == q['grossBuyAmount'], 'settled amounts')
    for value in amounts:
        _amount(value, bits)
    units = ['token-atom'] * len(tokens)
    if out:
        _require(route.get('amount_units', units) == units and not route.get('intermediate_surplus')
                 and not route.get('intermediate_transfer_fees'), 'unexpected transfer or surplus')
        hops = []
        for i, pool in enumerate(pools):
            hop = dict(poolId=pool, tokenIn=tokens[i], tokenOut=tokens[i+1],
                       amountIn=amounts[i], amountDelivered=amounts[i+1],
                       inputUnit='token-atom', outputUnit='token-atom')
            if i+1 < len(pools):
                hop.update(nextHopInput=amounts[i+1], intermediateSurplus='0')
            hops.append(hop)
        settlement = dict(routeIndex=0, targetOutput=req['buyAmount'], outputSurplus=q['outputSurplus'], hops=hops)
        domain = 'exact-out-route-settlement/v1'
    else:
        settlement = dict(routeIndex=0, tokens=tokens, amounts=amounts, amountUnits=units)
        domain = 'exact-in-route-settlement/v1'
    digest = _hash([domain, q['planHash'], [settlement]])
    _require(_hash(q['routeSettlements']) == _hash([settlement]) and q['routeSettlementHash'] == digest,
             'ordered settlement')
    return steps, protocols, pools, digest


def _verify(req, q, plan, profile, check_routes, *, lfj_surplus=False):
    kind, chain, slip = req['kind'], req['chainKey'], req['slippageBps']
    out = kind == 'EXACT_OUT'
    _require(kind in ('EXACT_IN', 'EXACT_OUT') and q['kind'] == kind and q['chainKey'] == chain
             and req['caller'] and req['recipient'] and req['verification'] == 'FAST'
             and type(slip) is int and 0 <= slip <= 10000
             and q['verification']['level'] == 'INDICATIVE' and q['verification']['success'] is False
             and q.get('estimateOnly', False) is False and 'executionSelectionHash' not in q
             and q['quality'].get('orderedExecutionAvailable', True) is True
             and 'executionSelection' not in q['quality']['costRanking'], 'ordered FAST quote required')
    snapshot = q['snapshotRef']
    deadline = q['validity']['expiresAtMs']
    _require(snapshot['block']['chain_key'] == chain and q['quoteViewId'] == _hash(snapshot)
             and q['ownerService'] == snapshot['owner_service'] and q['scopeHash'] == snapshot['scope_hash']
             and q['onlineGeneration'] == snapshot['online_generation']
             and type(deadline) is int and snapshot['block']['timestamp_ms'] < deadline < 1 << 64
             and q['validity']['canonicalEpoch'] == snapshot['canonical_epoch']
             and q['validity']['maxBlock'] is None, 'snapshot or deadline')
    request_hash = _request_hash(req, q, out, profile)
    bits = 64 if chain.startswith('solana:') else 256
    sold, bought = q['consumedIn'], q['grossBuyAmount']
    paid, received = _amount(sold, bits), _amount(bought, bits)
    maximum = None
    context = dict(chain_key=chain, sell_token=req['sellToken'], buy_token=req['buyToken'],
                   caller=req['caller'], recipient=req['recipient'], deadline_ms=deadline, slippage_bps=slip)
    expected = dict(context=context, snapshot=snapshot, economic_policy_hash=q['economicPolicyHash'])
    if out:
        budget = _amount(req['maxSellAmount'], bits)
        minimum = req['buyAmount']
        surplus = received - _amount(minimum, bits)
        _require(surplus == 0 or (lfj_surplus and surplus > 0), 'unexpected output surplus')
        maximum = str(min(budget, (paid * (10000 + slip) + 9999) // 10000))
        _require(paid <= budget and sold == q['requiredSellAmount'] and q['maxSellAmount'] == maximum
                 and q['inputBudget'] == req['maxSellAmount'] and q['unusedInputBudget'] == str(budget-paid)
                 and minimum == q['buyAmount'] and q['outputSurplus'] == str(surplus)
                 and q['intermediateSurplus'] == {}, 'ExactOut budget')
        allocation = dict(routes=q['routes'], input_budget=req['maxSellAmount'], required_input=sold,
                          unused_input_budget=str(budget-paid), target_output=minimum)
        if surplus:
            allocation.update(gross_buy_amount=bought)
        expected.update(engine=q['engineVersion'], max_sell_amount=maximum)
    else:
        minimum = str(received * (10000 - slip) // 10000)
        _require(req['sellAmount'] == sold == q['sellAmount'] and 'maxSellAmount' not in q, 'ExactIn amount')
        allocation = dict(routes=q['routes'], sell_amount=sold, gross_buy_amount=bought,
                          net_buy_amount=bought, refund='0')
    expected.update(allocation=allocation, min_buy_amount=minimum)
    plan_hash = _hash(expected)
    _require(q['minBuyAmount'] == minimum and q['refund'] == '0' and q['planHash'] == plan_hash
             and _hash(plan) == _hash(dict(expected, plan_hash=plan_hash)), 'plan hash or limits')
    steps, protocols, pools, settlement = check_routes(req, q, out, bits)
    # These archive runs have neither a fee model nor a price book.
    costs = dict(unavailableReason='CHAIN_FEE_MODEL_NOT_IMPLEMENTED', gasUnits=None, gasNative=None,
                 l1DataNative=None, approvalNative=None, totalNativeEstimate=None, feeBreakdown=[],
                 proposalActivationCostBuyToken='0', ignoredConfiguredActivationCostBuyToken='0',
                 configuredActivationCostApplied=False, deductedFromQuoteOutput=False,
                 chainFeeCompleteness='UNAVAILABLE', tokenValuationStatus='UNAVAILABLE')
    _require(_hash(q['costs']) == _hash(costs) and q['feeAdjustedAmount'] is None
             and q['netSellAmountEstimate' if out else 'netBuyAmountEstimate'] is None
             and q['quality']['costRanking']['costAdjustmentApplied'] is False, 'unexpected fee valuation')
    binding = dict(version='xone-execution-binding/1', chainKey=chain, mode=kind, planHash=plan_hash,
                   executionSelectionHash=None, requestHash=request_hash, quoteViewId=q['quoteViewId'],
                   expiresAtMs=deadline, caller=req['caller'], recipient=req['recipient'],
                   sellToken=req['sellToken'], buyToken=req['buyToken'], consumedIn=sold, grossBuyAmount=bought,
                   minBuyAmount=minimum, maxSellAmount=maximum, refund='0', allowedProtocols=protocols,
                   touchedPoolIds=pools, steps=steps, routesHash=_hash(q['routes']), costsHash=_hash(costs))
    commitment = _hash(binding)
    _require(_hash(q['executionBinding']) == commitment == q['executionBindingHash'], 'execution binding')
    identity = dict(request_hash=request_hash, plan_hash=plan_hash, expires=deadline,
                    execution_binding_hash=commitment)
    if settlement:
        identity['route_settlement_hash'] = settlement
    _require(q['quoteId'] == ('xo-' if out else '') + _hash(identity), 'quote ID')


def verify_grid_commitment(req, q, plan, *, process=False):
    """Require a complete fixed-grid commitment, raising ValueError on malformed input."""
    try:
        _verify(req, q, plan, 'process' if process else 'grid', _route)
    except (KeyError, IndexError, TypeError, AttributeError) as exc:
        raise ValueError(f'grid commitment: invalid field {exc}') from exc
