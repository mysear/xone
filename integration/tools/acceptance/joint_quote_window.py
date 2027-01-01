#!/usr/bin/env python3
"""Measure quotes and local process observations in the same acceptance window."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
from http.client import HTTPException
import json
import math
import os
from pathlib import Path
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request

from solana_native_cost_evidence import canonical


RESPONSE_BYTES = 4 << 20
STATE_REJECTIONS = {
    (503, "CHAIN_NOT_READY"), (503, "QUOTE_HEAD_UNAVAILABLE"), (503, "STATE_TOO_OLD"),
    (503, "STATE_CLOCK_SKEW"),
}
EXPECTED_REJECTIONS = STATE_REJECTIONS | {
    (409, "SNAPSHOT_REORGED"), (409, "QUOTE_STATE_CHANGED"),
    (422, "INDEPENDENT_SIMULATION_UNAVAILABLE"),
    (429, "RATE_LIMITED"), (504, "BUDGET_EXHAUSTED"),
}


def digest(value):
    return hashlib.sha256(canonical(value)).hexdigest()


def atoms(value):
    if not isinstance(value, str) or not value.isascii() or not value.isdigit() or len(value) > 78:
        raise ValueError("invalid atomic amount")
    number = int(value)
    if value != str(number) or number.bit_length() > 256:
        raise ValueError("invalid atomic amount")
    return number


def signed_objective(value):
    require(isinstance(value, str) and 0 < len(value) <= 79, "invalid signed objective")
    number = int(value)
    require(str(number) == value and number.bit_length() <= 257, "invalid signed objective")
    return number


def gap_atoms(value):
    amount = signed_objective(value)
    require(amount >= 0, "negative oracle gap")
    return amount


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def integer(value, lower=0, upper=2**64 - 1):
    require(type(value) is int and lower <= value <= upper, "invalid integer")
    return value


def sha256(value):
    return isinstance(value, str) and len(value) == 64 and all(c in "0123456789abcdef" for c in value)


def retained_path_binding(paths):
    require(isinstance(paths, list) and 0 < len(paths) <= 256, "invalid retained paths")
    for path in paths:
        require(isinstance(path, list) and 0 < len(path) <= 16, "invalid retained path")
        for edge in path:
            require(isinstance(edge, dict)
                    and set(edge) <= {"from_token", "orca_two_hop", "pool_id", "protocol", "zero_for_one", "to"}
                    and type(edge["zero_for_one"]) is bool, "invalid retained path edge")
            for field in ("pool_id", "protocol", "to"):
                require(isinstance(edge[field], str) and bool(edge[field]), "invalid retained path identity")
            if "from_token" in edge:
                require(isinstance(edge["from_token"], str) and bool(edge["from_token"]), "invalid source token")
            if "orca_two_hop" in edge:
                require(edge["orca_two_hop"] is True, "invalid Orca two-hop edge marker")
    return digest(["xone-retained-path-order/1", paths])


def scope_binding(quote):
    quality = quote["quality"]
    retained = quality.get("retainedAllocationScope")
    if retained is None:
        return None
    require(retained["version"] == 1 and sha256(retained["pathOrderSha256"])
            and retained["eachCandidateAtMostOnce"] is True
            and retained["rounding"] == "CUMULATIVE_FLOOR_ATOMIC_UNITS", "invalid retained allocation scope")
    paths = integer(retained["pathCount"], 1, 256)
    deferred = retained.get("deferredPathCount", 0)
    if "deferredPathCount" in retained:
        require(type(deferred) is int and 0 < deferred < paths, "invalid deferred path count")
    ordinary_paths = paths - deferred
    parts = integer(retained["gridParts"], 1, 100)
    order_amount = atoms(quote["buyAmount"] if quote["kind"] == "EXACT_OUT" else quote["sellAmount"])
    require(parts <= order_amount, "retained grid repeats atomic boundaries")
    integer(retained["maxSplits"], 1, min(parts, paths, 8))
    allocation_limit = integer(retained["maxEvaluations"], 1)
    search = quality["candidateSearch"]
    for name in ("maxHops", "maxCandidates", "maxExpansions", "probeParts"):
        integer(search[name], 1)
    policy = quote.get("searchPolicyLimits", {}).get("policyVersion")
    added = (integer(search.get("supplement", {}).get("added"), 0,
                     SUPPLEMENT_LIMITS["maxAddedCandidates"])
             if policy == SUPPLEMENT_POLICY else 0)
    require(ordinary_paths - added <= search["maxCandidates"],
            "retained path count exceeds candidate limit")
    if "retainedPaths" in search:
        require(integer(search["retainedPaths"], 0, 256) == ordinary_paths,
                "retained path count does not match ordinary candidates")
    allocation = quality.get("allocationSearch", {})
    if "evaluations" in allocation:
        integer(allocation["evaluations"], 1, allocation_limit)
    ranking = quality.get("costRanking", {})
    scope = {"retainedAllocationScope": retained, "excludedPools": quality.get("excludedPools"),
            "candidateSearch": {key: search.get(key) for key in
                                ("strategy", "maxHops", "maxCandidates", "maxExpansions", "probeParts")},
            "allocationStrategy": allocation.get("strategy"),
            "economicPolicyHash": quote.get("economicPolicyHash"), "estimateOnly": quote.get("estimateOnly") is True,
            "priceBookHash": ranking.get("priceBookHash"), "publicationRevision": ranking.get("publicationRevision")}
    pool_state = quality.get("retainedAllocationV2PoolStateSha256")
    if pool_state is not None:
        require(sha256(pool_state), "invalid retained V2 pool state digest")
        scope["retainedAllocationV2PoolStateSha256"] = pool_state
    if "searchPolicyHash" in quote:
        require(sha256(quote["searchPolicyHash"]), "invalid quote search policy digest")
        scope["searchPolicyHash"] = quote["searchPolicyHash"]
    if ranking.get("costAdjustmentApplied") is True:
        costs = quote["costs"]
        scope["executionFeeScope"] = {"scope": ranking["scope"], "authority": ranking["authority"],
            "chainFeeCompleteness": costs["chainFeeCompleteness"],
            "objective": (ranking["objective"] if "executionSelectionHash" in quote
                          else ranking["optimizer"]["objective"]), "token": costs["rankingObjective"]["token"]}
    return scope


def quantiles(values):
    ordered = sorted(values)
    if not ordered:
        return None
    return {name: ordered[math.ceil(len(ordered) * percent / 100) - 1]
            for name, percent in (("p50", 50), ("p95", 95), ("p99", 99), ("max", 100))}


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def quote_capacity_counters(base, token, timeout):
    request = urllib.request.Request(base.rstrip("/") + "/metrics",
        headers={"Authorization": "Bearer " + token})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    try:
        with opener.open(request, timeout=timeout) as response:
            payload = response.read(RESPONSE_BYTES + 1)
        if len(payload) > RESPONSE_BYTES:
            return None
        metrics = dict(line.split() for line in payload.decode().splitlines()
                       if line.startswith("xone_quote_compute_capacity_rejected_total{"))
        return {scope: int(metrics[f'xone_quote_compute_capacity_rejected_total{{scope="{scope}"}}'])
                for scope in ("chain", "process")}
    except (OSError, HTTPException, ValueError, KeyError):
        return None


def fetch_quote(base, token, quote, timeout):
    path = "/v1/quote-exact-out" if quote.get("kind") == "EXACT_OUT" else "/v1/quote"
    message = urllib.request.Request(base.rstrip("/") + path, method="POST",
        data=json.dumps(quote).encode(), headers={"Authorization": "Bearer " + token,
        "Content-Type": "application/json"})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    deadline = time.monotonic() + timeout
    try:
        response = opener.open(message, timeout=timeout)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        raw = bytearray()
        while True:
            if time.monotonic() >= deadline:
                raise TimeoutError("quote response exceeded the request deadline")
            chunk = response.read1(65536)
            if not chunk:
                break
            raw.extend(chunk)
            require(len(raw) <= RESPONSE_BYTES, "quote response exceeded the byte limit")
        value = json.loads(raw)
        require(isinstance(value, dict), "quote response is not an object")
        return response.code, value


CONNECTED_POLICY = "quote-search-policy/211"
CONNECTED_RETENTION = "FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_AND_CONNECTED_INTERMEDIATE"
SHARED_V2_RETENTION_POLICY = "quote-search-policy/212"
SHARED_V2_RETENTION = "FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_CONNECTED_AND_SHARED_V2"
SHARED_TRIPLE_POLICY = "quote-search-policy/213"
SHARED_TRIPLE_LIMITS = dict(scope="THREE_SPLIT_ELIGIBLE_PATHS_WITH_SHARED_STATE_ABOVE_INTEGER_PLAN_LIMIT",
                            policy="NEAR_THIRDS_AND_TWO_QUARTERS_PLUS_ONE_ALL_ORDERS_AFTER_COMPLETE_GRID",
                            maxOrderAtoms=128, maxIntegerPlans=4096, maxProposals=36)
TRIPLE_NEIGHBORHOOD_POLICY = "quote-search-policy/214"
TRIPLE_NEIGHBORHOOD_LIMITS = dict(policy="NEAREST_THIRD_FIRST_TWO_ALL_ORDERS_AFTER_COMPLETE_GRID",
                                  maxOrderAtoms=128, maxIntegerPlans=4096, radiusAtoms=3,
                                  maxProposals=294, exactIn=True, exactOut=True)
TRIPLE_RESERVE_POLICY = "quote-search-policy/215"
TRIPLE_RESERVE_LIMITS = dict(policy="UNISWAP_V2_COMPLETE_AGGREGATE_PRIOR_FLOW_BEST_PER_ORDER",
                             maxOrderAtoms=128, maxHops=3, maxEstimates=48006, maxProposals=6,
                             minRemainingEvaluations=6, exactIn=True, exactOut=True)
PAIR_RESERVE_POLICY = "quote-search-policy/216"
PAIR_RESERVE_LIMITS = dict(policy="UNISWAP_V2_COMPLETE_ORDERED_PAIR_BEST_PER_ORDER",
                           maxOrderAtoms=128, maxHops=3, maxEstimates=762, maxProposals=6,
                           minRemainingEvaluations=12, exactIn=True, exactOut=True)
BRANCH_TRIPLE_POLICY = "quote-search-policy/217"
BRANCH_TRIPLE_LIMITS = dict(maxAtoms=128, maxBranchHops=2, maxEstimates=8001, maxProposals=1)
BRANCH_OUTPUT_POLICY = "quote-search-policy/218"
BRANCH_OUTPUT_LIMITS = dict(BRANCH_TRIPLE_LIMITS, maxExactOutAtoms=512, maxExactOutEstimates=130305)
REQUEST_BUDGET_POLICY = "quote-search-policy/222"
SUPPLEMENT_POLICY = "quote-search-policy/223"
REQUEST_BUDGET_POLICIES = (SUPPLEMENT_POLICY, REQUEST_BUDGET_POLICY, "quote-search-policy/221",
                           "quote-search-policy/220", "quote-search-policy/219")
SUPPLEMENT_LIMITS = dict(maxLabelsPerTokenPerHop=2, maxBfsEdges=32768, maxPrices=4096,
                         maxVerifications=8, maxAddedCandidates=4, remainingTimeDivisor=4,
                         requestRemainingTimeDivisor=8)
REQUEST_BUDGET_LIMITS = dict(
    multiAssetPoolSlotPolicy="ONE_SLOT_PER_PHYSICAL_POOL_PER_PREFIX",
    candidateSimulationBudgetScope="REQUEST_ACROSS_REFRESH_ORDINARY_AND_SHARED_OP_TEMPLATES_SEPARATE")
BRANCH_LIMITS_BY_POLICY = {BRANCH_TRIPLE_POLICY: BRANCH_TRIPLE_LIMITS, BRANCH_OUTPUT_POLICY: BRANCH_OUTPUT_LIMITS,
                           **dict.fromkeys(REQUEST_BUDGET_POLICIES, BRANCH_OUTPUT_LIMITS)}
PAIR_RESERVE_POLICIES = (PAIR_RESERVE_POLICY, *BRANCH_LIMITS_BY_POLICY)
TRIPLE_RESERVE_POLICIES = (TRIPLE_RESERVE_POLICY, *PAIR_RESERVE_POLICIES)
TRIPLE_NEIGHBORHOOD_POLICIES = (TRIPLE_NEIGHBORHOOD_POLICY, *TRIPLE_RESERVE_POLICIES)
SHARED_TRIPLE_POLICIES = (SHARED_TRIPLE_POLICY, *TRIPLE_NEIGHBORHOOD_POLICIES)
SHARED_V2_RETENTION_POLICIES = (SHARED_V2_RETENTION_POLICY, *SHARED_TRIPLE_POLICIES)
CONNECTED_POLICIES = (CONNECTED_POLICY, *SHARED_V2_RETENTION_POLICIES)
BOUNDED_SEARCH_POLICIES = ("quote-search-policy/210", *CONNECTED_POLICIES)
BOUNDED_SEARCH_LIMITS = dict(maxFeeProbePaths=32, feeProbePlanDivisor=2, feeProbeTimeDivisor=4,
                             maxIndependentGridParts=32, minIndependentGridEvaluations=3)
PRICED_RETENTION_POLICIES = ("quote-search-policy/209", *BOUNDED_SEARCH_POLICIES)
GRID_EDGE_POLICIES = ("quote-search-policy/208", *PRICED_RETENTION_POLICIES)
ACTIVE_SHARED_POLICIES = ("quote-search-policy/207", *GRID_EDGE_POLICIES)
ACTIVE_ROUTE_POLICIES = ("quote-search-policy/206", *ACTIVE_SHARED_POLICIES)
ACTIVE_CENTER_POLICIES = ("quote-search-policy/205", *ACTIVE_ROUTE_POLICIES)
BASE_MIXED_POLICIES = ("quote-search-policy/204", *ACTIVE_CENTER_POLICIES)
TAIL_PROBE_POLICIES = ("quote-search-policy/203", *BASE_MIXED_POLICIES)
V3_FEE_ROUNDING_POLICIES = ("quote-search-policy/200", "quote-search-policy/201",
                            "quote-search-policy/202", *TAIL_PROBE_POLICIES)
CURVE_SEEDED_POLICIES = ("quote-search-policy/199", *V3_FEE_ROUNDING_POLICIES)
FUNDABLE_DIRECT_POLICIES = ("quote-search-policy/198", *CURVE_SEEDED_POLICIES)
FEE_SEED_POLICIES = ("quote-search-policy/197", *FUNDABLE_DIRECT_POLICIES)
GROSS_SEED_ORDER = "BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER"
NET_SEED_ORDER = "ALL_FULL_PATHS_PRICED_NET_LEADER_FIRST_ELSE_GROSS_THEN_FUNDABLE_DIRECT"
COMPARISON_POLICIES = ("quote-search-policy/195", "quote-search-policy/196", *FEE_SEED_POLICIES)


def validate_candidate_supplement(quote):
    limits = quote.get("searchPolicyLimits", {})
    search = quote["quality"]["candidateSearch"]
    if limits.get("policyVersion") != SUPPLEMENT_POLICY:
        require("supplement" not in search, "legacy policy claims candidate supplement")
        return {}
    supplement = search.get("supplement")
    require(isinstance(supplement, dict), "missing candidate supplement")
    for flag in ("ran", "bfsLimitHit", "priceLimitHit", "verificationLimitHit",
                 "candidateLimitHit", "deadlineHit", "traversalLimitHit"):
        require(type(supplement.get(flag)) is bool, "invalid supplement flag")
    for key, bound in (("bfsEdges", "maxBfsEdges"), ("prices", "maxPrices"),
                       ("verifications", "maxVerifications"), ("added", "maxAddedCandidates"),
                       ("traversalConsumed", None)):
        require(type(supplement.get(key)) is int and supplement[key] >= 0
                and (bound is None or supplement[key] <= SUPPLEMENT_LIMITS[bound]),
                "invalid supplement count")
        if not supplement["ran"]:
            require(supplement[key] == 0, "supplement count without run")
    require(supplement["added"] <= search.get("retainedPaths", -1),
            "supplement candidates exceed retained paths")
    if not supplement["ran"]:
        require(not any(supplement[key] for key in ("bfsLimitHit", "priceLimitHit", "verificationLimitHit",
                                                    "candidateLimitHit", "deadlineHit", "traversalLimitHit")),
                "supplement flag without run")
    return supplement


def audit_candidate_budget(quote):
    quality = quote["quality"]
    search = quality["candidateSearch"]
    reasons = quality["budgetReasons"]
    dropped = integer(search.get("candidateLimitDropped")) + integer(search.get("droppedLabels"))
    supplement = validate_candidate_supplement(quote)
    primary_cuts = {"CANDIDATE_LIMIT": dropped > 0,
                    "POOL_LIMIT": search.get("poolLimitHit"),
                    "SEARCH_WORK_LIMIT": search.get("searchWorkLimitHit"),
                    "CANDIDATE_DEADLINE": search.get("refinementDeadlineHit"),
                    "TRAVERSAL_LIMIT": search.get("traversalLimitHit")}
    require(all(type(hit) is bool for hit in primary_cuts.values()), "candidate budget mismatch")
    if supplement.get("ran"):
        require(any(primary_cuts.values()), "supplement ran without primary truncation")
    require(search.get("budgetExhausted") is any(primary_cuts.values()), "candidate budget mismatch")
    cuts = dict(primary_cuts)
    cuts["CANDIDATE_LIMIT"] |= supplement.get("candidateLimitHit") is True
    cuts["SEARCH_WORK_LIMIT"] |= any(supplement.get(key) is True
                                      for key in ("bfsLimitHit", "priceLimitHit", "verificationLimitHit"))
    cuts["CANDIDATE_DEADLINE"] |= supplement.get("deadlineHit") is True
    cuts["TRAVERSAL_LIMIT"] |= supplement.get("traversalLimitHit") is True
    # Traversal can also run out after candidate selection, during allocation.
    for row in (search, quality):
        traversal = row.get("traversalBudget")
        if traversal is not None:
            require(isinstance(traversal, dict) and type(traversal.get("budgetExhausted")) is bool,
                    "invalid traversal budget")
            if row is search:
                require(not traversal["budgetExhausted"] or cuts["TRAVERSAL_LIMIT"],
                        "candidate traversal mismatch")
            cuts["TRAVERSAL_LIMIT"] |= traversal["budgetExhausted"]
    for reason, hit in cuts.items():
        require(reasons.count(reason) == int(hit), "candidate reason mismatch: " + reason)

    audit_optimality_claim(quote)


def audit_optimality_claim(quote):
    quality = quote["quality"]
    claim = quality.get("optimalityClaim")
    ranking, costs = quality.get("costRanking", {}), quote.get("costs", {})
    verification = quote.get("verification", {})
    verified = verification.get("level") == "VERIFIED"
    require(verification.get("success") is verified, "inconsistent verification result")
    if quote.get("estimateOnly") is True:
        require(claim == "HEURISTIC_WITHIN_SCOPE" and not verified
                and not ranking.get("costAdjustmentApplied") and not costs.get("quoteRankingApplied"),
                "invalid estimate optimality claim")
        return

    priced = ranking.get("costAdjustmentApplied")
    require(type(priced) is bool and costs.get("quoteRankingApplied", False) is priced
            and isinstance(costs.get("rankingObjective"), dict) is priced, "inconsistent fee ranking")
    shared = quote.get("executionSelectionHash") is not None
    promoted = "primaryOrderedPlan" in quality
    # Verification of the original winner leaves its original objective intact.
    # Only a promoted ordered alternative or a gross shared winner uses the
    # independently verified candidate claim.
    if promoted or (shared and not priced):
        require(verified and not (promoted and shared) and isinstance(quality.get("verifiedExecutionSearch"), dict),
                "missing independent candidate verification")
        expected = ("FEE" if priced else "GROSS") + "_RANKED_INDEPENDENTLY_VERIFIED_CANDIDATES"
    elif (quote["kind"] == "EXACT_IN" and not priced
          and ranking.get("version") == "xone-cost-unavailable-ranking/1"):
        expected = "HEURISTIC_WITHIN_SCOPE"
    else:
        off_grid = integer(quality["allocationSearch"].get("offGridEvaluations", 0)) > 0
        scope = "ALLOCATIONS" if shared or off_grid else "ORDERED_GRID"
        if priced:
            completeness = costs.get("chainFeeCompleteness") if shared else ranking.get("chainFeeCompleteness")
            objective = ("ARBITRUM_ESTIMATED_FEE_OBJECTIVE" if completeness == "LOCAL_EVM_WITH_ARBITRUM_L1_ESTIMATE"
                         else "LOCAL_EXECUTION_FEE_OBJECTIVE")
        else:
            objective = "MINIMUM_RAW_INPUT" if quote["kind"] == "EXACT_OUT" else "MAXIMUM_RAW_OUTPUT"
        expected = f"{objective}_WITHIN_EVALUATED_{scope}"
    require(claim == expected, "invalid optimality claim")


def audit_request_attempts(quote):
    ranking = quote["quality"].get("costRanking")
    if not isinstance(ranking, dict):
        return
    limits = quote["searchPolicyLimits"]
    if limits["policyVersion"] not in REQUEST_BUDGET_POLICIES:
        require("requestAttempts" not in ranking, "invalid requestAttempts")
        return
    if not ranking.keys() & {"requestAttempts", "simulationAttempts", "sharedSimulationAttempts",
                             "preSignatureFeeReserves"}:
        return
    cap = integer(limits.get("solanaCandidateCostMaxPlans" if quote["chainKey"].startswith("solana:")
                             else "evmCandidateCostMaxPlans"))
    current = integer(ranking.get("simulationAttempts", 0)) + integer(ranking.get("sharedSimulationAttempts", 0))
    require(current <= cap, "candidate simulation budget exceeded")
    reserves = ranking.get("preSignatureFeeReserves", {"attemptedPlans": 0})
    require(isinstance(reserves, dict), "invalid preSignatureFeeReserves")
    current_op = integer(reserves.get("attemptedPlans"), 0, cap)
    if "requestAttempts" not in ranking:
        return
    attempts = ranking["requestAttempts"]
    require(isinstance(attempts, dict)
            and set(attempts) == {"previousSimulationPlans", "simulationPlans", "previousOpTemplates",
                                  "opTemplates", "reused"} and type(attempts["reused"]) is bool,
            "invalid requestAttempts")
    previous = integer(attempts["previousSimulationPlans"], 0, cap)
    previous_op = integer(attempts["previousOpTemplates"], 0, cap)
    require((previous or previous_op)
            and integer(attempts["simulationPlans"], 0, cap) == previous + (0 if attempts["reused"] else current)
            and integer(attempts["opTemplates"], 0, cap) == previous_op + (0 if attempts["reused"] else current_op),
            "requestAttempts mismatch")


def audit_bounded_search(quote):
    limits, quality = quote["searchPolicyLimits"], quote["quality"]
    supplement_policy = limits["policyVersion"] == SUPPLEMENT_POLICY
    validate_candidate_supplement(quote)
    require(digest(limits.get("supplement")) == digest(SUPPLEMENT_LIMITS)
            if supplement_policy else "supplement" not in limits,
            "invalid supplement limits")
    bounded = limits["policyVersion"] in BOUNDED_SEARCH_POLICIES
    require(digest(limits.get("minIntermediateDegree")) == digest(3)
            if limits["policyVersion"] in CONNECTED_POLICIES else "minIntermediateDegree" not in limits,
            "minIntermediateDegree")
    for key, value in BOUNDED_SEARCH_LIMITS.items():
        require(digest(limits.get(key)) == digest(value) if bounded else key not in limits, key)
    if limits["policyVersion"] in SHARED_TRIPLE_POLICIES:
        require(digest(limits.get("exactInSharedTripleRefinement")) == digest(SHARED_TRIPLE_LIMITS)
                and digest(limits.get("maxSharedIntegerPlans")) == digest(SHARED_TRIPLE_LIMITS["maxIntegerPlans"]),
                "exactInSharedTripleRefinement")
    else:
        require("exactInSharedTripleRefinement" not in limits, "legacy policy claims exactInSharedTripleRefinement")
    require(digest(limits.get("sharedTripleNeighborhood")) == digest(TRIPLE_NEIGHBORHOOD_LIMITS)
            if limits["policyVersion"] in TRIPLE_NEIGHBORHOOD_POLICIES else "sharedTripleNeighborhood" not in limits,
            "sharedTripleNeighborhood")
    require(digest(limits.get("sharedTripleReserveSeeds")) == digest(TRIPLE_RESERVE_LIMITS)
            if limits["policyVersion"] in TRIPLE_RESERVE_POLICIES else "sharedTripleReserveSeeds" not in limits,
            "sharedTripleReserveSeeds")
    require(digest(limits.get("sharedPairReserveSeeds")) == digest(PAIR_RESERVE_LIMITS)
            if limits["policyVersion"] in PAIR_RESERVE_POLICIES else "sharedPairReserveSeeds" not in limits,
            "sharedPairReserveSeeds")
    branch_limits = BRANCH_LIMITS_BY_POLICY.get(limits["policyVersion"])
    require(digest(limits.get("sharedV2BranchTripleSeed")) == digest(branch_limits)
            if branch_limits else "sharedV2BranchTripleSeed" not in limits,
            "sharedV2BranchTripleSeed")
    for key, value in REQUEST_BUDGET_LIMITS.items():
        require(limits.get(key) == value if limits["policyVersion"] in REQUEST_BUDGET_POLICIES
                else key not in limits, key)
    audit_request_attempts(quote)
    probe = quality["candidateSearch"].get("executionFeePruning", {})
    reasons = quality.get("budgetReasons", [])
    require(isinstance(probe, dict) and isinstance(reasons, list), "invalid fee probe disclosure")
    hit = probe.get("pathLimitHit") is True or probe.get("reason") == "PROBE_PATH_LIMIT"
    require(hit == ("FEE_PROBE_PATH_LIMIT" in reasons), "fee probe budget mismatch")
    if not bounded:
        require(not hit and "pathsLowerBound" not in probe, "legacy fee probe limit")
        return
    require("budgetReasons" in quality and quality.get("budgetExhausted") is bool(reasons),
            "fee probe budget mismatch")
    if limits["policyVersion"] in SHARED_V2_RETENTION_POLICIES:
        audit_candidate_budget(quote)
    cap = BOUNDED_SEARCH_LIMITS["maxFeeProbePaths"]
    paths = integer(probe.get("paths"), 0, cap + 1)
    overflow = paths > cap
    require(probe.get("pathsLowerBound") is overflow and (not hit or overflow),
            "invalid fee probe path lower bound")
    if overflow:
        require(hit or probe.get("reason") == "NO_COMPARABLE_EXECUTION_MODEL",
                "invalid fee probe overflow")
        require(integer(probe.get("simulationAttempts"), 0, cap) <= cap,
                "invalid fee probe attempts")


def audit_search_policy(quote):
    """Bind the revision, probe schedule and both directional strategy identifiers."""
    quality, limits = quote["quality"], quote["searchPolicyLimits"]
    version = limits["policyVersion"]
    audit_bounded_search(quote)
    probes = ("BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_TAILS_AND_GRID_EDGES" if version in GRID_EDGE_POLICIES
              else "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_AND_TAILS" if version in TAIL_PROBE_POLICIES
              else "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_AND_GAPS")
    require(limits.get("candidatePairProbePolicy") == probes, "invalid candidate pair probe policy")
    active_shared = version in ACTIVE_SHARED_POLICIES
    seeds = limits.get("sharedCurveSeeds")
    if active_shared or "sharedCurveSeeds" in limits:
        require(isinstance(seeds, dict)
                and digest(seeds.get("maxProposalsPerPair")) == digest(8 if active_shared else 4),
                "invalid shared curve proposal cap")
    if active_shared:
        require(digest(seeds.get("maxPairs")) == digest(4), "invalid shared curve pair cap")
        require(digest(limits.get("v3ActiveSharedSplit")) == digest({
            "scope": "SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3",
            "policy": "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND",
            "maxPairs": 4, "maxProposalsPerPair": 4,
        }), "invalid V3 active shared split policy")
    else:
        require("v3ActiveSharedSplit" not in limits, "legacy policy claims V3 active shared split")
    if version in ACTIVE_ROUTE_POLICIES:
        require(digest(limits.get("v3ActiveRouteSplit")) == digest({
            "scope": "INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR",
            "policy": "ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND",
            "maxRoutes": 32, "maxProposalsPerSubset": 2,
        }), "invalid V3 active route split policy")
    else:
        require("v3ActiveRouteSplit" not in limits, "legacy policy claims V3 active route split")
    if version in BASE_MIXED_POLICIES:
        require(digest(limits.get("baseMixedV3Split")) == digest({
            "scope": "BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR",
            "policy": "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY",
            "maxLegs": 32, "maxPairs": 32, "maxBoundariesPerPair": 4,
            "maxProposalsPerPair": 2,
        }), "invalid Base mixed V3 split policy")
    else:
        require("baseMixedV3Split" not in limits, "legacy policy claims Base mixed V3 split")
    if version in V3_FEE_ROUNDING_POLICIES:
        rounding = {
            "scope": "INDEPENDENT_SINGLE_HOP_UNISWAP_V3_PANCAKE_V3_PAIR",
            "policy": "ACTIVE_LIQUIDITY_INPUT_FEE_BOUNDARIES_WITH_ORDERED_REPLAY",
            "maxBoundariesPerPair": 4, "maxProposalsPerPair": 2,
        }
        if version in ACTIVE_CENTER_POLICIES:
            rounding.update(centerPolicy="ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND",
                            maxActiveCentersPerPair=1)
        require(digest(limits.get("v3FeeRounding")) == digest(rounding), "invalid V3 fee rounding policy")
    else:
        require("v3FeeRounding" not in limits, "legacy policy claims V3 fee rounding")
    if version in FEE_SEED_POLICIES:
        order = limits.get("singleRouteCostSeedOrder")
        splits, plans = limits.get("maxSplits"), limits.get("evmCandidateCostMaxPlans")
        # Earlier /219 captures used gross-first even with a large probe budget.
        require(order == GROSS_SEED_ORDER or (
            order == NET_SEED_ORDER and version in REQUEST_BUDGET_POLICIES
            and type(splits) is int and splits in (1, 2)
            and type(plans) is int and (4 if splits == 1 else 5) <= plans <= 16
        ), "invalid fee seed order")
    else:
        require("singleRouteCostSeedOrder" not in limits, "legacy policy claims fee seed order")
    if version in FUNDABLE_DIRECT_POLICIES:
        if version == SUPPLEMENT_POLICY:
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V47", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V72"}
        elif version in REQUEST_BUDGET_POLICIES:
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V46", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V71"}
        elif version in PAIR_RESERVE_POLICIES:
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V45", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V70"}
        elif version in SHARED_V2_RETENTION_POLICIES:
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V44", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V69"}
        elif version == CONNECTED_POLICY:
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V43", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V68"}
        elif version in GRID_EDGE_POLICIES:
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V42", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V67"}
        elif version in TAIL_PROBE_POLICIES:
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V41", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V66"}
        elif version == "quote-search-policy/202":
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V40", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V65"}
        elif version == "quote-search-policy/201":
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V39", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V64"}
        else:
            strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V38", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V63"}
        retention = (SHARED_V2_RETENTION if version in SHARED_V2_RETENTION_POLICIES
                     else CONNECTED_RETENTION if version == CONNECTED_POLICY
                     else "FULL_COST_WHEN_COMPARABLE_WITH_GROSS_AND_SPLIT_FALLBACK" if version in PRICED_RETENTION_POLICIES
                     else "KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_BEST_FUNDABLE_FULL_DIRECT")
        require(limits.get("finalCandidateRetentionPolicy") == retention, "invalid direct retention policy")
    elif version in ("quote-search-policy/196", "quote-search-policy/197"):
        strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V37", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V62"}
        require(limits.get("finalCandidateRetentionPolicy") ==
                "KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_MISSING_FULL_DIRECT", "invalid direct retention policy")
    else:
        strategies = {"EXACT_IN": "FORWARD_TOKEN_BEAM_V36", "EXACT_OUT": "REVERSE_TOKEN_BEAM_V61"}
        require("finalCandidateRetentionPolicy" not in limits, "legacy policy claims direct retention")
    require(version in ("quote-search-policy/192", "quote-search-policy/193", "quote-search-policy/194",
                        *COMPARISON_POLICIES)
            and quality["candidateSearch"]["strategy"] == strategies[quote["kind"]]
            and quote["searchPolicyHash"] == digest(dict(version=version, limits=limits,
                economicPolicyHash=quote["economicPolicyHash"], exactInStrategy=strategies["EXACT_IN"],
                exactOutStrategy=strategies["EXACT_OUT"])), "invalid shared search policy commitment")


def audit_shared_search(quote):
    """Counters are cumulative over all tried bases, including unsuccessful candidates."""
    audit_search_policy(quote)
    quality, limits = quote["quality"], quote["searchPolicyLimits"]
    version = limits["policyVersion"]
    if version in ("quote-search-policy/192", "quote-search-policy/193"):
        require("sharedV2BranchSearch" not in limits and "sharedSearch" not in quality,
                "legacy quote mixes different shared search policies")
        return None
    refinement = ("CURVE_SEEDED_ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS" if version in CURVE_SEEDED_POLICIES
                  else "ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS")
    require(limits["sharedV2BranchSearch"] == {"maxEvaluations": 256, "largeBranchParts": 32}
            and limits["sharedV2DagIntegerSearch"] == {"maxOrderAtoms": 32, "maxReplays": 64}
            and limits["sharedV2DagRefinement"] == {"maxReplays": 32, "policy": refinement},
            "wrong shared search limits")
    rows, reasons = quality["sharedSearch"], quality["budgetReasons"]
    require(set(rows) == {"sharedPrefix", "sharedSuffix", "sharedDag"}
            and isinstance(reasons, list) and all(isinstance(code, str) for code in reasons)
            and len(reasons) == len(set(reasons)) and quality["budgetExhausted"] is bool(reasons)
            and quality["sharedRefinementDeadlineHit"] is ("SHARED_REFINEMENT_DEADLINE" in reasons),
            "inconsistent shared search budget disclosure")
    amount = atoms(quote["buyAmount" if quote["kind"] == "EXACT_OUT" else "sellAmount"])
    for kind, row in rows.items():
        attempts = integer(row["attempts"])
        candidates = int(isinstance(quality.get(kind), dict)) + sum(
            entry["flow"] == kind for entry in quality.get("sharedExecutionCandidates", []))
        require(candidates <= attempts, "more shared candidates than searched bases")
        for stage, field, cap in (("branch", "branchEvaluations", 256),
                                  ("integer", "integerReplays", 64),
                                  ("refinement", "refinementReplays", 32)):
            eligible = stage == "branch" or (kind == "sharedDag" and (stage != "integer" or amount <= 32))
            count = integer(row[field], 0, attempts * cap if eligible else 0)
            hit = row[stage + "Truncated"]
            require(type(hit) is bool and (not hit or count >= (cap if stage == "refinement" else 1)),
                    "invalid shared truncation flag")
    for flag, code in (("branchTruncated", "SHARED_BRANCH_LIMIT"),
                       ("integerTruncated", "SHARED_DAG_INTEGER_LIMIT"),
                       ("refinementTruncated", "SHARED_DAG_REFINEMENT_LIMIT")):
        require(any(row[flag] for row in rows.values()) == (code in reasons),
                "shared search reason disagrees with counters")
    return rows


def shared_settlement(request, steps, paths, kind):
    """Settle only external flows. Intermediate outputs fund later steps, not the recipient."""
    sell, buy = request["sellToken"], request["buyToken"]
    admitted = set()
    for path in paths or []:
        source = sell
        for edge in path:
            admitted.add((source, canonical(edge)))
            source = edge["to"]
        require(source == buy, "retained path has wrong destination")
    producers, last_pool, balances = {}, {}, {}
    for i, step in enumerate(steps):
        origins, prior = step["inputFromSteps"], step["poolStateFromSteps"]
        for dependencies in (origins, prior):
            require(isinstance(dependencies, list) and all(type(n) is int and 0 <= n < i for n in dependencies),
                    "invalid shared step dependency")
        source = steps[origins[0]]["edges"][-1]["to"] if origins else sell
        require(source != buy and origins == producers.get(source, []), "wrong shared input sources")
        edges = step["edges"]
        require(isinstance(edges, list) and edges and (kind != "SHARED_DAG" or len(edges) == 1),
                "invalid shared step path")
        deps, token = set(), source
        for edge in edges:
            require(token != buy and edge["to"] != sell and edge["to"] != token
                    and (paths is None or (token, canonical(edge)) in admitted),
                    "shared step outside retained edge scope")
            pool = edge["pool_id"]
            if pool in last_pool:
                deps.add(last_pool[pool])
            last_pool[pool] = i
            token = edge["to"]
        require(prior == sorted(deps), "wrong shared pool state dependency")
        debit, credit = atoms(step["amountIn"]), atoms(step["amountOut"])
        balances[source] = balances.get(source, 0) - debit
        require(debit > 0 and credit > 0 and (source == sell or balances[source] >= 0),
                "unfunded shared step")
        balances[token] = balances.get(token, 0) + credit
        producers.setdefault(token, []).append(i)
    spent, gross = -balances.pop(sell), balances.pop(buy)
    require(not any(balances.values()), "unsettled shared intermediate tokens")
    return spent, gross


def audit_shared_binding(request, quote):
    """Reconstruct the execution manifest and its quote ID from the winning steps."""
    binding, views, steps = quote["executionBinding"], {}, []
    for i, route in enumerate(quote["routes"]):
        for j, edge in enumerate(route["edges"]):
            require(len(steps) < len(binding["steps"]), "missing bound shared hop")
            adapter = binding["steps"][len(steps)]["adapterVersion"]
            require(isinstance(adapter, str) and adapter, "missing shared adapter")
            key = edge["protocol"] + "@" + adapter
            views[key] = quote["protocolViewIds"][key]
            steps.append(dict(routeIndex=i, hopIndex=j, poolId=edge["pool_id"], protocol=edge["protocol"],
                              adapterVersion=adapter, protocolViewId=views[key]))
    expected = {k: request[k] for k in ("chainKey", "caller", "recipient", "sellToken", "buyToken")}
    expected.update({k: quote[k] for k in ("planHash", "requestHash", "quoteViewId", "consumedIn",
                                            "grossBuyAmount", "minBuyAmount", "refund", "executionSelectionHash")})
    expected.update(version="xone-execution-binding/1", mode=quote["kind"], expiresAtMs=quote["validity"]["expiresAtMs"],
                    maxSellAmount=quote.get("maxSellAmount"), steps=steps,
                    touchedPoolIds=list(dict.fromkeys(step["poolId"] for step in steps)),
                    allowedProtocols=list(dict.fromkeys(step["protocol"] for step in steps)),
                    routesHash=digest(quote["routes"]), costsHash=digest(quote["costs"]))
    require(quote["protocolViewIds"] == views and canonical(binding) == canonical(expected)
            and quote["executionBindingHash"] == digest(expected) and quote["refund"] == "0",
            "invalid shared execution binding")
    plan = quote["planHash"]
    choice = quote["quality"]["costRanking"]["executionSelection"]
    identity = dict(plan_hash=plan, request_hash=quote["requestHash"], expires=expected["expiresAtMs"],
                    execution_binding_hash=quote["executionBindingHash"], execution_selection_hash=choice["selectionHash"])
    basis = quote["quality"].get("orderedExecution") or quote["quality"]["sharedBasis"]
    exact_out = quote["kind"] == "EXACT_OUT"
    require(basis["planHash"] == plan, "invalid shared quote basis")
    if exact_out or "routeSettlements" in basis or "routeSettlementHash" in basis:
        tag = "exact-out-route-settlement/v1" if exact_out else "exact-in-route-settlement/v1"
        identity["route_settlement_hash"] = digest([tag, plan, basis["routeSettlements"]])
        require(identity["route_settlement_hash"] == basis["routeSettlementHash"], "invalid basis settlements")
    verification = quote["verification"]
    if verification["level"] == "VERIFIED":
        require(verification["executionSelectionHash"] == choice["selectionHash"] and verification["planHash"] == plan
                and verification["executionContextBlockHash"] == choice["executionBlockHash"],
                "verification does not cover shared execution")
        identity.update(verified_execution_block_hash=verification["executionContextBlockHash"],
                        verified_evm_evidence_id=verification["evidenceId"])
    require(quote["quoteId"] == ("xo-" if exact_out else "") + digest(identity), "invalid shared quote ID")


def shared_candidate_version(flow, quote):
    if flow == "dag":
        policy = quote["searchPolicyLimits"]["policyVersion"]
        if policy in CURVE_SEEDED_POLICIES:
            return "dag/7"
        return "dag/5" if policy == "quote-search-policy/192" else "dag/6"
    return {"prefix": "prefix/3", "suffix": "suffix/3"}[flow]


def shared_selection(request, quote, spent, gross):
    quality, costs = quote["quality"], quote["costs"]
    ranking = quality["costRanking"]
    choice = ranking["executionSelection"]
    kind = choice["kind"]
    field, flow = {"SHARED_PREFIX": ("sharedPrefix", "prefix"),
                   "SHARED_SUFFIX": ("sharedSuffix", "suffix"),
                   "SHARED_DAG": ("sharedDag", "dag")}[kind]
    version = shared_candidate_version(flow, quote)
    steps, plan, selection = quote["routes"], quote["planHash"], quote["executionSelectionHash"]
    require(kind == quote["routeKind"] and choice["steps"] == steps and choice["basisPlanHash"] == plan
            and choice["selectionHash"] == costs["executionSelectionHash"] == selection
            and selection == digest({k: v for k, v in choice.items() if k != "selectionHash"}),
            "detached shared execution selection")
    evidence = [quality[field]] + [row for row in quality.get("sharedExecutionCandidates", [])
                                    if row["flow"] == field]
    candidate, = [row for row in evidence if row["candidateHash"] == choice["candidateHash"]]
    basis = choice["sharedBasisPlanHash"]
    # Unpriced alternates are not preflighted during fee comparison. In
    # that case require the independent verification bound below instead.
    verified_alternate = (candidate is not quality[field] and candidate["executionSupported"] is None
                          and choice["scope"] == "GROSS_AMOUNTS" and quote["verification"]["level"] == "VERIFIED"
                          and quote["verification"]["success"] is True)
    require((candidate["executionSupported"] is True or verified_alternate) and candidate["basisPlanHash"] == basis
            and candidate["candidate"] == dict(steps=steps, sellAmount=choice["input"], buyAmount=choice["output"])
            and choice["candidateHash"] == digest(["xone-shared-v2-" + version, basis, candidate["candidate"]]),
            "invalid shared candidate commitment")
    paths = quality.get("retainedAllocationPaths")
    # The Router publishes the complete ordered edge list only for small graphs.
    if paths is None:
        integer(quality["retainedAllocationScope"]["pathCount"], 17, 256)
        retained_path_binding([step["edges"] for step in steps])
    require(shared_settlement(request, steps, paths, kind) == (spent, gross)
            and choice["input"] == quote["consumedIn"] == str(spent) and choice["output"] == str(gross)
            and choice["minBuyAmount"] == quote["minBuyAmount"] and atoms(quote["minBuyAmount"]) <= gross
            and choice["maxSellAmount"] == quote.get("maxSellAmount", str(spent))
            and spent <= atoms(choice["maxSellAmount"]) <= atoms(request.get("maxSellAmount", str(spent))),
            "shared amounts or limits do not reconcile")
    audit_shared_binding(request, quote)
    exact_out = quote["kind"] == "EXACT_OUT"
    amount = spent if exact_out else gross
    priced = choice["scope"] != "GROSS_AMOUNTS"
    require(ranking["costAdjustmentApplied"] is priced and costs["quoteRankingApplied"] is priced,
            "shared cost policy mismatch")
    if not priced:
        require(choice["objectiveAtoms"] == str(amount) and "feeAtoms" not in choice,
                "gross shared objective mismatch")
        return None
    fee = atoms(choice["feeAtoms"])
    selected = str(amount + fee if exact_out else amount - fee)
    objective = "MINIMUM_INPUT_PLUS_CANDIDATE_COST" if exact_out else "MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST"
    disclosed, adjusted = costs["rankingObjective"], quote["feeAdjustedAmount"]
    source = costs["sourceEvidence"]
    require(choice["scope"] in ("LOCAL_EVM_EXECUTION_FEES", "LOCAL_EVM_SHARED_EXECUTION_FEES")
            and ranking["objective"] == objective
            and choice["priceBookHash"] == ranking["priceBookHash"]
            and choice["publicationRevision"] == ranking["publicationRevision"]
            and all(source[k] == choice[k] for k in ("candidateHash", "bindingHash", "sharedBasisPlanHash",
                                                      "priceBookHash", "publicationRevision"))
            and source["snapshotRef"] == quote["snapshotRef"] and source["planHash"] == plan
            and costs["gasNative"] == choice["executionFeeNative"]
            and costs["payerNetNativeDebit"] == choice["payerNetNativeDebit"]
            and costs["bindingHash"] == choice["bindingHash"] and adjusted["rankingApplied"] is True
            and adjusted["baseAtoms"] == str(amount)
            and adjusted["token"] == disclosed["token"] == request["sellToken" if exact_out else "buyToken"]
            and adjusted["chainFeeCompleteness"] == disclosed["chainFeeCompleteness"] == costs["chainFeeCompleteness"]
            and adjusted["feeAtoms"] == disclosed["feeAtoms"] == str(fee)
            and adjusted["signedAmountAtoms"] == disclosed["signedAmountAtoms"] == choice["objectiveAtoms"] == selected,
            "shared execution fee does not reconcile with the selected objective")
    return selected


def local_single_score(request, quote, execution):
    """Recompute from balance deltas and the same side of the selected price book."""
    exact_out = quote["kind"] == "EXACT_OUT"
    side = "sell" if exact_out else "buy"
    costs, outcome = execution["costs"], execution["outcome"]
    source = quote["costs"]["sourceEvidence"]
    measured = costs["transactionEconomics"]
    selected = quote["costs"]["transactionEconomics"]
    require(execution["quoteKind"] == quote["kind"] and execution["verification"]["success"] is True
            and execution["authority"] == "PROVIDED_LOCAL_STATE" and sha256(execution["bindingHash"])
            and outcome["matches_plan"] is True and outcome["execution"]["status"] == "SUCCESS"
            and all(execution[k] == source[k] for k in ("bundleHash", "workerHash"))
            and execution["bindingHash"] == costs["bindingHash"] == measured["bindingHash"]
            and costs["chainFeeCompleteness"] == quote["costs"]["chainFeeCompleteness"]
            and measured["priceBookHash"] == selected["priceBookHash"] == source["priceBookHash"]
            and measured["valuationTimestampMs"] == selected["valuationTimestampMs"]
            and measured["feePayer"] == execution["transaction"]["from"] == request["caller"]
            and measured["recipient"] == request["recipient"]
            and execution["transaction"]["chain_key"] == request["chainKey"],
            "incomparable single-route execution")
    balances = outcome["balances"]
    spent = atoms(balances["caller_sell_before"]) - atoms(balances["caller_sell_after"])
    received = atoms(balances["recipient_buy_after"]) - atoms(balances["recipient_buy_before"])
    require(spent > 0 and received > 0 and outcome["refund"] == "0"
            and outcome["actual_input_consumed"] == measured["actualInput"] == str(spent)
            and outcome["actual_buy_amount"] == measured["actualOutput"] == str(received)
            and (received == atoms(request["buyAmount"]) and spent <= atoms(request["maxSellAmount"])
                 if exact_out else spent == atoms(request["sellAmount"])), "single-route settlement mismatch")
    price = measured[side + "Price"]
    debit = atoms(costs["payerNetNativeDebit"])
    fees = outcome["native_fees"]
    require(debit == atoms(fees["caller_before"]) - atoms(fees["caller_after"])
            and costs["gasNative"] == fees["execution_fee"]
            and atoms(costs["gasNative"]) == integer(outcome["execution"]["gas_used"]) * atoms(fees["effective_gas_price"]),
            "unreconciled local single-route fee")
    denominator = atoms(price["nativeAtoms"])
    require(denominator > 0 and atoms(price["tokenAtoms"]) > 0 and price == selected[side + "Price"]
            and price["token"] == request[side + "Token"]
            and measured["payerNetNativeDebit"] == str(debit), "single-route price mismatch")
    fee = (debit * atoms(price["tokenAtoms"]) + denominator - 1) // denominator
    require(measured[side + "TokenFee"] == str(fee), "single-route conversion mismatch")
    return spent, received, fee, spent + fee if exact_out else received - fee


def shared_single_improvement(request, quote, selected):
    """Compare the final choice, not the optimizer's pre-merge ordered winner."""
    quality = quote["quality"]
    ranking = quality["costRanking"]
    choice = ranking["executionSelection"]
    comparison = quality.get("sharedSingleRouteComparison")
    committed = (quote["costs"].get("sourceEvidence") or {}).get("sharedSingleRouteComparisonHash")
    if (quote["searchPolicyLimits"]["policyVersion"] not in COMPARISON_POLICIES
            or choice["scope"] != "LOCAL_EVM_EXECUTION_FEES"
            or ranking["scope"] != "LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY"):
        require(comparison is None and committed is None, "unexpected shared comparison")
        return None
    exact_out = quote["kind"] == "EXACT_OUT"
    optimizer = ranking["optimizer"]
    baseline = optimizer.get("best_single_route")
    # Original Router02 single swaps can be identified independently of
    # the optimizer's baseline. Skip the split executor and failed attempts.
    executions = ranking["candidateExecutions"]
    selector = "0x8803dbee" if exact_out else "0x38ed1739"
    singles = {key: local_single_score(request, quote, row) for key, row in executions.items()
               if row.get("verification", {}).get("success") is True
               and row["transaction"]["data"].startswith(selector)}
    if baseline is None:
        require(not singles and comparison is None and committed is None, "missing evaluated single-route baseline")
        return None
    require(isinstance(comparison, dict) and sha256(committed), "missing shared comparison")
    plan = comparison["singlePlan"]
    plan_hash = plan["plan_hash"]
    require(plan_hash == digest({k: v for k, v in plan.items() if k != "plan_hash"})
            and plan_hash in executions and plan["snapshot"] == quote["snapshotRef"]
            and plan["economic_policy_hash"] == quote["economicPolicyHash"]
            and plan["context"] == dict(chain_key=request["chainKey"], caller=request["caller"],
                recipient=request["recipient"], sell_token=request["sellToken"], buy_token=request["buyToken"],
                slippage_bps=request["slippageBps"], deadline_ms=quote["validity"]["expiresAtMs"]),
            "single-route plan mismatch")
    allocation = plan["allocation"]
    route, = allocation["routes"]
    path = route if exact_out else route["path"]
    edges = path["edges"]
    retained_path_binding([edges])
    pools = [edge["pool_id"] for edge in edges]
    require(path["tokens"] == [request["sellToken"]] + [edge["to"] for edge in edges]
            and path["tokens"][-1] == request["buyToken"] and pools == baseline["pools"]
            and (quality.get("retainedAllocationPaths") is None or edges in quality["retainedAllocationPaths"]),
            "single-route path mismatch")
    execution = executions[plan_hash]
    spent, received, fee, score = singles.get(plan_hash) or local_single_score(request, quote, execution)
    if plan_hash in singles:
        pairs = [row["output"] for row in execution["outcome"]["observations"]
                 if row["phase"] == "getPair(address,address)"]
        require(pairs == ["0x" + "0"*24 + pool[2:] for pool in pools], "single-route pair order mismatch")
    require(route["amount_in"] == path["amount_in"] == str(spent)
            and route["amount_out"] == path["amount_out"] == str(received)
            and (allocation["required_input"] == str(spent) and allocation["target_output"] == str(received)
                 and allocation["input_budget"] == request["maxSellAmount"]
                 and atoms(allocation["unused_input_budget"]) + spent == atoms(request["maxSellAmount"])
                 and plan["min_buy_amount"] == str(received)
                 and spent <= atoms(plan["max_sell_amount"]) <= atoms(request["maxSellAmount"]) if exact_out
                 else allocation["sell_amount"] == str(spent) and allocation["gross_buy_amount"] == str(received)
                 and allocation["refund"] == "0" and atoms(plan["min_buy_amount"]) <= received)
            and baseline["cost_token_units"] == str(fee) and baseline["signed_objective_token_units"] == str(score)
            and score == (min if exact_out else max)([score] + [row[3] for row in singles.values()]),
            "wrong evaluated single-route baseline")
    # A local-only winner may not pass independent verification. Preserve
    # the signed difference for the actual selected transaction in that case.
    improvement = score - signed_objective(selected) if exact_out else signed_objective(selected) - score
    expected = dict(scope="EVALUATED_LOCAL_EVM_SINGLE_ROUTES", mode=quote["kind"],
                    quoteViewId=quote["quoteViewId"], requestHash=quote["requestHash"],
                    selectionHash=quote["executionSelectionHash"], token=request["sellToken" if exact_out else "buyToken"],
                    priceBookHash=choice["priceBookHash"], publicationRevision=choice["publicationRevision"],
                    singlePlanHash=plan_hash, singlePlan=plan, singleBindingHash=execution["bindingHash"],
                    singleExecutionHash=digest(execution), pools=pools,
                    input=str(spent), output=str(received), feeAtoms=str(fee), objectiveAtoms=str(score),
                    selectedObjectiveAtoms=selected, improvementAtoms=str(improvement))
    require(committed == digest(expected) and canonical(comparison) == canonical(dict(expected, comparisonHash=committed)),
            "invalid shared single-route comparison")
    return improvement


def quote_quality(request, quote, rule, observed_ms):
    exact_out = request.get("kind") == "EXACT_OUT"
    expected_kind = "EXACT_OUT" if exact_out else "EXACT_IN"
    require(quote["kind"] == expected_kind, "wrong quote direction")
    reference = quote["snapshotRef"]
    block = reference["block"]
    require(quote["chainKey"] == request["chainKey"] == block["chain_key"], "wrong quote chain")
    require(isinstance(block["hash"], str) and block["hash"], "missing block identity")
    require(isinstance(quote["quoteViewId"], str) and quote["quoteViewId"], "missing quote view")
    for name, obj in (("canonical_epoch", reference), ("writer_epoch", reference),
                      ("online_generation", reference), ("number_or_slot", block)):
        require(integer(obj[name]) >= rule.get("snapshot_floor", {}).get(name, 0), "snapshot below " + name)
    if "onlineGeneration" in quote:
        require(quote["onlineGeneration"] == reference["online_generation"], "generation mismatch")
    expiry = quote.get("validity", {}).get("expiresAtMs")
    if expiry is not None:
        require(integer(expiry) > observed_ms, "already expired quote")
    age = observed_ms - integer(block["timestamp_ms"])
    require(age >= -rule["clock_skew_ms"], "snapshot timestamp exceeds clock skew")
    require(age <= rule["max_snapshot_age_ms"], "snapshot exceeds the age limit")
    verification = quote["verification"]
    if request["verification"] == "VERIFIED":
        require(verification["level"] == "VERIFIED" and verification["success"] is True,
                "VERIFIED quote was downgraded")
    quality = quote["quality"]
    require(type(quality["budgetExhausted"]) is bool, "missing quality budget flag")
    gross = atoms(quote["grossBuyAmount"])
    routes = quote["routes"]
    require(isinstance(routes, list) and routes, "missing routes")
    ranking = quality.get("costRanking", {})
    shared = (quote.get("executionSelectionHash") is not None or quote.get("routeKind") is not None
              or ranking.get("executionSelection") is not None)
    search = None
    limits = quote.get("searchPolicyLimits", {})
    if (shared or "sharedSearch" in quality or (not quote.get("estimateOnly")
            and ("sharedV2BranchSearch" in limits or limits.get("policyVersion") in
                 ("quote-search-policy/194", *COMPARISON_POLICIES)))):
        search = audit_shared_search(quote)
    elif limits.get("policyVersion") in SHARED_V2_RETENTION_POLICIES:
        # Addressless estimates have candidate evidence but no shared search.
        audit_search_policy(quote)
    if not shared:
        require("sharedSingleRouteComparison" not in quality, "shared comparison on ordinary quote")
        require(sum(atoms(route["amount_out"]) for route in routes) == gross, "route outputs do not add up")
    if exact_out:
        spent = atoms(quote["requiredSellAmount"])
        target = atoms(request["buyAmount"])
        maximum = atoms(request["maxSellAmount"])
        require(atoms(quote["buyAmount"]) == target and gross >= target, "output target not met")
        if shared:
            require(gross == target and quote["inputBudget"] == str(maximum)
                    and quote["outputSurplus"] == "0" and not quote["intermediateSurplus"],
                    "shared exact output target mismatch")
        else:
            require(sum(atoms(route.get("target_output", route["amount_out"])) for route in routes) == target,
                    "route targets do not add up")
        require(spent + atoms(quote["unusedInputBudget"]) == maximum, "input budget does not balance")
    else:
        spent = atoms(quote["consumedIn"])
        request_input = atoms(request["sellAmount"])
        require(atoms(quote["sellAmount"]) == request_input == spent + atoms(quote["refund"]),
                "input amount does not balance")
    if not shared:
        require(sum(atoms(route["amount_in"]) for route in routes) == spent, "route inputs do not add up")
    priced = ranking.get("costAdjustmentApplied") is True
    baseline = quality.get("singleRouteBaseline")
    improvement = None
    baseline_basis = None
    fee_objective = None
    if shared:
        # The ordinary optimizer and its single-route baseline describe the
        # ordered basis, not the independently selected shared transaction.
        fee_objective = shared_selection(request, quote, spent, gross)
        improvement = shared_single_improvement(request, quote, fee_objective)
        if improvement is not None:
            baseline_basis = "shared-vs-evaluated-local-single"
    elif baseline and not priced:
        required = atoms(baseline["requiredSellAmount"])
        delivered = atoms(baseline["grossBuyAmount"])
        if exact_out:
            require(delivered >= target, "single-route baseline misses the output target")
            improvement = required - spent
        else:
            require(required == spent, "single-route baseline uses a different input")
            improvement = gross - delivered
        require(improvement >= 0, "quote is worse than its same-snapshot single-route baseline")
        baseline_basis = "raw"
    elif priced:
        optimizer = ranking["optimizer"]
        objective = "MINIMUM_INPUT_PLUS_CANDIDATE_COST" if exact_out else "MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST"
        require(optimizer["objective"] == objective, "wrong execution fee objective")
        fee = atoms(optimizer["selected_cost_token_units"])
        selected = signed_objective(optimizer["signed_objective_token_units"])
        disclosed = quote["costs"]["rankingObjective"]
        token = request["sellToken"] if exact_out else request["buyToken"]
        require(selected == (spent + fee if exact_out else gross - fee)
                and disclosed["token"] == token and atoms(disclosed["feeAtoms"]) == fee
                and signed_objective(disclosed["signedAmountAtoms"]) == selected
                and disclosed["chainFeeCompleteness"] == quote["costs"]["chainFeeCompleteness"],
                "quoted execution fee does not reconcile with the objective")
        fee_objective = str(selected)
        valued_baseline = optimizer.get("best_single_route")
        if valued_baseline is not None:
            single = signed_objective(valued_baseline["signed_objective_token_units"])
            improvement = single - selected if exact_out else selected - single
            require(improvement >= 0, "fee-ranked quote is worse than its evaluated single-route baseline")
            baseline_basis = "evaluated-execution-fee"
    net = quote.get("netSellAmountEstimate" if exact_out else "netBuyAmountEstimate")
    scope = scope_binding(quote)
    allocation_on_grid = False
    if scope is not None and not shared:
        parts = scope["retainedAllocationScope"]["gridParts"]
        total = target if exact_out else request_input
        boundaries = {total * index // parts for index in range(1, parts + 1)}
        cumulative = 0
        allocation_on_grid = True
        for route in routes:
            amount = route.get("target_output", route["amount_out"]) if exact_out else route["amount_in"]
            cumulative += atoms(amount)
            allocation_on_grid &= cumulative in boundaries
        allocation_on_grid &= cumulative == total
    retained_paths = quality.get("retainedAllocationPaths")
    if retained_paths is not None:
        require(scope is not None and retained_path_binding(retained_paths)
                == scope["retainedAllocationScope"]["pathOrderSha256"]
                and len(retained_paths) == scope["retainedAllocationScope"]["pathCount"],
                "quote retained paths do not match the allocation scope")
        if "retainedAllocationV2PoolStateSha256" in scope and not shared:
            admitted = {canonical(path) for path in retained_paths}
            selected = [canonical((route if exact_out else route["path"])["edges"]) for route in routes]
            require(len(admitted) == len(retained_paths) and len(set(selected)) == len(selected)
                    and all(path in admitted for path in selected)
                    and len(selected) <= scope["retainedAllocationScope"]["maxSplits"],
                    "selected V2 allocation violates the retained path scope")
            if not exact_out:
                require(spent == request_input, "selected V2 allocation does not consume the full input")
    return {"snapshotRef": reference, "quoteViewId": quote["quoteViewId"], "ageMs": max(0, age),
            "inputAtoms": str(spent), "outputAtoms": str(gross), "netAtoms": None if net is None else str(atoms(net)),
            "priced": priced, "executionFeeObjectiveAtoms": fee_objective,
            "scopeBinding": scope, "scopeSha256": None if scope is None else digest(scope),
            "retainedAllocationPaths": retained_paths,
            "allocationOnGrid": allocation_on_grid,
            "sharedSearch": search, "sharedRouteKind": quote.get("routeKind"),
            "sharedSteps": routes if shared else None,
            "sharedRetainedEdgeMembership": (None if not shared else
                "CHECKED" if retained_paths is not None else "UNAVAILABLE_PATHS_NOT_PUBLISHED"),
            "budgetExhausted": quality["budgetExhausted"],
            "singleRouteBaselineBasis": baseline_basis,
            "singleRouteImprovementAtoms": None if improvement is None else str(improvement)}


def shared_v2_oracle(case, sample):
    snapshot = case.get("v2OracleSnapshot")
    scope = sample.get("scopeBinding")
    if (not sample.get("sharedRouteKind") or not scope or not sample.get("retainedAllocationPaths")
            or "retainedAllocationV2PoolStateSha256" not in scope
            or snapshot is None or snapshot["reference"] != sample["snapshotRef"]):
        return None
    from v2_shared_quote_oracle import replay

    return replay(case["request"], sample, snapshot)


def oracle_gap(case, sample):
    if sample["scopeBinding"] is None or sample.get("sharedRouteKind"):
        return None
    if sample["scopeBinding"]["retainedAllocationScope"].get("deferredPathCount", 0):
        # A deferred path has no valid independent quote. Do not accept a
        # stale externally supplied oracle that treats it as fundable alone.
        return None
    anchor = sample["snapshotRef"]
    hits = [oracle for oracle in case.get("oracles", [])
            if oracle["requestSha256"] == digest(case["request"])
            and oracle["snapshotRef"] == anchor and oracle["scopeSha256"] == sample["scopeSha256"]]
    require(len(hits) <= 1, "duplicate independent oracle evidence")
    snapshot = case.get("v2OracleSnapshot")
    if hits:
        oracle = hits[0]
    elif snapshot is not None and snapshot["reference"] == anchor and not sample["priced"]:
        from v2_small_quote_oracle import prove

        grid = case.get("v2OracleGrid", False)
        if grid and not sample.get("allocationOnGrid", False):
            return None
        result = prove(case["request"], sample, snapshot, grid=grid)
        if result is None:
            # Deferred paths are deliberately excluded from the independent
            # oracle. They can only be validated by the ordered quote replay.
            return None
        oracle = {**result, "evidenceSha256": digest(result)}
    else:
        return None
    scope = sample["scopeBinding"]["retainedAllocationScope"]
    require(len(oracle["retainedPaths"]) == scope["pathCount"]
            and retained_path_binding(oracle["retainedPaths"]) == scope["pathOrderSha256"],
            "independent oracle retained paths do not match the quote")
    basis = oracle["basis"]
    exact_out = case["request"].get("kind") == "EXACT_OUT"
    if basis == "evaluated-execution-fee":
        if sample["executionFeeObjectiveAtoms"] is None:
            return None
        actual = signed_objective(sample["executionFeeObjectiveAtoms"])
        optimum = signed_objective(oracle["bestAtoms"])
    elif basis == "net" and sample["netAtoms"] is not None:
        actual = atoms(sample["netAtoms"])
        optimum = atoms(oracle["bestAtoms"])
    elif not sample["priced"] and (
            basis == "raw" or (basis == "raw-grid" and sample.get("allocationOnGrid", False))):
        actual = atoms(sample["inputAtoms" if exact_out else "outputAtoms"])
        optimum = atoms(oracle["bestAtoms"])
    else:
        return None
    gap = actual - optimum if exact_out else optimum - actual
    require(gap >= 0, "quote exceeds its asserted independent oracle bound")
    observation = {"gapAtoms": str(gap), "basis": basis, "observedAtoms": str(actual),
                   "bestAtoms": str(optimum), "evidenceSha256": oracle["evidenceSha256"]}
    if "snapshotSha256" in oracle:
        require(sha256(oracle["snapshotSha256"]), "invalid oracle snapshot digest")
        observation["snapshotSha256"] = oracle["snapshotSha256"]
    if "evaluations" in oracle:
        observation["evaluations"] = integer(oracle["evaluations"], 1)
    return observation


def sample_quote(base, token, case_id, case, rule, timeout, phase_start):
    started = time.monotonic()
    finished = None
    sample = {"case": case_id, "verification": case["request"]["verification"],
              "chain": case["request"]["chainKey"], "requestSha256": digest(case["request"])}
    try:
        status, quote = fetch_quote(base, token, case["request"], timeout)
        finished = time.monotonic()
        sample["status"] = status
        if status == 200:
            sample.update(quote_quality(case["request"], quote, rule, time.time_ns() // 1_000_000))
            sample["oracle"] = oracle_gap(case, sample)
            sample["sharedV2Oracle"] = shared_v2_oracle(case, sample)
            sample["outcome"] = "served"
        else:
            error = quote.get("error")
            sample["error"] = error if (isinstance(error, str) and 0 < len(error) <= 100
                and all(char in "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_" for char in error)
                and token not in error) else "INVALID_ERROR_CODE"
            sample["outcome"] = "rejected" if (status, sample["error"]) in EXPECTED_REJECTIONS else "failure"
    except (OSError, HTTPException, ValueError, KeyError, TypeError) as error:
        sample.update(outcome="failure", error=type(error).__name__)
        if isinstance(error, ValueError) and error.args and isinstance(error.args[0], str):
            sample["violation"] = error.args[0][:160]
    if finished is None:
        finished = time.monotonic()
    sample["latencyMs"] = round((finished - started) * 1000, 3)
    sample["elapsedMs"] = round((finished - phase_start) * 1000, 3)
    return sample


def cpu_seconds(value):
    day, sep, rest = value.partition("-")
    parts = (rest if sep else day).split(":")
    seconds = float(parts.pop())
    minutes = int(parts.pop()) if parts else 0
    hours = int(parts.pop()) if parts else 0
    require(not parts and math.isfinite(seconds), "invalid process CPU time")
    return (int(day) * 24 * 3600 if sep else 0) + hours * 3600 + minutes * 60 + seconds


def process_metrics(pids):
    result = subprocess.run(["ps", "-p", ",".join(str(pid) for pid in pids.values()),
                             "-o", "pid=,rss=,time=,stat=,lstart="],
                            capture_output=True, text=True, timeout=3, check=False,
                            env={**os.environ, "LC_ALL": "C"})
    require(result.returncode in (0, 1) and not result.stderr, "process metrics unavailable")
    observed = {}
    for line in result.stdout.splitlines():
        pid, rss, cpu, state, started = line.split(maxsplit=4)
        if not state.startswith("Z"):
            observed[int(pid)] = {"rssKiB": int(rss), "cpuSeconds": cpu_seconds(cpu), "started": started}
    return {name: observed.get(pid) for name, pid in pids.items()}


def snapshot_progress(served, previous):
    epochs = ("writer_epoch", "canonical_epoch", "online_generation")
    advances = regressions = 0
    first = last = None
    for sample in served:
        reference = sample["snapshotRef"]
        block = reference["block"]
        current = {**{epoch: reference[epoch] for epoch in epochs},
                   "height": block["number_or_slot"], "hash": block["hash"]}
        if first is None:
            first = current
        if previous is not None:
            stale = any(current[epoch] < previous[epoch] for epoch in epochs)
            if current["canonical_epoch"] == previous["canonical_epoch"]:
                stale |= current["height"] < previous["height"] or (
                    current["height"] == previous["height"] and current["hash"] != previous["hash"])
            if stale:
                regressions += 1
                continue
        if last is not None and current["height"] > last["height"]:
            advances += 1
        last = previous = current
    return {"advances": advances, "authorityRegressions": regressions,
            "firstObserved": first, "lastAccepted": previous}


def measure_case(samples, rule, previous_snapshot=None):
    served = [sample for sample in samples if sample["outcome"] == "served"]
    valid_rejections = [sample for sample in samples if sample["outcome"] == "rejected"]
    oracle = [sample["oracle"] for sample in served if sample["oracle"] is not None]
    shared = [sample["sharedV2Oracle"] for sample in served if sample.get("sharedV2Oracle")]
    branch_gaps = [gap_atoms(row["gap"]["gapAtoms"]) for row in shared if row["gap"] is not None]
    baseline_matches = sum(sample["singleRouteImprovementAtoms"] is not None for sample in served)
    shared_deltas = [int(sample["singleRouteImprovementAtoms"]) for sample in served
                     if sample.get("singleRouteBaselineBasis") == "shared-vs-evaluated-local-single"]
    latency = quantiles([sample["latencyMs"] for sample in samples])
    first_ready = min((sample["elapsedMs"] for sample in served), default=None)
    passed = (bool(samples) and len(served) + len(valid_rejections) == len(samples)
              and latency["p99"] <= rule["p99_ms"])
    if rule["availability"] == "withdrawn":
        passed &= all((sample.get("status"), sample.get("error")) in STATE_REJECTIONS for sample in samples)
    else:
        passed &= bool(served) and len(served) >= len(samples) * rule["min_success_ratio"]
        if rule["availability"] == "recover":
            passed &= first_ready is not None and first_ready <= rule["max_recovery_ms"]
    passed &= len(oracle) >= rule.get("min_oracle_matches", 0)
    passed &= len(shared) >= rule.get("min_shared_v2_replays", 0)
    passed &= len(branch_gaps) >= rule.get("min_shared_v2_matches", 0)
    if "max_shared_v2_gap_atoms" in rule:
        passed &= bool(branch_gaps) and max(branch_gaps) <= gap_atoms(rule["max_shared_v2_gap_atoms"])
    passed &= baseline_matches >= rule.get("min_baseline_matches", 0)
    max_gap = rule.get("max_oracle_gap_atoms")
    if max_gap is not None:
        passed &= bool(oracle) and max(gap_atoms(item["gapAtoms"]) for item in oracle) <= gap_atoms(max_gap)
    gaps = quantiles([gap_atoms(item["gapAtoms"]) for item in oracle])
    gaps_by_basis = {}
    for basis in sorted({item["basis"] for item in oracle}):
        values = [gap_atoms(item["gapAtoms"]) for item in oracle if item["basis"] == basis]
        gaps_by_basis[basis] = {
            "matches": len(values),
            "gapAtoms": {metric: str(value) for metric, value in quantiles(values).items()},
        }
    progress = snapshot_progress(served, previous_snapshot)
    passed &= progress["authorityRegressions"] == 0 and progress["advances"] >= rule.get("min_snapshot_advances", 0)
    return {"passed": passed, "requests": len(samples), "served": len(served), "refused": len(valid_rejections),
            "failures": len(samples) - len(served) - len(valid_rejections), "latencyMs": latency,
            "snapshotAgeMs": quantiles([sample["ageMs"] for sample in served]),
            "truncatedQuotes": sum(sample["budgetExhausted"] for sample in served),
            "singleRouteBaselineMatches": baseline_matches, "oracleMatches": len(oracle),
            "sharedV2Oracle": {
                "replays": len(shared), "matches": len(branch_gaps),
                "gapAtoms": {k: str(v) for k, v in quantiles(branch_gaps).items()} if branch_gaps else None,
            },
            "sharedVsEvaluatedLocalSingle": {
                "matches": len(shared_deltas), "worse": sum(delta < 0 for delta in shared_deltas),
                "improvementAtoms": {k: str(v) for k, v in quantiles(shared_deltas).items()} if shared_deltas else None,
            },
            "oracleGapAtoms": None if gaps is None else {metric: str(value) for metric, value in gaps.items()},
            "oracleGapByBasis": gaps_by_basis,
            "snapshotProgress": progress, "firstValidQuoteMs": first_ready}


def validate_plan(plan):
    integer(plan["workers"], 1, 64)
    integer(plan["request_timeout_ms"], 1, 60_000)
    require(1 <= len(plan["routers"]) <= 8, "router count out of bounds")
    require(1 <= len(plan["pids"]) <= 32, "process count out of bounds")
    require(2 <= len(plan["cases"]) <= 64, "case count out of bounds")
    require(1 <= len(plan["phases"]) <= 16, "phase count out of bounds")
    require(len(set(plan["pids"].values())) == len(plan["pids"]), "duplicate PID")
    for pid in plan["pids"].values():
        integer(pid, 1, 2**31 - 1)
    for address in plan["routers"].values():
        url = urllib.parse.urlsplit(address)
        require(url.scheme in {"http", "https"} and url.hostname and not url.username
                and not url.password and not url.query and not url.fragment, "invalid router URL")
    chains = set()
    for case in plan["cases"].values():
        request = case["request"]
        chain = request["chainKey"]
        require(isinstance(chain, str) and bool(chain), "missing chain")
        chains.add(chain)
        require(request["verification"] in {"FAST", "VERIFIED"}, "invalid verification mode")
        require(request["kind"] in {"EXACT_IN", "EXACT_OUT"}, "invalid quote kind")
        for oracle in case.get("oracles", []):
            require(oracle["basis"] in {"raw", "raw-grid", "net", "evaluated-execution-fee"}, "invalid oracle basis")
            for field in ("evidenceSha256", "requestSha256", "scopeSha256"):
                require(sha256(oracle[field]), "invalid oracle digest")
            if oracle["basis"] == "evaluated-execution-fee":
                signed_objective(oracle["bestAtoms"])
            else:
                atoms(oracle["bestAtoms"])
            retained_path_binding(oracle["retainedPaths"])
    require(len(chains) >= 2, "the window must exercise multiple chains")
    require(len({phase["name"] for phase in plan["phases"]}) == len(plan["phases"]), "duplicate phase")
    sample_limit = 0
    for phase in plan["phases"]:
        require(phase["router"] in plan["routers"], "unknown router")
        duration = integer(phase["duration_ms"], 1, 3_600_000)
        interval = integer(phase["interval_ms"], 10, duration)
        require(set(phase["rules"]) == set(plan["cases"]), "each phase needs rules for every case")
        phase_rounds = math.ceil(duration / interval)
        load = phase.get("load_per_round", {})
        require(isinstance(load, dict) and set(load) <= set(plan["cases"]), "unknown load case")
        extra_requests = sum(integer(count, 1, 64) for count in load.values())
        require(extra_requests <= 256, "round load limit exceeded")
        capacity_limits = phase.get("max_compute_capacity_rejections", {})
        require(isinstance(capacity_limits, dict) and set(capacity_limits) <= {"chain", "process"},
                "unknown quote compute capacity scope")
        for limit in capacity_limits.values():
            integer(limit)
        if "fault_process" in phase:
            require(phase["fault_process"] in plan["pids"], "unknown fault process")
            phase_rounds += math.ceil(integer(phase["fault_wait_ms"], 1, 3_600_000) / interval)
        sample_limit += phase_rounds * (len(plan["cases"]) + extra_requests)
        for name, limits in phase.get("resource_limits", {}).items():
            require(name in plan["pids"], "unknown resource process")
            integer(limits.get("min_samples", 1), 1)
            if "max_rss_kib" in limits:
                integer(limits["max_rss_kib"], 1)
            if "p99_cpu_percent" in limits:
                upper = limits["p99_cpu_percent"]
                require(type(upper) in (int, float) and math.isfinite(upper) and upper >= 0,
                        "invalid CPU limit")
        for rule in phase["rules"].values():
            require(rule["availability"] in {"serve", "withdrawn", "recover"}, "invalid availability rule")
            integer(rule["p99_ms"], 1)
            integer(rule["max_snapshot_age_ms"], 1)
            integer(rule["clock_skew_ms"])
            if rule["availability"] != "withdrawn":
                ratio = rule["min_success_ratio"]
                require(type(ratio) in (int, float) and 0 < ratio <= 1, "invalid minimum success ratio")
            if rule["availability"] == "recover":
                integer(rule["max_recovery_ms"], 1)
            for field in ("min_oracle_matches", "min_baseline_matches", "min_snapshot_advances",
                          "min_shared_v2_replays", "min_shared_v2_matches"):
                integer(rule.get(field, 0))
            if rule["availability"] == "withdrawn":
                require(rule.get("min_snapshot_advances", 0) == 0, "withdrawn case cannot require snapshot advances")
            for field in ("max_oracle_gap_atoms", "max_shared_v2_gap_atoms"):
                if field in rule:
                    gap_atoms(rule[field])
            for key, floor in rule.get("snapshot_floor", {}).items():
                require(key in {"canonical_epoch", "writer_epoch", "online_generation", "number_or_slot"},
                        "invalid snapshot floor")
                integer(floor)
    require(sample_limit <= 100_000, "sample limit exceeded")


def load_oracle_pins(plan, directory):
    remaining_bytes = 32 << 20
    for case in plan["cases"].values():
        observations = []
        require(len(case.get("oracles", [])) <= 1024, "oracle pin limit exceeded")
        for pin in case.get("oracles", []):
            path = directory / pin["evidenceFile"]
            with path.open("rb") as stream:
                raw = stream.read(RESPONSE_BYTES + 1)
            require(len(raw) <= min(RESPONSE_BYTES, remaining_bytes), "oracle evidence exceeded the byte limit")
            remaining_bytes -= len(raw)
            actual_hash = hashlib.sha256(raw).hexdigest()
            require(actual_hash == pin["evidenceSha256"], "oracle evidence digest mismatch")
            observation = json.loads(raw)
            require(isinstance(observation, dict), "invalid oracle evidence object")
            observations.append({**observation, "evidenceSha256": actual_hash})
        case["oracles"] = observations
        pin = case.pop("v2_oracle_snapshot", None)
        if pin is not None:
            path = directory / pin["evidenceFile"]
            with path.open("rb") as stream:
                raw = stream.read(RESPONSE_BYTES + 1)
            require(len(raw) <= min(RESPONSE_BYTES, remaining_bytes), "oracle snapshot exceeded the byte limit")
            remaining_bytes -= len(raw)
            require(hashlib.sha256(raw).hexdigest() == pin["evidenceSha256"], "oracle snapshot digest mismatch")
            snapshot = json.loads(raw)
            require(isinstance(snapshot, dict) and isinstance(snapshot.get("reference"), dict)
                    and isinstance(snapshot.get("pools"), list), "invalid oracle snapshot")
            case["v2OracleSnapshot"] = snapshot
            case["v2OracleGrid"] = pin.get("grid", False)
            require(type(case["v2OracleGrid"]) is bool, "invalid oracle grid mode")


def observe_fault(process, pids, observed_identities, measured):
    require(process in observed_identities, "fault process was never observed running: " + process)
    observation = measured[process]
    if observation is None or observation["started"] != observed_identities[process]:
        return {"process": process, "pid": pids[process],
                "originalStart": observed_identities[process], "observedAtMs": time.time_ns() // 1_000_000}
    return None


def run_window(plan, token, samples_path):
    validate_plan(plan)
    phases = []
    identities = {}
    previous_metrics = {}
    previous_snapshots = {}
    timeout = plan["request_timeout_ms"] / 1000
    with samples_path.open("x") as stream, ThreadPoolExecutor(max_workers=plan["workers"]) as workers:
        for phase in plan["phases"]:
            print(json.dumps({"phase": phase["name"], "faultProcess": phase.get("fault_process")}), flush=True)
            waiting_for = phase.get("fault_process")
            if waiting_for is not None:
                require(waiting_for in identities, "fault process was never observed running: " + waiting_for)
            fault = None
            base = plan["routers"][phase["router"]]
            capacity_before = quote_capacity_counters(base, token, timeout)
            started = time.monotonic()
            scored_from = started
            duration = phase["duration_ms"] / 1000
            end = started + (phase["fault_wait_ms"] / 1000 if waiting_for is not None else duration)
            interval = phase["interval_ms"] / 1000
            samples = {case_id: [] for case_id in plan["cases"]}
            load_samples = {case_id: [] for case_id in phase.get("load_per_round", {})}
            resources = {process: [] for process in plan["pids"]}
            while time.monotonic() < end:
                round_start = time.monotonic()
                measured = process_metrics(plan["pids"])
                resource_time = time.monotonic()
                if waiting_for is not None:
                    fault = observe_fault(waiting_for, plan["pids"], identities, measured)
                    if fault is not None:
                        waiting_for = None
                        scored_from = time.monotonic()
                        end = scored_from + duration
                scored = waiting_for is None
                futures = [workers.submit(sample_quote, base, token, case_id, case,
                            phase["rules"][case_id], timeout, scored_from)
                           for case_id, case in plan["cases"].items()]
                load_futures = [
                    workers.submit(sample_quote, base, token, case_id, plan["cases"][case_id],
                                   phase["rules"][case_id], timeout, scored_from)
                    for case_id, count in phase.get("load_per_round", {}).items()
                    for _ in range(count)
                ]
                for name, resource in measured.items():
                    if resource is not None:
                        identity = identities.setdefault(name, resource["started"])
                        same_process = resource["started"] == identity
                        earlier = previous_metrics.get(name)
                        if same_process and earlier is not None and resource_time > earlier[0]:
                            used = resource["cpuSeconds"] - earlier[1]
                            require(used >= 0, "process CPU counter went backwards")
                            resource["cpuPercent"] = round(100 * used / (resource_time - earlier[0]), 3)
                        if same_process:
                            previous_metrics[name] = (resource_time, resource["cpuSeconds"])
                        if scored and same_process:
                            resources[name].append(resource)
                stream.write(json.dumps({"phase": phase["name"], "scored": scored, "processes": measured,
                    "elapsedMs": round((time.monotonic() - started) * 1000, 3)}) + "\n")
                for future in futures:
                    sample = future.result()
                    if scored:
                        samples[sample["case"]].append(sample)
                    stream.write(json.dumps({"phase": phase["name"], "scored": scored, "quote": sample}) + "\n")
                for future in load_futures:
                    sample = future.result()
                    if scored:
                        load_samples[sample["case"]].append(sample)
                    stream.write(json.dumps({"phase": phase["name"], "scored": False,
                                             "load": True, "quote": sample}) + "\n")
                stream.flush()
                time.sleep(max(0, min(round_start + interval, end) - time.monotonic()))
            elapsed_ms = round((time.monotonic() - started) * 1000, 3)
            capacity_after = quote_capacity_counters(base, token, timeout)
            capacity_delta = None
            if capacity_before is not None and capacity_after is not None and all(
                    capacity_after[scope] >= value for scope, value in capacity_before.items()):
                capacity_delta = {scope: capacity_after[scope] - value
                                  for scope, value in capacity_before.items()}
            capacity_limits = phase.get("max_compute_capacity_rejections", {})
            capacity_passed = not capacity_limits or (
                capacity_delta is not None and all(capacity_delta[scope] <= limit
                                                   for scope, limit in capacity_limits.items()))
            cases = {case_id: measure_case(items, phase["rules"][case_id], previous_snapshots.get(case_id))
                     for case_id, items in samples.items()}
            load_summary = {
                case_id: {"requests": len(items),
                          "outcomes": {outcome: sum(item["outcome"] == outcome for item in items)
                                       for outcome in ("served", "rejected", "failure")},
                          "latencyMs": quantiles([item["latencyMs"] for item in items])}
                for case_id, items in load_samples.items()
            }
            previous_snapshots = {case_id: case["snapshotProgress"]["lastAccepted"] for case_id, case in cases.items()}
            resource_summary = {name: {"samples": len(items),
                    "rssKiB": quantiles([item["rssKiB"] for item in items]),
                    "cpuPercent": quantiles([item["cpuPercent"] for item in items if "cpuPercent" in item])}
                for name, items in resources.items()}
            for name, limits in phase.get("resource_limits", {}).items():
                result = resource_summary[name]
                within_limits = result["samples"] >= limits.get("min_samples", 1)
                if "max_rss_kib" in limits:
                    within_limits &= result["rssKiB"] is not None and result["rssKiB"]["max"] <= limits["max_rss_kib"]
                if "p99_cpu_percent" in limits:
                    within_limits &= result["cpuPercent"] is not None and result["cpuPercent"]["p99"] <= limits["p99_cpu_percent"]
                result["passed"] = within_limits
            phases.append({"name": phase["name"], "router": phase["router"], "faultObservation": fault,
                "elapsedMs": elapsed_ms,
                "quoteComputeCapacityRejected": capacity_delta,
                "quoteComputeCapacityPassed": capacity_passed,
                "passed": waiting_for is None and all(case["passed"] for case in cases.values())
                    and capacity_passed and any(resources.values())
                    and all(result.get("passed", True) for result in resource_summary.values()),
                "cases": cases, "load": load_summary, "resources": resource_summary})
    return {"schemaVersion": 1, "planSha256": digest(plan), "scope": "OBSERVED_QUOTE_AND_PROCESS_WINDOWS",
            "productionReady": False, "passed": all(phase["passed"] for phase in phases), "phases": phases}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plan", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--token-env", default="XONE_API_TOKEN")
    args = parser.parse_args()
    with args.plan.open("rb") as stream:
        raw_plan = stream.read(RESPONSE_BYTES + 1)
    require(len(raw_plan) <= RESPONSE_BYTES, "plan exceeded the byte limit")
    plan = json.loads(raw_plan)
    token = os.environ.get(args.token_env)
    if not token or len(token) > 4096 or not all(33 <= ord(char) <= 126 for char in token):
        parser.error("the API token must be supplied through " + args.token_env)
    args.output.mkdir(parents=True, exist_ok=True)
    destination = args.output / "joint-quote-report.json"
    require(not destination.exists(), "joint quote report already exists")
    samples_path = args.output / "joint-quote-samples.ndjson"
    try:
        load_oracle_pins(plan, args.plan.parent)
        report = run_window(plan, token, samples_path)
    except (ValueError, OSError, TypeError, KeyError, subprocess.SubprocessError) as error:
        report = {"schemaVersion": 1, "planSha256": digest(plan), "passed": False,
                  "productionReady": False, "failure": str(error)[:200]}
    report["inputPlanSha256"] = hashlib.sha256(raw_plan).hexdigest()
    report["toolSha256"] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    if samples_path.exists():
        with samples_path.open("rb") as stream:
            report["samplesSha256"] = hashlib.file_digest(stream, "sha256").hexdigest()
    with destination.open("x") as stream:
        json.dump(report, stream, indent=2, allow_nan=False)
        stream.write("\n")
    print(json.dumps({"report": str(destination), "passed": report["passed"]}), flush=True)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
