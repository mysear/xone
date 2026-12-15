from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import joint_quote_window as joint


def shared_case(prefix, exact_out, common, *arms, reuse=False, common_reserves=(100, 100), branch_reserve=100):
    """Pin a shared graph with a reverse-oriented second pair."""
    reference = dict(block=dict(chain_key="evm:1", number_or_slot=51, hash="block-51", timestamp_ms=1000),
                     writer_epoch=2, canonical_epoch=4, online_generation=5)
    pools = []

    def edge(name, token_in, token_out, reverse=False):
        token0, token1 = (token_out, token_in) if reverse else (token_in, token_out)
        r0, r1 = common_reserves if name == "common" else (branch_reserve, branch_reserve)
        pools.append([name, "evm:1", "uniswap-v2", token0, token1, str(r0), str(r1), 3, 1000, "v2", "standard"])
        return dict(pool_id=name, protocol="uniswap-v2", zero_for_one=not reverse, to=token_out)

    shared = edge("common", "A", "M") if prefix else edge("common", "M", "B")
    tokens = ("M", "B") if prefix else ("A", "M")
    count = len(arms)
    edges = [edge(f"pair-{i}", *tokens, reverse=i == 1) for i in range(count)]
    paths = [[shared, arm] if prefix else [arm, shared] for arm in edges]

    def step(hop, amounts, origins, prior):
        return dict(edges=[hop], amountIn=str(amounts[0]), amountOut=str(amounts[1]),
                    inputFromSteps=origins, poolStateFromSteps=prior)

    main = step(shared, common, [] if prefix else list(range(count)), [])
    origins = [0] if prefix else []
    branches = [step(hop, amounts, origins, []) for hop, amounts in zip(edges, arms)]
    if reuse:
        branches[1] = step(edges[0], arms[1], origins, [1 if prefix else 0])
    steps = [main, *branches] if prefix else [*branches, main]
    spent = common[0] if prefix else sum(amount for amount, _ in arms)
    gross = sum(amount for _, amount in arms) if prefix else common[1]
    request = dict(chainKey="evm:1", sellToken="A", buyToken="B", verification="FAST")
    if exact_out:
        request.update(kind="EXACT_OUT", buyAmount=str(gross), maxSellAmount=str(max(100, spent)))
    else:
        request.update(kind="EXACT_IN", sellAmount=str(spent))
    scope = dict(retainedAllocationScope=dict(pathCount=count, maxSplits=count, gridParts=8,
                                              pathOrderSha256=joint.retained_path_binding(paths)),
                 retainedAllocationV2PoolStateSha256=joint.digest(["xone-retained-v2-pool-state/1", pools]))
    keys = ("pool_id", "chain_key", "protocol", "token0", "token1", "reserve0", "reserve1",
            "fee_numerator", "fee_denominator", "adapter_version", "token_behavior")
    snapshot = dict(reference=reference, pools=[dict(zip(keys, row)) for row in pools])
    sample = dict(snapshotRef=reference, requestSha256=joint.digest(request), scopeBinding=scope,
                  scopeSha256=joint.digest(scope), retainedAllocationPaths=paths, inputAtoms=str(spent),
                  outputAtoms=str(gross), priced=False, sharedSteps=steps,
                  sharedRouteKind="SHARED_PREFIX" if prefix else "SHARED_SUFFIX")
    return dict(request=request, v2OracleSnapshot=snapshot), sample


class SharedV2WindowTest(unittest.TestCase):
    def test_gap_includes_the_single_common_swap(self):
        # Splitting 20 units as 3+17 returns 16 versus 18 at 10+10.
        # Buying 20 costs 25 versus 23 at 9+11. The common swap can amplify the gap.
        for prefix, exact_out, common, observed, best in (
                (True, False, (26, 20), 16, 18), (False, False, (16, 13), 13, 15),
                (True, True, (34, 25), 34, 30), (False, True, (20, 16), 25, 23)):
            arms = ((4, 3), (21, 17)) if exact_out else ((3, 2), (17, 14))
            case, sample = shared_case(prefix, exact_out, common, *arms)
            with self.subTest(prefix=prefix, exact_out=exact_out):
                self.assertIsNone(joint.oracle_gap(case, sample))
                result = joint.shared_v2_oracle(case, sample)
                self.assertEqual((result["replayedSteps"], result["replayedHops"]), (3, 3))
                gap = result["gap"]
                self.assertEqual(gap["basis"], "raw-fixed-shared-branches")
                self.assertEqual((gap["observedAtoms"], gap["bestAtoms"]), (str(observed), str(best)))
                self.assertEqual(gap["gapAtoms"], str(abs(observed - best)))
                self.assertEqual(gap["evaluations"], 19)

    def test_conserving_intermediate_tamper_fails_independent_replay(self):
        for prefix, exact_out, common, first, second, totals in (
                (True, False, (26, 21), (4, 2), (17, 14), (26, 16)),
                (False, True, (21, 16), (4, 4), (21, 17), (25, 16))):
            case, sample = shared_case(prefix, exact_out, common, first, second)
            self.assertEqual(joint.shared_settlement(case["request"], sample["sharedSteps"],
                             sample["retainedAllocationPaths"], sample["sharedRouteKind"]), totals)
            with self.subTest(prefix=prefix), self.assertRaises(ValueError):
                joint.shared_v2_oracle(case, sample)

    def test_repeated_pair_uses_prior_balances_in_execution_order(self):
        # 3 -> 2 moves the reserves to 103/98. Selling 17 now returns 13, not 14.
        # Buying 3 moves reserves to 104/97. Buying 17 next requires 23, not 21.
        for prefix, exact_out, common, first, second, stale in (
                (True, False, (26, 20), (3, 2), (17, 13), (17, 14)),
                (False, True, (20, 16), (4, 3), (23, 17), (21, 17))):
            case, sample = shared_case(prefix, exact_out, common, first, second, reuse=True)
            result = joint.shared_v2_oracle(case, sample)
            self.assertEqual(result["replayedSteps"], 3)
            self.assertIsNone(result["gap"])
            with self.subTest(prefix=prefix), self.assertRaises(ValueError):
                joint.shared_v2_oracle(*shared_case(prefix, exact_out, common, first, stale, reuse=True))

    def test_exact_out_triple_limit_applies_to_the_intermediate_target_only(self):
        # Buying 100 from the common pair needs 512 or 513 intermediate atoms.
        cases = [(510, 512, [(207, 171), (207, 171), (206, 170)], 130305),
                 (511, 513, [(207, 171)] * 3, None),
                 (510, 512, [(346, 256)] * 2, None)]
        for reserve, target, arms, expected in cases:
            inputs = shared_case(False, True, (target, 100), *arms,
                                 common_reserves=(reserve, 200), branch_reserve=1000)
            with self.subTest(target=target, branches=len(arms)):
                result = joint.shared_v2_oracle(*inputs)
                self.assertEqual(result["replayedSteps"], len(arms) + 1)
                self.assertEqual(result["gap"] and result["gap"]["evaluations"], expected)

    def test_enumeration_limit_and_priced_quotes_still_require_replay(self):
        case, sample = shared_case(False, False, (57, 36), (3, 2), (125, 55))
        self.assertEqual(joint.shared_v2_oracle(case, sample)["gap"]["bestAtoms"], "43")
        sample["priced"] = True
        large = shared_case(False, False, (57, 36), (3, 2), (126, 55))
        many = shared_case(False, False, (96, 48), *((32, 24),) * 4)
        dag = shared_case(False, False, (57, 36), (3, 2), (125, 55))
        dag[1]["sharedRouteKind"] = "SHARED_DAG"
        for case, sample in ((case, sample), large, many, dag):
            self.assertIsNone(joint.shared_v2_oracle(case, sample)["gap"])
            steps = sample["sharedSteps"]
            steps[0]["amountOut"] = str(int(steps[0]["amountOut"]) + 1)
            steps[-1]["amountIn"] = str(int(steps[-1]["amountIn"]) + 1)
            with self.assertRaises(ValueError):
                joint.shared_v2_oracle(case, sample)

    def test_missing_evidence_is_unmatched_but_changed_reserves_are_rejected(self):
        case, sample = shared_case(True, False, (26, 20), (3, 2), (17, 14))
        self.assertIsNone(joint.shared_v2_oracle(dict(request=case["request"]), sample))
        self.assertIsNone(joint.shared_v2_oracle(case, dict(sample, retainedAllocationPaths=None)))
        self.assertIsNone(joint.shared_v2_oracle(case, dict(sample, snapshotRef={})))
        scope = dict(sample["scopeBinding"])
        del scope["retainedAllocationV2PoolStateSha256"]
        self.assertIsNone(joint.shared_v2_oracle(case, dict(sample, scopeBinding=scope, scopeSha256=joint.digest(scope))))
        case["v2OracleSnapshot"]["pools"][1]["reserve0"] = "101"
        with self.assertRaises(ValueError):
            joint.shared_v2_oracle(case, sample)

    def test_window_gates_separate_replay_from_optimization_and_ordinary_oracles(self):
        case, sample = shared_case(True, False, (26, 20), (3, 2), (17, 14))
        sample.update(outcome="served", latencyMs=10, elapsedMs=10, ageMs=10, budgetExhausted=False,
                      singleRouteImprovementAtoms=None, oracle=None, sharedV2Oracle=joint.shared_v2_oracle(case, sample))
        replay = dict(sample, sharedV2Oracle=joint.shared_v2_oracle(case, dict(sample, priced=True)))
        rule = dict(availability="serve", min_success_ratio=1, p99_ms=20, min_shared_v2_replays=2,
                    min_shared_v2_matches=1, max_shared_v2_gap_atoms="2")
        report = joint.measure_case([sample, replay], rule)
        self.assertTrue(report["passed"])
        self.assertEqual(report["oracleMatches"], 0)
        shared = report["sharedV2Oracle"]
        self.assertEqual((shared["replays"], shared["matches"], shared["gapAtoms"]["max"]), (2, 1, "2"))
        for change in (dict(min_shared_v2_replays=3), dict(min_shared_v2_matches=2),
                       dict(max_shared_v2_gap_atoms="1"), dict(min_oracle_matches=1)):
            with self.subTest(change=change):
                self.assertFalse(joint.measure_case([sample, replay], dict(rule, **change))["passed"])
