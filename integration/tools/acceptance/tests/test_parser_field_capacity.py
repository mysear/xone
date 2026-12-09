"""Check fault, native work and host observation bindings in the capacity entry point."""

from copy import deepcopy
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_capacity import SCOPE, read_tips, verify_field_capacity
from test_parser_field_continuity import ParserFieldContinuityTests
from test_parser_runtime_receipt import artifact


class FieldCapacityTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / 'approved.json'
        self.event = 'event'
        self.nonce = 'a' * 32
        self.pins = {name: value * 64 for name, value in zip(
            ('manifest', 'capture', 'release', 'zone', 'router', 'journal'), '123456', strict=True)}
        self.router_receipts = ({'role': 'router-start'}, {'role': 'router-end'})
        self.parser_receipts = ({'role': 'parser-start'}, {'role': 'parser-end'})
        self.runtime_receipts = dict(zip(('parser-start', 'parser-end'), self.parser_receipts, strict=True))
        self.release = dict(
            manifest_sha256=self.pins['manifest'], capture_sha256=self.pins['capture'], approval_sha256=self.pins['release'],
            zone_fault=dict(zone_fault_execution_verified=True, approval_sha256=self.pins['zone'], native_event_id='7' * 64),
            router_consumption=dict(router_consumption_verified=True, router_native_topic_identity_verified=True,
                                    approval_sha256=self.pins['router'], runtime=dict(opening_unix_ns=80, closing_unix_ns=500)),
            writer_journal_interval=dict(writer_journal_verified=True, version=2, approval_sha256=self.pins['journal']),
            writer_checkpoints=dict(version=2, checkpoints={'new': dict(reference={'writer_epoch': 3}, topic_id='4' * 32)}),
            observation=dict(event_id=self.event, chain_key='evm:8453'),
            instances={'new': [dict(opening_unix_ns=100, closing_unix_ns=490,
                                    before_sha256='parser-start', after_sha256='parser-end')]},
        )
        self.resources = {role: dict(capture={'path': role + '.json', 'sha256': value * 64}, policy={})
                          for role, value in (('parser', '8'), ('router', '9'))}
        self.approval = dict(
            version=1, scope=SCOPE, event_id=self.event, nonce=self.nonce,
            manifest_sha256=self.pins['manifest'], capture_sha256=self.pins['capture'],
            release_approval_sha256=self.pins['release'], zone_approval_sha256=self.pins['zone'],
            router_approval_sha256=self.pins['router'], writer_journal_approval_sha256=self.pins['journal'],
            observer_clock_uncertainty_ms=1, max_parser_tip_distance_ms=50,
            resources=self.resources, workload={}, tips={},
        )
        self.load = dict(verdict='PASS', isolation_interval_unix_ns=[110, 490],
                         workload_outer_interval_unix_ns=[150, 450])
        self.observed_resources = ([130, 470], [125, 475])

    def verify(self, resource_verdicts=('PASS', 'PASS'), *, container_ids=(None, None)):
        pin = artifact(self.path, self.approval)
        results = [dict(verdict=verdict, observed_interval_unix_ns=window)
                   for verdict, window in zip(resource_verdicts, self.observed_resources, strict=True)]
        with patch('parser_field_capacity.read_tips', return_value=({}, [(140, 160), (440, 460)])), \
                patch('parser_field_capacity.verify_capacity_workload', return_value=self.load), \
                patch('parser_field_capacity.verify_cgroup_capacity', side_effect=results) as read_resource:
            result = verify_field_capacity(self.path, pin, parser_release=self.release, candidate={},
                                           capture={'event': {'nonce': self.nonce}}, sides={},
                                           runtime_receipts=self.runtime_receipts, router_runtime_receipts=self.router_receipts,
                                           router_samples=[], journal_units=[])
        self.assertEqual([call.args[4] for call in read_resource.call_args_list], [self.parser_receipts, self.router_receipts])
        self.assertEqual([call.args[5] for call in read_resource.call_args_list], [[140, 460], [140, 460]])
        self.assertEqual([call.kwargs['expected_container_id'] for call in read_resource.call_args_list], list(container_ids))
        return result

    def test_actor_resources_enclose_all_possible_work_time_and_give_a_scoped_verdict(self):
        self.assertEqual(self.verify()['verdict'], 'PASS')
        self.assertEqual(self.verify(('PASS', 'INCONCLUSIVE'))['verdict'], 'INCONCLUSIVE')
        self.assertEqual(self.verify(('FAIL', 'PASS'))['verdict'], 'FAIL')
        self.load['verdict'] = 'FAIL'
        self.assertEqual(self.verify()['verdict'], 'FAIL')

    def test_capacity_requires_exact_fault_approval_and_native_router_identity(self):
        self.approval['zone_approval_sha256'] = 'f' * 64
        with self.assertRaisesRegex(ValueError, 'FIELD_CAPACITY_APPROVAL'):
            self.verify()
        self.approval['zone_approval_sha256'] = self.pins['zone']
        self.release['router_consumption']['router_native_topic_identity_verified'] = False
        with self.assertRaisesRegex(ValueError, 'FIELD_CAPACITY_REQUIRES_NATIVE_CONTINUITY'):
            self.verify()

    def test_required_resource_interval_must_fit_isolation_and_both_runtime_periods(self):
        self.load['isolation_interval_unix_ns'][0] = 145
        with self.assertRaisesRegex(ValueError, 'FIELD_CAPACITY_PARSER_OUTSIDE_ISOLATION'):
            self.verify()
        self.load['isolation_interval_unix_ns'][0] = 110
        period = self.release['router_consumption']['runtime']
        period['closing_unix_ns'] = 455
        with self.assertRaisesRegex(ValueError, 'FIELD_CAPACITY_ROUTER_RUNTIME_WINDOW'):
            self.verify()
        period['closing_unix_ns'] = 500
        self.release['instances']['new'][0]['opening_unix_ns'] = 145
        with self.assertRaisesRegex(ValueError, 'FIELD_CAPACITY_PARSER_RUNTIME_WINDOW'):
            self.verify()

    def test_resources_from_outside_the_confirmed_fault_cannot_prove_headroom(self):
        self.observed_resources[0][0] = 100
        with self.assertRaisesRegex(ValueError, 'FIELD_CAPACITY_RESOURCE_OUTSIDE_ISOLATION'):
            self.verify()

    def test_container_bindings_come_from_same_verified_parser_period_and_native_router_receipts(self):
        parser_id, router_id = 'a' * 64, 'b' * 64
        self.release['placement'] = dict(parser_placement_verified=True, parser_kv_mount_verified=True,
                                         runtime_receipt_sha256={'new': 'parser-start'}, container_ids={'new': parser_id})
        for receipt in self.router_receipts:
            receipt['container_id'] = router_id
        self.verify(container_ids=(parser_id, router_id))
        self.release['placement']['runtime_receipt_sha256']['new'] = 'other-period'
        self.router_receipts[1]['container_id'] = 'c' * 64
        self.verify()

    def test_capacity_tips_require_native_tail_receipts_and_distinct_authenticated_parser_samples(self):
        fixture = ParserFieldContinuityTests()
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        writer = fixture.writer()
        approvals = dict(observer_clock_uncertainty_ms=1, max_parser_tip_distance_ms=50, tips={})
        checkpoint_fields = {'matched_sample_index', 'sample_distance_upper_ms', 'evidence_sha256'}
        opening = {key: value for key, value in writer['checkpoints']['new'].items() if key not in checkpoint_fields}
        closing = {key: value for key, value in writer['checkpoints']['recovered'].items() if key not in checkpoint_fields}
        for name, row in (('opening', opening), ('closing', closing)):
            file = self.path.parent / (name + '.json')
            approvals['tips'][name] = dict(path=file.name, sha256=artifact(file, row))
        with self.assertRaisesRegex(ValueError, 'FIELD_WRITER_CHECKPOINT_BINDING'):
            read_tips(approvals, self.path, writer, fixture.capture, fixture.sides, fixture.report)
        native_opening = deepcopy(opening)
        native_opening['version'] = 2
        approvals['tips']['opening']['sha256'] = artifact(self.path.parent / 'opening.json', native_opening)
        with patch('parser_field_capacity.matched_sample', side_effect=[(1, 0), (2, 0)]) as matching:
            tips, bounds = read_tips(approvals, self.path, writer, fixture.capture, fixture.sides, fixture.report)
        self.assertEqual(len(bounds), 4)
        self.assertEqual(tips['opening']['next_offset'], opening['next_offset'])
        self.assertTrue(all(call.args[0] == 'new' for call in matching.call_args_list))
        with patch('parser_field_capacity.matched_sample', side_effect=[(1, 0), (1, 0)]):
            with self.assertRaisesRegex(ValueError, 'FIELD_CAPACITY_PARSER_TIP_ORDER'):
                read_tips(approvals, self.path, writer, fixture.capture, fixture.sides, fixture.report)


if __name__ == '__main__':
    unittest.main()
