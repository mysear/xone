#!/usr/bin/env python3
"""Exhaust independent integer allocations for a pinned standard V2 quote sample."""

import argparse
import json
from pathlib import Path
import re

from joint_quote_window import RESPONSE_BYTES, atoms, digest, integer, require, retained_path_binding


PROFILES = {"uniswap-v2", "uniswap-v2-complete", "pancake-v2", "sushiswap-v2"}
UNISWAP_FACTORY_CODE = "3abc53f12a9cb8ae37ebfada9efc261c1ab4c2759d161e341a49bf67df3f8321"
UNISWAP_PAIR_CODE = "8b5db55fa9ab3b9527508d4abe0b39eb588bf310270c8e04b3f38214e8ba63b4"
MAX_RESERVE = (1 << 112) - 1
MAX_EVALUATIONS = 200_000
PANCAKE_FACTORY = "0xca143ce32fe78f1f7019d7d551a6402fc5350c73"
PANCAKE_FACTORY_CODE = "74aa65f879c1865d63680e869d990a43a151431b52836929dd0d166e4f056f7f"
PANCAKE_PAIR_CODE = "ab89a0244c7e5a86aa8e1673b4c5b825db93bc406c7934e923ebb0a7c4548ac7"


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


def v2_input(target, reserve_in, reserve_out, fee, denominator, strict, balance_in):
    if target >= reserve_out:
        return None
    # Search the invariant directly. Complete pairs and Pancake require a strictly
    # larger input when the inverse is an exact rational division.
    left, right = 1, MAX_RESERVE - balance_in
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
    return left if left <= MAX_RESERVE - balance_in else None


def complete_balances(pool, block):
    pair = pool["v2"]
    swap = pair["swap"]
    addresses = (pool["pool_id"], pool["token0"], pool["token1"], pair["factory"])
    if pool["protocol"] == "uniswap-v2-complete":
        require(re.fullmatch(r"evm:[1-9][0-9]*", pool["chain_key"])
                and pool["adapter_version"] == "uniswap-v2/core-1.0.1-full-swap-1"
                and (pool["fee_numerator"], pool["fee_denominator"]) == (3, 1000)
                and pair["code_sha256"] == UNISWAP_PAIR_CODE
                and swap["factory_code_sha256"] == UNISWAP_FACTORY_CODE,
                "invalid complete Uniswap V2 pair")
    else:
        require(pool["protocol"] == "pancake-v2" and pool["chain_key"] == "evm:56"
                and pool["adapter_version"] == "pancake-v2/core-1"
                and (pool["fee_numerator"], pool["fee_denominator"]) == (25, 10000)
                and pair["factory"] == PANCAKE_FACTORY and pair["code_sha256"] == PANCAKE_PAIR_CODE
                and swap["factory_code_sha256"] == PANCAKE_FACTORY_CODE,
                "invalid complete Pancake V2 pair")
    require(len(set(addresses)) == 4 and pool["token0"] < pool["token1"]
            and all(re.fullmatch("0x[0-9a-f]{40}", a) and int(a, 16) for a in addresses)
            and swap["unlocked"] is True, "invalid complete V2 pair")
    require(integer(swap["bank_block_number"]) == integer(block["number_or_slot"])
            and swap["bank_block_hash"] == block["hash"]
            and re.fullmatch("0x[0-9a-f]{64}", block["hash"]) and int(block["hash"], 16)
            and integer(swap["bank_unix_timestamp"]) * 1000 == integer(block["timestamp_ms"]),
            "V2 swap state belongs to a different block")
    integer(swap["block_timestamp_last"], 0, 2**32 - 1)
    for key in ("price0_cumulative_last", "price1_cumulative_last"):
        atoms(swap[key])
    return atoms(swap["raw_balance0"]), atoms(swap["raw_balance1"])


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
        reserves, balances = state[pool_id]
        reserve_in, reserve_out = reserves if zero else reserves[::-1]
        balance_in, balance_out = balances if zero else balances[::-1]
        fee, denominator, strict = fees[pool_id]
        if exact_out:
            output = amount
            input_ = v2_input(output, reserve_in, reserve_out, fee, denominator, strict, balance_in)
        else:
            input_ = amount
            output = v2_output(input_, reserve_in, reserve_out, fee, denominator)
        if input_ is None or not output:
            return None
        # Router prices from stored reserves. Pair settles against actual token
        # balances, including donations on either side, then synchronizes both.
        after_in, after_out = balance_in + input_, balance_out - output
        if not (0 < after_in <= MAX_RESERVE and 0 < after_out <= MAX_RESERVE):
            return None
        incoming_in = max(0, after_in - reserve_in)
        incoming_out = max(0, balance_out - reserve_out)
        adjusted_in = after_in * denominator - incoming_in * fee
        adjusted_out = after_out * denominator - incoming_out * fee
        if (not (incoming_in or incoming_out)
                or adjusted_in * adjusted_out < reserve_in * reserve_out * denominator**2):
            return None
        updated = (after_in, after_out) if zero else (after_out, after_in)
        next_state[pool_id] = (updated, updated)
        amount = input_ if exact_out else output
    return amount, next_state


def pinned_state(request, sample, snapshot, *, max_paths):
    scope = sample["scopeBinding"]
    retained = scope["retainedAllocationScope"]
    paths = sample["retainedAllocationPaths"]
    require(sample["snapshotRef"] == snapshot["reference"]
            and sample["requestSha256"] == digest(request)
            and snapshot["reference"]["block"]["chain_key"] == request["chainKey"]
            and sample["scopeSha256"] == digest(scope)
            and retained_path_binding(paths) == retained["pathOrderSha256"]
            and len(paths) == retained["pathCount"] <= max_paths,
            "oracle inputs are not pinned to the same request scope and snapshot")
    pools = {pool["pool_id"]: pool for pool in snapshot["pools"]}
    require(len(pools) == len(snapshot["pools"]), "duplicate oracle pool")
    validate_paths(request, paths, pools)
    pool_ids = sorted({edge["pool_id"] for path in paths for edge in path})
    fields = ("pool_id", "chain_key", "protocol", "token0", "token1", "reserve0", "reserve1",
              "fee_numerator", "fee_denominator", "adapter_version", "token_behavior")
    selected = [pools[pool_id] for pool_id in pool_ids]
    complete = []
    for pool in selected:
        pair = pool.get("v2")
        require(pair is None or isinstance(pair, dict), "invalid V2 pair state")
        swap = pair.get("swap") if pair else None
        if pool["protocol"] == "uniswap-v2-complete" or swap is not None:
            require(isinstance(swap, dict), "invalid V2 swap state")
            complete.append(pool)
    # Match objective_bounds.rs: one complete pair commits every
    # retained pool in full. Never retry a failed /2 digest with reserve rows.
    version = 2 if complete else 1
    rows = selected if complete else [[pool[field] for field in fields] for pool in selected]
    require(digest([f"xone-retained-v2-pool-state/{version}", rows])
            == scope.get("retainedAllocationV2PoolStateSha256"),
            "oracle reserves or fees differ from the quote's pinned pool state")
    raw = {pool["pool_id"]: complete_balances(pool, snapshot["reference"]["block"])
           for pool in complete}
    state, fees = {}, {}
    for pool_id in pool_ids:
        pool = pools[pool_id]
        reserves = tuple(atoms(pool[key]) for key in ("reserve0", "reserve1"))
        require(all(0 < reserve <= MAX_RESERVE for reserve in reserves), "invalid V2 reserves")
        state[pool_id] = (reserves, raw.get(pool_id, reserves))
        denominator = integer(pool["fee_denominator"], 1)
        fees[pool_id] = (integer(pool["fee_numerator"], 0, denominator - 1),
                         denominator, pool["protocol"] in ("pancake-v2", "uniswap-v2-complete"))
    require(request["kind"] in ("EXACT_IN", "EXACT_OUT"), "unknown quote mode")
    return state, fees


def prove(request, sample, snapshot, *, grid=False):
    retained = sample["scopeBinding"]["retainedAllocationScope"]
    deferred = retained.get("deferredPathCount", 0)
    if "deferredPathCount" in retained:
        require(type(deferred) is int and 0 < deferred < retained["pathCount"],
                "invalid deferred path count")
    if deferred:
        # Deferred paths are executable only after an ordered predecessor has
        # changed shared-pool state. Treating them as independent legs would
        # make this oracle prove a false optimum.
        return None
    state, fees = pinned_state(request, sample, snapshot, max_paths=8)
    paths = sample["retainedAllocationPaths"]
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
