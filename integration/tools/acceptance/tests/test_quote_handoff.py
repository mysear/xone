"""Exercise joins between the offline replays independently of the VM engines."""
from copy import deepcopy
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from grid_parity import digest, read
import quote_handoff as gate


class HandoffTest(unittest.TestCase):
    def test_group_policies_compare_split_order_without_conflating_budget_profiles(self):
        split = 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39'
        limits = dict(policyVersion=gate.POLICY, splitEvaluationPolicy=split)
        groups = {name: [dict(searchPolicyLimits=dict(limits, maxAllocationEvaluations=cap))]
                  for name, cap in [('base', 1000), ('base_limited', 12), ('shared', 4)]}
        gate.check_group_policies(groups, (gate.POLICY, split))
        shared = groups['shared'][0]['searchPolicyLimits']
        shared['splitEvaluationPolicy'] = 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38'
        with self.assertRaisesRegex(ValueError, 'mixed search policy: shared'):
            gate.check_group_policies(groups, (gate.POLICY, split))
        del shared['splitEvaluationPolicy']
        with self.assertRaisesRegex(ValueError, 'invalid split'):
            gate.check_group_policies(groups, (gate.POLICY, split))

    def test_process_router_digest_must_cover_each_deployment_once(self):
        pins = {f'original/{case}/router-binary': 'router' for case in gate.PINS}
        gate.check_process_build(pins, 'router')
        first, second = list(pins)[:2]
        for mutation in ('missing', 'other-build', 'duplicate'):
            bad = pins.copy()
            del bad[first]
            if mutation == 'other-build':
                bad[first] = 'old'
            if mutation == 'duplicate':
                bad['replay/' + second] = 'router'
            with self.subTest(mutation=mutation), self.assertRaisesRegex(ValueError, 'router binary mismatch'):
                gate.check_process_build(bad, 'router')

    def test_matrix_defaults_to_request_budget_and_requires_explicit_archive_policy(self):
        for revision in range(207, 219):
            with self.subTest(revision=revision):
                self.check_archive_policy(f'quote-search-policy/{revision}')

    def check_archive_policy(self, old):
        new = 'quote-search-policy/219'
        plans = [dict(policyVersion=old) for _ in range(68)]
        cells = [dict(plans=[p]) for p in plans[:64]]
        cells[0]['plans'].extend(plans[64:])
        solana = dict(binaries=dict(router='router'), fresh_original_SBF_execution=True, bound_cells=12)
        matrix = dict(passed=True, errors=[], missing=[], matched_cells=64, expected_cells=64,
                      cells=cells, checked_plans=68, policy_versions=[old], sources=dict(solana=solana))
        with self.assertRaisesRegex(ValueError, 'coverage or version'):
            gate.verify_matrix(matrix, 'router')
        self.assertEqual(len(gate.verify_matrix(matrix, 'router', policy=old)), 68)
        matrix['policy_versions'] = [new]
        for plan in plans[1:]:
            plan['policyVersion'] = new
        with self.assertRaisesRegex(ValueError, 'plan policy mismatch'):
            gate.verify_matrix(matrix, 'router')
        plans[0]['policyVersion'] = new
        with self.assertRaisesRegex(ValueError, 'controlled Solana'):
            gate.verify_matrix(matrix, 'router')

    def test_router_and_harness_have_distinct_capture_digests(self):
        with TemporaryDirectory() as tmp:
            extra = Path(tmp)
            router, harness = extra / 'router', extra / 'harness'
            for path in (router, harness):
                path.write_bytes(path.name.encode())
                path.with_suffix('.sha256').write_text(digest(path.read_bytes()) + '\n')
            gate.check_builds(extra, router, harness)
            with self.assertRaisesRegex(ValueError, 'router binary mismatch'):
                gate.check_builds(extra, harness, router)
            harness.write_bytes(router.read_bytes())
            with self.assertRaisesRegex(ValueError, 'harness binary mismatch'):
                gate.check_builds(extra, router, harness)
            harness.with_suffix('.sha256').write_text(digest(harness.read_bytes()))
            with self.assertRaisesRegex(ValueError, 'distinct'):
                gate.check_builds(extra, router, harness)

    def test_ids_are_unique_across_groups(self):
        a = dict(quoteId='q1', planHash='p1', executionBindingHash='b1')
        b = dict(quoteId='q2', planHash='p2', executionBindingHash='b2')
        gate.check_identities(dict(single_pool=[a], ethereum=[b]))
        for name in a:
            for wrong in ('', a[name]):
                with self.subTest(field=name, value=wrong), self.assertRaisesRegex(ValueError, name):
                    gate.check_identities(dict(single_pool=[a], ethereum=[dict(b, **{name: wrong})]))

    def test_cost_and_execution_must_refer_to_the_same_plan(self):
        quotes, costs, modes = {}, {}, {}
        dag = Path('dag')
        for mode in ('exact-in', 'exact-out'):
            costs[mode] = {}
            for level, name in [('FAST', 'quote.json'), ('VERIFIED', 'verified-quote.json')]:
                q = dict(quoteId='q'+mode+level, planHash='p'+mode+level, executionBindingHash='b'+mode+level)
                quotes[dag / mode / name] = q
                costs[mode][level] = dict(q)
            modes[mode] = dict(costs[mode]['VERIFIED'])
        shared = dict(modes=modes, policy=gate.POLICY)
        gate.check_shared(dag, quotes, shared, costs)
        for key in ('planHash', 'quoteId', 'executionBindingHash'):
            altered = deepcopy(shared)
            altered['modes']['exact-in'][key] = modes['exact-out'][key]
            with self.assertRaisesRegex(ValueError, 'execution plan mismatch'):
                gate.check_shared(dag, quotes, altered, costs)
        costs['exact-in']['FAST'] = costs['exact-in']['VERIFIED']
        with self.assertRaisesRegex(ValueError, 'cost comparison plan mismatch'):
            gate.check_shared(dag, quotes, shared, costs)


@unittest.skipUnless(os.environ.get('XONE_GRID_CASE_DIR') and os.environ.get('XONE_HANDOFF_DIR'),
                     'requires original fixed and supplemental grids')
class CapturedHandoffTest(unittest.TestCase):
    def test_process_http_evidence_cannot_be_removed_or_reassigned(self):
        matrix, _ = read(Path(os.environ['XONE_GRID_CASE_DIR']) / 'matrix.json')
        if matrix.get('evm_process', {}).get('status') not in ('COMPLETE', 'PARTIAL'):
            self.skipTest('requires optional EVM process reports')
        router = matrix['sources']['solana']['binaries']['router']
        policy, = matrix['policy_versions']
        process = matrix['evm_process']
        self.assertEqual(process['http_quotes'], process['matched_plans'])
        self.assertEqual(process['strict_http_quotes'], process['strict_plans'])
        self.assertEqual(process['http_policy_version'], policy)
        for source in set(process['sources']) - {'MISSING'}:
            for field in ('process_plan_hash', 'process_quote_id', 'process_execution_binding_hash',
                          'process_policy_version'):
                bad = deepcopy(matrix)
                row = next(r for r in bad['evm_process']['requests'] if r['source'] == source)
                del row[field]
                bad['evm_process']['requests_sha256'] = gate.canonical(bad['evm_process']['requests'])
                with self.subTest(source=source, field=field), self.assertRaises(ValueError):
                    gate.verify_matrix(bad, router, policy=policy)
            bad = deepcopy(matrix)
            process = bad['evm_process']
            row = next(r for r in process['requests'] if r['source'] == source and r['kind'] == 'EXACT_IN')
            row.update(process_quote_id='1' * 64, process_plan_hash='2' * 64, process_execution_binding_hash='3' * 64)
            process['requests_sha256'] = gate.canonical(process['requests'])
            with self.subTest(source=source), self.assertRaisesRegex(ValueError, 'identity or report'):
                gate.verify_matrix(bad, router, policy=policy)

    def test_matrix_requires_one_version_and_binary(self):
        matrix, _ = read(Path(os.environ['XONE_GRID_CASE_DIR']) / 'matrix.json')
        router = matrix['sources']['solana']['binaries']['router']
        policy, = matrix['policy_versions']
        self.assertEqual(len(gate.verify_matrix(matrix, router, policy=policy)), 68)
        with self.assertRaisesRegex(ValueError, 'binary mismatch'):
            gate.verify_matrix(matrix, '0' * 64, policy=policy)
        for mutation in ('incomplete', 'failed', 'mixed', 'unbound', 'stale'):
            altered = deepcopy(matrix)
            if mutation == 'incomplete':
                altered['cells'].pop()
            elif mutation == 'failed':
                altered['errors'].append('missing VM')
            elif mutation == 'mixed':
                altered['cells'][0]['plans'][0]['policyVersion'] = next(v for v in gate.POLICIES if v != policy)
            elif mutation == 'unbound':
                altered['sources']['solana']['bound_cells'] = 0
            else:
                altered['sources']['solana']['fresh_original_SBF_execution'] = False
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                gate.verify_matrix(altered, router, policy=policy)

    @unittest.skipUnless(os.environ.get('XONE_SOLANA_BOUND_RESULTS'), 'requires fixed Solana process results')
    def test_matrix_binds_original_actors_limits_and_parser_vaults(self):
        matrix, _ = read(Path(os.environ['XONE_GRID_CASE_DIR']) / 'matrix.json')
        router = matrix['sources']['solana']['binaries']['router']
        directory = Path(os.environ['XONE_SOLANA_BOUND_RESULTS'])
        records = {case: read(directory / case / 'result.json')[0] for case in ('cpmm', 'clmm', 'orca')}
        self.assertEqual(len(gate.verify_matrix(matrix, router, bound_records=records)), 68)
        for case, record in records.items():
            pool, = record['parser_baseline']['body']['pools']
            state, = [v for v in pool.values() if isinstance(v, dict) and 'vault0' in v]
            bound = record['address_free_exact_out_quotes'][1]['bound']
            for target, key in [(state, 'vault0'), (state, 'raw_vault1'), (bound['request'], 'recipient'),
                                (bound['response']['body'], 'maxSellAmount'), (bound['evidence'], 'body_sha256')]:
                saved = target[key]
                target[key] = 'wrong'
                with self.subTest(case=case, field=key), self.assertRaisesRegex(ValueError, 'Solana bound'):
                    gate.verify_matrix(matrix, router, bound_records=records)
                target[key] = saved

    def test_base_profiles_are_not_interchangeable(self):
        normal, _ = read(Path(os.environ['XONE_GRID_CASE_DIR']) / 'base-grid.json')
        limited, _ = read(Path(os.environ['XONE_HANDOFF_DIR']) / 'limited.json')
        for grid, cap, other in [(normal, 1000, limited), (limited, 12, normal)]:
            gate.check_budget(grid, cap)
            with self.assertRaisesRegex(ValueError, 'budget profile'):
                gate.check_budget(other, cap)
            mixed = deepcopy(grid)
            mixed['rows'][1] = other['rows'][1]
            with self.assertRaisesRegex(ValueError, 'budget profile'):
                gate.check_budget(mixed, cap)
            altered = deepcopy(grid)
            altered['rows'][0]['response']['quality']['allocationSearch']['exhaustiveWithinGrid'] = cap == 12
            with self.assertRaisesRegex(ValueError, 'coverage'):
                gate.check_budget(altered, cap)


if __name__ == '__main__':
    unittest.main()
