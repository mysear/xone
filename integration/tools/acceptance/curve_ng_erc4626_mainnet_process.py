#!/usr/bin/env python3
"""Compare two adjacent live Curve NG Router views with the original pool."""

import argparse
from contextlib import ExitStack
import copy
import json
from pathlib import Path
import secrets
import subprocess
import time

from configuration import ROOT, config_for, save_config
from r01_public_catalog_evm_process import free_port, read_http


CHAIN = "evm:1"
GENESIS = "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3"
GET_DY = "0x5e0d443f"
STLINK = "0xb8b295df2cd735b15be5eb419517aa626fc43cd5"


def stop(process):
    if process.poll() is None:
        process.terminate()
    try:
        process.wait(timeout=8)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def call_uint(endpoint, target, data, block):
    query = {
        "jsonrpc": "2.0", "id": 1, "method": "eth_call",
        "params": [
            {"to": target, "data": data},
            {"blockHash": block["hash"], "requireCanonical": True},
        ],
    }
    raw = subprocess.check_output(
        ["curl", "-fsS", "--max-time", "15", "--max-filesize", "65536",
         "-H", "Content-Type: application/json", "--data-binary", json.dumps(query), endpoint]
    )
    response = json.loads(raw)
    result = response.get("result")
    if not isinstance(result, str) or len(result) != 66 or not result.startswith("0x"):
        raise RuntimeError(f"Invalid uint256 response for {data[:10]}: {response.get('error')}")
    return int(result, 16)


def stlink_pool_credit(endpoint, pool_id, amount, block):
    pool_word = pool_id[2:].zfill(64)
    pool_shares = call_uint(endpoint, STLINK, f"0xf5eb42dc{pool_word}", block)  # sharesOf
    incoming = call_uint(endpoint, STLINK, f"0x8ce09bb8{amount:064x}", block)  # getSharesByStake
    before = call_uint(endpoint, STLINK, f"0x70a08231{pool_word}", block)  # balanceOf
    after_shares = pool_shares + incoming
    after = call_uint(endpoint, STLINK, f"0xd7379028{after_shares:064x}", block)  # getStakeByShares
    if incoming == 0 or after <= before or after < 100:
        raise RuntimeError("stLINK transfer has no usable pool credit")
    return after - before


def check_block_quotes(router, token, pool, oracle_rpc, stlink_share_oracle):
    views = []
    amount = 10**18
    coins = [pool["token0"], pool["token1"]]
    for sell, buy in ((0, 1), (1, 0)):
        request = {
            "chainKey": CHAIN, "kind": "EXACT_IN",
            "sellToken": coins[sell], "buyToken": coins[buy],
            "sellAmount": str(amount), "slippageBps": 0,
            "verification": "FAST", "constraints": {"maxHops": 1},
        }
        response = read_http(router + "/v1/quote", token, request)
        if response["status"] != 200:
            raise RuntimeError(f"Router quote failed: {response}")
        quote = response["body"]
        if not quote["estimateOnly"]:
            raise RuntimeError("Expected an estimate that needs no addresses")
        block = quote["snapshotRef"]["block"]
        pool_input = (
            stlink_pool_credit(oracle_rpc, pool["id"], amount, block)
            if stlink_share_oracle and coins[sell] == STLINK else amount
        )
        data = f"{GET_DY}{sell:064x}{buy:064x}{pool_input:064x}"
        expected = str(call_uint(oracle_rpc, pool["id"], data, block))
        if quote["grossBuyAmount"] != expected:
            raise RuntimeError(f"Quote at {block['hash']} differs from original pool")
        views.append({
            "block": block, "sell_token": coins[sell], "buy_token": coins[buy],
            "amount_in": str(amount), "pool_input": str(pool_input), "amount_out": expected,
        })
    return views if views[0]["block"] == views[1]["block"] else None


def run(args):
    pool = json.loads(args.pool_config.read_text())
    if pool["protocol"] != "curve-stableswap-ng" or len(pool["multi_asset"]["tokens"]) != 2:
        raise ValueError("Expected a two-coin Curve StableSwap NG pool configuration")
    args.out.mkdir(parents=True)
    token = secrets.token_urlsafe(32)
    owner_port, router_port = free_port(), free_port()
    owner, router = f"http://127.0.0.1:{owner_port}", f"http://127.0.0.1:{router_port}"
    chain = {
        "key": CHAIN, "owner_service": "chain-parser-go", "assignment_version": 1,
        "genesis_hash": GENESIS, "rpc_urls": [args.owner_rpc],
        "pools": [pool], "confirmation_tag": "finalized", "auto_reorg_window": 128,
    }
    with ExitStack() as cleanup:
        processes = []
        for service, port, binary in (
            ("chain-parser-go", owner_port, args.parser_bin),
            ("dex-router", router_port, args.router_bin),
        ):
            directory = args.out / service
            config = config_for(service, directory, token, port)
            config["chains"] = [copy.deepcopy(chain)]
            config["history"]["enabled"] = False
            config["control"].update(backend="disabled", dsn_file="")
            config["journal"].update(transport="http-development", source_urls=[owner],
                                     poll_interval_ms=250, request_timeout_ms=10000)
            if service == "chain-parser-go":
                config["chains"][0]["receipts_mode"] = "bulk-auto"
            else:
                config["chains"][0].update(rpc_urls=[], pools=[])
                config["routing"].update(max_hops=1, max_splits=1)
            path = save_config(directory, config)
            log = cleanup.enter_context((directory / "service.log").open("w"))
            process = subprocess.Popen(
                [str(binary.resolve()), "--config", str(path.resolve())],
                cwd=ROOT / service, stdout=log, stderr=subprocess.STDOUT,
            )
            cleanup.callback(stop, process)
            processes.append(process)
        deadline = time.monotonic() + args.timeout
        previous = None
        checked_hash = None
        while time.monotonic() < deadline:
            if any(process.poll() is not None for process in processes):
                raise RuntimeError("Owner or router exited before completing acceptance")
            status = read_http(f"{router}/internal/chains/{CHAIN}/status", token)
            body = status.get("body", {})
            if body.get("ready") and body["snapshot_ref"]["block"]["hash"] != checked_hash:
                views = check_block_quotes(router, token, pool, args.oracle_rpc, args.stlink_share_oracle)
                if views:
                    block = views[0]["block"]
                    if previous and block["parent_hash"] == previous[0]["block"]["hash"]:
                        return {"pool": pool["id"], "quotes": previous + views}
                    checked_hash = block["hash"]
                    previous = views
            time.sleep(1)
        raise TimeoutError("No two adjacent finalized views were observed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pool-config", type=Path, required=True)
    parser.add_argument("--parser-bin", type=Path, required=True)
    parser.add_argument("--router-bin", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--owner-rpc", default="https://ethereum-rpc.publicnode.com")
    parser.add_argument("--oracle-rpc", default="https://eth.drpc.org")
    parser.add_argument("--stlink-share-oracle", action="store_true")
    parser.add_argument("--timeout", type=int, default=900)
    args = parser.parse_args()
    report = run(args)
    (args.out / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(f"Matched {len(report['quotes'])} reports across adjacent blocks")


if __name__ == "__main__":
    main()
