from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import v2_small_quote_oracle as oracle
from joint_quote_window import digest, retained_path_binding


class PancakeOracleTest(unittest.TestCase):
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

    def prove(self, exact_out=True, zero=True, pin=None):
        p = self.pool
        sell, buy = (p["token0"], p["token1"]) if zero else (p["token1"], p["token0"])
        req = dict(chainKey="evm:56", sellToken=sell, buyToken=buy)
        if exact_out:
            req.update(kind="EXACT_OUT", buyAmount="399", maxSellAmount="900")
        else:
            req.update(kind="EXACT_IN", sellAmount="800")
        paths = [[dict(protocol=p["protocol"], pool_id=p["pool_id"], zero_for_one=zero, to=buy)]]
        snapshot = dict(reference=dict(block=self.block), pools=[p])
        scope = dict(retainedAllocationScope=dict(pathCount=1, maxSplits=1, gridParts=1,
                                                  pathOrderSha256=retained_path_binding(paths)),
                     retainedAllocationV2PoolStateSha256=pin or digest(["xone-retained-v2-pool-state/2", [p]]))
        sample = dict(snapshotRef=snapshot["reference"], scopeBinding=scope, scopeSha256=digest(scope),
                      requestSha256=digest(req), retainedAllocationPaths=paths, inputAtoms="800")
        return oracle.prove(req, sample, snapshot)["bestAtoms"]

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
