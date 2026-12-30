from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import v2_small_quote_oracle as oracle
from joint_quote_window import digest, retained_path_binding


class CompleteV2OracleTest(unittest.TestCase):
    def setUp(self):
        self.block = dict(chain_key="evm:56", number_or_slot=101, hash="0x" + "ab" * 32, timestamp_ms=9000)
        self.swap = dict(raw_balance0="798", raw_balance1="798", block_timestamp_last=8,
                         price0_cumulative_last="0", price1_cumulative_last="0", unlocked=True,
                         factory_code_sha256=oracle.PANCAKE_FACTORY_CODE, bank_block_number=101,
                         bank_block_hash=self.block["hash"], bank_unix_timestamp=9)
        self.pool = dict(pool_id="0x" + "11" * 20, chain_key="evm:56", protocol="pancake-v2",
                         token0="0x" + "22" * 20, token1="0x" + "33" * 20, token_behavior="standard",
                         reserve0="798", reserve1="798", fee_numerator=25, fee_denominator=10000,
                         adapter_version="pancake-v2/core-1",
                         v2=dict(factory=oracle.PANCAKE_FACTORY, code_sha256=oracle.PANCAKE_PAIR_CODE,
                                 swap=self.swap))

    def prove(self, exact_out=True, zero=True, pin=None, target="399", sell_amount="800"):
        p = self.pool
        sell, buy = (p["token0"], p["token1"]) if zero else (p["token1"], p["token0"])
        req = dict(chainKey=p["chain_key"], sellToken=sell, buyToken=buy)
        if exact_out:
            req.update(kind="EXACT_OUT", buyAmount=target, maxSellAmount="3000")
        else:
            req.update(kind="EXACT_IN", sellAmount=sell_amount)
        paths = [[dict(protocol=p["protocol"], pool_id=p["pool_id"], zero_for_one=zero, to=buy)]]
        snapshot = dict(reference=dict(block=self.block), pools=[p])
        scope = dict(retainedAllocationScope=dict(pathCount=1, maxSplits=1, gridParts=1,
                                                  pathOrderSha256=retained_path_binding(paths)),
                     retainedAllocationV2PoolStateSha256=pin or digest(["xone-retained-v2-pool-state/2", [p]]))
        sample = dict(snapshotRef=snapshot["reference"], scopeBinding=scope, scopeSha256=digest(scope),
                      requestSha256=digest(req), retainedAllocationPaths=paths, inputAtoms=sell_amount)
        return oracle.prove(req, sample, snapshot)["bestAtoms"]

    def use_complete_uniswap(self):
        self.block["chain_key"] = "evm:1"
        self.pool.update(chain_key="evm:1", protocol="uniswap-v2-complete",
                         adapter_version="uniswap-v2/core-1.0.1-full-swap-1",
                         reserve0="1994", reserve1="1994", fee_numerator=3, fee_denominator=1000)
        self.pool["v2"].update(factory="0x" + "44" * 20, code_sha256=oracle.UNISWAP_PAIR_CODE)
        self.swap.update(factory_code_sha256=oracle.UNISWAP_FACTORY_CODE,
                         raw_balance0="1994", raw_balance1="1994")

    def test_complete_uniswap_uses_strict_inverse_and_raw_balances(self):
        self.use_complete_uniswap()
        for zero in (True, False):
            self.assertEqual(self.prove(False, zero, sell_amount="2000"), "997")
            self.assertEqual(self.prove(True, zero, target="997"), "2001")
        pin = digest(["xone-retained-v2-pool-state/2", [self.pool]])
        self.swap["raw_balance0"] = "1980"
        with self.assertRaisesRegex(ValueError, "pinned pool state"):
            self.prove(pin=pin)
        with self.assertRaisesRegex(ValueError, "no complete allocation"):
            self.prove(target="997")

    def test_complete_uniswap_requires_full_state_and_matching_code(self):
        self.use_complete_uniswap()
        p = self.pool
        legacy = digest(["xone-retained-v2-pool-state/1", [[
            p["pool_id"], p["chain_key"], p["protocol"], p["token0"], p["token1"],
            "1994", "1994", 3, 1000, p["adapter_version"], "standard"]]])
        with self.assertRaisesRegex(ValueError, "pinned pool state"):
            self.prove(pin=legacy)
        self.swap["factory_code_sha256"] = oracle.PANCAKE_FACTORY_CODE
        with self.assertRaisesRegex(ValueError, "invalid complete Uniswap"):
            self.prove()
        p["v2"].pop("swap")
        with self.assertRaisesRegex(ValueError, "invalid V2 swap state"):
            self.prove(pin=legacy)

    def test_pancake_uses_strict_inverse_even_at_an_exact_division(self):
        for zero in (True, False):
            self.assertEqual(self.prove(False, zero), "399")
            self.assertEqual(self.prove(True, zero), "801")

    def test_complete_state_cannot_downgrade_to_reserves_only(self):
        p = self.pool
        legacy = digest(["xone-retained-v2-pool-state/1", [[
            p["pool_id"], "evm:56", "pancake-v2", p["token0"], p["token1"],
            "798", "798", 25, 10000, "pancake-v2/core-1", "standard"]]])
        with self.assertRaisesRegex(ValueError, "pinned pool state"):
            self.prove(pin=legacy)
        pin = digest(["xone-retained-v2-pool-state/2", [p]])
        self.swap["raw_balance0"] = "799"
        with self.assertRaisesRegex(ValueError, "pinned pool state"):
            self.prove(pin=pin)
        p["v2"].pop("swap")
        self.assertEqual(self.prove(pin=legacy), "801")
        p["v2"] = None
        self.assertEqual(self.prove(pin=legacy), "801")

    def test_rejects_invalid_full_state_even_if_repinned(self):
        for key, value in [("unlocked", False), ("bank_unix_timestamp", 10),
                           ("bank_block_hash", "0x" + "cd" * 32), ("bank_block_number", 102),
                           ("factory_code_sha256", "0" * 64), ("raw_balance0", str(2**112)),
                           ("raw_balance1", "790")]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.pool["v2"]["swap"] = {**self.swap, key: value}
                self.prove()

    def test_shared_pair_synchronizes_donation_on_first_use_only(self):
        path = [dict(pool_id="p", zero_for_one=True)]
        fees = {"p": (25, 10000, True)}
        state = {"p": ((100, 100), (100, 200))}
        for exact_out, first, second, synced in [(False, 9, 15, (110, 191)), (True, 12, 7, (112, 190))]:
            value, updated = oracle.apply_path(path, 10, state, fees, exact_out)
            self.assertEqual((value, updated["p"]), (first, (synced, synced)))
            value, _ = oracle.apply_path(path, 10, updated, fees, exact_out)
            self.assertEqual(value, second)

    def test_deferred_path_is_not_treated_as_independent_oracle_leg(self):
        self.use_complete_uniswap()
        pool = self.pool
        sell, buy = pool["token0"], pool["token1"]
        request = dict(chainKey=pool["chain_key"], sellToken=sell, buyToken=buy,
                       kind="EXACT_IN", sellAmount="10")
        paths = [[dict(protocol=pool["protocol"], pool_id=pool["pool_id"],
                       zero_for_one=True, to=buy)],
                 [dict(protocol=pool["protocol"], pool_id=pool["pool_id"],
                       zero_for_one=True, to=buy)]]
        snapshot = dict(reference=dict(block=self.block), pools=[pool])
        scope = dict(retainedAllocationScope=dict(pathCount=2, maxSplits=2, gridParts=1,
                                                  deferredPathCount=1,
                                                  pathOrderSha256=retained_path_binding(paths)),
                     retainedAllocationV2PoolStateSha256=digest(["xone-retained-v2-pool-state/2", [pool]]))
        sample = dict(snapshotRef=snapshot["reference"], scopeBinding=scope,
                      scopeSha256=digest(scope), requestSha256=digest(request),
                      retainedAllocationPaths=paths, inputAtoms="10")
        self.assertIsNone(oracle.prove(request, sample, snapshot))
