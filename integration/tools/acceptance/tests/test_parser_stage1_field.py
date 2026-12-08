"""Exercise stage-one field joins using the verifier report contracts."""

from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_capacity import SCOPE as CAPACITY_SCOPE
from parser_field_capacity_workload import SCOPE as WORKLOAD_SCOPE
from parser_field_dependencies import SCOPE as DEPENDENCIES_SCOPE
from parser_field_operational import DEPENDENCY_RECOVERY_SCOPES, FAULT_MODES, SCOPE as OPERATIONAL_SCOPE
from parser_field_slo import SCOPE as SLO_SCOPE, launch_targets
from parser_stage1_field import DEPENDENCY_CHECKS, DEPENDENCY_DESIGN_SCOPES, verified_router_handoff, verify_stage1_field
from parser_stage1_field_placement import DESIGN_SCOPE as REPLICA_DESIGN, SCOPE as REPLICA_SCOPE
from parser_stage1_field_sources import DESIGN_SCOPE as SOURCE_DESIGN, SCOPE as SOURCE_SCOPE


MANIFEST = '7' * 64
TOPIC = '9' * 32
CASE_CHAINS = {
    'process_fault': 'solana:mainnet-beta', 'ec2_node_fault': 'evm:1',
    'ebs_volume_fault': 'evm:8453', 'zone_fault': 'evm:10',
}


def time_window(start, end):
    return dict(start_unix_ms=start, end_unix_ms=end)


def router_handoff(chain):
    return dict(approval_sha256='2' * 64, capture_sha256='3' * 64, evidence_interval_sha256='4' * 64,
                kafka_topic_id=TOPIC, kafka_topic_sha256='5' * 64, checkpoints={name: {
                    'reference': dict(block={'chain_key': chain}, journal_seq=sequence, writer_epoch=writer),
                    'next_offset': offset, 'history_gaps': [], 'unit_sha256': f'{sequence:064x}',
                    'unit_kind': 'BLOCK_COMMIT',
                } for name, sequence, writer, offset in (('old', 100, 3, 401), ('new', 102, 4, 414),
                                                          ('continued', 106, 4, 452))})


class ParserStage1FieldTests(unittest.TestCase):
    def setUp(self):
        self.targets, self.targets_pin = launch_targets()
        self.slo = dict(version=2, scope=SLO_SCOPE, verdict='PASS', approval_sha256='1' * 64,
                        preflight_sha256='5' * 64, manifest_sha256=MANIFEST, targets_sha256=self.targets_pin,
                        approved_window=dict(time_window(1_000, 7_000), min_common_overlap_ms=3_000),
                        common_window=time_window(2_000, 5_500), common_observation_ms=3_500, missing_chains=[],
                        chains={chain: dict(verdict='PASS', counts={'FALSE_READY': 0, 'QUALIFIED': 8},
                                            coverage_start_unix_ms=1_650, coverage_end_unix_ms=5_800,
                                            common_window=dict(verdict='PASS', required_qualified_samples=3,
                                                               counts={'FALSE_READY': 0, 'QUALIFIED': 5}))
                                for chain in self.targets})
        cases = {}
        for index, (mode, chain) in enumerate(CASE_CHAINS.items(), 1):
            cases[mode] = dict(verdict='PASS', chain_key=chain, mode=mode, event_id=f'accepted-case-{index}',
                               capture_sha256=f'{index:064x}', fault_approval_sha256='9' * 64,
                               native_fault_scope=FAULT_MODES[mode][0], sampled_false_ready={'old': 0, 'new': 0},
                               observation_window=time_window(11_000, 13_500), parser_recovery_upper_ms=900,
                               handoff_upper_ms=1_400, router_recovery_upper_ms=1_200,
                               max_parser_recovery_ms=1_000, max_handoff_ms=1_800, max_router_recovery_ms=1_500,
                               writer_post_return_units=2, router_native_topic_identity_verified=True,
                               router_handoff=router_handoff(chain))
        zone = cases['zone_fault']
        zone['native_event_id'] = 'e' * 64
        match = {key: zone[key] for key in ('event_id', 'chain_key', 'native_event_id')}
        match.update(verdict='PASS', manifest_sha256=MANIFEST, resource_interval_unix_ns=[12_000_000_000, 13_000_000_000])
        zone['isolated_workload_capacity'] = dict(**match, scope=CAPACITY_SCOPE, approval_sha256='c' * 64,
                                                 resources={'parser': {'verdict': 'PASS'}, 'router': {'verdict': 'PASS'}},
                                                 workload=dict(scope=WORKLOAD_SCOPE, verdict='PASS', capacity_workload_verified=True,
                                                               canonical_commits=3, router_topic_id=TOPIC, writer_epoch=4,
                                                               isolation_interval_unix_ns=[11_900_000_000, 13_200_000_000],
                                                               workload_outer_interval_unix_ns=[12_050_000_000, 12_900_000_000]))
        zone['isolated_dependency_observation'] = dict(**match, scope=DEPENDENCIES_SCOPE, approval_sha256='b' * 64,
                                                      complete_samples=3, projected_journal_positions=2,
                                                      checks=dict.fromkeys(DEPENDENCY_CHECKS, True))
        self.operational = dict(version=2, scope=OPERATIONAL_SCOPE, verdict='PASS', approval_sha256='a' * 64,
                                manifest_sha256=MANIFEST, targets_sha256=self.targets_pin, missing_cases=[],
                                approved_window=time_window(10_000, 15_000), cases=cases)

    def verify(self, **kwargs):
        return verify_stage1_field(self.slo, self.operational, expected_manifest_sha256=MANIFEST,
                                   expected_targets_sha256=self.targets_pin, **kwargs)

    def add_dependency_recovery_cases(self):
        """Supply model verifier reports, with a different approved event per case."""
        cases = self.operational['cases']
        names = {}
        for name, mode, start in (('kafka_recovery', 'zone_fault', 30),
                                  ('postgres_recovery', 'process_fault', 50)):
            names[name] = {}
            for chain_index, chain in enumerate(sorted(self.targets), 1):
                index = start + chain_index
                case = f'{name}-{index}'
                row = deepcopy(cases[mode])
                handoff = router_handoff(chain)
                handoff.update(kafka_topic_id=f'{chain_index:032x}', kafka_topic_sha256=f'{chain_index:064x}',
                               evidence_interval_sha256=f'{index + 100:064x}')
                row.update(chain_key=chain, event_id=f'dependency-event-{index}', capture_sha256=f'{index:064x}',
                           router_handoff=handoff)
                evidence = dict(version=1, scope=DEPENDENCY_RECOVERY_SCOPES[name], verdict='PASS',
                                manifest_sha256=MANIFEST, approval_sha256=f'{index + 200:064x}',
                                chain_key=chain, event_id=row['event_id'], capture_sha256=row['capture_sha256'],
                                topic_id=handoff['kafka_topic_id'],
                                evidence_interval_sha256=handoff['evidence_interval_sha256'])
                if mode == 'zone_fault':
                    native_event_id = f'{index + 300:064x}'
                    row['native_event_id'] = evidence['native_event_id'] = native_event_id
                    for key in ('isolated_workload_capacity', 'isolated_dependency_observation'):
                        row[key].update(chain_key=chain, event_id=row['event_id'], native_event_id=native_event_id)
                    row['isolated_workload_capacity']['workload']['router_topic_id'] = handoff['kafka_topic_id']
                else:
                    evidence.update(promotion={'verdict': 'PASS'}, backup_restore={'verdict': 'PASS'})
                row[name] = evidence
                cases[case] = row
                names[name][chain] = case
        return names

    def assert_dependency_recovery(self, result, name, missing):
        recovery = result['dependency_recovery'][name]
        self.assertEqual(recovery['missing_chains'], missing)
        self.assertEqual(recovery['verdict'], 'INCONCLUSIVE' if missing else 'PASS')
        scope = DEPENDENCY_DESIGN_SCOPES[name]
        self.assertEqual(scope in result['unproven_design_scopes'], bool(missing))
        self.assertEqual(scope in result['missing_design_scope_inputs'], bool(missing))
        self.assertEqual(set(recovery['cases']), set(self.targets) - set(missing))

    def test_dependency_recovery_gates_each_require_all_launch_chains(self):
        baseline = set(self.verify()['unproven_design_scopes'])
        names = self.add_dependency_recovery_cases()
        result = self.verify()
        self.assertEqual(set(result['unproven_design_scopes']), baseline - set(DEPENDENCY_DESIGN_SCOPES.values()))
        cases = self.operational['cases']
        for name, other in (('kafka_recovery', 'postgres_recovery'), ('postgres_recovery', 'kafka_recovery')):
            with self.subTest(recovery=name):
                self.assert_dependency_recovery(result, name, [])
                self.assertEqual(result['dependency_recovery'][name]['cases'],
                                 {chain: [case] for chain, case in names[name].items()})
                missing = 'solana:mainnet-beta'
                row = cases[names[name][missing]]
                saved = row.pop(name)
                incomplete = self.verify()
                self.assert_dependency_recovery(incomplete, name, [missing])
                self.assert_dependency_recovery(incomplete, other, [])
                row[name] = saved

    def test_dependency_recovery_requires_the_matching_replayed_case(self):
        names = self.add_dependency_recovery_cases()
        cases = self.operational['cases']
        chain = 'evm:1'
        for name, other in (('kafka_recovery', 'postgres_recovery'), ('postgres_recovery', 'kafka_recovery')):
            row = cases[names[name][chain]]
            foreign = cases[names[name]['evm:8453']][name]
            valid = row[name]
            for key, wrong in (('manifest_sha256', '8' * 64), ('capture_sha256', foreign['capture_sha256']),
                               ('event_id', foreign['event_id']), ('chain_key', foreign['chain_key']),
                               ('topic_id', foreign['topic_id']),
                               ('evidence_interval_sha256', foreign['evidence_interval_sha256'])):
                with self.subTest(recovery=name, key=key):
                    row[name] = dict(valid, **{key: wrong})
                    result = self.verify()
                    self.assert_dependency_recovery(result, name, [chain])
                    self.assert_dependency_recovery(result, other, [])
            row[name] = valid

    def test_kafka_requires_a_zone_case_and_postgres_requires_both_subresults(self):
        names = self.add_dependency_recovery_cases()
        cases = self.operational['cases']
        chain = 'evm:1'
        kafka = cases[names['kafka_recovery'][chain]]
        kafka.update(mode='process_fault', native_fault_scope=FAULT_MODES['process_fault'][0])
        self.assert_dependency_recovery(self.verify(), 'kafka_recovery', [chain])
        self.assert_dependency_recovery(self.verify(), 'postgres_recovery', [])
        kafka.update(mode='zone_fault', native_fault_scope=FAULT_MODES['zone_fault'][0])

        postgres = cases[names['postgres_recovery'][chain]]
        evidence = postgres['postgres_recovery']
        for key in ('backup_restore', 'promotion'):
            with self.subTest(subresult=key):
                postgres['postgres_recovery'] = dict(evidence, **{key: {'verdict': 'INCONCLUSIVE'}})
                result = self.verify()
                self.assert_dependency_recovery(result, 'postgres_recovery', [chain])
                self.assert_dependency_recovery(result, 'kafka_recovery', [])

    def test_only_all_chain_source_coverage_clears_the_matching_scope(self):
        row = dict(verdict='PASS', transition_approval_sha256='d' * 64, topology_sha256='e' * 64)
        source = dict(scope=SOURCE_SCOPE, manifest_sha256=MANIFEST, targets_sha256=self.targets_pin,
                      verdict='PASS', approval_sha256='f' * 64, missing_chains=[], chains=dict.fromkeys(self.targets, row))
        baseline = self.verify()['unproven_design_scopes']
        self.assertEqual(set(self.verify(source_report=source)['unproven_design_scopes']), set(baseline) - {SOURCE_DESIGN})
        for altered in (dict(source, targets_sha256='a' * 64),
                        dict(source, chains={'evm:1': row}),
                        dict(source, verdict='INCONCLUSIVE')):
            with self.subTest(altered=altered):
                self.assertIn(SOURCE_DESIGN, self.verify(source_report=altered)['unproven_design_scopes'])

    def test_replica_placement_requires_native_handoff_coverage_on_every_chain(self):
        cases = self.operational['cases']
        template = deepcopy(cases['process_fault'])
        for index, chain in enumerate(sorted(self.targets), 20):
            handoff = router_handoff(chain)
            row = dict(template, chain_key=chain, capture_sha256=f'{index:064x}', event_id=f'placement-{index}',
                       router_handoff=handoff)
            row['replica_placement'] = dict(
                version=1, scope=REPLICA_SCOPE, verdict='PASS', manifest_sha256=MANIFEST, chain_key=chain,
                event_id=row['event_id'], parser_capture_sha256=row['capture_sha256'], approval_sha256='1' * 64,
                parser_placement_approval_sha256='9' * 64,
                router_approvals={'first': handoff['approval_sha256'], 'second': '8' * 64},
                inventory_sha256=dict(before='2' * 64, after='3' * 64, infrastructure='4' * 64),
                **{key: handoff[key] for key in ('kafka_topic_id', 'kafka_topic_sha256', 'evidence_interval_sha256')},
            )
            cases[f'replica-{index}'] = row
        result = self.verify()
        self.assertEqual(result['replica_placement_verdict'], 'PASS')
        self.assertNotIn(REPLICA_DESIGN, result['unproven_design_scopes'])
        first = cases['replica-20']
        first['replica_placement']['kafka_topic_id'] = '8' * 32
        result = self.verify()
        self.assertEqual(result['replica_placement_verdict'], 'INCONCLUSIVE')
        self.assertEqual(result['missing_replica_placement_chains'], [first['chain_key']])
        self.assertIn(REPLICA_DESIGN, result['unproven_design_scopes'])

    def test_scoped_pass_covers_eight_chains_four_modes_and_both_runtimes(self):
        result = self.verify()
        self.assertEqual(result['verdict'], 'PASS')
        self.assertTrue(result['machine_checks_met'])
        self.assertEqual(result['steady_state_slo']['qualified_chains'], sorted(self.targets))
        self.assertEqual(result['missing_fault_modes'], [])
        self.assertEqual(result['missing_owner_runtimes'], [])
        self.assertEqual(result['qualifying_zone_cases'], ['zone_fault'])
        self.assertEqual(set(result['router_handoffs']), set(CASE_CHAINS))
        self.assertIn('postgres_primary_failover_and_backup_recovery', result['unproven_design_scopes'])
        self.assertNotIn('parser_stage_accepted', result)

    def test_requires_same_candidate_exact_targets_and_new_approval_version(self):
        self.slo['manifest_sha256'] = '4' * 64
        self.assertEqual(self.verify()['verdict'], 'INVALID_ARTIFACT')
        self.slo['manifest_sha256'] = MANIFEST
        self.operational['targets_sha256'] = '4' * 64
        self.assertEqual(self.verify()['verdict'], 'INVALID_ARTIFACT')
        self.operational['targets_sha256'] = self.targets_pin
        self.slo['version'] = 1
        self.assertEqual(self.verify()['steady_state_slo']['verdict'], 'INCONCLUSIVE')
        self.slo['version'] = 2
        self.operational['version'] = 1
        self.assertEqual(self.verify()['operational_takeover_slo']['verdict'], 'INCONCLUSIVE')
        with self.assertRaisesRegex(ValueError, 'STAGE1_FIELD_CANDIDATE_AND_TARGETS'):
            verify_stage1_field(self.slo, self.operational, expected_manifest_sha256=MANIFEST,
                                expected_targets_sha256='4' * 64)

    def test_no_report_or_incomplete_common_window_contributes_no_pass(self):
        self.assertEqual(verify_stage1_field(None, None, expected_manifest_sha256=MANIFEST,
                                            expected_targets_sha256=self.targets_pin)['verdict'], 'INCONCLUSIVE')
        self.slo['common_observation_ms'] -= 1
        self.assertEqual(self.verify()['steady_state_slo']['verdict'], 'INCONCLUSIVE')
        self.slo['common_observation_ms'] += 1
        del self.slo['chains']['evm:1']
        result = self.verify()
        self.assertEqual(result['verdict'], 'INCONCLUSIVE')
        self.assertEqual(result['steady_state_slo']['missing_chains'], ['evm:1'])

    def test_false_ready_on_an_individual_chain_or_fault_cannot_be_masked(self):
        self.slo['chains']['evm:1']['counts']['FALSE_READY'] = 1
        self.assertEqual(self.verify()['steady_state_slo']['verdict'], 'FAIL')
        self.slo['chains']['evm:1']['counts']['FALSE_READY'] = 0
        self.operational['cases']['process_fault']['sampled_false_ready']['old'] = 1
        self.assertEqual(self.verify()['operational_takeover_slo']['verdict'], 'FAIL')

    def test_optional_solana_history_archive_keeps_router_handoff_compatible(self):
        chain = 'solana:mainnet-beta'
        handoff = router_handoff(chain)
        self.assertTrue(verified_router_handoff(handoff, chain))
        anchor = handoff['checkpoints']['continued']
        archive = {'through': 1, 'sha256': '3' * 64}
        anchor['history_gap_archive'] = archive
        self.assertTrue(verified_router_handoff(handoff, chain))
        for invalid in (None, dict(archive, through=0), dict(archive, through=True), dict(archive, sha256='AB' * 32)):
            with self.subTest(invalid=invalid):
                anchor['history_gap_archive'] = invalid
                self.assertFalse(verified_router_handoff(handoff, chain))
        evm = router_handoff('evm:1')
        evm['checkpoints']['continued']['history_gap_archive'] = archive
        self.assertFalse(verified_router_handoff(evm, 'evm:1'))

    def test_missing_runtime_and_router_native_checkpoints_are_explicit(self):
        cases = self.operational['cases']
        cases['process_fault']['chain_key'] = 'evm:56'
        cases['process_fault']['router_handoff'] = router_handoff('evm:56')
        result = self.verify()
        self.assertEqual(result['missing_fault_modes'], [])
        self.assertEqual(result['missing_owner_runtimes'], ['chain-parser-rust'])
        del cases['ebs_volume_fault']['router_handoff']['checkpoints']['continued']
        result = self.verify()
        self.assertEqual(result['missing_fault_modes'], ['ebs_volume_fault'])
        self.assertNotIn('ebs_volume_fault', result['router_handoffs'])

    def test_zone_dependencies_must_cover_the_same_workload_and_native_event(self):
        zone = self.operational['cases']['zone_fault']
        valid = deepcopy(zone['isolated_dependency_observation'])
        for change in (None, {'resource_interval_unix_ns': [12_000_000_000, 13_100_000_000]},
                       {'native_event_id': 'd' * 64}, {'verdict': 'INCONCLUSIVE'}):
            with self.subTest(change=change):
                zone['isolated_dependency_observation'] = None if change is None else dict(valid, **change)
                result = self.verify()
                self.assertEqual(result['verdict'], 'INCONCLUSIVE')
                self.assertEqual(result['missing_fault_modes'], ['zone_fault'])
                self.assertEqual(result['qualifying_zone_cases'], [])
        zone['isolated_dependency_observation'] = valid
        zone['isolated_workload_capacity']['workload']['router_topic_id'] = 'b' * 32
        self.assertNotIn('zone_fault', self.verify()['router_handoffs'])

    def test_archive_restore_clears_only_observed_isolation_gap(self):
        zone = self.operational['cases']['zone_fault']
        recovery = dict(scope='FIELD_ROUTER_ARCHIVE_RECOVERY', verdict='PASS', router_archive_recovery_verified=True,
                        manifest_sha256=MANIFEST, event_id=zone['event_id'], chain_key=zone['chain_key'],
                        native_event_id=zone['native_event_id'], topic_id=TOPIC, approval_sha256='1' * 64,
                        checkpoint_manifest_sha256='2' * 64, checkpoint_payload_sha256='3' * 64,
                        recovery_unix_ns=[12_100_000_000, 12_300_000_000])
        isolated = 'checkpoint_archive_recovery_during_observed_isolation'
        placement = 'checkpoint_archive_independent_failure_domain_placement'
        self.assertIn(isolated, self.verify()['unproven_design_scopes'])
        zone['isolated_archive_recovery'] = recovery
        result = self.verify()
        self.assertIn('zone_fault', result['archive_recoveries'])
        self.assertNotIn(isolated, result['unproven_design_scopes'])
        self.assertIn(placement, result['unproven_design_scopes'])
        for change in ({'native_event_id': 'f' * 64}, {'topic_id': '0' * 32},
                       {'recovery_unix_ns': [11_000_000_000, 12_300_000_000]}):
            with self.subTest(change=change):
                zone['isolated_archive_recovery'] = dict(recovery, **change)
                self.assertEqual(self.verify()['archive_recoveries'], {})
                self.assertIn(isolated, self.verify()['unproven_design_scopes'])
