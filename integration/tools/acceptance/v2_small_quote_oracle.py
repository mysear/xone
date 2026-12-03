#!/usr/bin/env python3
"""Exhaust independent integer allocations for a pinned standard V2 quote sample."""

import argparse
import json
from pathlib import Path

from joint_quote_window import RESPONSE_BYTES, atoms, digest, integer, require, retained_path_binding


PROFILES = {"uniswap-v2", "pancake-v2", "sushiswap-v2"}
MAX_RESERVE = (1 << 112) - 1
MAX_EVALUATIONS = 200_000


def read_object(path):
    with path.open("rb") as stream:
        raw = stream.read(RESPONSE_BYTES + 1)
    require(len(raw) <= RESPONSE_BYTES, "oracle input exceeded its byte budget")
    result = json.loads(raw)
    require(isinstance(result, dict), "oracle input must be an object")
    return result


def v2_output(amount, reserve_in, reserve_out, fee, denominator):
    effective = amount * (denominator - fee)
    numerator = effective * reserve_out
    divisor = reserve_in * denominator + effective
    if max(effective, numerator, divisor).bit_length() > 256:
        return None
    return numerator // divisor


def v2_input(target, reserve_in, reserve_out, fee, denominator, strict):
    if target >= reserve_out:
        return None
    # Search the invariant directly. Pancake Router02 requires a strictly
    # larger input when the inverse is an exact rational division.
    left, right = 1, MAX_RESERVE - reserve_in
    threshold = reserve_in * denominator * target
    multiplier = (denominator - fee) * (reserve_out - target)
    if right * multiplier < threshold or (strict and right * multiplier == threshold):
        return None
    while left <= right:
        middle = (left + right) // 2
        delta = middle * multiplier - threshold
        if delta > 0 or (delta == 0 and not strict):
            right = middle - 1
        else:
            left = middle + 1
    return left if left <= MAX_RESERVE - reserve_in else None


def validate_paths(request, paths, pools):
    for path in paths:
        token = request["sellToken"]
        used = set()
        for edge in path:
            pool_id = edge["pool_id"]
            pool = pools[pool_id]
            require(pool_id not in used and pool["chain_key"] == request["chainKey"]
                    and pool["token_behavior"] == "standard" and pool["protocol"] in PROFILES
                    and edge["protocol"] == pool["protocol"] and not edge.get("orca_two_hop"),
                    "oracle path is outside the standard V2 scope")
            token_in, token_out = (pool["token0"], pool["token1"]) if edge["zero_for_one"] else (
                pool["token1"], pool["token0"])
            require(token == token_in == edge.get("from_token", token) and edge["to"] == token_out,
                    "oracle path has discontinuous token flow")
            token = token_out
            used.add(pool_id)
        require(token == request["buyToken"], "oracle path has a different output token")


def apply_path(path, amount, state, fees, exact_out):
    next_state = state.copy()
    for edge in reversed(path) if exact_out else path:
        pool_id = edge["pool_id"]
        zero = edge["zero_for_one"]
        reserve0, reserve1 = state[pool_id]
        reserve_in, reserve_out = (reserve0, reserve1) if zero else (reserve1, reserve0)
        fee, denominator, strict = fees[pool_id]
        if exact_out:
            output = amount
            input_ = v2_input(output, reserve_in, reserve_out, fee, denominator, strict)
        else:
            input_ = amount
            output = v2_output(input_, reserve_in, reserve_out, fee, denominator)
        if input_ is None or reserve_in + input_ > MAX_RESERVE or not output:
            return None
        updated = (reserve_in + input_, reserve_out - output)
        next_state[pool_id] = updated if zero else updated[::-1]
        amount = input_ if exact_out else output
    return amount, next_state


def prove(request, sample, snapshot, *, grid=False):
    scope = sample["scopeBinding"]
    retained = scope["retainedAllocationScope"]
    paths = sample["retainedAllocationPaths"]
    require(sample["snapshotRef"] == snapshot["reference"]
            and sample["requestSha256"] == digest(request)
            and snapshot["reference"]["block"]["chain_key"] == request["chainKey"]
            and sample["scopeSha256"] == digest(scope)
            and retained_path_binding(paths) == retained["pathOrderSha256"]
            and len(paths) == retained["pathCount"] <= 8,
            "oracle inputs are not pinned to the same request scope and snapshot")
    pools = {pool["pool_id"]: pool for pool in snapshot["pools"]}
    require(len(pools) == len(snapshot["pools"]), "duplicate oracle pool")
    validate_paths(request, paths, pools)
    pool_ids = sorted({edge["pool_id"] for path in paths for edge in path})
    fields = ("pool_id", "chain_key", "protocol", "token0", "token1", "reserve0", "reserve1",
              "fee_numerator", "fee_denominator", "adapter_version", "token_behavior")
    rows = [[pools[pool_id][field] for field in fields] for pool_id in pool_ids]
    require(digest(["xone-retained-v2-pool-state/1", rows])
            == scope.get("retainedAllocationV2PoolStateSha256"),
            "oracle reserves or fees differ from the quote's pinned pool state")
    state, fees = {}, {}
    for pool_id in pool_ids:
        pool = pools[pool_id]
        state[pool_id] = tuple(atoms(pool[key]) for key in ("reserve0", "reserve1"))
        require(all(0 < reserve <= MAX_RESERVE for reserve in state[pool_id]), "invalid V2 reserves")
        denominator = integer(pool["fee_denominator"], 1)
        fees[pool_id] = (integer(pool["fee_numerator"], 0, denominator - 1),
                         denominator, pool["protocol"] == "pancake-v2")
    require(request["kind"] in ("EXACT_IN", "EXACT_OUT"), "unknown quote mode")
    exact_out = request["kind"] == "EXACT_OUT"
    total = atoms(request["buyAmount" if exact_out else "sellAmount"])
    max_input = atoms(request["maxSellAmount"]) if exact_out else None
    require(exact_out or atoms(sample["inputAtoms"]) == total,
            "raw ExactIn oracle requires a quote for the full input")
    splits = integer(retained["maxSplits"], 1, len(paths))
    require(total > 0 and (grid or splits == 1 or total <= 32), "oracle multi-route atomic amount limit exceeded")
    parts = integer(retained["gridParts"], 1, min(100, total))
    boundaries = tuple(total * index // parts for index in range(1, parts + 1)) if grid else ()
    best = None
    best_allocation = ()
    evaluations = 0

    def search(remaining, available, slots, reserves, objective, allocation):
        nonlocal best, best_allocation, evaluations
        if remaining == 0:
            if best is None or (objective < best if exact_out else objective > best):
                best = objective
                best_allocation = allocation
            return
        if slots == 0:
            return
        for index in available:
            next_paths = tuple(other for other in available if other != index)
            can_split = slots > 1 and bool(next_paths)
            if can_split and grid:
                consumed = total - remaining
                amounts = (boundary - consumed for boundary in boundaries if boundary > consumed)
            else:
                amounts = range(1, remaining + 1) if can_split else (remaining,)
            for amount in amounts:
                evaluations += 1
                require(evaluations <= MAX_EVALUATIONS, "oracle evaluation limit exceeded")
                result = apply_path(paths[index], amount, reserves, fees, exact_out)
                if result is None:
                    continue
                value, next_reserves = result
                candidate = objective + value
                if max_input is None or candidate <= max_input:
                    search(remaining - amount, next_paths, slots - 1, next_reserves, candidate,
                           (*allocation, (index, amount)))

    search(total, tuple(range(len(paths))), splits, state, 0, ())
    require(best is not None, "no complete allocation in the pinned V2 oracle scope")
    return {"basis": "raw-grid" if grid else "raw", "bestAtoms": str(best), "requestSha256": digest(request),
            "snapshotRef": snapshot["reference"], "scopeSha256": sample["scopeSha256"],
            "snapshotSha256": digest(snapshot), "retainedPaths": paths, "evaluations": evaluations,
            "bestAllocation": [{"pathIndex": index, "allocatedAtoms": str(amount)}
                               for index, amount in best_allocation]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("request", "sample", "snapshot", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--grid", action="store_true", help="exhaust the advertised cumulative integer grid")
    args = parser.parse_args()
    sample = read_object(args.sample)
    result = prove(read_object(args.request), sample.get("quote", sample), read_object(args.snapshot), grid=args.grid)
    with args.output.open("x") as stream:
        json.dump(result, stream, indent=2)
        stream.write("\n")


if __name__ == "__main__":
    main()
