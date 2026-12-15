"""Matrix accounting independent of optional local archives."""
from collections import Counter
from copy import deepcopy
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import fixed_quote_matrix as matrix
import quote_handoff as handoff
from quote_window_coverage import PROFILE_FAMILIES, SOLANA_FAMILIES
from r01_public_catalog_solana_process import DEFAULT_LABELS, SPECS


def attach_settlement(row):
    label, = [name for name in DEFAULT_LABELS
              if matrix.protocol_family(SPECS[name][1]) == matrix.protocol_family(row['protocol'])]
    sell, buy = ('a', 'b') if row['direction'] == 'ZERO_FOR_ONE' else ('b', 'a')
    out = row['kind'] == 'EXACT_OUT'
    sold, bought = (100, 15000) if out else (1000000, 1000)
    row.update(case=label, protocol=SPECS[label][1], sell=sell, buy=buy, amount_in=str(sold),
               reference_amount_in=str(sold), amount_out=str(bought), reference_amount_out=str(bought))

    def account(name, mint, delta):
        return dict(address=label + name, owner=name, mint=mint, before='2000000',
                    after=str(2000000 + delta), delta=str(delta))

    row['controlled_spl_settlement'] = dict(
        synthetic_local_funding=True, unit='token-atom', plan_hash=row['planHash'],
        transaction_sha256=handoff.canonical(row), min_buy_amount='15000' if out else '995',
        max_sell_amount='101' if out else None,
        accounts=dict(payer=account('pay', sell, -sold), recipient=account('receive', buy, bought),
                      input_vault=account(sell, sell, sold), output_vault=account(buy, buy, -bought)))


def samples():
    rows = []
    for chain, family in matrix.targets()[0]:
        profile = (SOLANA_FAMILIES[family] + '-static' if family in SOLANA_FAMILIES
                   else sorted(PROFILE_FAMILIES[family])[0])
        for pool in range(2 if family == 'Uniswap V2' else 1):
            for kind, zero in matrix.QUOTE_DIRECTIONS:
                rows.append(dict(chainKey=chain, protocol=profile, case=profile, pool=str(pool),
                                 slot=10, height=12, quoteViewId='view', searchPolicyHash='policy',
                                 hash='block', kind=kind, direction='ZERO_FOR_ONE' if zero else 'ONE_FOR_ZERO',
                                 planHash=str(len(rows)), policyVersion='quote-search-policy/203',
                                 amount_in='17', amount_out='21', reference_amount_in='17', reference_amount_out='21'))
    return rows


class MatrixTest(unittest.TestCase):
    def test_count_extra_deployment_only_once(self):
        result = matrix.assemble(samples(), {}, [])
        self.assertTrue(result['passed'])
        self.assertEqual((result['checked_plans'], result['matched_cells']), (68, 64))
        self.assertEqual(sum(len(cell['plans']) == 2 for cell in result['cells']), 4)
        self.assertFalse(result['field_admission'])
        self.assertFalse(result['historical_original_bank_verified'])

    def test_do_not_splice_two_pools_or_snapshots(self):
        for field in ('pool', 'hash', 'quoteViewId', 'searchPolicyHash', 'height', 'slot'):
            rows = samples()
            if field == 'slot':
                next(r for r in rows if r['chainKey'].startswith('solana:'))[field] += 1
            else:
                rows[-1][field] = 13 if field == 'height' else 'other'
            result = matrix.assemble(rows, {}, [])
            self.assertFalse(result['passed'])
            self.assertEqual(len(result['missing']), 4)

    def test_reject_mixed_policy_and_duplicate_or_inconsistent_samples(self):
        rows = samples()
        rows[0]['policyVersion'] = 'quote-search-policy/202'
        self.assertFalse(matrix.assemble(rows, {}, [])['passed'])
        for field, replacement in [('planHash', '1'), ('direction', 'ONE_FOR_ZERO'),
                                   ('amount_in', '18'), ('reference_amount_out', '20'),
                                   ('chainKey', 'evm:0')]:
            rows = samples()
            rows[0][field] = replacement
            with self.subTest(field=field), self.assertRaises(ValueError):
                matrix.assemble(rows, {}, [])

    def test_failed_replay_records_gaps_without_promoting_the_other_source(self):
        evm = [r for r in samples() if r['chainKey'].startswith('evm:')]
        args = matrix.argparse.Namespace(evm_grid_dir=None, evm_reports=None, output=None,
                                         solana_bound=None, catalog=None, bank_directory=None)
        with patch.object(matrix, 'evm_plans', return_value=(evm, {})), \
                patch.object(matrix, 'solana_plans', side_effect=ValueError('bad evidence')):
            result = matrix.run(args)
        self.assertEqual(result['matched_cells'], 52)
        self.assertEqual(len(result['missing']), 12)
        self.assertEqual(result['errors'], ['solana: bad evidence'])
        self.assertFalse(result['passed'])

    def test_invalid_join_still_returns_a_failure_report(self):
        rows = samples()
        rows[-1]['planHash'] = rows[0]['planHash']
        args = matrix.argparse.Namespace(evm_grid_dir=None, evm_reports=None, output=None,
                                         solana_bound=None, catalog=None, bank_directory=None)
        with patch.object(matrix, 'evm_plans', return_value=(rows[:-1], {})), \
                patch.object(matrix, 'solana_plans', return_value=(rows[-1:], {})):
            result = matrix.run(args)
        self.assertFalse(result['passed'])
        self.assertEqual(len(result['missing']), 64)
        self.assertIn('duplicate plan', result['errors'][0])


class ProcessCoverageTest(unittest.TestCase):
    """A complete amount matrix must not imply a full process replay."""
    def setUp(self):
        self.evm, self.solana = [], []
        deployments = iter(('ethereum-uniswap-v2', 'ethereum-uniswap-v2-dai-weth', 'ethereum-uniswap-v3',
                            'base-uniswap-v3', 'base-aerodrome-v2', 'base-aerodrome-slipstream',
                            'bsc-pancake-v2', 'bsc-pancake-v3', 'arbitrum-uniswap-v3', 'optimism-uniswap-v3',
                            'optimism-velodrome-v2', 'polygon-uniswap-v3', 'avalanche-uniswap-v3', 'avalanche-lfj-v21'))
        for row in samples():
            row['policyVersion'] = handoff.POLICY
            row['splitEvaluationPolicy'] = 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39'
            if row['chainKey'].startswith('solana:'):
                attach_settlement(row)
                self.solana.append(row)
                continue
            if len(self.evm) % 4 == 0:
                case = next(deployments)
            row.update(case=case, derived_snapshot=case in matrix.grid_parser_plans.PROCESS_VIEWS,
                       report_sha256=matrix.grid_parity.digest(case.encode()))
            self.evm.append(row)
        self.gaps = {r['case'] for r in self.evm if r['protocol'] in ('uniswap-v2', 'pancake-v2')}

    def verification(self, gaps):
        rows = []
        for i, cell in enumerate(self.evm):
            if cell['case'] in gaps:
                source = 'ORIGINAL_EXACT_IN_ONLY' if cell['kind'] == 'EXACT_IN' else 'MISSING'
            else:
                source = 'PROCESS_REPLAY' if cell['derived_snapshot'] else 'ORIGINAL_COMPLETE'
            row = dict(index=i, archive_id=cell['case'], block_hash=cell['hash'], kind=cell['kind'],
                       report_sha256=cell['report_sha256'], zero_for_one=cell['direction'] == 'ZERO_FOR_ONE',
                       source=source)
            if source == 'MISSING':
                row['error'] = 'GRID_PROCESS_MISSING'
            else:
                row.update(sold=cell['amount_in'], bought=cell['amount_out'], plan_hash=cell['planHash'])
                prefix = 'xo-' if cell['kind'] == 'EXACT_OUT' else ''
                row.update(process_execution_binding_hash=f'{i:064x}', process_plan_hash=f'{i + 100:064x}',
                           process_quote_id=prefix + f'{i + 200:064x}', process_policy_version=cell['policyVersion'])
            rows.append(row)
        counts = Counter(row['source'] for row in rows)
        return dict(requests=rows, sources=dict(counts), expected_requests=56, matched_plans=56 - counts['MISSING'],
                    process_manifest_sha256='c' * 64, missing_process_reports=sorted(gaps),
                    production=False, freshness_claimed=False, full_grid_complete=not gaps)

    def report(self, gaps=None, strict=False, **extra):
        paths = gaps is not None
        args = matrix.argparse.Namespace(evm_grid_dir=None, evm_reports=None, output=None,
                                         solana_bound=None, catalog=None, bank_directory=None,
                                         process_grid=Path('plans.json') if paths else None,
                                         process_reports=Path('process') if paths else None,
                                         factory_supplement=None, require_evm_process=strict, **extra)
        source, evm = {}, deepcopy(self.evm)
        if paths:
            verification = self.verification(gaps)
            process = matrix.process_summary(evm, verification)
            for cell, request in zip(evm, verification['requests'], strict=True):
                cell['process_evidence'] = matrix.process_evidence(request)
            pins = {f"{r['case']}/report.json": r['report_sha256'] for r in self.evm}
            pins.update({f'{name}/router-binary': 'router' for name in matrix.grid_parity.PINS})
            pins.update({f'{name}/parser-binary': 'parser' for name in matrix.grid_parity.PINS})
            source['evm_process'] = dict(process, inputs_sha256=pins)
        solana = dict(binaries=dict(router='router'), fresh_original_SBF_execution=True, bound_cells=12,
                      scope='FIXED_PUBLIC_ACCOUNTS_CONTROLLED_SBF', matched_cells=12, controlled_spl_settlement_cells=12,
                      historical_original_bank_verified=False, production_router_instruction_execution_verified=False,
                      current_mainnet_freshness_claimed=False)
        with patch.object(matrix, 'evm_plans', return_value=(evm, source)), \
                patch.object(matrix, 'solana_plans', return_value=(self.solana, solana)):
            return matrix.run(args)

    def supplement(self):
        block = dict(chain_key='evm:56', number_or_slot=139490144)
        rows = []
        for cell in self.evm:
            if cell['case'] != 'bsc-pancake-v2':
                continue
            cell['height'] = 136159243
            limits = {k: cell[k] for k in ('policyVersion', 'splitEvaluationPolicy')}
            rows.append(dict(request=dict(sellToken=cell['direction']),
                             quote=dict(chainKey=cell['chainKey'], kind=cell['kind'], searchPolicyLimits=limits,
                                        consumedIn='19', grossBuyAmount='27', quoteId=cell['planHash'],
                                        planHash=cell['planHash'], executionBindingHash=cell['planHash'])))
        pool = dict(pool_id='0', protocol='pancake-v2', token0='ZERO_FOR_ONE')
        view = dict(view='new', rows=rows, snapshot=dict(reference=dict(block=block), pools=[pool]))
        return dict(views=[view, deepcopy(view)], parser_sha256='parser', router_sha256='router', archive_sha256='sha')

    def supplemented(self, report, strict=False, **kwargs):
        opts = {k: k for k in matrix.BSC_OPTIONS}
        opts.update(bsc_expected_sha256=matrix.BSC_CALLS_SHA256)
        opts.update(kwargs)
        files = {'bsc_report': (report, 'report'), 'bsc_baseline_report': ({}, 'baseline'),
                 'bsc_replay': ({}, matrix.BSC_CALLS_SHA256)}
        with patch.object(matrix, 'read', side_effect=lambda p: files[p] if p in files else self.read_config(p)), \
                patch('bsc_recent_quotes.recheck') as check, patch('bsc_recent_rpc.RecentRPC') as rpc:
            rpc.return_value.block = dict(chain_key='evm:56', number_or_slot=139490144)
            result = self.report({'bsc-pancake-v2'}, strict=strict, **opts)
            if result['passed']:
                check.assert_called_once_with({}, 'baseline', report, 'report', {})
                rpc.assert_called_once_with('bsc_archive', 'sha')
            return result

    read_config = staticmethod(matrix.read)

    def test_cross_height_coverage_preserves_fixed_process_gap(self):
        report = self.supplement()
        result = self.supplemented(report)
        self.assertTrue(result['passed'], result['errors'])
        self.assertEqual(result['evm_process'], self.report({'bsc-pancake-v2'})['evm_process'])
        coverage = result['cross_height_evm_process']
        self.assertEqual((coverage['fixed_strict_cells'], coverage['matched_cells']), (48, 52))
        self.assertEqual([r['sold'] for r in coverage['supplement']['requests']], ['19'] * 4)
        self.assertFalse(coverage['fixed_grid_complete'])
        self.assertFalse(self.supplemented(report, strict=True)['passed'])

    def test_cross_height_requires_matching_evidence_builds_policy_and_four_directions(self):
        report = self.supplement()
        for option in matrix.BSC_OPTIONS:
            with self.subTest(option=option):
                self.assertFalse(self.supplemented(report, **{option: None})['passed'])
        self.assertFalse(self.supplemented(report, bsc_expected_sha256='other')['passed'])
        for key in ('parser_sha256', 'router_sha256'):
            self.assertFalse(self.supplemented(dict(report, **{key: 'other'}))['passed'])
        view, restart = report['views']
        restart['rows'][0]['quote']['searchPolicyLimits']['splitEvaluationPolicy'] = (
            'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38')
        self.assertFalse(self.supplemented(report)['passed'])
        report = self.supplement()
        rows = report['views'][0]['rows']
        rows[0] = rows[1]
        self.assertFalse(self.supplemented(report)['passed'])
        rows.pop()
        self.assertFalse(self.supplemented(report)['passed'])

    def test_legacy_amount_report_does_not_authorize_process_handoff(self):
        report = self.report()
        self.assertEqual(report['evm_process']['status'], 'NOT_CHECKED')
        self.assertEqual(len(handoff.verify_matrix(report, 'router')), 68)
        with self.assertRaises(ValueError):
            handoff.verify_matrix(report, 'router', require_evm_process=True)
        self.assertFalse(self.report(strict=True)['passed'])

    def test_controlled_spl_replay_cannot_be_downgraded_or_reassigned(self):
        original = self.report()
        for mutation in ('omit', 'count', 'production', 'swap', 'direction', 'input', 'output',
                         'payer', 'recipient', 'input_vault', 'output_vault', 'wire', 'max', 'min'):
            report = deepcopy(original)
            source = report['sources']['solana']
            rows = [c['plans'][0] for c in report['cells'] if c['chain'].startswith('solana:')]
            row = rows[0]
            settlement = row['controlled_spl_settlement']
            if mutation == 'omit':
                del source['controlled_spl_settlement_cells']
                for entry in rows:
                    del entry['controlled_spl_settlement']
            elif mutation == 'count':
                source['controlled_spl_settlement_cells'] -= 1
            elif mutation == 'production':
                source['production_router_instruction_execution_verified'] = True
            elif mutation == 'swap':
                row['controlled_spl_settlement'] = rows[1]['controlled_spl_settlement']
            elif mutation == 'direction':
                row['direction'] = rows[1]['direction']
            elif mutation in ('input', 'output'):
                row['reference_amount_' + ('in' if mutation == 'input' else 'out')] = '1'
            elif mutation == 'wire':
                settlement['transaction_sha256'] = rows[1]['controlled_spl_settlement']['transaction_sha256']
            elif mutation == 'max':
                rows[2]['controlled_spl_settlement']['max_sell_amount'] = '1000000'
            elif mutation == 'min':
                settlement['min_buy_amount'] = '1'
            else:
                settlement['accounts'][mutation]['after'] = '0'
            with self.subTest(field=mutation), self.assertRaises(ValueError):
                handoff.verify_matrix(report, 'router')

    def test_split_policy_is_consistent_across_profiles_and_fixed_handoff(self):
        report = self.report()
        for row in self.solana:
            row['splitEvaluationPolicy'] = 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38'
        self.assertIn('mixed search policy versions', self.report()['errors'])
        plan = report['cells'][0]['plans'][0]
        plan['splitEvaluationPolicy'] = self.solana[0]['splitEvaluationPolicy']
        with self.assertRaisesRegex(ValueError, 'mixed fixed split'):
            handoff.verify_matrix(report, 'router')
        del plan['splitEvaluationPolicy']
        with self.assertRaisesRegex(ValueError, 'invalid split'):
            handoff.verify_matrix(report, 'router')
        del self.solana[0]['splitEvaluationPolicy']
        self.assertFalse(self.report()['passed'])

    def test_partial_process_coverage_keeps_duplicate_ethereum_deployments_separate(self):
        report = self.report(self.gaps)
        self.assertTrue(report['passed'])
        self.assertEqual(report['matched_cells'], 64)
        partial = report['evm_process']
        self.assertEqual(partial['status'], 'PARTIAL')
        self.assertEqual((partial['http_quotes'], partial['strict_http_quotes']), (50, 44))
        self.assertEqual(len(handoff.verify_matrix(report, 'router')), 68)
        self.assertEqual((partial['matched_plans'], partial['strict_plans']), (50, 44))
        self.assertEqual((partial['matched_cells'], partial['strict_cells']), (48, 44))
        self.assertEqual(len(partial['missing']), 4)
        self.assertFalse(self.report(self.gaps, strict=True)['passed'])
        with self.assertRaises(ValueError):
            handoff.verify_matrix(report, 'router', require_evm_process=True)

        # The other ETH pool covers all four family cells but cannot close this pool's gap.
        one = {next(case for case in self.gaps if 'uniswap' in case)}
        report = self.report(one)
        self.assertEqual(report['evm_process']['strict_cells'], 52)
        self.assertEqual(report['evm_process']['strict_plans'], 52)
        self.assertFalse(self.report(one, strict=True)['passed'])

    def test_full_process_handoff_requires_every_plan(self):
        report = self.report(set(), strict=True)
        self.assertTrue(report['passed'])
        self.assertEqual(report['evm_process']['status'], 'COMPLETE')
        self.assertEqual(len(handoff.verify_matrix(report, 'router', require_evm_process=True)), 68)
        for key in ('matched_plans', 'strict_plans', 'strict_cells', 'http_quotes', 'strict_http_quotes'):
            wrong = deepcopy(report)
            wrong['evm_process'][key] -= 1
            with self.subTest(key=key), self.assertRaises(ValueError):
                handoff.verify_matrix(wrong, 'router', require_evm_process=True)

    def test_all_sources_require_distinct_bound_http_replies(self):
        for source, gaps in [('ORIGINAL_COMPLETE', set()), ('PROCESS_REPLAY', set()),
                             ('ORIGINAL_EXACT_IN_ONLY', self.gaps)]:
            verification = self.verification(gaps)
            first, second = [r for r in verification['requests'] if r['source'] == source and r['kind'] == 'EXACT_IN'][:2]
            for field in ('process_execution_binding_hash', 'process_quote_id', 'process_plan_hash'):
                for value in (None, 'bad', second[field]):
                    changed = deepcopy(verification)
                    changed['requests'][first['index']][field] = value
                    with self.subTest(source=source, key=field, value=value), self.assertRaisesRegex(ValueError, field):
                        matrix.process_summary(self.evm, changed)
            first['process_policy_version'] = 'quote-search-policy/207'
            with self.assertRaisesRegex(ValueError, 'HTTP policy'):
                matrix.process_summary(self.evm, verification)
        verification = self.verification(self.gaps)
        absent = next(r for r in verification['requests'] if r['source'] == 'MISSING')
        absent['process_quote_id'] = 'xo-' + 'f' * 64
        with self.assertRaisesRegex(ValueError, 'missing request'):
            matrix.process_summary(self.evm, verification)

    def test_handoff_rechecks_requests_instead_of_trusting_complete_counters(self):
        report = self.report(set(), strict=True)
        for mutation in ('empty', 'snapshot-only', 'wrong-build', 'mixed-policy', 'duplicate', 'substitution',
                         'report-hash', 'wrong-pool', 'wrong-source', 'wrong-delta'):
            wrong = deepcopy(report)
            process = wrong['evm_process']
            rows = process['requests']
            if mutation == 'empty':
                rows.clear()
            elif mutation == 'snapshot-only':
                del rows[0]['process_quote_id']
            elif mutation == 'wrong-build':
                process['inputs_sha256']['ethereum-uniswap-v2/router-binary'] = 'old'
            elif mutation == 'mixed-policy':
                rows[0]['process_policy_version'] = 'quote-search-policy/207'
            elif mutation == 'duplicate':
                rows[0]['process_plan_hash'] = rows[1]['process_plan_hash']
            elif mutation == 'substitution':
                rows[0]['process_plan_hash'] = 'f' * 64
            elif mutation == 'report-hash':
                rows[0]['report_sha256'] = 'd' * 64
            elif mutation == 'wrong-pool':
                rows[0]['pool'] = 'different'
            elif mutation == 'wrong-source':
                rows[0]['source'] = 'ORIGINAL_COMPLETE'
            else:
                rows[0]['sold'] = '18'
            if mutation != 'substitution':
                process['requests_sha256'] = handoff.canonical(rows)
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                handoff.verify_matrix(wrong, 'router', require_evm_process=True)

    def test_rehashed_process_identity_substitution_cannot_replace_the_verified_cell(self):
        for gaps, source in [(set(), 'PROCESS_REPLAY'), (set(), 'ORIGINAL_COMPLETE'),
                             (self.gaps, 'ORIGINAL_EXACT_IN_ONLY')]:
            report = self.report(gaps)
            for field in ('process_quote_id', 'process_plan_hash', 'process_execution_binding_hash',
                          'process_policy_version', 'report_sha256'):
                bad = deepcopy(report)
                summary = bad['evm_process']
                row = next(r for r in summary['requests'] if r['source'] == source and r['kind'] == 'EXACT_IN')
                row[field] = 'quote-search-policy/207' if field == 'process_policy_version' else 'f' * 64
                if field == 'report_sha256':
                    summary['inputs_sha256'][row['archive_id'] + '/report.json'] = row[field]
                summary['requests_sha256'] = handoff.canonical(summary['requests'])
                with self.subTest(source=source, field=field), self.assertRaisesRegex(ValueError, 'identity or report'):
                    handoff.verify_matrix(bad, 'router', require_evm_process=not gaps)
            del report['evm_process']
            with self.assertRaisesRegex(ValueError, 'missing EVM process summary'):
                handoff.verify_matrix(report, 'router')

    def test_process_comparison_is_bound_to_the_same_vm_request(self):
        for key, value in [('index', 1), ('kind', 'EXACT_OUT'), ('zero_for_one', False),
                           ('archive_id', 'other'), ('block_hash', 'other'), ('sold', '18'),
                           ('bought', '22'), ('source', 'DERIVED')]:
            verification = self.verification(set())
            verification['requests'][0][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                matrix.process_summary(self.evm, verification)
        for source, key in [('ORIGINAL_COMPLETE', 'report_sha256'), ('PROCESS_REPLAY', 'process_execution_binding_hash')]:
            verification = self.verification(set())
            next(r for r in verification['requests'] if r['source'] == source)[key] = ''
            with self.subTest(key=key), self.assertRaises(ValueError):
                matrix.process_summary(self.evm, verification)

    def make_process_files(self, args):
        for name in matrix.grid_parity.PINS:
            replay = name in ('base-aerodrome-v2', 'optimism-velodrome-v2')
            directory = (args.process_reports if replay else args.evm_reports) / name
            directory.mkdir(parents=True)
            for leaf in ('report.json', 'parser-binary', 'router-binary'):
                (directory / leaf).write_text(leaf)

    def test_process_reports_cannot_mix_router_or_parser_builds(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            args = matrix.argparse.Namespace(process_reports=root, process_grid=root / 'plans.json',
                                             evm_reports=root / 'archives')
            for name in ('manifest.json', 'parser-fields.json', 'plans.json'):
                (root / name).write_text('{}')
            self.make_process_files(args)
            pins = matrix.process_inputs(args)
            for case in (root / 'optimism-velodrome-v2', args.evm_reports / 'polygon-uniswap-v3',
                         args.evm_reports / 'bsc-pancake-v2'):
                for leaf in ('parser-binary', 'router-binary'):
                    self.assertIn(str(case / leaf), pins)
                    (case / leaf).write_text('other-build')
                    with self.subTest(case=case, leaf=leaf), self.assertRaisesRegex(ValueError, 'mixed process builds'):
                        matrix.process_inputs(args)
                    (case / leaf).write_text(leaf)

    def test_original_complete_and_exact_in_fallback_require_normal_process(self):
        plans = matrix.grid_parser_plans
        with TemporaryDirectory() as tmp, patch.object(plans, 'ROOT', Path(tmp).resolve()):
            builds = {}
            for name in ('polygon-uniswap-v3', 'bsc-pancake-v2'):
                case = plans.ROOT / name
                case.mkdir()
                binaries = {}
                for service in ('parser', 'router'):
                    data = service.encode()
                    (plans.ROOT / service).write_bytes(data)
                    file = case / (service + '-binary')
                    file.write_bytes(data)
                    binaries[service] = dict(source=service, pinned=str(file.relative_to(plans.ROOT)),
                                             sha256=matrix.grid_parity.digest(data))
                ref = dict(block='fixed')
                snapshot = dict(reference=ref, source='CURRENT_CHAIN_STATE', pools=[dict(protocol='v')])
                status = dict(status=200, body=dict(ready=True, snapshot_ref=ref))
                report = dict(id=name, profile='v', binaries=binaries, process_exit_codes=[0, 0],
                              binary_source_changed=dict(parser=False, router=False),
                              normal_parser_router_quote_observed=True, pool_gross_equals_original_VM_recipient_delta=True,
                              network_requests_during_process_replay=0, production_build_executed=False,
                              current_quote_freshness_claimed=False, unrecorded_rpc_requests=[], rpc_trace=[dict(error=None)],
                              parser_baseline=dict(status=200, body=snapshot), original_VM_recipient_delta='2',
                              quote=dict(status=200, body=dict(snapshotRef=ref, grossBuyAmount='2')),
                              parser_status=status, router_status=deepcopy(status))
                plans.check_process_run(case, name, report, builds)
                for path, value in [('normal_parser_router_quote_observed', False), ('process_exit_codes', [1, 1]),
                                    ('binaries', {}), ('binaries.router.sha256', '0' * 64),
                                    ('binaries.parser.pinned', 'wrong'), ('binary_source_changed.router', True),
                                    ('binaries.parser.source', 'router'), ('parser_status.body.ready', False),
                                    ('router_status.body.ready', False), ('network_requests_during_process_replay', 1),
                                    ('unrecorded_rpc_requests', ['eth_call']), ('production_build_executed', True)]:
                    bad = deepcopy(report)
                    target = bad
                    *keys, leaf = path.split('.')
                    for key in keys:
                        target = target[key]
                    target[leaf] = value
                    with self.subTest(name=name, mutation=path), self.assertRaises(ValueError):
                        plans.check_process_run(case, name, bad, builds)

    def test_parser_replay_receives_fresh_vm_and_detects_input_change(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            args = matrix.argparse.Namespace(process_reports=root, process_grid=root / 'plans.json',
                                             evm_reports=root / 'archives', factory_supplement=root / 'supplement.json')
            self.make_process_files(args)
            for name in ('manifest.json', 'parser-fields.json', 'supplement.json', 'plans.json',
                         'fixed_evm_capability_grid.json'):
                (root / name).write_text('{}')
            (root / 'fixed_enriched_plan_grid.json').write_text('{"rows":[],"derived_snapshots":[]}')
            vm = dict(rows=[], errors=[], scope='vm', evidence={})
            with patch.object(matrix.grid_parity, 'evaluate', return_value=vm), \
                    patch.object(matrix.enriched_grid_test, 'verify'), \
                    patch.object(matrix.grid_parser_plans, 'verify') as verify, \
                    patch.object(matrix, 'process_summary', return_value={}):
                verify.return_value = dict(requests=[])
                matrix.evm_plans(root, root, root / 'matrix.json', args)
                self.assertIs(verify.call_args.args[6], vm)
                self.assertEqual(verify.call_args.args[7], args.factory_supplement)
                verify.side_effect = lambda *a: args.factory_supplement.write_text('changed')
                with self.assertRaisesRegex(ValueError, 'inputs changed'):
                    matrix.evm_plans(root, root, root / 'matrix.json', args)
            args.process_grid = None
            with self.assertRaises(ValueError):
                matrix.process_inputs(args)


if __name__ == '__main__':
    unittest.main()
