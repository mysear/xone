import json
from pathlib import Path
import sys
import tempfile
from threading import Barrier
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import launch_parser_windows as launcher
from launch_parser_windows import run_evm_tasks, run_tasks


class OfflineReplayScheduling(unittest.TestCase):
    def test_evm_windows_overlap_with_isolated_paths_and_ordered_results(self):
        both_running = Barrier(2)

        def replay(name, directory, timeout, *, stop_event):
            (directory / 'fixture').write_text(name)
            both_running.wait(timeout)
            if name == 'invalid':
                raise ValueError('witness rejected')
            return dict(status='PASSED')

        def solana(directory, timeout):
            return dict(status='PASSED')

        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            names = ['valid', 'invalid']
            outcomes = run_evm_tasks([(name, replay, (name,)) for name in names], output, 5, 2)
            outcomes.extend(run_tasks([('solana', solana, ())], output, 5, first=len(names) + 1))
            self.assertEqual(outcomes, [
                dict(run='01-valid', status='PASSED'),
                dict(run='02-invalid', status='INVALID_ARTIFACT', error='witness rejected'),
                dict(run='03-solana', status='PASSED'),
            ])
            self.assertEqual((output / '01-valid/fixture').read_text(), 'valid')
            self.assertEqual((output / '02-invalid/fixture').read_text(), 'invalid')


class LiveFaultBinaryBinding(unittest.TestCase):
    def test_fault_report_matches_both_runtime_files_and_initial_candidate(self):
        paths = [
            'chain-parser-go/bin/chain-parser-go',
            'chain-parser-rust/target/debug/fixture-parser-rust',
            'dex-router/target/debug/dex-router',
        ]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for name in paths:
                path = root / name
                path.parent.mkdir(parents=True)
                path.write_bytes(name.encode())
            binaries = {name: launcher.file_sha256(root / name) for name in paths}

            def run(command, _log_path, _timeout):
                self.assertIn('--parser-router-consumption', command)
                report_path = Path(command[command.index('--output') + 1])
                report_path.write_text(json.dumps(dict(
                    tool_sha256=launcher.file_sha256(launcher.TOOLS / 'reorg_smoke.py'),
                    measured_at_unix_ms=time.time_ns() // 1_000_000,
                    process_binaries_sha256=binaries,
                )))
                return dict(status='PASSED')

            with patch.object(launcher, 'ROOT', root), patch.object(launcher, 'run_fault_command', run):
                with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_FAULT_CANDIDATE_BINARIES'):
                    launcher.run_local_faults(root, 5, expected_binaries={**binaries, paths[-1]: '0' * 64})
                (root / paths[-1]).write_bytes(b'replaced')
                with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_FAULT_PROCESS_BINARIES'):
                    launcher.run_local_faults(root, 5)


class CaptureBuildBinding(unittest.TestCase):
    def test_launcher_keeps_artifact_and_capture_selected_before_aliases_change(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            original, replacement = root / 'original', root / 'replacement'
            for folder in (original, replacement):
                folder.mkdir()
                (folder / 'binary').write_bytes(folder.name.encode())
            binary_alias, capture_alias = root / 'bin-latest', root / 'capture-latest'
            binary_alias.symlink_to(original / 'binary')
            capture_alias.symlink_to(original, target_is_directory=True)
            manifest = dict(source={'commit': '1' * 40}, artifacts={
                role: {'path': f'bin/{role}'}
                for role in ('go-parser-acceptance', 'go-source-evidence', 'rust-source-evidence')
            })
            capture_digest = '1' * 64
            argv = ['launcher', '--output', str(root / 'out'), '--evm-capture', 'base-follow', str(capture_alias),
                    '--capture-sha256', str(capture_alias), capture_digest, '--parser-acceptance-bin', str(binary_alias),
                    '--candidate-build-manifest', str(root / 'manifest.json'), '--candidate-build-manifest-sha256', '2' * 64]

            def verify(_manifest, role, path):
                self.assertEqual(role, 'go-parser-acceptance')
                self.assertEqual(path, (original / 'binary').resolve())
                binary_alias.unlink()
                binary_alias.symlink_to(replacement / 'binary')
                capture_alias.unlink()
                capture_alias.symlink_to(replacement, target_is_directory=True)
                return launcher.file_sha256(path)

            def replay(path, _name, _target, binary, _pool_witness, _policy_dir, _timeout, *,
                       capture_digest, pool_witness_digest):
                self.assertEqual(path, original.resolve())
                self.assertEqual(binary, (original / 'binary').resolve())
                self.assertEqual(capture_digest, '1' * 64)
                self.assertIsNone(pool_witness_digest)
                return dict(status='PASSED', chain_key='evm:8453', pools=[], restart_replayed=False)

            with patch.object(sys, 'argv', argv), patch.object(launcher, 'read_build_manifest', return_value=manifest), \
                    patch.object(launcher, 'verify_build_artifact', verify), patch.object(launcher, 'run_evm', replay):
                self.assertEqual(launcher.main(), 0)
            summary = json.loads((root / 'out/summary.json').read_text())
            self.assertEqual(summary['tools']['evm_parser_sha256'], launcher.file_sha256(original / 'binary'))

    def test_evm_capture_pin_is_checked_before_starting_the_parser(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'capture.json').write_text('{}')
            with patch.object(launcher, 'run_case') as run:
                with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_CAPTURE_DIGEST'):
                    launcher.run_evm(root, 'base-follow', {}, root / 'binary', None, root, 5,
                                     capture_digest='a' * 64)
                run.assert_not_called()

    def test_bsc_owner_manifest_pin_is_checked_before_starting_the_replay(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'owner-capture.json').write_text('{}')
            with patch.object(launcher, 'run_case') as run:
                with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_CAPTURE_DIGEST'):
                    launcher.run_bsc_owner_sample(root, 'root', 'commit', root / 'binary', {}, root, 5,
                                                  capture_digest='a' * 64)
                run.assert_not_called()

    def test_independently_pinned_evm_witness_cannot_be_replaced(self):
        case = launcher.CASES['base-follow']
        capture = dict(case='base-follow', creation_hash=case.creation_hash, target_hash=case.quote_hash,
                       successor_hashes=list(case.quote_successors), rpc_sha256=['1' * 64] * len(case.sources))
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            prior = [(capture, '2' * 64), (capture, '2' * 64), ({}, '3' * 64), ({}, '4' * 64)]
            with (patch.object(launcher, 'read_object', side_effect=prior),
                  patch.object(launcher, 'run_case', return_value={'status': 'PASSED'}),
                  patch.object(launcher, 'evm_window', return_value={}),
                  patch('parser_pool_witness.verify_parser_pool_witness') as verify):
                outcome = launcher.run_evm(root, 'base-follow', {}, root / 'binary', (root / 'witness', []),
                                           root, 5, capture_digest='2' * 64, pool_witness_digest='9' * 64)
            self.assertEqual(outcome['independent_pool_state'],
                             dict(status='INVALID_ARTIFACT', error='PARSER_WINDOW_EVM_WITNESS_DIGEST'))
            verify.assert_not_called()

    def test_active_slipstream_requires_an_independent_capture_pin_before_replay(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'capture.json').write_text('{}')
            sources = root / 'sources.json'
            sources.write_text('{}')
            with patch.object(launcher, 'run_case') as run:
                for digest in (None, 'a' * 64):
                    with self.subTest(digest=digest), self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_CAPTURE_DIGEST'):
                        launcher.run_base_slipstream_active(root, sources, {}, root / 'binary', root, 5,
                                                           capture_digest=digest)
                run.assert_not_called()

    def test_solana_capture_metadata_requires_an_independent_capture_pin_and_correct_roles(self):
        candidate = dict(source={'commit': '1' * 40}, artifacts={
            'rust-parser': {'sha256': 'b' * 64},
            'rust-source-evidence': {'sha256': 'c' * 64},
        })
        digest = 'a' * 64
        outcome = {}
        self.assertEqual(launcher.recorded_solana_owner_binding(outcome, candidate, digest), 'NOT_RECORDED')
        outcome['recorded_capture_owner_build'] = dict(manifest_sha256=digest, source_commit='1' * 40,
                                                      rust_parser_sha256='b' * 64, rust_source_evidence_sha256='c' * 64)
        self.assertEqual(launcher.recorded_solana_owner_binding(outcome, candidate, digest),
                         'CAPTURE_NOT_INDEPENDENTLY_PINNED')
        outcome['independent_capture_manifest_sha256'] = 'd' * 64
        self.assertEqual(launcher.recorded_solana_owner_binding(outcome, candidate, digest),
                         'PINNED_CAPTURE_METADATA_MATCHES')
        outcome['recorded_capture_owner_build']['rust_parser_sha256'] = 'c' * 64
        self.assertEqual(launcher.recorded_solana_owner_binding(outcome, candidate, digest), 'CANDIDATE_METADATA_MISMATCH')


class FieldOperationalLauncher(unittest.TestCase):
    def test_field_results_require_candidate_and_leave_stage_acceptance_separate(self):
        approval_digest = 'a' * 64
        candidate_digest = 'b' * 64
        candidate = dict(source={'commit': '1' * 40}, artifacts={
            role: {'path': f'bin/{role}'}
            for role in ('go-parser-acceptance', 'go-source-evidence', 'rust-source-evidence')
        })
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            manifest = root / 'manifest.json'
            approval = root / 'approval.json'
            inputs = root / 'inputs.json'
            plan = ['--field-operational-plan', str(approval), approval_digest, str(inputs)]
            argv = ['launcher', '--output', str(root / 'missing-candidate'), *plan]
            with patch.object(sys, 'argv', argv), patch.object(sys.stderr, 'write') as stderr:
                with self.assertRaises(SystemExit) as error:
                    launcher.main()
                self.assertEqual(error.exception.code, 2)
                self.assertIn('--field-operational-plan requires the candidate', stderr.call_args.args[0])

            for verdict, status in (('PASS', 0), ('INCONCLUSIVE', 1)):
                with self.subTest(verdict=verdict):
                    output = root / verdict
                    argv = ['launcher', '--output', str(output), *plan, '--candidate-build-manifest', str(manifest),
                            '--candidate-build-manifest-sha256', candidate_digest, '--case-timeout', '90']
                    with patch.object(sys, 'argv', argv), patch.object(launcher, 'read_build_manifest', return_value=candidate), \
                            patch('parser_field_operational.verify_operational_campaign',
                                  return_value={'verdict': verdict}) as verify:
                        self.assertEqual(launcher.main(), status)
                    result = json.loads((output / 'summary.json').read_text())
                    verify.assert_called_once_with(approval, approval_digest, inputs, manifest,
                                                   expected_manifest_sha256=candidate_digest,
                                                   expected_targets_sha256=result['targets_sha256'],
                                                   journal_auditor=root / 'bin/go-source-evidence', journal_timeout=90)
                    self.assertEqual(result['stage1_evidence']['operational_takeover_slo'], verdict)
                    self.assertEqual(result['stage1_evidence']['mainnet_operational_slo'], 'NOT_EVALUATED')
                    self.assertFalse(result['parser_stage_accepted'])


class Stage1SealLauncher(unittest.TestCase):
    def test_strict_mode_requires_a_candidate_before_creating_output(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / 'summary'
            argv = ['launcher', '--output', str(output), '--require-stage1-seal']
            with patch.object(sys, 'argv', argv), patch.object(sys.stderr, 'write') as stderr:
                with self.assertRaises(SystemExit) as error:
                    launcher.main()
                self.assertEqual(error.exception.code, 2)
                self.assertIn('--require-stage1-seal requires the candidate', stderr.call_args.args[0])
            self.assertFalse(output.exists())

    def test_strict_mode_reports_unproven_scopes_and_exits_nonzero_on_a_candidate_only(self):
        from test_parser_build_manifest import manifest

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            output = root / 'summary'
            argv = ['launcher', '--output', str(output), '--require-stage1-seal',
                    '--candidate-build-manifest', str(root / 'manifest.json'),
                    '--candidate-build-manifest-sha256', 'b' * 64]
            with patch.object(sys, 'argv', argv), patch.object(launcher, 'read_build_manifest', return_value=manifest()):
                self.assertEqual(launcher.main(), 1)
            report = json.loads((output / 'summary.json').read_text())
            self.assertFalse(report['parser_stage_accepted'])
            self.assertEqual(report['stage1_seal']['verdict'], 'INCONCLUSIVE')
            self.assertEqual(report['stage1_seal']['checks']['candidate_executables'], 'MANIFEST_VERIFIED')
            self.assertIn('verified_router_consumable_snapshot_payloads_for_launch_matrix',
                          report['stage1_seal']['unverified_design_scopes'])

    def test_passing_machine_prerequisites_do_not_certify_unverified_field_scopes(self):
        summary = dict(stage1_evidence={}, windows=[], supplemental_evidence=[], targets_sha256='a' * 64,
                       candidate_build={'status': 'PASSED'})
        field = dict(verdict='PASS', unproven_design_scopes=['independent checkpoint archive'])
        with (patch('parser_stage1_replay.verify_stage1_replay', return_value={'verdict': 'PASS'}),
              patch('parser_stage1_field.verify_stage1_field', return_value=field),
              patch('parser_stage1_solana_sources.verify_stage1_solana_sources', return_value={'verdict': 'PASS'}),
              patch('parser_stage1_snapshots.verify_stage1_snapshots', return_value={'verdict': 'PASS'})):
            result = launcher.stage1_seal(summary, {}, {}, 'b' * 64, targets={}, output=Path('unused'))
        self.assertEqual(result['prerequisites_verdict'], 'PASS')
        self.assertEqual(result['verdict'], 'INCONCLUSIVE')
        self.assertIn('independent checkpoint archive', result['unverified_design_scopes'])
        self.assertIn('solana_source_transition_raw_kafka_payloads', result['unverified_design_scopes'])

    def test_strict_seal_requires_verified_solana_rwx_even_if_other_scopes_pass(self):
        summary = dict(stage1_evidence={}, windows=[], supplemental_evidence=[], targets_sha256='a' * 64,
                       candidate_build={'status': 'PASSED'})
        passing = {'verdict': 'PASS'}
        field = dict(verdict='PASS', unproven_design_scopes=[])
        source = dict(verdict='PASS', raw_kafka_payloads_verified=True)
        with (patch('parser_stage1_replay.verify_stage1_replay', return_value=passing),
              patch('parser_stage1_field.verify_stage1_field', return_value=field),
              patch('parser_stage1_field_sources.verify_field_sources', return_value=passing),
              patch('parser_stage1_solana_sources.verify_stage1_solana_sources', return_value=source),
              patch('parser_stage1_evm_body_sources.verify_stage1_evm_body_sources', return_value=passing),
              patch('parser_stage1_snapshots.verify_stage1_snapshots', return_value=passing)):
            result = launcher.stage1_seal(summary, {}, {}, 'b' * 64, targets={}, output=Path('unused'))
            self.assertEqual(result['checks']['solana_bank_exchange_rwx'], 'INCONCLUSIVE')
            self.assertEqual(result['verdict'], 'INCONCLUSIVE')
            self.assertIn('solana_bank_exchange_cross_node_locks_and_physical_storage', result['unverified_design_scopes'])
            with patch('parser_stage1_solana_rwx.verify_stage1_solana_rwx', return_value=passing):
                result = launcher.stage1_seal(summary, {}, {}, 'b' * 64, targets={}, output=Path('unused'))
            self.assertEqual(result['verdict'], 'PASS')
            with patch('parser_stage1_solana_rwx.verify_stage1_solana_rwx', side_effect=ValueError('invalid packet')):
                result = launcher.stage1_seal(summary, {}, {}, 'b' * 64, targets={}, output=Path('unused'))
            self.assertEqual(result['checks']['solana_bank_exchange_rwx'], 'INVALID_ARTIFACT')
            self.assertEqual(result['verdict'], 'INVALID_ARTIFACT')


class Stage1SlipstreamCoverage(unittest.TestCase):
    def test_active_slipstream_coverage_does_not_satisfy_fixed_regression(self):
        chain = 'evm:8453'
        block = dict(chain_key=chain, number_or_slot=67579269, hash='0x' + 'a' * 64)
        pool = dict(pool_id='0x' + 'b' * 40, protocol='aerodrome-slipstream-context')
        fields = sorted(launcher.POOL_IDENTITY_FIELDS | launcher.EVM_WITNESS_FIELDS['Slipstream'])
        name = 'slipstream-active-history-follow'
        result = dict(status='PASSED', run=name, case=name, chain_key=chain, last=block,
                      pools=[pool], restart_replayed=True, independent_pool_state=dict(
                          status='PASSED', reference={'block': block}, pools=[dict(pool, fields=fields)],
                          witness_source_ids=['rpc-' + 'a' * 24, 'rpc-' + 'b' * 24],
                          owner_endpoint_hosts_checked=True, evidence_sha256='c' * 64))
        targets = {'base': dict(chain_key=chain, family='evm', planned_protocols=['Slipstream'])}
        matrix = launcher.planned_matrix(targets, [result])
        self.assertEqual(matrix[0]['window_status'], 'REPLAY_VERIFIED')

        evidence = launcher.stage1_evidence(matrix, [result], [], required=True)
        self.assertEqual(evidence['evm_states'][0]['qualifying_runs'], [name])
        self.assertFalse(evidence['checks']['fixed_slipstream_regression'])
        self.assertEqual(evidence['fixed_slipstream_regression'], dict(
            case='slipstream-swaps-follow', status='MISSING_OR_UNVERIFIED', qualifying_runs=[]))


if __name__ == '__main__':
    unittest.main()
