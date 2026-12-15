"""Replay V2 shared executions and exhaust positive splits on a fixed fan-in or fan-out."""

from functools import lru_cache
from itertools import combinations
from math import comb

from joint_quote_window import atoms, digest, require, shared_settlement
from v2_small_quote_oracle import apply_path, pinned_state


MAX_BRANCH_ATOMS = 128
MAX_COMPOSITIONS = 10_000
MAX_TRIPLE_OUTPUT_ATOMS = 512
MAX_TRIPLE_OUTPUT_COMPOSITIONS = 130_305


def branch_gap(sample, state, fees, exact_out):
    """Keep every winning branch active. This is not a bound over retained routes."""
    kind, steps = sample["sharedRouteKind"], sample["sharedSteps"]
    if sample["priced"] or kind not in ("SHARED_PREFIX", "SHARED_SUFFIX"):
        return None
    prefix = kind == "SHARED_PREFIX"
    common, branches = (steps[0], steps[1:]) if prefix else (steps[-1], steps[:-1])
    count = len(branches)
    paths = sample["retainedAllocationPaths"]
    if not 2 <= count <= min(8, sample["scopeBinding"]["retainedAllocationScope"]["maxSplits"]):
        return None
    # Only disjoint steps can be priced independently or moved past one
    # another when solving backwards. Other schedules still get a full replay.
    ids = [edge["pool_id"] for step in steps for edge in step["edges"]]
    if len(ids) != len(set(ids)):
        return None
    for branch in branches:
        pair = (common, branch) if prefix else (branch, common)
        if pair[0]["edges"] + pair[1]["edges"] not in paths:
            return None
    total = sum(atoms(branch["amountOut" if exact_out else "amountIn"]) for branch in branches)
    max_atoms, max_compositions = MAX_BRANCH_ATOMS, MAX_COMPOSITIONS
    if exact_out and count == 3:
        max_atoms, max_compositions = MAX_TRIPLE_OUTPUT_ATOMS, MAX_TRIPLE_OUTPUT_COMPOSITIONS
    if total > max_atoms or comb(total - 1, count - 1) > max_compositions:
        return None

    def price(step, units):
        result = apply_path(step["edges"], units, state, fees, exact_out)
        return result[0] if result else None

    # At least one atom must remain for each other branch. Price each
    # reachable amount once even when scanning all 130,305 triples.
    prices = [[None] + [price(branch, n) for n in range(1, total - count + 2)] for branch in branches]

    @lru_cache(maxsize=512)
    def common_price(units):
        return price(common, units)

    observed = atoms(sample["inputAtoms" if exact_out else "outputAtoms"])
    best, evaluations = None, 0
    for cuts in combinations(range(1, total), count - 1):
        evaluations += 1
        values = [prices[i][end - start] for i, (start, end) in
                  enumerate(zip((0, *cuts), (*cuts, total)))]
        if None in values:
            continue
        value = sum(values)
        # Prefix ExactIn and suffix ExactOut have a fixed common leg. For
        # the other modes a new split changes the common leg's amount.
        if prefix == exact_out:
            value = common_price(value)
            if value is None:
                continue
        if best is None or (value < best if exact_out else value > best):
            best = value
    require(best is not None, "no valid allocation for the selected shared branches")
    gap = observed - best if exact_out else best - observed
    require(gap >= 0, "shared quote beats its fixed-branch oracle")
    return dict(basis="raw-fixed-shared-branches", gapAtoms=str(gap), observedAtoms=str(observed),
                bestAtoms=str(best), evaluations=evaluations)


def replay(request, sample, snapshot):
    state, fees = pinned_state(request, sample, snapshot, max_paths=16)
    steps, kind = sample["sharedSteps"], sample["sharedRouteKind"]
    require(kind in ("SHARED_PREFIX", "SHARED_SUFFIX", "SHARED_DAG") and steps,
            "invalid V2 shared execution")
    exact_out = request["kind"] == "EXACT_OUT"
    spent, gross = shared_settlement(request, steps, sample["retainedAllocationPaths"], kind)
    require(spent == atoms(sample["inputAtoms"]) and gross == atoms(sample["outputAtoms"]),
            "shared execution totals differ from the quote")
    if exact_out:
        require(gross == atoms(request["buyAmount"]) and spent <= atoms(request["maxSellAmount"]),
                "shared execution violates the output target or budget")
    else:
        require(spent == atoms(request["sellAmount"]), "shared execution did not consume the full input")
    current = state
    hops = 0
    for step in steps:
        edges = step["edges"]
        require(len({edge["pool_id"] for edge in edges}) == len(edges),
                "repeated pool inside one shared step")
        hops += len(edges)
        debit, credit = atoms(step["amountIn"]), atoms(step["amountOut"])
        result = apply_path(edges, credit if exact_out else debit, current, fees, exact_out)
        require(result is not None and result[0] == (debit if exact_out else credit),
                "shared V2 step disagrees with independent reserve replay")
        current = result[1]
    return dict(snapshotSha256=digest(snapshot), stepsSha256=digest(steps),
                replayedSteps=len(steps), replayedHops=hops,
                gap=branch_gap(sample, state, fees, exact_out))
