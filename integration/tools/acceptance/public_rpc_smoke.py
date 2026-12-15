#!/usr/bin/env python3
"""Read finalized mainnet pool state and cross-check normal development parsers."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import copy
from contextlib import contextmanager, ExitStack
from functools import partial
import hashlib
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

from current_v2_evidence import pairs, require

ROOT = Path(__file__).resolve().parents[3]
SOL_BLOCK = {"commitment": "finalized", "transactionDetails": "none", "rewards": False,
             "maxSupportedTransactionVersion": 0}
V3_PROBE_PROTOCOLS = {'uniswap-v3', 'pancake-v3'}
OP_STACK_V2_PROBE_CHAINS = {'aerodrome-v2-volatile': 'evm:8453', 'velodrome-v2-volatile': 'evm:10'}
V3_MULTICALL = {
    "evm:1": ("0xca11bde05977b3631167028862be2a173976ca11",
              "2756d7c52baee85cacb504f6ee1df7aad6809ac8d94a4a111d76991f90d36d6e"),
    "evm:56": ("0xca11bde05977b3631167028862be2a173976ca11",
               "2756d7c52baee85cacb504f6ee1df7aad6809ac8d94a4a111d76991f90d36d6e"),
    "evm:137": ("0xca11bde05977b3631167028862be2a173976ca11",
                "2756d7c52baee85cacb504f6ee1df7aad6809ac8d94a4a111d76991f90d36d6e"),
    "evm:8453": ("0xca11bde05977b3631167028862be2a173976ca11",
                 "2756d7c52baee85cacb504f6ee1df7aad6809ac8d94a4a111d76991f90d36d6e"),
    "evm:43114": ("0xca11bde05977b3631167028862be2a173976ca11",
                  "2756d7c52baee85cacb504f6ee1df7aad6809ac8d94a4a111d76991f90d36d6e"),
    # Arbitrum Multicall2 returns the L2 height through ArbSys.
    "evm:42161": ("0x842ec2c7d803033edf55e478f461fc547bc54eb2",
                  "4bd978d40dd68b2ed2d952952ba438f6182afc914ea29c2a2c79d7fa41642152"),
}
MULTICALL_TICK_LIMIT = 64


def rpc(url, method, params, *, exchange=None):
    reply = (exchange or rpc_reply)(url, {"id": 1, "jsonrpc": "2.0", "method": method, "params": params}, method)
    if (not isinstance(reply, dict) or reply.get("jsonrpc") != "2.0" or type(reply.get("id")) is not int
            or reply["id"] != 1 or reply.get("result") is None or "error" in reply):
        raise ValueError(f"{method} invalid RPC reply {reply.get('error') if isinstance(reply, dict) else 'envelope'}")
    return reply["result"]


def rpc_reply(url, request, method):
    return json.loads(rpc_wire(url, request, method), object_pairs_hook=pairs)


def rpc_wire(url, request, method, *, loopback=False):
    transport = ["--proto", "=http", "--noproxy", "*"] if loopback else ["--proto", "=https"]
    result = subprocess.run(
        ["curl", "-q", "--silent", "--show-error", "--fail", *transport,
         "--max-time", "15", "--max-filesize", "4194304", "--compressed",
         "-H", "Content-Type: application/json", "--data-binary", "@-", url],
        input=json.dumps(request).encode(), capture_output=True, timeout=18)
    if result.returncode:
        raise ValueError(f"{method} {result.stderr.decode(errors='replace').strip()}")
    return result.stdout


def block_from_provider(target, url, height, *, genesis_by_hash_fallback=False, read=None):
    """Always check genesis on the same endpoint that supplies the block."""
    read = read or rpc
    if target["family"] == "evm":
        if read(url, "eth_chainId", []) != hex(target["chain_id"]):
            raise RuntimeError("wrong EVM chain ID")
        try:
            genesis = read(url, "eth_getBlockByNumber", ["0x0", False])
        except (ValueError, subprocess.TimeoutExpired):
            if not genesis_by_hash_fallback:
                raise
            genesis = read(url, "eth_getBlockByHash", [target["genesis_hash"], False])
        if genesis["number"] != "0x0" or genesis["hash"] != target["genesis_hash"]:
            raise RuntimeError("wrong EVM genesis")
        block = read(url, "eth_getBlockByNumber", ["finalized" if height is None else hex(height), False])
        number, timestamp = int(block["number"], 16), int(block["timestamp"], 16)
        block_hash, parent = block["hash"], block["parentHash"]
        if any(not isinstance(value, str) or not re.fullmatch(r"0x[0-9a-fA-F]{64}", value)
               for value in (block_hash, parent)):
            raise RuntimeError("invalid EVM block hash")
    else:
        if read(url, "getGenesisHash", []) != target["genesis_hash"]:
            raise RuntimeError("wrong Solana genesis")
        number = height if height is not None else read(url, "getSlot", [{"commitment": "finalized"}])
        block = read(url, "getBlock", [number, SOL_BLOCK])
        timestamp, block_hash, parent = block["blockTime"], block["blockhash"], block["previousBlockhash"]
    if number <= 0 or timestamp <= 0 or not block_hash or not parent or (height is not None and number != height):
        raise RuntimeError("invalid block reference")
    return dict(chain_key=target["chain_key"], number_or_slot=number, timestamp_ms=timestamp * 1000,
                hash=block_hash, parent_hash=parent)


def check_block(target, urls, expected=None):
    failures = []
    for url in urls:
        try:
            ref = block_from_provider(target, url, expected["number_or_slot"] if expected else None)
        except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired) as exc:
            failures.append(f"{url} {exc}")
            continue
        if expected is not None and ref != expected:
            raise ValueError(f"parser block differs from {url} at {expected['number_or_slot']}")
        return dict(rpc=url, block=ref)
    raise RuntimeError(" | ".join(failures) or "empty RPC list")


def abi_words(url, pool, selector, height, count, *, read=None):
    raw = (read or rpc)(url, "eth_call", [{"to": pool, "data": selector}, height])
    return decode_abi_words(raw, selector, count)


def decode_abi_words(raw, selector, count):
    if not isinstance(raw, str) or not re.fullmatch("0x[0-9a-fA-F]{" + str(count * 64) + "}", raw):
        raise RuntimeError("invalid ABI response for " + selector)
    return [int(raw[i:i+64], 16) for i in range(2, len(raw), 64)]


def multicall_v3_ticks(url, address, pool, height, selectors, *, read=None):
    # aggregate((address,bytes)[]) returns the execution height and bytes[] in order.
    count = len(selectors)
    offsets = ''.join(f'{32 * (count + 5 * index):064x}' for index in range(count))
    calls = ''.join(f'{int(pool, 16):064x}{64:064x}{36:064x}{selector[2:]:0<128}' for selector in selectors)
    data = f'0x252dba42{32:064x}{count:064x}{offsets}{calls}'
    raw = (read or rpc)(url, 'eth_call', [dict(to=address, data=data), height])
    values = decode_abi_words(raw, 'Multicall aggregate', 3 + 10 * count)
    if values[:3] != [int(height, 16), 64, count]:
        raise RuntimeError('invalid V3 Multicall execution height or result count')
    answers = []
    for index in range(count):
        offset = count + 9 * index
        start = 3 + offset
        if values[3 + index] != 32 * offset or values[start] != 256:
            raise RuntimeError('invalid V3 Multicall tick result layout')
        answers.append(values[start+1:start+9])
    return answers


def v3_tick_window(url, pool, height, tick, config, *, read=None):
    read = read or rpc
    spacing, = abi_words(url, pool, "0xd0c93a7c", height, 1, read=read)
    if not 0 < spacing < 16384:
        raise RuntimeError("invalid V3 tick spacing")
    center = (tick // spacing) // 256
    radius = config["tick_word_radius"]
    if not 0 <= radius <= 16:
        raise RuntimeError("V3 witness scope exceeds configured limits")
    lower = max(center - radius, (-887272 // spacing) // 256)
    upper = min(center + radius, (887272 // spacing) // 256)
    words, indices = [], []
    for pos in range(lower, upper + 1):
        selector = "0x5339c296" + f"{pos % (1 << 256):064x}"
        bitmap, = abi_words(url, pool, selector, height, 1, read=read)
        words.append(dict(word_pos=pos, bitmap=str(bitmap)))
        indices.extend((pos * 256 + bit) * spacing for bit in range(256) if bitmap & (1 << bit))
    if len(indices) > config["max_initialized_ticks"] or any(not -887272 <= index <= 887272 for index in indices):
        raise RuntimeError("invalid V3 initialized tick coverage")
    return spacing, words, indices


def v3_tick_state(url, pool, height, tick, config, *, read=None, exchange=None, observe_tick=None):
    read = read or rpc
    batch_size = max(1, config.get("tick_read_batch_size", 0))
    if batch_size > 16:
        raise RuntimeError("V3 witness scope exceeds configured limits")
    spacing, words, indices = v3_tick_window(url, pool, height, tick, config, read=read)
    ticks = []
    multicall = config.get('multicall_witness') if indices else None
    if multicall:
        address, expected_digest = V3_MULTICALL[multicall]
        code = read(url, 'eth_getCode', [address, height])
        if not isinstance(code, str) or not re.fullmatch(r'0x(?:[0-9a-fA-F]{2})+', code):
            raise RuntimeError('missing Multicall runtime')
        if hashlib.sha256(bytes.fromhex(code[2:])).hexdigest() != expected_digest:
            raise RuntimeError('Multicall runtime differs')
        batch_size = MULTICALL_TICK_LIMIT
    for offset in range(0, len(indices), batch_size):
        group = indices[offset:offset+batch_size]
        selectors = ["0xf30dba93" + f"{index % (1 << 256):064x}" for index in group]
        if multicall:
            answers = multicall_v3_ticks(url, address, pool, height, selectors, read=read)
        elif len(group) == 1:
            answers = [abi_words(url, pool, selectors[0], height, 8, read=read)]
        else:
            requests = [dict(id=i, jsonrpc="2.0", method="eth_call", params=[dict(to=pool, data=selector), height])
                        for i, selector in enumerate(selectors, 1)]
            reply = (exchange or rpc_reply)(url, requests, "V3 tick batch")
            if (not isinstance(reply, list) or len(reply) != len(requests)
                    or any(not isinstance(row, dict) or row.get("jsonrpc") != "2.0" or type(row.get("id")) is not int
                           or "error" in row for row in reply)
                    or sorted(row["id"] for row in reply) != list(range(1, len(requests) + 1))):
                raise ValueError("invalid V3 tick batch reply")
            answers = [decode_abi_words(row.get("result"), selector, 8)
                       for row, selector in zip(sorted(reply, key=lambda row: row["id"]), selectors)]
        for index, values in zip(group, answers):
            gross, net = values[:2]
            if net >= 1 << 255:
                net -= 1 << 256
            if not 0 < gross < 1 << 128 or not -(1 << 127) <= net < 1 << 127 or abs(net) > gross or values[7] != 1:
                raise RuntimeError("invalid V3 initialized tick")
            ticks.append(dict(tick=index, liquidity_gross=str(gross), liquidity_net=str(net)))
            if observe_tick is not None:
                observe_tick(index, values)
    return dict(tick_spacing=spacing, tick_words=words, ticks=ticks)


def op_stack_v2_identity(probe):
    return dict(expected_factory=probe['factory'], expected_code_sha256=probe['runtime_sha256'],
                expected_factory_code_sha256=probe['factory_runtime_sha256'],
                expected_implementation=probe['implementation'],
                expected_implementation_code_sha256=probe['implementation_runtime_sha256'])


def pool_amount_out(call, pool, amount, sell):
    require(type(amount) is int and 0 <= amount < 1 << 256, 'POOL_AMOUNT_OUT_INPUT')
    result = call(pool, f'0xf140a35a{amount:064x}{sell[2:].zfill(64)}')
    require(isinstance(result, str) and re.fullmatch(r'0x[0-9a-fA-F]{64}', result), 'POOL_AMOUNT_OUT')
    return int(result, 16)


def volatile_minimum_input(reserve_in, reserve_out, output, fee):
    require(reserve_in > 0 and 0 < output < reserve_out and 0 <= fee <= 300, 'VOLATILE_EXACT_OUT_PARAMETERS')
    remaining = reserve_out - output
    net = (reserve_in * output + remaining - 1) // remaining
    return (net - 1) * 10000 // (10000 - fee) + 1


def op_stack_v2_pool_state(read, url, probe, anchor, code):
    implementation = probe['implementation']
    require(code == '0x363d3d373d3d3d363d73' + implementation[2:] + '5af43d82803e903d91602b57fd5bf3',
            'OP_STACK_POOL_IMPLEMENTATION')
    for address, digest in ((implementation, probe['implementation_runtime_sha256']),
                            (probe['factory'], probe['factory_runtime_sha256'])):
        runtime = read(url, 'eth_getCode', [address, anchor])
        require(isinstance(runtime, str) and re.fullmatch(r'0x(?:[0-9a-f]{2})+', runtime)
                and hashlib.sha256(bytes.fromhex(runtime[2:])).hexdigest() == digest,
                'OP_STACK_POOL_RUNTIME')
    scale0, scale1, reserve0, reserve1, stable, token0, token1 = abi_words(
        url, probe['pool'], '0x392f37e9', anchor, 7, read=read)
    require(stable == 0 and (token0, token1) == (int(probe['token0'], 16), int(probe['token1'], 16))
            and min(scale0, scale1, reserve0, reserve1) > 0, 'OP_STACK_POOL_METADATA')
    paused, = abi_words(url, probe['factory'], '0xb187bd26', anchor, 1, read=read)
    fee, = abi_words(url, probe['factory'], f"0xcc56b2c5{probe['pool'][2:].zfill(64)}{0:064x}", anchor, 1, read=read)
    require(paused == 0 and 0 <= fee <= 300, 'OP_STACK_POOL_FACTORY')
    return dict(reserve0=str(reserve0), reserve1=str(reserve1), rate0=str(scale0), rate1=str(scale1),
                fee_numerator=fee)


def check_public_pool(target, expected=None, urls=None, v3_config=None, *, exchange=None):
    """Pin the deployed contracts and read their state on one finalized block."""
    probe = target["public_pool_probe"]
    pool = probe["pool"]
    read = rpc if exchange is None else partial(rpc, exchange=exchange)
    failures = []
    for url in (urls if urls is not None else target["rpc_urls"]):
        try:
            ref = block_from_provider(target, url, expected["number_or_slot"] if expected else None,
                                      genesis_by_hash_fallback=expected is not None, read=read)
            if expected is not None and ref != expected:
                raise RuntimeError(f"parser block differs from {url} at {expected['number_or_slot']}")
            height = hex(ref["number_or_slot"])
            op_stack = probe['protocol'] in OP_STACK_V2_PROBE_CHAINS
            anchor = dict(blockHash=ref['hash'], requireCanonical=True) if op_stack else height
            code = read(url, "eth_getCode", [pool, anchor])
            if not isinstance(code, str) or not re.fullmatch(r"0x(?:[0-9a-fA-F]{2})+", code):
                raise RuntimeError("missing deployed pool code")
            if hashlib.sha256(bytes.fromhex(code[2:])).hexdigest() != probe["runtime_sha256"]:
                raise RuntimeError(f"pool runtime differs at {height} on {url}")
            for key, selector in (("token0", "0x0dfe1681"), ("token1", "0xd21220a7"), ("factory", "0xc45a0155")):
                value, = abi_words(url, pool, selector, anchor, 1, read=read)
                if value != int(probe[key], 16):
                    raise RuntimeError(f"pool {key} differs at {height} on {url}")
            if probe["protocol"] in {"pancake-v2", "uniswap-v2-complete"}:
                r0, r1, stamp = abi_words(url, pool, "0x0902f1ac", height, 3, read=read)
                if r0 >= 1 << 112 or r1 >= 1 << 112 or stamp >= 1 << 32:
                    raise RuntimeError("invalid V2 reserve encoding")
                state = dict(reserve0=str(r0), reserve1=str(r1))
            elif op_stack:
                require(OP_STACK_V2_PROBE_CHAINS[probe['protocol']] == target['chain_key'], 'OP_STACK_POOL_CHAIN')
                state = op_stack_v2_pool_state(read, url, probe, anchor, code)
            elif probe["protocol"] in V3_PROBE_PROTOCOLS:
                slot = abi_words(url, pool, "0x3850c7bd", height, 7, read=read)
                liquidity, = abi_words(url, pool, "0x1a686502", height, 1, read=read)
                tick = slot[1] - (1 << 256) if slot[1] >= 1 << 255 else slot[1]
                if not 0 < slot[0] < 1 << 160 or not -887272 <= tick < 887272 or liquidity >= 1 << 128:
                    raise RuntimeError("invalid V3 price, tick or liquidity")
                state = dict(sqrt_price_x96=str(slot[0]), tick=tick, liquidity=str(liquidity))
                if probe['protocol'] == 'pancake-v3':
                    code = read(url, 'eth_getCode', [probe['factory'], height])
                    if (not isinstance(code, str) or not re.fullmatch(r'0x(?:[0-9a-fA-F]{2})+', code)
                            or hashlib.sha256(bytes.fromhex(code[2:])).hexdigest() != probe['factory_runtime_sha256']):
                        raise RuntimeError('Pancake V3 factory runtime differs')
                    lm, = abi_words(url, pool, '0x540d4918', height, 1, read=read)
                    fee, = abi_words(url, pool, '0xddca3f43', height, 1, read=read)
                    if lm != 0 or fee != probe['fee_numerator'] or slot[6] != 1:
                        raise RuntimeError('Pancake V3 execution scope differs')
                    if (slot[5] >> 16) > 10000 or (slot[5] & 65535) > 10000:
                        raise RuntimeError('invalid Pancake V3 protocol fee')
                    state['fee_protocol'] = slot[5]
                if v3_config is not None:
                    state.update(v3_tick_state(url, pool, height, tick, v3_config, read=read, exchange=exchange))
            else:
                raise RuntimeError("unsupported public pool probe")
            closing = read(url, "eth_getBlockByNumber", [height, False])
            if (closing["number"], closing["hash"], closing["parentHash"], int(closing["timestamp"], 16) * 1000) != (
                    height, ref["hash"], ref["parent_hash"], ref["timestamp_ms"]):
                raise RuntimeError(f"provider changed block at {height} on {url}")
            return dict(rpc=url, block=ref, pool=pool, protocol=probe["protocol"], contract_state=state)
        except (ValueError, KeyError, TypeError, OSError, subprocess.TimeoutExpired) as error:
            failures.append(f"{url} {error}")
    raise RuntimeError(" | ".join(failures) or "empty RPC list")


@contextmanager
def owner_process(binary, config, directory):
    token = secrets.token_urlsafe(32)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        listen = f"127.0.0.1:{sock.getsockname()[1]}"
    config["state"]["path"] = str(directory / "state")
    config["api"].update(listen=listen, auth_token=token)
    path = directory / "config-dev.yaml"
    path.write_text(json.dumps(config))
    path.chmod(0o600)
    local = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def read(path):
        request = urllib.request.Request(f"http://{listen}{path}", headers={"Authorization": f"Bearer {token}"})
        with local.open(request, timeout=2) as response:
            return json.load(response)

    with (directory / "parser.log").open("w+b") as log:
        proc = subprocess.Popen([str(binary), "--config", str(path)], stdout=log, stderr=log)
        try:
            yield proc, read, log
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


def parser_baselines(binary, config, directory, *, on_ready=None):
    keys = [chain["key"] for chain in config["chains"]]
    snapshots = {}
    with owner_process(binary, config, directory) as (proc, read, log):
        deadline = time.monotonic() + 150
        while proc.poll() is None and time.monotonic() < deadline:
            poll_interval = max(0.5, 60 * (len(keys) - len(snapshots)) / config["api"]["requests_per_minute"])
            for key in keys:
                if key in snapshots:
                    continue
                try:
                    snapshots[key] = read(f"/internal/chains/{key}/baseline")
                except (urllib.error.URLError, TimeoutError, ConnectionError):
                    continue
                if on_ready is not None:
                    on_ready(key, snapshots[key])
            if len(snapshots) == len(keys):
                return snapshots
            time.sleep(min(poll_interval, max(0, deadline - time.monotonic())))
        end = log.seek(0, 2)
        log.seek(max(0, end - 2048))
        missing = sorted(set(keys) - snapshots.keys())
        raise RuntimeError(f"no parser baseline for {missing} (exit {proc.poll()}) {log.read().decode(errors='replace')}")


def probe_owner_chain(base, target):
    """Build a chain-specific owner scope from the pinned public deployment."""
    probe = target["public_pool_probe"]
    pool = {key: probe[key] for key in ("protocol", "token0", "token1", "fee_numerator", "fee_denominator")}
    pool["id"] = probe["pool"]
    identity = dict(expected_factory=probe["factory"], expected_code_sha256=probe["runtime_sha256"])
    if pool["protocol"] in V3_PROBE_PROTOCOLS:
        # Free endpoints impose different batch limits. Polygon's dRPC witness
        # rejects batches above ten, including on failover from PublicNode.
        batch_size = {"evm:8453": 1, "evm:137": 10}.get(target["chain_key"], 16)
        pool["v3"] = dict(identity, tick_word_radius=0, tick_read_concurrency=4, tick_read_batch_size=batch_size,
                          max_initialized_ticks=256, max_steps=8192)
        if pool['protocol'] == 'pancake-v3':
            pool['v3']['expected_factory_code_sha256'] = probe['factory_runtime_sha256']
    elif pool["protocol"] in OP_STACK_V2_PROBE_CHAINS:
        require(OP_STACK_V2_PROBE_CHAINS[pool['protocol']] == target['chain_key'], 'OP_STACK_POOL_CHAIN')
        pool['stable'] = op_stack_v2_identity(probe)
    elif pool["protocol"] in {"pancake-v2", "uniswap-v2-complete"}:
        pool["v2"] = identity
    else:
        raise ValueError("unsupported public pool protocol")
    if base["block_integrity"] != "known-evm-native-commitments-v2" or base["receipts_mode"] != "bulk-auto":
        raise ValueError("expected native EVM commitments and receipts")
    chain = {key: base[key] for key in ("owner_service", "assignment_version", "confirmation_tag", "block_integrity",
                                         "native_proof", "receipts_mode", "auto_reorg_window")}
    chain.update(key=target["chain_key"], genesis_hash=target["genesis_hash"], rpc_urls=target["rpc_urls"][:2],
                 pools=[pool])
    if chain["key"] == base["key"] and base.get("uniswap_v2_complete_journal"):
        chain["uniswap_v2_complete_journal"] = True
    return chain


def freeze_evm_window(config, key, archive):
    # The owner keeps following fast chains while slow chains are starting.
    # Pin every sealed file visible now, including failures and conflicting
    # replies. The normal replay reader verifies all of them after shutdown.
    name = key.replace(":", "-")
    source = Path(config["state"]["path"]) / "raw-evidence" / name
    records = [p for p in source.iterdir() if p.name.endswith(".raw")]
    destination = archive / name
    destination.mkdir(parents=True)
    for record in records:
        require(not record.is_symlink() and record.is_file(), "REGULAR_CAPTURE_REQUIRED")
        os.link(record, destination / record.name, follow_symlinks=False)


def replay_evm_baselines(binary, live_config, snapshots, directory, *, archive=None):
    from replay_beacon_window import BATCH_METHOD, provider_id, read_window

    config = copy.deepcopy(live_config)
    if archive is None:
        archive = Path(config["state"]["path"]) / "raw-evidence"
    by_chain = {}
    with ExitStack() as servers:
        for chain in config["chains"]:
            key = chain["key"]
            urls = list(chain["rpc_urls"])
            if chain.get("proof_rpc_url"):
                urls.append(chain["proof_rpc_url"])
            sources, _ = read_window(archive / key.replace(":", "-"), urls, key)
            by_chain[key] = sources
            local = {}
            for url in dict.fromkeys(urls):
                source = sources[provider_id(url)]
                servers.callback(source.close)
                local[url] = source.start()
            chain["rpc_urls"] = [local[url] for url in chain["rpc_urls"]]
            if chain.get("proof_rpc_url"):
                chain["proof_rpc_url"] = local[chain["proof_rpc_url"]]
        try:
            replay = parser_baselines(binary, config, directory)
        except RuntimeError as error:
            missed = [entry for sources in by_chain.values() for source in sources.values() for entry in source.trace]
            raise RuntimeError(f"offline EVM replay failed (missing reads: {missed[:2]}) {error}") from error
    if replay != snapshots:
        raise ValueError("offline EVM snapshot differs from the published snapshot")
    result = {}
    for chain in config["chains"]:
        key = chain["key"]
        sources = by_chain[key]
        if any(not source.served or source.trace for source in sources.values()):
            raise ValueError(f"{key} replay required an unrecorded read or skipped a provider")
        batched_pools = {pool["id"] for pool in chain["pools"] if pool.get("v3", {}).get("tick_read_batch_size", 0) > 1}
        if (any(pool["pool_id"] in batched_pools and len(pool["v3"]["ticks"]) > 1 for pool in replay[key]["pools"])
                and not any(source.served_batches for source in sources.values())):
            raise ValueError(f"{key} replay did not use a recorded tick batch")
        encoded = json.dumps(replay[key], sort_keys=True, separators=(",", ":")).encode()
        providers = [dict(provider_id=source.source, requests=source.served,
                          recorded_batches=sum(method == BATCH_METHOD for method, _ in source.index),
                          replayed_batches=source.served_batches)
                     for source in sources.values()]
        result[key] = dict(snapshot_sha256=hashlib.sha256(encoded).hexdigest(), providers=providers)
    return result


def check_owners(targets, binary, evm_replay=False):
    project = targets[0]["owner"]
    if any(target["owner"] != project for target in targets):
        raise ValueError("a shared parser must own every selected chain")
    config = json.loads((ROOT / project / "config/config-dev.yaml").read_bytes())
    base, = config["chains"]
    chains = [probe_owner_chain(base, t) if "public_pool_probe" in t and t["chain_key"] != base["key"]
              else base for t in targets]
    for target, chain in zip(targets, chains):
        if (chain["key"], chain["genesis_hash"], chain["confirmation_tag"]) != (
                target["chain_key"], target["genesis_hash"], "finalized"):
            raise ValueError("development config identity or commitment differs from target")
    config["chains"] = chains
    if evm_replay:
        config["journal"]["raw_evidence"] = dict(max_bytes=512 << 20, max_records=8192,
                                                 max_record_bytes=4 * config["journal"]["max_payload_bytes"] + 16384)
    with tempfile.TemporaryDirectory(prefix="xone-public-rpc-") as tmp:
        max_age = config["startup"]["max_baseline_age_ms"]
        archive = None
        if len(chains) > 1 and project == "chain-parser-go":
            # Recent-state RPCs may prune an early finalized block before
            # the last chain starts. Check each first baseline immediately.
            by_key = {chain["key"]: (target, chain) for target, chain in zip(targets, chains)}
            checks = {}
            if evm_replay:
                archive = Path(tmp) / "first-baselines"
            with ThreadPoolExecutor(max_workers=min(7, len(chains))) as workers:
                def on_ready(key, snapshot):
                    target, chain = by_key[key]
                    checks[key] = workers.submit(check_snapshot, target, chain, snapshot, max_age)
                    if archive is not None:
                        freeze_evm_window(config, key, archive)

                snapshots = parser_baselines(binary, config, Path(tmp), on_ready=on_ready)
                rows = [checks[chain["key"]].result() for chain in chains]
        else:
            snapshots = parser_baselines(binary, config, Path(tmp))
            rows = [check_snapshot(target, chain, snapshots[chain["key"]], max_age)
                    for target, chain in zip(targets, chains)]
        if evm_replay:
            offline = Path(tmp) / "offline"
            offline.mkdir()
            replays = replay_evm_baselines(binary, config, snapshots, offline, archive=archive)
            for row, chain in zip(rows, chains):
                row["offline_replay"] = replays[chain["key"]]
        return rows


def check_snapshot(target, chain, snapshot, max_age_ms, *, verify_v3_ticks=False, exchange=None):
    project = target["owner"]
    expected = {(p["id"], p["protocol"], p["token0"], p["token1"]) for p in chain["pools"]}
    observed = {(p["pool_id"], p["protocol"], p["token0"], p["token1"]) for p in snapshot["pools"]}
    if (not expected or observed != expected or len(observed) != len(snapshot["pools"])
            or snapshot["reference"]["owner_service"] != project
            or any(p["chain_key"] != target["chain_key"] for p in snapshot["pools"])
            or snapshot["reference"]["block"]["chain_key"] != target["chain_key"]):
        raise ValueError("parser pool scope differs from configured pools")
    ref = snapshot["reference"]["block"]
    age = int(time.time() * 1000) - ref["timestamp_ms"]
    if not -30000 <= age <= max_age_ms:
        raise ValueError(f"parser baseline outside configured freshness window ({age} ms)")
    # Prefer the secondary for the cross-check. Report the actual responding URL.
    urls = list(reversed(chain["rpc_urls"]))
    if (probe := target.get("public_pool_probe")) is not None:
        pool, = snapshot["pools"]
        if (pool["pool_id"], pool["protocol"], pool["token0"], pool["token1"]) != (
                probe["pool"], probe["protocol"], probe["token0"], probe["token1"]):
            raise ValueError("published pool differs from the public pool probe")
        v3_config = chain["pools"][0].get("v3") if verify_v3_ticks else None
        row = check_public_pool(target, ref, urls, v3_config=v3_config, exchange=exchange)
        values = pool["v3"] if pool["protocol"] in V3_PROBE_PROTOCOLS else pool
        if pool['protocol'] == 'pancake-v3':
            values = dict(values, fee_protocol=values.get('fee_protocol', 0))
        if pool['protocol'] in OP_STACK_V2_PROBE_CHAINS:
            values = dict(pool, rate0=pool['stable']['rate0'], rate1=pool['stable']['rate1'])
        if any(values[key] != observed for key, observed in row["contract_state"].items()):
            raise ValueError("parser pool state differs from the same-block contract reads")
        if pool["protocol"] in V3_PROBE_PROTOCOLS:
            row["initialized_ticks"] = len(values["ticks"])
    else:
        row = check_block(target, urls, ref)
        if target["chain_key"] == "solana:mainnet-beta":
            pool, = snapshot["pools"]
            state = pool["raydium_cpmm"]
            if pool["protocol"] != "raydium-cpmm-creator" or state["bank_slot"] != ref["number_or_slot"]:
                raise ValueError("Raydium pool bank differs from the parser block")
            for i in (0, 1):
                amounts = [state[key + str(i)] for key in ("raw_vault", "protocol_fees", "fund_fees", "creator_fees")]
                if any(type(n) is not int or not 0 <= n < 1 << 64 for n in amounts):
                    raise ValueError("Raydium vault amount outside u64")
                reserve = amounts[0] - sum(amounts[1:])
                if reserve <= 0 or str(reserve) != pool["reserve" + str(i)]:
                    raise ValueError("Raydium reserve differs from vault less accrued fees")
            row["parser_pool_state"] = dict(bank_slot=state["bank_slot"], reserve0=pool["reserve0"], reserve1=pool["reserve1"])
    row.update(parser=project, pools=[p["pool_id"] for p in snapshot["pools"]])
    return row


def check_replayed_snapshot(live, replay, account_url, cold_start):
    read = replay["read"]
    number = replay["read_number"]
    if (replay["scope"] != "offline-rpc-baseline-read" or replay["evidence_only"] is not True
            or type(number) is not int or number < 1 or read["source_id"] != hashlib.sha256(account_url.encode()).hexdigest()
            or type(read["session_id"]) is not int or read["session_id"] < 1
            or not isinstance(read["sequences"], list) or len(read["sequences"]) != 4
            or any(type(n) is not int or n < 1 for n in read["sequences"])
            or not re.fullmatch("[a-f0-9]{64}", read["snapshot_sha256"])):
        raise ValueError("offline replay did not select the recorded provider and read")
    # The owner assigns publication epochs, sequence, generation and gap history
    # after decoding. Empty-state startup also checks those fields in full.
    decoded = replay["snapshot"]
    source_ref = {k: v for k, v in live["reference"].items()
                  if k not in {"canonical_epoch", "journal_seq", "online_generation", "writer_epoch"}}
    replay_ref = {k: v for k, v in decoded["reference"].items()
                  if k not in {"canonical_epoch", "journal_seq", "online_generation", "writer_epoch"}}
    if (source_ref != replay_ref or decoded["pools"] != live["pools"] or decoded["source"] != live["source"]
            or (cold_start and decoded != live)):
        raise ValueError("offline RPC evidence differs from the published snapshot")
    return dict(read_number=number, session_id=read["session_id"], calls=len(read["sequences"]),
                raw_records=len(set(read["sequences"])), snapshot_sha256=read["snapshot_sha256"])


def check_solana_replay(target, binary):
    config = json.loads((ROOT / target["owner"] / "config/config-dev.yaml").read_bytes())
    chain, = config["chains"]
    first, second = chain["rpc_urls"]
    if first == second or chain["key"] != target["chain_key"] or chain["genesis_hash"] != target["genesis_hash"]:
        raise ValueError("expected two public mainnet RPC providers")
    with tempfile.TemporaryDirectory(prefix="xone-public-solana-replay-") as tmp:
        directory = Path(tmp)
        rows, samples = [], []
        for account_url, witness in [(first, second), (second, first)]:
            chain["rpc_urls"] = [account_url]
            sample = parser_baselines(binary, config, directory)[chain["key"]]
            samples.append(sample)
            row = check_snapshot(target, dict(chain, rpc_urls=[witness]), sample, config["startup"]["max_baseline_age_ms"])
            rows.append(dict(row, account_rpc=account_url))
        a, b = (s["reference"] for s in samples)
        if (b["block"]["number_or_slot"] <= a["block"]["number_or_slot"] or b["online_generation"] <= a["online_generation"]
                or b["journal_seq"] <= a["journal_seq"] or b["writer_epoch"] <= a["writer_epoch"]):
            raise ValueError("restart did not publish a later bank and owner generation")
        chain["rpc_urls"] = [first, second]
        path = directory / "config-dev.yaml"
        path.write_text(json.dumps(config))
        tool = binary.with_name("source-evidence-rust")
        # A poll may complete after the API sample but before process exit. Walk
        # this private archive backwards and match the published block and provider.
        selection = []
        for sample, row in reversed(list(zip(samples, rows))):
            while True:
                run = subprocess.run([str(tool), "--replay-rpc", "--config", str(path), "--chain", chain["key"], *selection],
                                     capture_output=True, text=True, timeout=60)
                if run.returncode:
                    raise RuntimeError(f"offline replay failed: {run.stderr.strip()}")
                reply = json.loads(run.stdout)
                number = reply["read_number"]
                if type(number) is not int or number < 1 or (selection and str(number) != selection[1]):
                    raise ValueError("offline replay returned an unexpected read number")
                selection = ["--read", str(number - 1)]
                if (reply["read"]["source_id"] == hashlib.sha256(row["account_rpc"].encode()).hexdigest()
                        and reply["snapshot"]["reference"]["block"] == sample["reference"]["block"]):
                    row["offline_replay"] = check_replayed_snapshot(sample, reply, row["account_rpc"], row is rows[0])
                    break
                if number == 1:
                    raise ValueError("archive has no read matching the published bank and provider")
        if rows[1]["offline_replay"]["session_id"] <= rows[0]["offline_replay"]["session_id"]:
            raise ValueError("both reads came from the same WAL session")
        return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--go-binary", type=Path, default=ROOT / "chain-parser-go/bin/chain-parser-go")
    rust_target = ROOT / "chain-parser-rust" / os.environ.get("CARGO_TARGET_DIR", "target")
    parser.add_argument("--rust-binary", type=Path, default=rust_target / "debug/chain-parser-rust")
    targets = json.loads((ROOT / "integration/config/chain-targets.json").read_bytes())["targets"]
    parser.add_argument("--all-owners", action="store_true", help="require a live parser baseline for each selected chain")
    parser.add_argument("--chain", choices=targets, action="append", help="limit this run to the selected chain(s)")
    parser.add_argument("--shared-owner", action="store_true", help="run the selected chains in a single owner process")
    replays = parser.add_mutually_exclusive_group()
    replays.add_argument("--solana-replay", action="store_true", help="restart across two mainnet RPCs and replay both recorded Solana snapshots offline")
    replays.add_argument("--evm-replay", action="store_true", help="record live EVM owners and reproduce their snapshots from sealed RPC responses")
    args = parser.parse_args()
    binaries = {"chain-parser-go": args.go_binary.resolve(), "chain-parser-rust": args.rust_binary.resolve()}
    names = list(dict.fromkeys(args.chain or targets))
    if args.evm_replay:
        if args.chain and any(targets[name]["family"] != "evm" for name in names):
            parser.error("--evm-replay requires EVM chains")
        names = [name for name in names if targets[name]["family"] == "evm"]
    if args.solana_replay:
        if args.shared_owner or (args.chain and names != ["solana"]):
            parser.error("--solana-replay selects Solana mainnet")
        try:
            for row in check_solana_replay(targets["solana"], binaries["chain-parser-rust"]):
                print(json.dumps(row), flush=True)
        except (ValueError, KeyError, TypeError, OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
            print(f"Solana replay FAILED {exc}", file=sys.stderr, flush=True)
            return 1
        return 0
    if args.shared_owner:
        selected = [targets[name] for name in names]
        if len(names) < 2 or len({t["owner"] for t in selected}) != 1:
            parser.error("--shared-owner requires at least two chains owned by the same parser")
        try:
            for row in check_owners(selected, binaries[selected[0]["owner"]], args.evm_replay):
                print(json.dumps(row), flush=True)
        except (ValueError, KeyError, TypeError, OSError, RuntimeError) as exc:
            print(f"shared owner {names} FAILED {exc}", file=sys.stderr, flush=True)
            return 1
        return 0
    failed = False
    for name in names:
        target = targets[name]
        try:
            if args.evm_replay or args.all_owners or "public_pool_probe" not in target:
                row, = check_owners([target], binaries[target["owner"]], args.evm_replay)
            else:
                row = check_public_pool(target)
            print(json.dumps(row), flush=True)
        except (ValueError, KeyError, TypeError, OSError, RuntimeError) as exc:
            print(f"{name} FAILED {exc}", file=sys.stderr, flush=True)
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
