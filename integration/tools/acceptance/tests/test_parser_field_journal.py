"""Reverify a retained FIELD takeover's finite committed Kafka interval."""

from copy import deepcopy
import json
from pathlib import Path
from subprocess import CompletedProcess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_evidence import rpc_block
from parser_field_journal import verify_committed_interval
from parser_field_takeover import report_takeover
from parser_field_writer import verify_writer_checkpoints
from test_parser_field_evidence import evm_hash
from test_parser_field_writer import EVENT, MANIFEST_PIN, NONCE, TOPIC_ID, TOPIC_PIN, takeover_capture
from test_parser_runtime_receipt import artifact


class ParserFieldJournalTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.capture, _, self.sides, fixtures = takeover_capture()
        old_ref = deepcopy(fixtures['old'].reference)
        new_ref = deepcopy(fixtures['new'].reference)
        new_ref.update(journal_seq=4, block=dict(new_ref['block'], number_or_slot=102, hash=evm_hash('4'),
                                                parent_hash=evm_hash('3'), timestamp_ms=(fixtures['new'].timestamp + 1) * 1000))
        for sample in self.capture['new']['samples'][1:]:
            for name in ('status', 'status_after'):
                fixtures['new'].set_body(sample[name], fixtures['new'].ready(new_ref))
            sample['anchor'].update(request=rpc_block('0x66', False), body_base64=sample['head']['body_base64'])
        policy = dict(version=1, scope='FIELD', event_id=EVENT,
                      old_policy_sha256=self.capture['old']['policy_sha256'],
                      new_policy_sha256=self.capture['new']['policy_sha256'], max_takeover_ms=60_000)
        self.report = report_takeover(policy, self.sides, self.capture, self.capture['policy_sha256'])
        self.report['field_release_verified'] = True
        self.assertEqual(self.report['serving_observation_verdict'], 'PASS')
        self.capture_pin = artifact(self.root / 'capture.json', self.capture)

        previous_block = dict(old_ref['block'], number_or_slot=101, hash=evm_hash('3'),
                              parent_hash=old_ref['block']['hash'], timestamp_ms=new_ref['block']['timestamp_ms'])
        old_block = dict(old_ref, journal_seq=2, block=previous_block)
        new_baseline = dict(new_ref, journal_seq=3, block=previous_block)
        self.units = [
            self.unit(old_ref, 'ONLINE_BASELINE_COMMIT', 10, '5' * 64, 0),
            self.unit(old_block, 'BLOCK_COMMIT', 23, '6' * 64, 0),
            self.unit(new_baseline, 'ONLINE_BASELINE_COMMIT', 37, '7' * 64, 1),
            self.unit(new_ref, 'BLOCK_COMMIT', 50, '8' * 64, 1),
        ]
        self.checkpoints = self.writer_checkpoints()
        self.return_end = max(wire['unix_ms'] for wire in self.capture['old_return'].values())
        self.closing_end = max(self.capture[role]['closing']['config']['unix_ms'] for role in ('old', 'new'))

    @staticmethod
    def unit(reference, kind, begin, digest, epoch):
        return dict(reference=reference, unit_kind=kind, begin_offset=begin, next_offset=begin + 10,
                    unit_sha256=digest, producer_id=7, producer_epoch=epoch)

    def writer_checkpoints(self):
        instances = {}
        for role, index, sample, holder in (('old', 0, 0, 'a' * 64), ('new', -1, 1, 'b' * 64)):
            path = self.root / f'{role}-checkpoint.json'
            unit = {key: value for key, value in self.units[index].items() if not key.startswith('producer_')}
            time = self.capture[role]['samples'][sample]['status']['started_unix_ms']
            document = dict(version=1, scope='PARSER_COMMITTED_CHECKPOINT', holder_sha256=holder,
                            topic_id=TOPIC_ID, topic_sha256=TOPIC_PIN, partition=0,
                            observation_unix_ms=[time - 12, time + 12], **unit)
            instances[role] = dict(path=path.name, sha256=artifact(path, document), holder_sha256=holder)
        approval = self.root / 'writer-approval.json'
        pin = artifact(approval, dict(version=1, capture_sha256=self.capture_pin, manifest_sha256=MANIFEST_PIN,
                                      event_id=EVENT, nonce=NONCE, topic_id=TOPIC_ID, topic_sha256=TOPIC_PIN,
                                      max_sample_distance_ms=50, observer_clock_uncertainty_ms=2, instances=instances))
        return verify_writer_checkpoints(approval, pin, self.capture, self.report, MANIFEST_PIN,
                                         self.capture_pin, self.sides)

    def pin_interval(self, *, units=None, time=None, **overrides):
        points = self.checkpoints['checkpoints']
        if time is None:
            time = [self.closing_end + 25, self.closing_end + 45]
        document = dict(version=1, scope='PARSER_COMMITTED_JOURNAL_INTERVAL', topic_id=TOPIC_ID,
                        topic_sha256=TOPIC_PIN, partition=0, old_checkpoint_sha256=points['old']['evidence_sha256'],
                        new_checkpoint_sha256=points['new']['evidence_sha256'], observation_unix_ms=time,
                        units=self.units if units is None else units)
        document.update(overrides)
        source = self.root / 'interval.json'
        approval = self.root / 'interval-approval.json'
        pin = artifact(approval, dict(version=1, capture_sha256=self.capture_pin, manifest_sha256=MANIFEST_PIN,
                                      event_id=EVENT, nonce=NONCE, observer_clock_uncertainty_ms=2,
                                      max_archive_delay_ms=500, interval=dict(path=source.name, sha256=artifact(source, document))))
        return approval, pin

    def verify(self, approval, pin, **native_options):
        return verify_committed_interval(approval, pin, self.checkpoints, self.capture, self.report,
                                         MANIFEST_PIN, self.capture_pin, self.sides, **native_options)

    def test_contiguous_commits_bind_the_anchors_with_a_fenced_producer_epoch(self):
        result = self.verify(*self.pin_interval())
        self.assertIs(result['writer_journal_interval_verified'], True)
        self.assertIs(result['raw_units_verified'], False)
        self.assertEqual(self.report['verdict'], 'INCONCLUSIVE')
        self.assertIs(self.report['writer_journal_verified'], False)
        self.assertIs(self.report['fault_execution_verified'], False)
        self.assertIs(self.report['physical_fault_domains_verified'], False)

    def test_pins_native_verifier_results_to_the_exact_interval_and_coverage(self):
        units = [dict(row, commit_payload_sha256=row['unit_sha256']) for row in self.units]
        approval, _ = self.pin_interval(version=3, units=units)
        source = json.loads(approval.read_bytes())
        source.update(version=2, units_directory='raw-units')
        pin = artifact(approval, source)
        interval = self.root / source['interval']['path']
        expected = dict(version=2, scope='PARSER_COMMITTED_JOURNAL_UNITS_VERIFIED', verdict='PASS',
                        interval_sha256=source['interval']['sha256'], unit_count=4, topic_id=TOPIC_ID,
                        begin_offset=10, next_offset=60)
        auditor = self.root / 'source-evidence'

        def native_result(command, *, stdout, **options):
            self.assertEqual(command, [str(auditor), '--verify-parser-journal-units', '--interval', str(interval),
                                       '--expected-interval-sha256', source['interval']['sha256'],
                                       '--units-dir', str(self.root / 'raw-units')])
            self.assertEqual(options['timeout'], 90)
            stdout.write(json.dumps(expected).encode())
            return CompletedProcess(command, 0)

        with self.assertRaisesRegex(ValueError, 'FIELD_JOURNAL_NATIVE_VERIFIER'):
            self.verify(approval, pin)
        with (patch('parser_field_journal.verify_build_artifact', return_value='3' * 64) as verified,
              patch('parser_field_journal.subprocess.run', side_effect=native_result)):
            result = self.verify(approval, pin, candidate={}, auditor=auditor, timeout=90)
            self.assertEqual(result['raw_unit_verifier_sha256'], '3' * 64)
            self.assertIs(result['raw_units_verified'], True)
            self.assertEqual(verified.call_count, 2)
            expected.update(next_offset=61)
            with self.assertRaisesRegex(ValueError, 'FIELD_JOURNAL_NATIVE_REPORT'):
                self.verify(approval, pin, candidate={}, auditor=auditor, timeout=90)

    def test_legacy_summary_cannot_be_promoted_to_original_payload_evidence(self):
        approval, _ = self.pin_interval(version=2)
        source = json.loads(approval.read_bytes())
        source.update(version=2, units_directory='raw-units')
        pin = artifact(approval, source)
        with (patch('parser_field_journal.verify_native_units') as verifier,
              self.assertRaisesRegex(ValueError, 'FIELD_JOURNAL_COMMIT_PAYLOAD_REQUIRED')):
            self.verify(approval, pin)
        verifier.assert_not_called()

    def test_rejects_gaps_bad_anchors_and_writers_that_do_not_follow_the_interval(self):
        with self.assertRaises(ValueError):
            self.verify(*self.pin_interval(units=self.units[:1] + self.units[2:]))
        variants = (
            (0, 'unit_sha256', 'c' * 64),
            (1, 'begin_offset', 19),
            (1, 'producer_id', 8),
            (2, 'producer_epoch', 0),
            (2, 'unit_kind', 'BLOCK_COMMIT'),
            (2, 'reference', dict(self.units[2]['reference'], writer_epoch=4)),
            (2, 'reference', dict(self.units[2]['reference'], canonical_epoch=2)),
            (2, 'reference', dict(self.units[2]['reference'], scope_hash='d' * 64)),
        )
        for index, field, replacement in variants:
            with self.subTest(index=index, field=field), self.assertRaises(ValueError):
                units = deepcopy(self.units)
                units[index][field] = replacement
                self.verify(*self.pin_interval(units=units))

    def test_rejects_wrong_pins_tampering_and_invalid_archive_timing(self):
        for time in ([self.return_end - 10, self.return_end - 1],
                     [self.return_end + 1, self.return_end + 25],
                     [self.closing_end + 499, self.closing_end + 500]):
            with self.subTest(time=time), self.assertRaises(ValueError):
                self.verify(*self.pin_interval(time=time))
        with self.assertRaises(ValueError):
            self.verify(*self.pin_interval(new_checkpoint_sha256='f' * 64))
        approval, pin = self.pin_interval()
        source = self.root / 'interval.json'
        source.write_bytes(source.read_bytes() + b'\n')
        with self.assertRaises(ValueError):
            self.verify(approval, pin)


if __name__ == '__main__':
    unittest.main()
