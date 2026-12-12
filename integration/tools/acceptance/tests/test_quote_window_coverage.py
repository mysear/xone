import contextlib
import io
import json
import pathlib
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))

import quote_window_coverage as coverage


def quotes(chain='evm:1', protocol='uniswap-v2'):
    for kind, direction in coverage.QUOTE_DIRECTIONS:
        tokens = ['A', 'B'] if direction else ['B', 'A']
        path = {
            'tokens': tokens, 'amount_in': '11', 'amount_out': '9',
            'edges': [{'pool_id': 'pool', 'protocol': protocol, 'to': tokens[1],
                       'zero_for_one': direction}],
        }
        quote = {
            'chainKey': chain, 'kind': kind, 'grossBuyAmount': '9',
            'snapshotRef': {
                'block': {'chain_key': chain, 'hash': 'block', 'number_or_slot': 10},
                'owner_service': 'chain-parser-rust' if chain.startswith('solana:') else 'chain-parser-go',
                'owner_assignment_version': 1, 'writer_epoch': 1, 'online_generation': 1,
                'journal_seq': 1, 'canonical_epoch': 1, 'schema_version': 1,
                'scope_hash': '1' * 64, 'adapter_set_hash': '2' * 64,
            },
        }
        if kind == 'EXACT_IN':
            quote.update(sellAmount='11', consumedIn='11', refund='0',
                         routes=[{'path': path, 'amount_in': '11', 'amount_out': '9'}])
        else:
            path['amounts'] = ['11', '9']
            quote.update(requiredSellAmount='11', buyAmount='9', routes=[path])
        yield quote


class QuoteCoverageTest(unittest.TestCase):
    def summary(self, report):
        targets = {'ethereum': {'chain_key': 'evm:1', 'planned_protocols': ['Uniswap V2']}}
        rows = coverage.observed_quote_coverage(report, include_matrix=True)
        return coverage.summarize(targets, rows)

    def test_directions_cannot_be_combined_across_pool_profile_tokens_or_generation(self):
        for change in ('pool', 'profile', 'token', 'generation', 'scope'):
            with self.subTest(change=change):
                report = list(quotes())
                quote = report[-1]
                route = quote['routes'][0]
                edge = route['edges'][0]
                if change == 'pool':
                    edge['pool_id'] = 'other'
                elif change == 'profile':
                    edge['protocol'] = 'uniswap-v2-complete'
                elif change == 'token':
                    route['tokens'][0] = 'C'
                elif change == 'generation':
                    quote['snapshotRef']['online_generation'] += 1
                else:
                    quote['snapshotRef']['scope_hash'] = '3' * 64
                result = self.summary(report)
                self.assertTrue(result['bidirectional_coverage_complete'])
                matrix = result['same_snapshot_matrix']
                self.assertEqual(matrix['observed_cells'], 3)
                self.assertFalse(matrix['complete'])
                self.assertIsNone(matrix['cells'][-1]['evidence'])

    def test_reject_partial_split_invalid_atoms_and_incomplete_snapshot(self):
        for change in ('partial', 'split', 'mismatch', 'width', 'direction', 'snapshot', 'target'):
            with self.subTest(change=change):
                report = list(quotes())
                if change == 'partial':
                    report[0].update(sellAmount='12', refund='1')
                elif change == 'split':
                    report[0]['routes'] *= 2
                elif change == 'mismatch':
                    report[0]['grossBuyAmount'] = '13'
                elif change == 'width':
                    report[-1]['requiredSellAmount'] = report[-1]['routes'][0]['amount_in'] = str(1 << 256)
                elif change == 'direction':
                    report[-1]['routes'][0]['edges'][0]['zero_for_one'] = 0
                elif change == 'snapshot':
                    del report[-1]['snapshotRef']['journal_seq']
                else:
                    report[-1]['buyAmount'] = '10'
                self.assertEqual(self.summary(report)['same_snapshot_matrix']['observed_cells'], 3)

    def test_complete_snapshot_beats_partial_newer_snapshot(self):
        rows = list(quotes())
        newer = next(quotes())
        newer['snapshotRef']['block']['number_or_slot'] += 1
        matrix = self.summary([newer, *rows, *rows])['same_snapshot_matrix']
        self.assertTrue(matrix['complete'])
        self.assertEqual(matrix['observed_cells'], 4)
        self.assertEqual({cell['evidence']['height'] for cell in matrix['cells']}, {10})
        self.assertFalse(matrix['independent_amount_parity_verified'])

    def test_strict_gate_rejects_invalid_http_or_inconsistent_quote_without_losing_observations(self):
        for change in ('http_status', 'status', 'chain', 'amounts', 'to', 'edge', 'token'):
            with self.subTest(change=change):
                report = list(quotes())
                quote = report[-1]
                route = quote['routes'][0]
                if change in ('http_status', 'status'):
                    report[-1] = {change: 409, 'body': quote}
                elif change == 'chain':
                    quote['chainKey'] = 'evm:10'
                elif change == 'amounts':
                    route['amounts'][0] = '12'
                elif change == 'edge':
                    route['edges'][0]['to'] = 'C'
                elif change == 'to':
                    route['to'] = 'C'
                else:
                    quote['buyToken'] = 'C'
                result = self.summary(report)
                self.assertTrue(result['bidirectional_coverage_complete'])
                self.assertEqual(result['same_snapshot_matrix']['observed_cells'], 3)

    def test_launcher_fills_split_snapshot_hole_and_writes_incomplete_summary_on_failure(self):
        import launch_quote_windows as launch

        target = {'chain_key': 'evm:1', 'family': 'evm', 'planned_protocols': ['Uniswap V2'],
                  'public_pool_probe': {'protocol': 'uniswap-v2', 'pool': 'pool'}}
        partial = list(quotes())
        partial[-1]['snapshotRef']['writer_epoch'] += 1
        for fill in (True, False):
            def window(case, *args, **kwargs):
                if case.startswith('solana-'):
                    return {'status': 'PASSED'}, []
                batch = list(quotes()) if fill and case.startswith('pinned-') else partial
                return {'status': 'PASSED'}, launch.window_coverage({'quotes': batch}, 'evm:1')

            with tempfile.TemporaryDirectory() as directory:
                root = pathlib.Path(directory)
                config = root / 'integration/config/chain-targets.json'
                config.parent.mkdir(parents=True)
                config.write_text(json.dumps({'targets': {'ethereum': target}}))
                out = root / 'result'
                args = ['launch', '--output', str(out), '--evm-parser', 'parser', '--router', 'router',
                        '--router-replay', 'replay', '--solana-witness', 'witness',
                        '--archived-solana-window', 'capture', 'config', '--require-same-snapshot-coverage']
                with patch.object(launch, 'ROOT', root), patch.object(sys, 'argv', args), \
                        patch.object(launch, 'execute_window', side_effect=window) as run:
                    self.assertEqual(launch.main(), int(not fill))
                self.assertIn('pinned-ethereum-uniswap-v2', [call.args[0] for call in run.call_args_list])
                result = json.loads((out / 'summary.json').read_text())
                self.assertTrue(result['same_snapshot_coverage_required'])
                self.assertEqual(result['same_snapshot_matrix']['complete'], fill)

    def test_offline_gate_reports_all_launch_cells_and_excludes_unknown_solana_profiles(self):
        targets = json.loads((coverage.ROOT / 'integration/config/chain-targets.json').read_text())['targets']
        report = []
        for target in targets.values():
            for family in target['planned_protocols']:
                if family in coverage.SOLANA_FAMILIES:
                    profile = next(p for p in sorted(coverage.SOLANA_SWAP_PROFILES)
                                   if coverage.matches_profile(family, p))
                else:
                    profile = sorted(coverage.PROFILE_FAMILIES[family])[0]
                report.extend(quotes(target['chain_key'], profile))
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / 'report.json'
            for expected in (0, 1):
                if expected:
                    for quote in report:
                        if quote['snapshotRef']['block']['chain_key'].startswith('solana:'):
                            edge = quote['routes'][0]['path']['edges'][0]
                            edge['protocol'] += '-unsupported'
                            break
                path.write_text(json.dumps(report))
                output = io.StringIO()
                with patch.object(sys, 'argv', ['coverage', '--require-same-snapshot-coverage', str(path)]), \
                        contextlib.redirect_stdout(output):
                    self.assertEqual(coverage.main(), expected)
                matrix = json.loads(output.getvalue())['same_snapshot_matrix']
                self.assertEqual(matrix['expected_cells'], 64)
                self.assertEqual(matrix['observed_cells'], 64 - expected)
                self.assertEqual(len(matrix['cells']), 64)


if __name__ == '__main__':
    unittest.main()
