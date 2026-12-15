import copy
from contextlib import contextmanager
import hashlib
import json
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import public_rpc_smoke as smoke


class PublicPoolProbe(unittest.TestCase):
    def setUp(self):
        self.pool = dict(protocol="uniswap-v3", pool="0x" + "1"*40, token0="0x" + "2"*40,
                         token1="0x" + "3"*40, factory="0x" + "4"*40,
                         runtime_sha256=hashlib.sha256(b"\x60\x00").hexdigest())
        self.target = dict(family="evm", chain_id=10, chain_key="evm:10", genesis_hash="0x" + "b"*64,
                           rpc_urls=["https://one.example", "https://two.example"], public_pool_probe=self.pool)
        self.block = dict(number="0x64", timestamp="0xa", hash="0x" + "a"*64, parentHash="0x" + "c"*64)
        self.balance = [37, 55, 10]
        self.change = None
        self.servers = []
        self.chain_id = 10

    def rpc(self, url, method, params):
        self.servers.append(url)
        if self.change == "offline" and url == self.target["rpc_urls"][0]:
            raise OSError("unavailable")
        if method == "eth_chainId":
            return "0x99" if self.change == "chain" else hex(self.chain_id)
        if method == "eth_getBlockByNumber":
            selector, full = params
            self.assertIs(full, False)
            if selector == "0x0":
                return dict(number="0x0", hash="0x" + "0"*64 if self.change == "genesis" else self.target["genesis_hash"])
            self.assertIn(selector, ("finalized", self.block["number"]))
            if self.change == "reorg" and selector != "finalized":
                return dict(self.block, hash="0x" + "f"*64)
            return self.block
        if method == "eth_getCode":
            if params[0] == self.pool['factory'] and self.pool['protocol'] == 'pancake-v3':
                self.assertEqual(params[1], self.block['number'])
                return '0x6002' if self.change == 'factory-code' else '0x6000'
            self.assertEqual(params, [self.pool["pool"], self.block["number"]])
            return "0x6001" if self.change == "code" else "0x6000"
        self.assertEqual(method, "eth_call")
        call, height = params
        self.assertEqual((call["to"], height), (self.pool["pool"], "0x64"))
        words = {
            "0x0dfe1681": [int(self.pool["token0"], 16)],
            "0xd21220a7": [int(self.pool["token1"], 16)],
            "0xc45a0155": [0 if self.change == "factory" else int(self.pool["factory"], 16)],
            "0x0902f1ac": self.balance, "0x3850c7bd": [1 << 96, (1 << 256)-3, 0, 1, 1, 0, 1],
            "0x1a686502": [60],
            "0x540d4918": [1 if self.change == 'lm' else 0],
            "0xddca3f43": [self.pool.get('fee_numerator', 500)],
            "0xd0c93a7c": [3],
            "0x5339c296" + "f" * 64: [(1 << 254) | (1 << 255)],
        }[call["data"]]
        return "0x" + "".join(f"{v:064x}" for v in words)

    def test_reads_pinned_v3_price_and_signed_tick_and_v2_reserves(self):
        with patch.object(smoke, "rpc", self.rpc):
            row = smoke.check_public_pool(self.target)
            self.assertEqual(row["contract_state"], dict(sqrt_price_x96=str(1 << 96), tick=-3, liquidity="60"))
            self.pool["protocol"] = "pancake-v2"
            self.assertEqual(smoke.check_public_pool(self.target)["contract_state"], dict(reserve0="37", reserve1="55"))

    def test_pancake_v3_probe_rejects_nonzero_lm_and_changed_factory(self):
        self.pool.update(protocol='pancake-v3', fee_numerator=500,
                         factory_runtime_sha256=self.pool['runtime_sha256'])
        with patch.object(smoke, 'rpc', self.rpc):
            self.assertEqual(smoke.check_public_pool(self.target)['contract_state']['fee_protocol'], 0)
            for changed, reason in (('lm', 'execution scope'), ('factory-code', 'factory runtime')):
                self.change = changed
                with self.subTest(changed=changed), self.assertRaisesRegex(RuntimeError, reason):
                    smoke.check_public_pool(self.target)

    def test_checks_v3_quote_ticks_and_rejects_a_changed_published_tick(self):
        config = dict(tick_word_radius=0, tick_read_batch_size=2, max_initialized_ticks=256)
        chain = dict(rpc_urls=[self.target['rpc_urls'][1]], pools=[dict(
            id=self.pool['pool'], protocol=self.pool['protocol'], token0=self.pool['token0'],
            token1=self.pool['token1'], v3=config)])
        self.target['owner'] = 'chain-parser-go'
        ref = dict(chain_key='evm:10', number_or_slot=100, timestamp_ms=10000,
                   hash=self.block['hash'], parent_hash=self.block['parentHash'])
        tick_data = [dict(tick=-6, liquidity_gross='60', liquidity_net='3'),
                     dict(tick=-3, liquidity_gross='70', liquidity_net='-7')]
        v3 = dict(sqrt_price_x96=str(1 << 96), tick=-3, liquidity='60', tick_spacing=3, ticks=tick_data,
                  tick_words=[dict(word_pos=-1, bitmap=str((1 << 254) | (1 << 255)))])
        snapshot = dict(reference=dict(block=ref, owner_service=self.target['owner']), pools=[dict(
            pool_id=self.pool['pool'], protocol=self.pool['protocol'], token0=self.pool['token0'],
            token1=self.pool['token1'], chain_key='evm:10', v3=v3)])

        def reply(url, requests, method):
            self.assertEqual((url, method), (chain['rpc_urls'][0], 'V3 tick batch'))
            self.assertEqual([row['params'] for row in requests], [[dict(
                to=self.pool['pool'], data='0xf30dba93' + f'{index % (1 << 256):064x}'), '0x64'] for index in (-6, -3)])
            values = [[60, 3, 0, 0, 0, 0, 0, 1], [70, (1 << 256) - 7, 0, 0, 0, 0, 0, 1]]
            return [dict(jsonrpc='2.0', id=i, result='0x' + ''.join(f'{value:064x}' for value in values[i-1]))
                    for i in (2, 1)]

        with patch.object(smoke, 'rpc', self.rpc), patch.object(smoke, 'rpc_reply', reply), \
                patch.object(smoke.time, 'time', return_value=10):
            result = smoke.check_snapshot(self.target, chain, snapshot, 10000, verify_v3_ticks=True)
            self.assertEqual(result['contract_state'], v3)
            tick_data[1]['liquidity_net'] = '-8'
            with self.assertRaisesRegex(ValueError, 'parser pool state differs'):
                smoke.check_snapshot(self.target, chain, snapshot, 10000, verify_v3_ticks=True)

    def test_conflicting_runtime_factory_or_header_cannot_be_masked_by_fallback(self):
        for self.change in ("chain", "genesis", "code", "factory", "reorg"):
            self.servers.clear()
            with self.subTest(change=self.change), patch.object(smoke, "rpc", self.rpc), self.assertRaises(RuntimeError):
                smoke.check_public_pool(self.target)
            self.assertEqual(set(self.servers), {self.target["rpc_urls"][0]})

    def test_v3_multicall_binds_runtime_height_and_order(self):
        url, _ = self.target['rpc_urls']
        pool = self.pool['pool']
        profile = 'evm:42161'
        multicall, _ = smoke.V3_MULTICALL[profile]
        seen = []
        reply = [100, 64, 2, 64, 352, 256, 60, 3, 0, 0, 0, 0, 0, 1,
                 256, 70, (1 << 256) - 7, 0, 0, 0, 0, 0, 1]

        def rpc(endpoint, method, params):
            self.assertEqual(endpoint, url)
            if method == 'eth_getCode':
                self.assertEqual(params, [multicall, '0x64'])
                return '0x6000'
            if params[0]['to'] != multicall:
                return self.rpc(endpoint, method, params)
            call, height = params
            self.assertEqual((method, height), ('eth_call', '0x64'))
            self.assertTrue(call['data'].startswith('0x252dba42'))
            body = smoke.decode_abi_words('0x' + call['data'][10:], 'aggregate input', 14)
            self.assertEqual(body[:4], [32, 2, 64, 224])
            for offset, tick in ((4, -6), (9, -3)):
                self.assertEqual(body[offset:offset+3], [int(pool, 16), 64, 36])
                encoded = ''.join(f'{word:064x}' for word in body[offset+3:offset+5])
                self.assertEqual(encoded, 'f30dba93' + f'{tick % (1 << 256):064x}' + '0'*56)
            seen.append(call['data'])
            return '0x' + ''.join(f'{word:064x}' for word in reply)

        config = dict(tick_word_radius=0, tick_read_batch_size=1, max_initialized_ticks=256,
                      multicall_witness=profile)
        with patch.object(smoke, 'rpc', rpc):
            with self.assertRaisesRegex(RuntimeError, 'runtime differs'):
                smoke.v3_tick_state(url, pool, '0x64', -3, config)
            self.assertFalse(seen)
            with patch.dict(smoke.V3_MULTICALL, {profile: (multicall, self.pool['runtime_sha256'])}):
                ticks = smoke.v3_tick_state(url, pool, '0x64', -3, config)['ticks']
                self.assertEqual([tick['liquidity_net'] for tick in ticks], ['3', '-7'])
                self.assertEqual(len(seen), 1)
                reply[0] += 1
                with self.assertRaisesRegex(RuntimeError, 'execution height'):
                    smoke.v3_tick_state(url, pool, '0x64', -3, config)

    def test_fallback_rechecks_identity_and_reads_state_from_the_responding_provider(self):
        self.change = "offline"
        with patch.object(smoke, "rpc", self.rpc):
            row = smoke.check_public_pool(self.target)
        self.assertEqual(row["rpc"], self.target["rpc_urls"][1])
        self.assertEqual(row["block"]["hash"], self.block["hash"])

    def test_fixed_height_must_equal_parser_reference(self):
        with patch.object(smoke, "rpc", self.rpc):
            expected = smoke.block_from_provider(self.target, self.target["rpc_urls"][0], None)
            row = smoke.check_public_pool(self.target, expected=expected)
            self.assertEqual(row["block"], expected)
            with self.assertRaisesRegex(RuntimeError, "parser block differs"):
                smoke.check_public_pool(self.target, expected=dict(expected, parent_hash="0x" + "e" * 64))

    def test_fixed_pool_witness_can_lookup_the_genesis_by_hash(self):
        url, = self.target["rpc_urls"][:1]
        with patch.object(smoke, "rpc", self.rpc):
            expected = smoke.block_from_provider(self.target, url, None)

        def rpc_without_numbered_genesis(endpoint, method, params):
            if method == "eth_getBlockByNumber" and params == ["0x0", False]:
                raise ValueError("numbered genesis unavailable")
            if method == "eth_getBlockByHash":
                self.assertEqual(params, [self.target["genesis_hash"], False])
                return dict(number="0x0", hash=self.target["genesis_hash"])
            return self.rpc(endpoint, method, params)

        with patch.object(smoke, "rpc", rpc_without_numbered_genesis):
            self.assertEqual(smoke.check_public_pool(self.target, expected=expected, urls=[url])["block"], expected)
            with self.assertRaisesRegex(RuntimeError, "numbered genesis unavailable"):
                smoke.check_public_pool(self.target, urls=[url])

    def test_ethereum_owner_reserves_must_match_finalized_contract(self):
        self.chain_id = 1
        target = dict(self.target, chain_key="evm:1", chain_id=1, owner="chain-parser-go",
                      public_pool_probe=dict(self.pool, protocol="uniswap-v2-complete"))
        chain = dict(rpc_urls=target["rpc_urls"], pools=[dict(
            id=self.pool["pool"], protocol="uniswap-v2-complete", token0=self.pool["token0"], token1=self.pool["token1"],
            v2=dict(expected_factory=self.pool["factory"], expected_code_sha256=self.pool["runtime_sha256"]))])
        with patch.object(smoke, "rpc", self.rpc), patch.object(smoke.time, "time", return_value=11):
            block = smoke.block_from_provider(target, chain["rpc_urls"][0], None)
            pool = dict(pool_id=self.pool["pool"], chain_key=target["chain_key"], protocol="uniswap-v2-complete",
                        token0=self.pool["token0"], token1=self.pool["token1"], reserve0="37", reserve1="55")
            snapshot = dict(reference=dict(owner_service=target["owner"], block=block), pools=[pool])
            row = smoke.check_snapshot(target, chain, snapshot, 10000)
            self.assertEqual(row["contract_state"], dict(reserve0="37", reserve1="55"))
            self.assertEqual(row["rpc"], chain["rpc_urls"][1])
            different_pool = dict(target, public_pool_probe=dict(target["public_pool_probe"], pool="0x" + "9" * 40))
            with self.assertRaisesRegex(ValueError, "differs from the public pool probe"):
                smoke.check_snapshot(different_pool, chain, snapshot, 10000)
            pool["reserve1"] = "56"
            with self.assertRaisesRegex(ValueError, "same-block contract"):
                smoke.check_snapshot(target, chain, snapshot, 10000)

    def test_invalid_block_hash_cannot_bind_a_contract_observation(self):
        self.block["hash"] = "0xabc"
        with patch.object(smoke, "rpc", self.rpc), self.assertRaisesRegex(RuntimeError, "invalid EVM block hash"):
            smoke.check_public_pool(self.target)

    def test_invalid_v2_width_is_rejected(self):
        self.pool["protocol"] = "pancake-v2"
        self.balance[0] = 1 << 112
        with patch.object(smoke, "rpc", self.rpc), self.assertRaisesRegex(RuntimeError, "invalid V2 reserve encoding"):
            smoke.check_public_pool(self.target)

    def test_owner_templates_pin_the_deployment_and_keep_native_commitments(self):
        import json
        targets = json.loads((smoke.ROOT / "integration/config/chain-targets.json").read_bytes())["targets"]
        config = json.loads((smoke.ROOT / "chain-parser-go/config/config-dev.yaml").read_bytes())
        for target in targets.values():
            if "public_pool_probe" not in target:
                continue
            with self.subTest(chain=target["chain_key"]):
                base, = config["chains"]
                chain = smoke.probe_owner_chain(base, target)
                pool, = chain["pools"]
                probe = target["public_pool_probe"]
                self.assertEqual((chain["key"], chain["genesis_hash"]), (target["chain_key"], target["genesis_hash"]))
                self.assertEqual((pool["id"], pool["protocol"]), (probe["pool"], probe["protocol"]))
                self.assertEqual(chain["rpc_urls"], target["rpc_urls"][:2])
                self.assertNotIn("proof_rpc_url", chain)
                self.assertEqual(chain["block_integrity"], "known-evm-native-commitments-v2")
                self.assertEqual(chain["confirmation_tag"], "finalized")
                if pool["protocol"] == "uniswap-v3":
                    self.assertEqual(pool["v3"]["tick_read_concurrency"], 4)
                    expected_batch = {"evm:8453": 1, "evm:137": 10}.get(chain["key"], 16)
                    self.assertEqual(pool["v3"]["tick_read_batch_size"], expected_batch)
                if chain["key"] == "evm:1":
                    self.assertEqual(chain["pools"], base["pools"])

    def test_pool_from_different_chain_cannot_match_by_address(self):
        chain = {"pools": [{"id": "pool", "token0": "a", "token1": "b", "protocol": "pancake-v2"}]}
        pool = dict(pool_id="pool", protocol="pancake-v2", token0="a", token1="b", chain_key="evm:10")
        target = dict(owner="chain-parser-go", chain_key="evm:8453")
        snapshot = dict(pools=[pool], reference=dict(owner_service="chain-parser-go", block={"chain_key": "evm:8453"}))
        with self.assertRaisesRegex(ValueError, "pool scope differs"):
            smoke.check_snapshot(target, chain, snapshot, 1200000)

    def test_solana_snapshot_binds_vault_reserves_to_its_account_bank(self):
        key = "solana:mainnet-beta"
        target = dict(owner="chain-parser-rust", chain_key=key)
        chain = dict(rpc_urls=["primary", "secondary"], pools=[
            dict(id="pool", protocol="raydium-cpmm-creator", token0="a", token1="b")])
        state = dict(bank_slot=44, raw_vault0=40, raw_vault1=50, fund_fees0=1, fund_fees1=1,
                     protocol_fees0=2, protocol_fees1=2, creator_fees0=3, creator_fees1=3)
        block = dict(chain_key=key, number_or_slot=44, timestamp_ms=10000)
        pool = dict(pool_id="pool", protocol="raydium-cpmm-creator", chain_key=key, token0="a", token1="b",
                    reserve0="34", reserve1="44", raydium_cpmm=state)
        snapshot = dict(pools=[pool], reference=dict(owner_service=target["owner"], block=block))
        with patch.object(smoke, "check_block", return_value={"block": block}), patch.object(smoke.time, "time", return_value=10):
            row = smoke.check_snapshot(target, chain, snapshot, 120000)
            self.assertEqual(row["parser_pool_state"], dict(bank_slot=44, reserve0="34", reserve1="44"))
            for changed in (dict(bank_slot=45), dict(fund_fees0=0), dict(raw_vault1=1 << 64), dict(creator_fees0=50)):
                with self.subTest(changed=changed), patch.dict(state, changed), self.assertRaises(ValueError):
                    smoke.check_snapshot(target, chain, snapshot, 120000)

    def test_offline_read_binds_published_state_call_count_and_provider(self):
        live = dict(source="RPC", reference=dict(writer_epoch=1, scope_hash="scope", block=dict(number_or_slot=44)),
                    pools=[dict(reserve0="34")], history_gaps=[])
        replay = dict(scope="offline-rpc-baseline-read", evidence_only=True, read_number=3, snapshot=copy.deepcopy(live),
                      read=dict(session_id=2, source_id=hashlib.sha256(b"provider").hexdigest(),
                                sequences=[1, 2, 3, 3], snapshot_sha256="f"*64))
        receipt = smoke.check_replayed_snapshot(live, replay, "provider", True)
        self.assertEqual((receipt["calls"], receipt["raw_records"], receipt["read_number"]), (4, 3, 3))
        live["reference"]["writer_epoch"] = 2
        live["history_gaps"].append({"from": 40})
        smoke.check_replayed_snapshot(live, replay, "provider", False)
        with self.assertRaises(ValueError):
            smoke.check_replayed_snapshot(live, replay, "provider", True)
        for obj, changes in [(replay, dict(evidence_only=False)), (replay["read"], dict(sequences=[1, 2, 3])),
                             (replay["read"], dict(source_id="0"*64)), (replay["snapshot"]["reference"], dict(scope_hash="new")),
                             (replay["snapshot"], dict(pools=[dict(reserve0="35")]))]:
            with self.subTest(changes=changes), patch.dict(obj, changes), self.assertRaises(ValueError):
                smoke.check_replayed_snapshot(live, replay, "provider", False)

    def test_shared_first_baselines_are_checked_and_frozen_without_waiting_for_slow_chains(self):
        configured = json.loads((smoke.ROOT / "integration/config/chain-targets.json").read_bytes())["targets"]
        targets = [configured["ethereum"], configured["optimism"]]
        slow, fast = [t["chain_key"] for t in targets]
        started, other_checked = threading.Event(), threading.Event()
        snapshots = {key: {"key": key} for key in (slow, fast)}
        first_poll = True

        @contextmanager
        def owner(binary, config, directory):
            root = directory / "state"
            config["state"]["path"] = str(root)
            folders = {k: root / "raw-evidence" / k.replace(":", "-") for k in snapshots}
            for folder in folders.values():
                folder.mkdir(parents=True)
                (folder / "first.raw").write_bytes(b"first")

            def read(path):
                nonlocal first_poll
                if path == f"/internal/chains/{slow}/baseline":
                    if first_poll:
                        first_poll = False
                        raise TimeoutError
                    self.assertTrue(started.wait(3))
                    (folders[fast] / "later.raw").write_bytes(b"second finalized")
                    return snapshots[slow]
                self.assertEqual(path, f"/internal/chains/{fast}/baseline")
                return snapshots[fast]

            yield Mock(**{"poll.return_value": None}), read, None

        def check(target, chain, snapshot, age):
            key = chain["key"]
            self.assertEqual(key, target["chain_key"])
            self.assertIs(snapshot, snapshots[key])
            if key == fast:
                started.set()
                self.assertTrue(other_checked.wait(3))
            else:
                other_checked.set()
            return {"chain": key}

        def replay(binary, cfg, live, folder, *, archive):
            self.assertEqual(snapshots, live)
            for key in live:
                pinned = archive / key.replace(":", "-")
                self.assertEqual([p.name for p in pinned.iterdir()], ["first.raw"])
                self.assertEqual((pinned / "first.raw").read_bytes(), b"first")
            return {key: {"digest": key} for key in live}

        with patch.object(smoke, "owner_process", owner), patch.object(smoke.time, "sleep"), \
                patch.object(smoke, "check_snapshot", side_effect=check) as checks, \
                patch.object(smoke, "replay_evm_baselines", side_effect=replay):
            rows = smoke.check_owners(targets, Path("parser"), evm_replay=True)
        self.assertEqual(checks.call_count, 2)
        self.assertEqual(rows, [{"chain": key, "offline_replay": {"digest": key}} for key in (slow, fast)])

    def test_frozen_window_keeps_conflicts_and_rejects_bad_seals(self):
        from replay_beacon_window import provider_id, read_window

        url = "https://example.invalid"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / "raw-evidence/evm-1"
            folder.mkdir(parents=True)
            for name in ("a.raw", "b.raw", "unfinished.tmp"):
                (folder / name).write_bytes(b"{}")
            smoke.freeze_evm_window({"state": {"path": tmp}}, "evm:1", root / "pin")
            frozen = root / "pin/evm-1"
            self.assertEqual({p.name for p in frozen.iterdir()}, {"a.raw", "b.raw"})
            with self.assertRaisesRegex(ValueError, "CAPTURE_ENVELOPE"):
                read_window(frozen, [url])
            replies = [("eth_getBlockByNumber", ["finalized", False],
                        json.dumps({"jsonrpc": "2.0", "id": 1, "result": number}).encode(), 200)
                       for number in ("0x10", "0x11")]
            with patch("replay_beacon_window.sealed_payload", return_value=({"ProviderID": provider_id(url)}, b"", {})), \
                    patch("replay_beacon_window.rpc_observation", side_effect=replies), \
                    self.assertRaisesRegex(ValueError, "AMBIGUOUS_CAPTURE_RESULT"):
                read_window(frozen, [url])

    def test_evm_replay_remaps_proof_provider_and_requires_every_source(self):
        from replay_beacon_window import ArchiveRPC, provider_id

        urls = ["https://one.example", "https://two.example", "https://proof.example"]
        pool = dict(id="pool", v3=dict(tick_read_batch_size=16))
        config = dict(state=dict(path="/live"), chains=[dict(key="evm:1", rpc_urls=urls[:2], proof_rpc_url=urls[2], pools=[pool])])
        expected = {"evm:1": {"pools": [dict(pool_id=pool["id"], v3=dict(ticks=[-1, 1]))]}}
        sources = {provider_id(url): ArchiveRPC(provider_id(url)) for url in urls}
        local = {source: f"http://127.0.0.1:{3000+i}" for i, source in enumerate(sources)}
        for source in sources.values():
            source.served = 1
        primary = sources[provider_id(urls[0])]
        primary.served_batches = 1

        def baseline(binary, cfg, directory):
            chain, = cfg["chains"]
            self.assertEqual(chain["rpc_urls"], [local[provider_id(url)] for url in urls[:2]])
            self.assertEqual(chain["proof_rpc_url"], local[provider_id(urls[2])])
            return copy.deepcopy(expected)

        with patch("replay_beacon_window.read_window", return_value=(sources, {})), \
                patch.object(ArchiveRPC, "start", lambda rpc: local[rpc.source]), \
                patch.object(smoke, "parser_baselines", side_effect=baseline) as parser:
            args = (Path("parser"), config, expected, Path("/offline"))
            row = smoke.replay_evm_baselines(*args)["evm:1"]
            self.assertEqual(len(row["providers"]), 3)
            self.assertEqual([item["replayed_batches"] for item in row["providers"]], [1, 0, 0])
            self.assertEqual(config["chains"][0]["rpc_urls"], urls[:2])
            primary.served_batches = 0
            with self.assertRaisesRegex(ValueError, "did not use a recorded tick batch"):
                smoke.replay_evm_baselines(*args)
            primary.served_batches = 1
            source = sources[provider_id(urls[1])]
            for served, trace in [(0, []), (1, [{"error": "UNRECORDED_RPC_REQUEST"}])]:
                source.served, source.trace = served, trace
                with self.assertRaisesRegex(ValueError, "unrecorded read or skipped"):
                    smoke.replay_evm_baselines(*args)
            parser.side_effect = lambda *_: {"evm:1": {"pools": []}}
            with self.assertRaisesRegex(ValueError, "differs"):
                smoke.replay_evm_baselines(*args)
