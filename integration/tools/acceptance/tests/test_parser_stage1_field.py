"""Exercise stage-one field joins using the verifier report contracts."""

from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_capacity import SCOPE as CAPACITY_SCOPE
from parser_field_capacity_workload import SCOPE as WORKLOAD_SCOPE
from parser_field_dependencies import SCOPE as DEPENDENCIES_SCOPE
from parser_field_operational import (
    DEPENDENCY_RECOVERY_SCOPES, FAULT_MODES, SCOPE as OPERATIONAL_SCOPE, TERMINAL_FAULT_MODES,
)
from parser_field_slo import SCOPE as SLO_SCOPE, launch_targets
from parser_field_zone import OUTAGE_SCOPE
from parser_stage1_field import (
    ARCHIVE_ISOLATION_SCOPE, ARCHIVE_PLACEMENT_SCOPE, DEPENDENCY_CHECKS, DEPENDENCY_DESIGN_SCOPES,
    TERMINAL_FAILURE_SCOPE, verified_router_handoff, verify_stage1_field,
)
from parser_stage1_field_placement import DESIGN_SCOPE as REPLICA_DESIGN, SCOPE as REPLICA_SCOPE
from parser_stage1_field_sources import DESIGN_SCOPE as SOURCE_DESIGN, SCOPE as SOURCE_SCOPE


MANIFEST = '7' * 64
TOPIC = '9' * 32
ZONE_LOSS_DESIGN = 'availability_zone_loss_beyond_the_observed_approved_vpc_network_isolation'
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


def replica_placement(row):
    handoff = row['router_handoff']
    return dict(
        version=1, scope=REPLICA_SCOPE, verdict='PASS', manifest_sha256=MANIFEST, chain_key=row['chain_key'],
        event_id=row['event_id'], parser_capture_sha256=row['capture_sha256'], approval_sha256='1' * 64,
        parser_placement_approval_sha256='9' * 64, router_accepted_sockets_verified=True,
        router_approvals={'first': handoff['approval_sha256'], 'second': '8' * 64},
        inventory_sha256=dict(before='2' * 64, after='3' * 64, infrastructure='4' * 64),
        router_domains={'first': dict(host_id='router-host-1', region='us-east-1', zone_id='use1-az2'),
                        'second': dict(host_id='router-host-2', region='us-east-1', zone_id='use1-az3')},
        **{key: handoff[key] for key in ('kafka_topic_id', 'kafka_topic_sha256', 'evidence_interval_sha256')},
    )


class ParserStage1FieldTests(unittest.TestCase):
    def setUp(self):
        self.targets, self.targets_pin = launch_targets()
        self.slo = dict(version=2, scope=SLO_SCOPE, verdict='PASS', approval_sha256='1' * 64,
                        preflight_sha256='5' * 64, manifest_sha256=MANIFEST, targets_sha256=self.targets_pin,
                        approved_window=dict(time_window(1_000, 7_000), min_common_overlap_ms=3_000),
                        common_window=time_window(2_000, 5_500), common_observation_ms=3_500, missing_chains=[],
                        chains={chain: dict(verdict='PASS', counts={'FALSE_READY': 0, 'QUALIFIED': 8},
                                            parser_accepted_sockets_verified=True,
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
                               raw_journal_units_verified=True, raw_journal_unit_verifier_sha256='8' * 64,
                               parser_accepted_sockets_verified=True, router_accepted_sockets_verified=True,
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

    def field_case(self, mode, chain, index):
        row = deepcopy(self.operational['cases'][mode])
        chain_index = sorted(self.targets).index(chain) + 1
        handoff = router_handoff(chain)
        handoff.update(kafka_topic_id=f'{chain_index:032x}', kafka_topic_sha256=f'{chain_index:064x}',
                       evidence_interval_sha256=f'{index + 100:064x}')
        row.update(chain_key=chain, event_id=f'field-event-{index}', capture_sha256=f'{index:064x}',
                   router_handoff=handoff)
        if mode == 'zone_fault':
            row['native_event_id'] = f'{index + 300:064x}'
            for key in ('isolated_workload_capacity', 'isolated_dependency_observation'):
                row[key].update(chain_key=chain, event_id=row['event_id'], native_event_id=row['native_event_id'])
            row['isolated_workload_capacity']['workload']['router_topic_id'] = handoff['kafka_topic_id']
        return row

    def observed_zone_case(self, chain='evm:10', index=111):
        row = self.field_case('zone_fault', chain, index)
        start, end = row['isolated_workload_capacity']['workload']['isolation_interval_unix_ns']
        row['native_fault_scope'] = OUTAGE_SCOPE
        row['replica_placement'] = replica_placement(row)
        row['observed_zone_outage'] = dict(
            version=1, scope=OUTAGE_SCOPE, zone_fault_execution_verified=True, manifest_sha256=MANIFEST,
            approval_sha256=row['fault_approval_sha256'], capture_sha256=row['capture_sha256'],
            event_id=row['event_id'], chain_key=row['chain_key'], native_event_id=row['native_event_id'],
            evidence_interval_sha256=row['router_handoff']['evidence_interval_sha256'],
            region='us-east-1', zone_ids={'old': 'use1-az1', 'new': 'use1-az2'},
            provider_receipt_sha256={'health': 'b' * 64, 'affected': 'c' * 64}, old_unavailable_requests=1,
            observation_unix_ns={'before': [start - 300, start - 200], 'isolated': [start - 1, start],
                                 'held': [end, end + 1], 'resumed': [end + 200, end + 300]},
            observer_clock_uncertainty_ns=0,
        )
        return row

    def assert_unproven_zone_loss(self):
        result = self.verify()
        self.assertEqual(result['observed_zone_outages'], [])
        self.assertIn(ZONE_LOSS_DESIGN, result['unproven_design_scopes'])
        self.assertIn(ZONE_LOSS_DESIGN, result['missing_design_scope_inputs'])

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
                row = self.field_case(mode, chain, index)
                handoff = row['router_handoff']
                evidence = dict(version=1, scope=DEPENDENCY_RECOVERY_SCOPES[name], verdict='PASS',
                                manifest_sha256=MANIFEST, approval_sha256=f'{index + 200:064x}',
                                chain_key=chain, event_id=row['event_id'], capture_sha256=row['capture_sha256'],
                                topic_id=handoff['kafka_topic_id'],
                                evidence_interval_sha256=handoff['evidence_interval_sha256'])
                if mode == 'zone_fault':
                    evidence['native_event_id'] = row['native_event_id']
                else:
                    evidence.update(promotion={'verdict': 'PASS'}, backup_restore={'verdict': 'PASS'})
                row[name] = evidence
                cases[case] = row
                names[name][chain] = case
        return names

    def add_terminal_fault_cases(self):
        names = {}
        for mode, base, start in (('process_exit', 'process_fault', 70),
                                  ('local_disk_fault', 'ebs_volume_fault', 72)):
            names[mode] = {}
            scope, verified = TERMINAL_FAULT_MODES[mode]
            for index, chain in enumerate(('evm:1', 'solana:mainnet-beta'), start + 1):
                owner = self.targets[chain]['owner']
                case = f'{mode}-{owner}'
                row = self.field_case(base, chain, index)
                handoff = row['router_handoff']
                row.update(mode=mode, native_fault_scope=scope, terminal_fault=dict(
                    version=1, scope=scope, verdict='PASS', manifest_sha256=MANIFEST,
                    approval_sha256=row['fault_approval_sha256'], capture_sha256=row['capture_sha256'],
                    chain_key=chain, event_id=row['event_id'], topic_id=handoff['kafka_topic_id'],
                    evidence_interval_sha256=handoff['evidence_interval_sha256'], **{verified: True}))
                self.operational['cases'][case] = row
                names[mode][owner] = case
        return names

    def add_archive_placement_cases(self):
        names = {}
        for index, chain in enumerate(sorted(self.targets), 91):
            case = f'archive-placement-{index}'
            row = self.field_case('zone_fault', chain, index)
            handoff = row['router_handoff']
            row['isolated_archive_recovery'] = dict(
                scope='FIELD_ROUTER_ARCHIVE_RECOVERY', verdict='PASS', router_archive_recovery_verified=True,
                router_accepted_sockets_verified=True,
                manifest_sha256=MANIFEST, event_id=row['event_id'], chain_key=chain, native_event_id=row['native_event_id'],
                topic_id=handoff['kafka_topic_id'], approval_sha256='1' * 64, checkpoint_manifest_sha256='2' * 64,
                checkpoint_payload_sha256='3' * 64, recovery_unix_ns=[12_100_000_000, 12_300_000_000],
                parser_capture_sha256=row['capture_sha256'], evidence_interval_sha256=handoff['evidence_interval_sha256'],
                archive_independent_fault_domain_verified=True, archive_provider=dict(
                    scope='AWS_S3_REGIONAL_VERSIONED_OBJECTS', region='us-east-1',
                    storage_classes={'manifest': 'STANDARD', 'payload': 'STANDARD_IA'}, cloudtrail_sha256='f' * 64,
                    object_head_sha256={'manifest': 'a' * 64, 'payload': 'b' * 64},
                    request_ids={'manifest': f'MANIFEST{index:012d}', 'payload': f'PAYLOAD{index:012d}'}))
            self.operational['cases'][case] = row
            names[chain] = case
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

    def approved_sources(self):
        rows = {}
        for chain, slo in self.slo['chains'].items():
            slo.update(policy_sha256='b' * 64, source_approval=dict(
                owner_operators=['operator-a', 'operator-b', 'operator-c'], witness_operator='witness-a',
                witness_url_sha256='c' * 64,
            ))
            rows[chain] = dict(verdict='PASS', transition_approval_sha256='d' * 64, topology_sha256='e' * 64,
                               source_endpoints=[dict(operator='operator-a', endpoint_sha256='1' * 64),
                                                 dict(operator='operator-b', endpoint_sha256='2' * 64)])
        return dict(scope=SOURCE_SCOPE, manifest_sha256=MANIFEST, targets_sha256=self.targets_pin,
                    verdict='PASS', approval_sha256='f' * 64, missing_chains=[], chains=rows)

    def test_only_all_chain_source_coverage_clears_the_matching_scope(self):
        source = self.approved_sources()
        baseline = self.verify()['unproven_design_scopes']
        report = self.verify(source_report=source)
        self.assertEqual(set(report['unproven_design_scopes']), set(baseline) - {SOURCE_DESIGN})
        self.assertEqual(report['steady_state_source_binding'], dict(
            verdict='PASS', qualified_chains=sorted(self.targets), missing_chains=[], reasons={},
        ))
        for altered in (dict(source, targets_sha256='a' * 64),
                        dict(source, chains={'evm:1': source['chains']['evm:1']}),
                        dict(source, verdict='INCONCLUSIVE')):
            with self.subTest(altered=altered):
                self.assertIn(SOURCE_DESIGN, self.verify(source_report=altered)['unproven_design_scopes'])

    def test_slo_witness_must_be_distinct_from_primary_and_backup(self):
        for chain in ('evm:1', 'solana:mainnet-beta'):
            for index in range(2):
                with self.subTest(chain=chain, source_index=index):
                    source = self.approved_sources()
                    owner = source['chains'][chain]['source_endpoints'][index]
                    approval = self.slo['chains'][chain]['source_approval']
                    approval['witness_url_sha256'] = owner['endpoint_sha256']
                    report = self.verify(source_report=source)
                    self.assertIn(SOURCE_DESIGN, report['unproven_design_scopes'])
                    self.assertEqual(report['steady_state_source_binding']['reasons'], {
                        chain: 'STAGE1_SLO_WITNESS_URL_MATCHES_OWNER_SOURCE',
                    })
                    approval.update(witness_operator=owner['operator'], witness_url_sha256='c' * 64)
                    approval['owner_operators'].remove(owner['operator'])
                    report = self.verify(source_report=source)
                    self.assertEqual(report['steady_state_source_binding']['reasons'], {
                        chain: 'STAGE1_SLO_WITNESS_OPERATOR_MATCHES_OWNER_SOURCE',
                    })

    def test_slo_must_approve_both_native_operators(self):
        chain = 'evm:1'
        source = self.approved_sources()
        slo = self.slo['chains'][chain]
        slo['source_approval']['owner_operators'].remove('operator-b')
        report = self.verify(source_report=source)
        self.assertEqual(report['steady_state_slo']['verdict'], 'PASS')
        self.assertIn(SOURCE_DESIGN, report['unproven_design_scopes'])
        self.assertEqual(report['steady_state_source_binding']['reasons'], {
            chain: 'STAGE1_SLO_OWNER_SOURCE_APPROVAL_INCOMPLETE',
        })
        del slo['source_approval']
        report = self.verify(source_report=source)
        self.assertIn(SOURCE_DESIGN, report['unproven_design_scopes'])
        self.assertEqual(report['steady_state_source_binding']['reasons'], {
            chain: 'STAGE1_SLO_SOURCE_APPROVAL_MISSING_OR_INVALID',
        })

    def test_replica_placement_requires_native_handoff_coverage_on_every_chain(self):
        cases = self.operational['cases']
        template = deepcopy(cases['process_fault'])
        for index, chain in enumerate(sorted(self.targets), 20):
            handoff = router_handoff(chain)
            row = dict(template, chain_key=chain, capture_sha256=f'{index:064x}', event_id=f'placement-{index}',
                       router_handoff=handoff)
            row['replica_placement'] = replica_placement(row)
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
        self.assertEqual(result['steady_state_slo']['missing_parser_socket_binding_chains'], ['evm:1'])

    def test_strict_steady_state_requires_an_exact_socket_binding_for_every_chain(self):
        key = 'parser_accepted_sockets_verified'
        missing = 'solana:mainnet-beta'
        false = 'evm:1'
        del self.slo['chains'][missing][key]
        self.slo['chains'][false][key] = False
        result = self.verify()
        self.assertEqual(result['verdict'], 'INCONCLUSIVE')
        self.assertFalse(result['machine_checks_met'])
        self.assertEqual(result['steady_state_slo']['verdict'], 'INCONCLUSIVE')
        self.assertEqual(result['steady_state_slo']['missing_parser_socket_binding_chains'], [false, missing])
        self.assertEqual(result['steady_state_slo']['missing_chains'], [false, missing])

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

    def test_strict_operational_handoff_requires_the_router_response_socket(self):
        case = self.operational['cases']['process_fault']
        for flag in (None, False, 1):
            with self.subTest(router_socket_flag=flag):
                if flag is None:
                    case.pop('router_accepted_sockets_verified', None)
                else:
                    case['router_accepted_sockets_verified'] = flag
                result = self.verify()
                self.assertEqual(result['operational_takeover_slo']['verdict'], 'INCONCLUSIVE')
                self.assertEqual(result['missing_router_socket_binding_cases'], ['process_fault'])
                self.assertNotIn('process_fault', result['router_handoffs'])

    def test_strict_takeover_with_legacy_parser_sockets_preserves_false_ready_detection(self):
        case = self.operational['cases']['process_fault']
        case.pop('parser_accepted_sockets_verified')
        result = self.verify()
        self.assertEqual(result['operational_takeover_slo']['verdict'], 'INCONCLUSIVE')
        self.assertEqual(result['missing_parser_socket_binding_cases'], ['process_fault'])
        self.assertNotIn('process_fault', result['router_handoffs'])
        case['sampled_false_ready']['old'] = 1
        self.assertEqual(self.verify()['verdict'], 'FAIL')

    def test_strict_takeover_does_not_count_an_interval_summary_without_native_units(self):
        case = self.operational['cases']['process_fault']
        case.pop('raw_journal_units_verified')
        result = self.verify()
        self.assertEqual(result['operational_takeover_slo']['verdict'], 'INCONCLUSIVE')
        self.assertEqual(result['missing_raw_journal_unit_cases'], ['process_fault'])
        self.assertNotIn('process_fault', result['router_handoffs'])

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

    def test_observed_zone_outage_closes_only_its_design_scope(self):
        self.assert_unproven_zone_loss()
        baseline = set(self.verify()['unproven_design_scopes'])
        row = self.observed_zone_case()
        self.operational['cases']['observed-zone'] = row
        result = self.verify()
        self.assertEqual(result['verdict'], 'PASS')
        self.assertEqual(result['observed_zone_outages'], ['observed-zone'])
        self.assertIn('observed-zone', result['qualifying_zone_cases'])
        self.assertEqual(set(result['unproven_design_scopes']), baseline - {ZONE_LOSS_DESIGN})
        self.assertNotIn(ZONE_LOSS_DESIGN, result['missing_design_scope_inputs'])

        row['native_fault_scope'] = FAULT_MODES['zone_fault'][0]
        self.assert_unproven_zone_loss()

    def test_one_outage_can_cover_distinct_chains_once_each(self):
        rows = self.operational['cases']
        rows['outage-base'] = self.observed_zone_case('evm:8453', 111)
        rows['outage-optimism'] = self.observed_zone_case('evm:10', 112)
        incident = rows['outage-base']['native_event_id']
        for report in (rows['outage-optimism'], rows['outage-optimism']['observed_zone_outage'],
                       rows['outage-optimism']['isolated_workload_capacity'],
                       rows['outage-optimism']['isolated_dependency_observation']):
            report['native_event_id'] = incident
        result = self.verify()
        self.assertEqual(result['observed_zone_outages'], ['outage-base', 'outage-optimism'])
        self.assertEqual(result['verdict'], 'PASS')

    def test_observed_zone_outage_requires_the_native_receipt_and_exact_context(self):
        cases = self.operational['cases']
        for key, invalid in (('manifest_sha256', '8' * 64), ('approval_sha256', '8' * 64),
                             ('capture_sha256', 'a' * 64), ('event_id', 'another-event'),
                             ('chain_key', 'evm:8453'), ('native_event_id', 'b' * 64),
                             ('evidence_interval_sha256', 'd' * 64), ('old_unavailable_requests', 0),
                             ('provider_receipt_sha256', {'health': 'b' * 64}),
                             ('provider_receipt_sha256', dict.fromkeys(('health', 'affected'), 'b' * 64)),
                             ('observer_clock_uncertainty_ns', 1)):
            with self.subTest(key=key, invalid=invalid):
                row = self.observed_zone_case()
                row['observed_zone_outage'][key] = invalid
                cases['observed-zone'] = row
                self.assert_unproven_zone_loss()
        del cases['observed-zone']['observed_zone_outage']
        self.assert_unproven_zone_loss()

    def test_observed_zone_outage_requires_bound_surviving_router_and_workload(self):
        cases = self.operational['cases']
        for label, path, invalid in (
            ('router-in-affected-zone', ('replica_placement', 'router_domains', 'first', 'zone_id'), 'use1-az1'),
            ('router-in-other-region', ('replica_placement', 'router_domains', 'first', 'region'), 'us-west-2'),
            ('router-approval-from-other-case', ('replica_placement', 'router_approvals', 'first'), 'd' * 64),
            ('router-observing-another-topic', ('replica_placement', 'kafka_topic_id'), 'f' * 32),
            ('router-placement-missing', ('replica_placement',), None),
            ('wrong-outage-workload', ('isolated_workload_capacity', 'native_event_id'), 'a' * 64),
            ('dependency-probe-missing', ('isolated_dependency_observation',), None),
        ):
            with self.subTest(label=label):
                row = self.observed_zone_case()
                target = row
                for key in path[:-1]:
                    target = target[key]
                target[path[-1]] = invalid
                cases['observed-zone'] = row
                self.assert_unproven_zone_loss()

    def test_archive_restore_clears_only_observed_isolation_gap(self):
        zone = self.operational['cases']['zone_fault']
        recovery = dict(scope='FIELD_ROUTER_ARCHIVE_RECOVERY', verdict='PASS', router_archive_recovery_verified=True,
                        router_accepted_sockets_verified=True,
                        manifest_sha256=MANIFEST, event_id=zone['event_id'], chain_key=zone['chain_key'],
                        native_event_id=zone['native_event_id'], topic_id=TOPIC, approval_sha256='1' * 64,
                        checkpoint_manifest_sha256='2' * 64, checkpoint_payload_sha256='3' * 64,
                        recovery_unix_ns=[12_100_000_000, 12_300_000_000])
        self.assertIn(ARCHIVE_ISOLATION_SCOPE, self.verify()['unproven_design_scopes'])
        zone['isolated_archive_recovery'] = recovery
        result = self.verify()
        self.assertIn('zone_fault', result['archive_recoveries'])
        self.assertNotIn(ARCHIVE_ISOLATION_SCOPE, result['unproven_design_scopes'])
        self.assertIn(ARCHIVE_PLACEMENT_SCOPE, result['unproven_design_scopes'])
        for change in ({'native_event_id': 'f' * 64}, {'topic_id': '0' * 32}, {'router_accepted_sockets_verified': False},
                       {'recovery_unix_ns': [11_000_000_000, 12_300_000_000]}):
            with self.subTest(change=change):
                zone['isolated_archive_recovery'] = dict(recovery, **change)
                self.assertEqual(self.verify()['archive_recoveries'], {})
                self.assertIn(ARCHIVE_ISOLATION_SCOPE, self.verify()['unproven_design_scopes'])

    def test_terminal_faults_require_each_mode_on_both_owner_runtimes(self):
        owners = {self.targets[chain]['owner'] for chain in ('evm:1', 'solana:mainnet-beta')}
        baseline = self.verify()
        self.assertEqual(baseline['verdict'], 'PASS')
        self.assertIn(TERMINAL_FAILURE_SCOPE, baseline['unproven_design_scopes'])
        for coverage in baseline['terminal_faults'].values():
            self.assertEqual(coverage, dict(owner_runtimes={}, missing_owner_runtimes=sorted(owners)))

        names = self.add_terminal_fault_cases()
        result = self.verify()
        self.assertNotIn(TERMINAL_FAILURE_SCOPE, result['unproven_design_scopes'])
        self.assertNotIn(TERMINAL_FAILURE_SCOPE, result['missing_design_scope_inputs'])
        for mode, cases in names.items():
            self.assertEqual(result['terminal_faults'][mode], dict(
                owner_runtimes={owner: [case] for owner, case in cases.items()}, missing_owner_runtimes=[]))

        rust = self.targets['solana:mainnet-beta']['owner']
        go = self.targets['evm:1']['owner']
        del self.operational['cases'][names['process_exit'][rust]]
        del self.operational['cases'][names['local_disk_fault'][go]]
        result = self.verify()
        self.assertEqual(result['verdict'], 'PASS')
        self.assertEqual(result['terminal_faults']['process_exit']['missing_owner_runtimes'], [rust])
        self.assertEqual(result['terminal_faults']['local_disk_fault']['missing_owner_runtimes'], [go])
        self.assertIn(TERMINAL_FAILURE_SCOPE, result['unproven_design_scopes'])

    def test_terminal_fault_provenance_cannot_qualify_a_stage1_case(self):
        owner = self.targets['solana:mainnet-beta']['owner']
        names = self.add_terminal_fault_cases()
        for mode, field, invalid in (('process_exit', 'manifest_sha256', '8' * 64),
                                     ('process_exit', 'event_id', 'other-fault-event'),
                                     ('local_disk_fault', 'topic_id', 'f' * 32),
                                     ('local_disk_fault', 'evidence_interval_sha256', 'd' * 64)):
            with self.subTest(mode=mode, field=field):
                case = names[mode][owner]
                receipt = self.operational['cases'][case]['terminal_fault']
                saved = receipt[field]
                receipt[field] = invalid
                result = self.verify()
                receipt[field] = saved
                self.assertNotIn(case, result['router_handoffs'])
                self.assertEqual(result['terminal_faults'][mode]['missing_owner_runtimes'], [owner])
                self.assertEqual(result['operational_takeover_slo']['verdict'], 'INCONCLUSIVE')
                self.assertIn(TERMINAL_FAILURE_SCOPE, result['unproven_design_scopes'])

    def test_independent_archive_placement_requires_all_launch_chains(self):
        names = self.add_archive_placement_cases()
        result = self.verify()
        self.assertEqual(set(result['archive_recoveries']), set(names.values()))
        self.assertEqual(result['archive_placement'], {chain: [case] for chain, case in names.items()})
        self.assertEqual(result['missing_archive_placement_chains'], [])
        self.assertNotIn(ARCHIVE_PLACEMENT_SCOPE, result['unproven_design_scopes'])
        self.assertNotIn(ARCHIVE_ISOLATION_SCOPE, result['unproven_design_scopes'])

        chain = 'solana:mainnet-beta'
        case = names[chain]
        del self.operational['cases'][case]['isolated_archive_recovery']['archive_provider']
        result = self.verify()
        self.assertIn(case, result['archive_recoveries'])
        self.assertNotIn(chain, result['archive_placement'])
        self.assertEqual(result['missing_archive_placement_chains'], [chain])
        self.assertIn(ARCHIVE_PLACEMENT_SCOPE, result['missing_design_scope_inputs'])
        self.assertNotIn(ARCHIVE_ISOLATION_SCOPE, result['unproven_design_scopes'])

    def test_sharded_archive_placement_requires_the_complete_object_set(self):
        chain = 'solana:mainnet-beta'
        case = self.add_archive_placement_cases()[chain]
        row = self.operational['cases'][case]
        archive = row['isolated_archive_recovery']
        provider = archive['archive_provider']
        archive.update(checkpoint_shard_count=2, checkpoint_payload_size=(1 << 20) + 1)
        self.assertEqual(self.verify()['missing_archive_placement_chains'], [chain])
        for key, value in (('storage_classes', 'STANDARD'), ('object_head_sha256', 'c' * 64),
                           ('request_ids', 'LASTSHARD0001')):
            data = provider[key]
            data.update(shard_0000=data.pop('payload'), shard_0001=value)
        self.assertEqual(self.verify()['missing_archive_placement_chains'], [])
        for name, value in (('checkpoint_shard_count', 3), ('checkpoint_payload_size', 1 << 20),
                            ('checkpoint_shard_count', None), ('checkpoint_payload_size', True)):
            with self.subTest(field=name, value=value):
                row['isolated_archive_recovery'] = dict(archive, **{name: value})
                self.assertEqual(self.verify()['missing_archive_placement_chains'], [chain])
        for field in ('storage_classes', 'object_head_sha256', 'request_ids'):
            with self.subTest(field=field):
                incomplete = deepcopy(provider)
                del incomplete[field]['shard_0001']
                row['isolated_archive_recovery'] = dict(archive, archive_provider=incomplete)
                self.assertEqual(self.verify()['missing_archive_placement_chains'], [chain])

    def test_archive_provider_roles_and_pins_do_not_substitute_for_recovery(self):
        chain = 'evm:8453'
        case = self.add_archive_placement_cases()[chain]
        row = self.operational['cases'][case]
        recovery = row['isolated_archive_recovery']
        provider = recovery['archive_provider']
        for field, invalid in (('scope', 'OTHER_PROVIDER'), ('region', 'bogus'),
                               ('storage_classes', {'manifest': 'STANDARD'}), ('cloudtrail_sha256', 'bad'),
                               ('storage_classes', dict(provider['storage_classes'], payload='ONEZONE_IA')),
                               ('object_head_sha256', dict(provider['object_head_sha256'], payload='bad')),
                               ('request_ids', dict.fromkeys(('manifest', 'payload'), 'DUPLICATE001'))):
            with self.subTest(field=field):
                row['isolated_archive_recovery'] = dict(recovery, archive_provider=dict(provider, **{field: invalid}))
                result = self.verify()
                self.assertIn(case, result['archive_recoveries'])
                self.assertEqual(result['missing_archive_placement_chains'], [chain])
        for field, invalid in (('parser_capture_sha256', 'a' * 64), ('evidence_interval_sha256', 'd' * 64),
                               ('archive_independent_fault_domain_verified', False)):
            with self.subTest(field=field):
                row['isolated_archive_recovery'] = dict(recovery, **{field: invalid})
                result = self.verify()
                self.assertIn(case, result['archive_recoveries'])
                self.assertEqual(result['missing_archive_placement_chains'], [chain])

    def test_archive_recovery_must_match_candidate_event_topic_and_isolation(self):
        chain = 'evm:1'
        case = self.add_archive_placement_cases()[chain]
        row = self.operational['cases'][case]
        recovery = row['isolated_archive_recovery']
        for field, invalid in (('manifest_sha256', '8' * 64), ('event_id', 'unrelated-zone-event'),
                               ('native_event_id', 'a' * 64), ('topic_id', 'f' * 32),
                               ('recovery_unix_ns', [11_000_000_000, 12_300_000_000])):
            with self.subTest(field=field):
                row['isolated_archive_recovery'] = dict(recovery, **{field: invalid})
                result = self.verify()
                self.assertNotIn(case, result['archive_recoveries'])
                self.assertNotIn(chain, result['archive_placement'])
                self.assertEqual(result['missing_archive_placement_chains'], [chain])
