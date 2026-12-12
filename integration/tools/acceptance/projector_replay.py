#!/usr/bin/env python3
"""Offline HTTP/evidence captures and projector regression matrix. No RPC or signing."""

import argparse
import copy
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[3]
ROUTER = ROOT / "dex-router"
# Projector, retained contract fixture, case, pool ledger.
CASES = (
    ("exact-out", "v2-exact-out", 0, "v2"),
    ("lfj", "lfj-v21-state", 42, "lfj"),
    ("lfj-exact-out", "lfj-exact-out", 1, "lfj"),
    ("slipstream", "slipstream-context-state", 1, "slipstream_context"),
    ("slipstream-exact-out", "slipstream-exact-out", 1, "slipstream_context"),
    ("pancake-lm", "pancake-lm-state", 1, "pancake_lm"),
    ("pancake-lm-exact-out", "pancake-lm-exact-out", 1, "pancake_lm"),
    ("pancake-bsc4", "pancake-bsc4-state", 1, "pancake_bsc_lm"),
    ("pancake-bsc-exact-out", "pancake-bsc4-exact-out", 1, "pancake_bsc_lm"),
    ("meteora", "meteora-mm", 2, "meteora"),
    ("meteora-exact-out", "meteora-exact-out", 4, "meteora"),
    ("pump", "pump-bonding", 26, "pump"),
    ("solana", "pump-amm", 5, "pump"),
)


def write(path, data):
    with path.open("x") as output:
        json.dump(data, output, sort_keys=True, separators=(",", ":"))


def source(name, fixture, index, field):
    raw = (ROUTER / "test/contracts" / f"{fixture}.json").read_bytes()
    data = json.loads(raw)
    case = data["cases"][index]
    exact_out = name.endswith("exact-out")
    solana = field in ("pump", "meteora")
    family = "solana" if solana else "evm"
    snapshot = json.loads((ROUTER / f"test/fixtures/{family}/baseline.json").read_bytes())
    block = snapshot["reference"]["block"]
    if field == "v2":
        grid = data["grid"]
        pools = grid["pools"]
        bank = pools[0]["v2"]["swap"]
        block.update(number_or_slot=bank["bank_block_number"], hash=bank["bank_block_hash"],
                     timestamp_ms=bank["bank_unix_timestamp"] * 1000,
                     parent_hash=case["source"]["header"]["parent_hash"])
        sell, buy = grid["paths"][0]
        caller, recipient = grid["context"]["sender"], grid["context"]["recipient"]
        amounts = dict(buyAmount=grid["target_output"], maxSellAmount=grid["max_input"])
    else:
        step = case["steps"][0] if solana else case
        pool = step["pool"]
        pools = [pool]
        bank = pool[field]
        if field == "pancake_bsc_lm":
            bank = bank["ledger"]
        if name == "lfj":
            # LFJ's two-pool fixture uses the same structural peer as lfj_smoke.py.
            pools.append(dict(pool, pool_id="0x000000000000000000000000000000000000aacc"))
        if case["index"] != index or not step.get("zero_for_one", case.get("kind") == "sell"):
            raise ValueError(f"{name}: fixture case or direction changed")
        sell, buy = pool["token0"], pool["token1"]
        block.update(chain_key=pool["chain_key"], timestamp_ms=int(bank["timestamp"]) * 1000)
        if solana:
            block["number_or_slot"] = bank["slot"]
            caller = "9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso"
            recipient = "4pKpaEbYfLmCba11Zz9o1V2Ter2FR1mdoeaQ1abjqXxE"
            if field == "pump":
                caller = recipient = bank["user"]
        else:
            block.update(number_or_slot=bank["block_number"], hash=bank["block_hash"])
            dep = data["deployment"]
            caller = dep["caller"]["address"] if field.startswith("pancake") else dep["sender"]
            recipient = "0x000000000000000000000000000000000000beef"
        if exact_out:
            amounts = dict(buyAmount=step["target" if solana else "target_output"],
                           maxSellAmount=str(10**15 if solana else 10**24))
        else:
            amounts = dict(sellAmount=step["amount" if field == "pump" else "input"])
    snapshot.update(pools=pools, source="CONTROLLED_PROJECTOR_REPLAY")
    request = dict(chainKey=block["chain_key"], kind="EXACT_OUT" if exact_out else "EXACT_IN",
                   sellToken=sell, buyToken=buy, caller=caller, recipient=recipient,
                   slippageBps=50, verification="FAST", constraints={"maxHops":3 if field == "v2" else 1},
                   **amounts)
    return dict(name=name, fixture=fixture, fixture_sha256=hashlib.sha256(raw).hexdigest(),
                case_index=index, request=request, snapshot=snapshot)


def digest(value):
    # Legacy request and ID domains contain ASCII addresses, amounts and hashes.
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def reconstructed(record):
    """Recreate the pre-search-policy envelope, never relabel it as a captured archive."""
    q = record["quote"]
    for key in ("executionBinding", "executionBindingHash", "searchPolicyLimits", "searchPolicyHash"):
        del q[key]
    q.pop("routeSettlementHash", None)
    q.pop("routeSettlements", None)
    q["quality"].pop("optionalEvidenceDeadlineHit", None)
    del q["quality"]["candidateSearch"]["strategy"]
    q["requestHash"] = digest(dict(request=record["request"], view_id=q["quoteViewId"],
                                   policy=q["economicPolicyHash"], engine=q["engineVersion"]))
    prefix = "xo-" if q["kind"] == "EXACT_OUT" else ""
    q["quoteId"] = prefix + digest(dict(request_hash=q["requestHash"], plan_hash=q["planHash"],
                                        expires=q["validity"]["expiresAtMs"]))


def project(binary, out, path, variant, error=None):
    target = out / f"{path.stem}.model.json"
    process = subprocess.run([binary, path, target], capture_output=True, text=True, timeout=120)
    if error:
        if process.returncode != 1 or target.exists() or error not in process.stderr:
            raise RuntimeError(f"{path.name}: expected {error}, got {process.stderr[:800]}")
        return dict(variant=variant, rejected=error)
    if process.returncode:
        raise RuntimeError(f"{path.name}: {process.stderr[:800]}")
    model = json.loads(target.read_bytes())
    raw = path.read_bytes()
    record, = json.loads(raw)["records"]
    result, = model["records"]
    if (model["passed"] is not True or model["production_ready"] is not False
            or model["input_sha256"] != hashlib.sha256(raw).hexdigest()
            or result["quote_id"] != record["quote"]["quoteId"]
            or result["plan_hash"] != record["execution_plan"]["plan_hash"]
            or not result["steps"]):
        raise ValueError(f"{path.name}: projection mismatch")
    return dict(variant=variant, input_sha256=model["input_sha256"], quote_id=result["quote_id"])


def check(name, binaries, inputs, out):
    binary = binaries / f"{name}-plan-projector"
    current = inputs / f"{name}.json"
    capture = json.loads(current.read_bytes())
    checks = [project(binary, out, current, "http")]
    for variant in ("reconstructed", "legacy-mismatch", "missing-binding", "mismatch",
                    "forged-net", "price-book-only", "price-revision-only"):
        data = copy.deepcopy(capture)
        record, = data["records"]
        q = record["quote"]
        error = "PROJECT_EXECUTION_BINDING"
        if variant in ("reconstructed", "legacy-mismatch"):
            reconstructed(record)
            error = None
            if variant == "legacy-mismatch":
                q["quoteId"] = capture["records"][0]["quote"]["quoteId"]
                error = "PROJECT_COMMITMENT" if name.endswith("exact-out") else "PROJECT_QUOTE_HASH"
        elif variant == "missing-binding":
            del q["executionBinding"], q["executionBindingHash"]
        elif variant == "forged-net":
            q["netSellAmountEstimate" if q["kind"] == "EXACT_OUT" else "netBuyAmountEstimate"] = "1"
            error = "PROJECT_VERIFICATION_BOUNDARY"
        elif variant in ("price-book-only", "price-revision-only"):
            ranking = q["quality"]["costRanking"]
            if variant == "price-book-only":
                ranking.pop("publicationRevision", None)
                ranking["priceBookHash"] = "book"
            else:
                ranking.pop("priceBookHash", None)
                ranking["publicationRevision"] = 3
            error = "PROJECT_PRICE_IDENTITY"
        else:
            q["executionBindingHash"] = "0" * 64
        path = out / f"{name}.{variant}.json"
        write(path, data)
        checks.append(project(binary, out, path, variant, error))
    return checks


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, help="New evidence directory (default: temporary)")
    parser.add_argument("--replay", type=Path, help="Reuse a previous capture directory")
    parser.add_argument("--bin-dir", type=Path, help="Use existing projector binaries without building")
    args = parser.parse_args()
    if args.out:
        args.out.mkdir(parents=True, exist_ok=False)
    out = args.out.resolve() if args.out else Path(tempfile.mkdtemp(prefix="projector-replay-"))
    print(f"Evidence: {out}", flush=True)
    binaries = args.bin_dir
    if not binaries:
        examples = [arg for name, *_ in CASES for arg in ("--example", f"{name}-plan-projector")]
        subprocess.run(["cargo", "build", "--offline", "--locked", *examples], cwd=ROUTER, check=True)
        binaries = ROUTER / os.environ.get("CARGO_TARGET_DIR", "target") / "debug/examples"
    if not args.replay:
        write(out / "sources.json", [source(*case) for case in CASES])
        subprocess.run(["cargo", "test", "--offline", "--locked", "-p", "xone-quote-api",
                        "--test", "projector_replay", "--", "--ignored", "--nocapture"],
                       env=dict(os.environ, XONE_PROJECTOR_REPLAY=str(out)), cwd=ROUTER, check=True)
    checks = {name: check(name, binaries, args.replay or out, out) for name, *_ in CASES}
    write(out / "report.json", dict(passed=True, checks=checks, production_ready=False,
                                    original_program_execution_claimed=False))
    print(f"Passed {len(checks)} projectors, {sum(map(len, checks.values()))} projections/rejections")


if __name__ == "__main__":
    main()
