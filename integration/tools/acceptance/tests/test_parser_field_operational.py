"""Bind the approved operational cohort to original FIELD takeover captures."""

from pathlib import Path
import sys
import unittest
from unittest.mock import patch


TESTS = Path(__file__).resolve().parent
sys.path[:0] = [str(TESTS.parent), str(TESTS)]
from parser_field_operational import CONTINUATION_PINS, FAULT_MODES, SCOPE, verify_operational_campaign
from parser_field_release import verify_release
from parser_field_slo import launch_targets
from test_parser_field_evidence import evm_block, rpc_reply
import test_parser_field_continuity as continuity_fixtures
import test_parser_field_release as release_fixtures
from test_parser_runtime_receipt import artifact


class FieldOperationalTests(unittest.TestCase):
    def setUp(self):
        self.release = release_fixtures.ParserFieldReleaseTests()
        self.release.setUp()
        self.addCleanup(self.release.doCleanups)
        self.root = self.release.directory
        self.targets, self.targets_sha256 = launch_targets()
        self.approval = dict(version=1, scope=SCOPE, manifest_sha256=self.release.manifest_pin,
                             targets_sha256=self.targets_sha256,
                             window=dict(start_unix_ms=1_760_000_000_900, end_unix_ms=1_760_000_003_000),
                             cases={})
        self.inputs = {}
        self.replayed = []
        self.native_id = True
        self.router_socket_binding = True
        self.router_recovery = 300
        self.writer_version = 2
        self.zone_events = {}
        self.capacity_verdict = 'PASS'
        self.dependencies_verdict = 'PASS'
        self.archive_verdict = 'PASS'

    def add_case(self, name, mode='process_fault', *, false_ready=False, nonce=None, capacity=False, dependencies=False,
                 archive=False):
        fixture = continuity_fixtures.ParserFieldContinuityTests()
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        chain = 'evm:8453'
        event_id = f'{name}-event'
        genesis_hash = self.targets[chain]['genesis_hash']
        directory = self.root / name
        directory.mkdir()
        paths = {}
        pins = {}
        instance_periods = {}
        capture = fixture.capture
        if false_ready:
            fixture.sides['new']['max_state_age_ms'] = 3
        for index, (role, cert) in enumerate((('old', release_fixtures.PEER_A), ('new', release_fixtures.PEER_B))):
            side, capture_side = fixture.sides[role], capture[role]
            side['genesis_hash'] = genesis_hash
            for phase in ('opening', 'closing'):
                block = dict(evm_block(0, '0', '0', 1), hash=genesis_hash)
                fixture.fixtures[role].set_body(capture_side[phase]['genesis'], rpc_reply(block))
            groups = [capture_side['opening'], *capture_side['samples'], capture_side['closing']]
            if role == 'old':
                groups.append(capture['old_return'])
            instance_periods[role] = [self.release.approval(release_fixtures.owner_wires(*groups),
                                                            'go-parser', 21 + index, cert)]
            key = role + '_policy'
            paths[key] = f'{name}/{key}.json'
            fixture.policy[key + '_sha256'] = capture_side['policy_sha256'] = artifact(self.root / paths[key], side)
        fixture.policy['event_id'] = event_id
        paths['policy'] = f'{name}/policy.json'
        pins['policy'] = capture['policy_sha256'] = artifact(self.root / paths['policy'], fixture.policy)
        event = capture['event']
        event['nonce'] = nonce or f'{len(self.approval["cases"]) + 1:032x}'
        event['receipt'].update(event_id=event_id, nonce=event['nonce'])
        paths['capture'] = f'{name}/capture.json'
        pins['capture'] = artifact(self.root / paths['capture'], capture)
        paths['approval'] = f'{name}/release-approval.json'
        pins['approval'] = artifact(self.root / paths['approval'], dict(
            version=1, capture_sha256=pins['capture'], manifest_sha256=self.release.manifest_pin,
            instances=instance_periods))
        only_used = {entry[key] for periods in instance_periods.values() for entry in periods
                     for key in ('before_sha256', 'after_sha256')}
        paths['runtime_receipts'] = [
            [self.release.receipt_paths[pin].name, pin] for pin in sorted(only_used)]
        extra = {'placement'} if mode != 'process_fault' else set()
        if capacity:
            extra.add('capacity')
        if dependencies:
            extra.add('dependencies')
        if archive:
            extra.add('archive_recovery')
        for key in CONTINUATION_PINS | {mode} | extra:
            paths[key] = f'{name}/{key}.json'
            pins[key] = artifact(self.root / paths[key], dict(kind=key, event=event_id))
        self.inputs[name] = paths
        self.approval['cases'][name] = dict(chain_key=chain, event_id=event_id, mode=mode,
                                           max_handoff_ms=3_000, max_router_recovery_ms=1_000, pins=pins)
        if self.approval['version'] == 2:
            self.approval['cases'][name]['max_parser_recovery_ms'] = 1_000

    def replay(self, args):
        base_vars = {key: value for key, value in vars(args).items()
                     if key not in CONTINUATION_PINS | FAULT_MODES.keys()
                     | {'placement', 'capacity', 'dependencies', 'archive_recovery'}}
        # The original takeover policies, capture, TLS responses and runtime receipts
        # go through the real release verifier. Existing per-fault tests cover the
        # provider, Kafka and Router-specific receipt shapes behind that verifier.
        if vars(args) == base_vars:
            return verify_release(args)
        result = verify_release(type(args)(**base_vars))
        name = args.capture.parent.name
        self.replayed.append(name)
        case = self.approval['cases'][name]
        mode = case['mode']
        for key in case['pins'].keys() - {'policy', 'capture', 'approval'}:
            path, pin = getattr(args, key)
            self.assertEqual(path, self.root / self.inputs[name][key])
            self.assertEqual(pin, case['pins'][key])
        scope, predicate = FAULT_MODES[mode]
        result[mode] = dict(scope=scope, approval_sha256=case['pins'][mode], **{predicate: True})
        if mode == 'zone_fault':
            result[mode]['native_event_id'] = self.zone_events.get(name, 'b' * 64)
        if 'capacity' in case['pins']:
            result['capacity'] = dict(approval_sha256=case['pins']['capacity'], verdict=self.capacity_verdict)
        if 'dependencies' in case['pins']:
            result['dependencies'] = dict(approval_sha256=case['pins']['dependencies'], verdict=self.dependencies_verdict)
        if 'archive_recovery' in case['pins']:
            result['archive_recovery'] = dict(approval_sha256=case['pins']['archive_recovery'], verdict=self.archive_verdict)
        result['writer_checkpoints'] = dict(version=self.writer_version, writer_checkpoint_evidence_verified=True)
        result['writer_journal_interval'] = dict(version=self.writer_version, writer_journal_verified=True,
                                                 post_return_units=1, raw_units_verified=True,
                                                 raw_unit_verifier_sha256='a' * 64)
        result['router_consumption'] = dict(router_consumption_verified=True,
                                             router_native_topic_identity_verified=self.native_id,
                                             router_accepted_sockets_verified=self.router_socket_binding,
                                             recovery_upper_ms=self.router_recovery,
                                             approval_sha256=case['pins']['router_consumption'],
                                             capture_sha256='c' * 64, evidence_interval_sha256='d' * 64,
                                             kafka_topic_id='e' * 32 if self.native_id else None,
                                             kafka_topic_sha256='f' * 64,
                                             checkpoints={'continued': {'history_gaps': []}})
        return result

    def verify(self, **overrides):
        approval_path = self.root / 'campaign.json'
        pin = artifact(approval_path, self.approval)
        inputs_path = self.root / 'inputs.json'
        artifact(inputs_path, self.inputs)
        expected = dict(expected_manifest_sha256=self.release.manifest_pin, expected_targets_sha256=self.targets_sha256)
        with patch('parser_field_operational.verify_release', side_effect=self.replay):
            return verify_operational_campaign(approval_path, pin, inputs_path, self.release.manifest_path,
                                               **(expected | overrides))

    def test_replays_all_approved_modes_with_scope_limited_to_cases(self):
        self.approval['version'] = 2
        self.add_case('process')
        self.add_case('node', mode='ec2_node_fault')
        self.add_case('volume', mode='ebs_volume_fault')
        self.add_case('zone', mode='zone_fault')
        result = self.verify()
        self.assertEqual((result['scope'], result['verdict']), (SCOPE, 'PASS'))
        self.assertEqual(self.replayed, ['node', 'process', 'volume', 'zone'])
        self.assertEqual(result['cases']['volume']['native_fault_scope'], 'FIELD_EBS_VOLUME_DETACH_ATTACH')
        self.assertEqual(result['cases']['zone']['native_fault_scope'], 'FIELD_AWS_FIS_AZ_NETWORK_ISOLATION')
        self.assertIs(result['cases']['zone']['router_accepted_sockets_verified'], True)
        self.assertIs(result['cases']['zone']['raw_journal_units_verified'], True)
        handoff = result['cases']['zone']['router_handoff']
        self.assertEqual(handoff['kafka_topic_id'], 'e' * 32)
        self.assertEqual(handoff['checkpoints']['continued']['history_gaps'], [])
        self.assertNotIn('physical_fault_domains_verified', result)

    def test_missing_approved_case_is_inconclusive_and_unapproved_case_is_rejected(self):
        self.add_case('process')
        self.add_case('node', mode='ec2_node_fault')
        del self.inputs['node']
        result = self.verify()
        self.assertEqual((result['verdict'], result['missing_cases']), ('INCONCLUSIVE', ['node']))
        self.assertEqual(result['cases']['node']['reason'], 'FIELD_OPERATIONAL_CASE_MISSING')
        self.inputs['other'] = self.inputs['process']
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_UNAPPROVED_CASE'):
            self.verify()

    def test_legacy_router_or_out_of_budget_observation_does_not_qualify(self):
        self.add_case('process')
        self.native_id = False
        self.assertEqual(self.verify()['cases']['process']['reason'], 'FIELD_OPERATIONAL_ROUTER_TOPIC_ID_UNPROVEN')
        self.native_id = True
        self.router_recovery = 1_001
        self.assertEqual(self.verify()['cases']['process']['reason'], 'FIELD_OPERATIONAL_ROUTER_BOUND')
        self.approval['cases']['process']['max_handoff_ms'] = 1
        self.assertEqual(self.verify()['cases']['process']['reason'], 'FIELD_OPERATIONAL_HANDOFF_BOUND')

    def test_standalone_replay_preserves_the_case_result_with_legacy_router_evidence(self):
        self.approval['version'] = 2
        self.add_case('process')
        self.router_socket_binding = False
        row = self.verify()['cases']['process']
        self.assertEqual(row['verdict'], 'PASS')
        self.assertIs(row['router_accepted_sockets_verified'], False)

    def test_writer_v1_never_qualifies_and_bad_field_samples_fail(self):
        self.add_case('process')
        self.writer_version = 1
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_CONTINUATION_UNVERIFIED'):
            self.verify()
        self.writer_version = 2
        self.add_case('unsafe', false_ready=True)
        outcome = self.verify()
        self.assertEqual(outcome['verdict'], 'FAIL')
        self.assertGreater(outcome['cases']['unsafe']['sampled_false_ready']['new'], 0)

    def test_rejects_wrong_candidate_stale_window_and_duplicate_raw_event(self):
        self.add_case('process', nonce='1' * 32)
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_RELEASE_AND_TARGETS'):
            self.verify(expected_manifest_sha256='8' * 64)
        self.approval['window']['start_unix_ms'] += 150
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_CAPTURE_OUTSIDE_APPROVED_WINDOW'):
            self.verify()
        self.approval['window']['start_unix_ms'] -= 150
        self.add_case('node', mode='ec2_node_fault', nonce='1' * 32)
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_REUSED_FAULT_EVENT'):
            self.verify()

    def test_zonal_case_requires_a_distinct_verified_provider_experiment(self):
        self.approval['version'] = 2
        self.add_case('zone-a', mode='zone_fault')
        self.add_case('zone-b', mode='zone_fault')
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_REUSED_FAULT_EVENT'):
            self.verify()
        self.zone_events['zone-b'] = 'unverified'
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_ZONE_EVENT_UNVERIFIED'):
            self.verify()
        self.zone_events['zone-b'] = 'c' * 64
        result = self.verify()
        self.assertEqual(result['verdict'], 'PASS')
        self.assertEqual(result['cases']['zone-b']['native_event_id'], self.zone_events['zone-b'])

    def test_archive_recovery_is_bound_to_zonal_case_and_approved_failure_blocks_it(self):
        self.approval['version'] = 2
        self.add_case('zone', mode='zone_fault', archive=True)
        row = self.verify()['cases']['zone']
        self.assertEqual(row['isolated_archive_recovery']['approval_sha256'],
                         self.approval['cases']['zone']['pins']['archive_recovery'])
        self.archive_verdict = 'INCONCLUSIVE'
        row = self.verify()['cases']['zone']
        self.assertEqual((row['verdict'], row['reason']), ('INCONCLUSIVE', 'FIELD_OPERATIONAL_ARCHIVE_RECOVERY'))
        self.add_case('node', mode='ec2_node_fault', archive=True)
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_CASE_PINS'):
            self.verify()

    def test_zonal_recovery_policy_is_separate_from_full_exercise_duration(self):
        self.add_case('zone', mode='zone_fault')
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_PARSER_RECOVERY_POLICY'):
            self.verify()
        self.approval['version'] = 2
        case = self.approval['cases']['zone']
        case['max_parser_recovery_ms'] = 1
        result = self.verify()['cases']['zone']
        self.assertEqual(result['reason'], 'FIELD_OPERATIONAL_PARSER_RECOVERY_BOUND')
        self.assertGreater(result['parser_recovery_upper_ms'], 1)
        self.assertLess(result['parser_recovery_upper_ms'], result['handoff_upper_ms'])
        case['max_parser_recovery_ms'] = result['parser_recovery_upper_ms']
        self.assertEqual(self.verify()['verdict'], 'PASS')

    def test_zonal_case_accounts_for_capacity_only_when_approved(self):
        self.approval['version'] = 2
        self.add_case('zone', mode='zone_fault', capacity=True)
        for verdict in ('PASS', 'INCONCLUSIVE', 'FAIL'):
            with self.subTest(verdict=verdict):
                self.capacity_verdict = verdict
                result = self.verify()
                self.assertEqual(result['verdict'], verdict)
                self.assertEqual(result['cases']['zone']['isolated_workload_capacity']['verdict'], verdict)
        self.add_case('node', mode='ec2_node_fault', capacity=True)
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_CASE_PINS'):
            self.verify()

    def test_zonal_case_keeps_dependency_and_process_capacity_verdicts(self):
        self.approval['version'] = 2
        self.add_case('zone', mode='zone_fault', capacity=True, dependencies=True)
        for capacity, dependencies, expected in (('PASS', 'PASS', 'PASS'), ('FAIL', 'PASS', 'FAIL'),
                                                  ('PASS', 'INCONCLUSIVE', 'INCONCLUSIVE'), ('PASS', 'FAIL', 'FAIL')):
            with self.subTest(capacity=capacity, dependencies=dependencies):
                self.capacity_verdict, self.dependencies_verdict = capacity, dependencies
                result = self.verify()
                self.assertEqual(result['verdict'], expected)
                self.assertEqual(result['cases']['zone']['isolated_dependency_observation']['verdict'], dependencies)
        del self.approval['cases']['zone']['pins']['capacity']
        with self.assertRaisesRegex(ValueError, 'FIELD_OPERATIONAL_CASE_PINS'):
            self.verify()


if __name__ == '__main__':
    unittest.main()
