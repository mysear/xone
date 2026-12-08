"""Bind the Parser's post-return progress to live committed journal tips."""

from copy import deepcopy
from pathlib import Path
import sys
import tempfile
import unittest

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_evidence import rpc_block
from parser_field_journal import verify_committed_interval
from parser_field_takeover import report_takeover
from parser_field_writer import verify_writer_checkpoints
from test_parser_field_evidence import evm_block, evm_hash, rpc_reply
from test_parser_field_writer import EVENT, MANIFEST_PIN, NONCE, TOPIC_ID, TOPIC_PIN, takeover_capture
from test_parser_runtime_receipt import artifact


class ParserFieldContinuityTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.capture, _, self.sides, self.fixtures = takeover_capture()
        self.policy = dict(version=2, scope='FIELD', event_id=EVENT, post_return_samples=2,
                           old_policy_sha256=self.capture['old']['policy_sha256'],
                           new_policy_sha256=self.capture['new']['policy_sha256'], max_takeover_ms=60_000)
        for role, extra_delay in (('old', 330), ('new', 220)):
            self.sides[role]['sample_count'] = 4
            side = self.capture[role]
            side['samples'].append(self.shifted(side['samples'][-1], extra_delay))
            side['closing'] = self.shifted(side['closing'], 220)
        old, first = (self.fixtures[role].reference for role in ('old', 'new'))
        recovered = self.advance(first, 101, '3', '1')
        continued = self.advance(recovered, 102, '4', '3')
        self.points = {
            'old': self.point(old, 'ONLINE_BASELINE_COMMIT', 10, '5', 2),
            'new': self.point(first, 'ONLINE_BASELINE_COMMIT', 23, '6', 3),
            'recovered': self.point(recovered, 'BLOCK_COMMIT', 36, '7', 3),
            'continued': self.point(continued, 'BLOCK_COMMIT', 49, '8', 3),
        }
        self.set_new_sample(2, recovered, '3', '1')
        self.set_new_sample(3, continued, '4', '3')
        self.replay()

    @staticmethod
    def shifted(group, delay):
        result = deepcopy(group)
        for wire in result.values():
            if wire is not None:
                for key in ('started_ms', 'finished_ms', 'started_unix_ms', 'unix_ms'):
                    wire[key] += delay
        return result

    def advance(self, previous, number, block_id, parent):
        block = dict(previous['block'], number_or_slot=number, hash=evm_hash(block_id),
                     parent_hash=evm_hash(parent), timestamp_ms=(self.fixtures['new'].timestamp + 1) * 1000)
        return dict(previous, journal_seq=previous['journal_seq'] + 1, block=block)

    def set_new_sample(self, index, reference, block_id, parent):
        fixture = self.fixtures['new']
        sample = self.capture['new']['samples'][index]
        for key in ('status', 'status_after'):
            fixture.set_body(sample[key], fixture.ready(reference))
        block = reference['block']
        number = block['number_or_slot']
        sample['anchor']['request'] = rpc_block(hex(number), False)
        fixture.set_body(sample['anchor'], rpc_reply(evm_block(number, block_id, parent, block['timestamp_ms'] // 1000)))

    def replay(self):
        self.report = report_takeover(self.policy, self.sides, self.capture, self.capture['policy_sha256'])
        self.assertEqual(self.report['serving_observation_verdict'], 'PASS')
        self.assertIs(self.report['old_read_rejection_verified'], True)
        self.report['field_release_verified'] = True
        self.capture_pin = artifact(self.directory / 'capture.json', self.capture)

    @staticmethod
    def point(reference, kind, begin, digest, epoch):
        return dict(reference=reference, unit_kind=kind, begin_offset=begin, next_offset=begin + 10,
                    unit_sha256=digest * 64, producer_id=11, producer_epoch=epoch)

    def writer(self, *, receipts=None):
        instances = {}
        overrides = receipts or {}
        for role, side, index in (('old', 'old', 0), ('new', 'new', 1), ('recovered', 'new', 2), ('continued', 'new', 3)):
            path = self.directory / f'{role}-checkpoint.json'
            unit = {key: value for key, value in self.points[role].items() if not key.startswith('producer_')}
            time = self.capture[side]['samples'][index]['status']['started_unix_ms']
            holder = ('a' if role == 'old' else 'b') * 64
            document = dict(version=1 if role in ('old', 'new') else 2, scope='PARSER_COMMITTED_CHECKPOINT',
                            holder_sha256=holder, topic_id=TOPIC_ID, topic_sha256=TOPIC_PIN, partition=0,
                            observation_unix_ms=[time - 12, time + 12], **unit)
            document.update(overrides.get(role, {}))
            instances[role] = dict(path=path.name, sha256=artifact(path, document), holder_sha256=document['holder_sha256'])
        path = self.directory / 'writer-approval.json'
        pin = artifact(path, dict(version=2, capture_sha256=self.capture_pin, manifest_sha256=MANIFEST_PIN,
                                  event_id=EVENT, nonce=NONCE, topic_id=TOPIC_ID, topic_sha256=TOPIC_PIN,
                                  max_sample_distance_ms=50, observer_clock_uncertainty_ms=2, instances=instances))
        return verify_writer_checkpoints(path, pin, self.capture, self.report, MANIFEST_PIN, self.capture_pin, self.sides)

    def journal(self, checkpoints, *, units=None, archive_version=2):
        anchors = checkpoints['checkpoints']
        closing = max(self.capture[role]['closing']['config']['unix_ms'] for role in ('old', 'new'))
        path = self.directory / 'interval.json'
        if units is None:
            units = list(self.points.values())
        journal = dict(version=archive_version, scope='PARSER_COMMITTED_JOURNAL_INTERVAL', topic_id=TOPIC_ID,
                       topic_sha256=TOPIC_PIN, partition=0, old_checkpoint_sha256=anchors['old']['evidence_sha256'],
                       new_checkpoint_sha256=anchors['continued']['evidence_sha256'],
                       observation_unix_ms=[closing + 40, closing + 50], units=units)
        entry = dict(path=path.name, sha256=artifact(path, journal))
        path = self.directory / 'interval-approval.json'
        pin = artifact(path, dict(version=1, capture_sha256=self.capture_pin, manifest_sha256=MANIFEST_PIN,
                                  event_id=EVENT, nonce=NONCE, observer_clock_uncertainty_ms=2,
                                  max_archive_delay_ms=1000, interval=entry))
        return verify_committed_interval(path, pin, checkpoints, self.capture, self.report, MANIFEST_PIN,
                                         self.capture_pin, self.sides)

    def test_reverifies_progress_after_old_returns_and_binds_both_middle_rows(self):
        checkpoints = self.writer()
        self.assertEqual(checkpoints['checkpoints']['recovered']['matched_sample_index'], 2)
        self.assertEqual(checkpoints['checkpoints']['continued']['matched_sample_index'], 3)
        journal = self.journal(checkpoints)
        self.assertIs(journal['writer_journal_verified'], True)
        self.assertEqual(journal['recovered_journal_seq'], 3)
        self.assertEqual(journal['continued_journal_seq'], 4)
        self.assertEqual(journal['unit_count'], 4)
        self.assertIs(self.report['fault_execution_verified'], False)
        self.assertIs(self.report['physical_fault_domains_verified'], False)

    def test_recovers_same_tip_with_new_observation_before_later_progress(self):
        self.points['recovered'] = self.points['new']
        self.set_new_sample(2, self.points['new']['reference'], '1', '2')
        self.points['continued'] = self.points['continued'].copy()
        block = self.advance(self.points['new']['reference'], 101, '3', '1')
        self.points['continued']['reference'] = block
        self.set_new_sample(3, block, '3', '1')
        self.replay()
        checkpoints = self.writer()
        self.assertEqual(checkpoints['checkpoints']['recovered']['reference'], self.points['new']['reference'])
        self.assertNotEqual(checkpoints['checkpoints']['recovered']['evidence_sha256'],
                            checkpoints['checkpoints']['new']['evidence_sha256'])
        rows = [self.points[role] for role in ('old', 'new', 'continued')]
        self.assertIs(self.journal(checkpoints, units=rows)['writer_journal_verified'], True)

    def test_rejects_legacy_tip_alternative_holder_and_checkpoint_from_before_old_return(self):
        returned = min(wire['started_unix_ms'] for wire in self.capture['old_return'].values())
        for defect in ({'version': 1}, {'holder_sha256': 'c' * 64},
                       {'observation_unix_ms': [returned - 20, returned - 10]}):
            with self.subTest(defect=defect), self.assertRaises(ValueError):
                self.writer(receipts={'recovered': defect})

    def test_rejects_substituted_middle_unit_and_a_different_post_return_producer(self):
        checkpoints = self.writer()
        for role, field, value in (('new', 'unit_sha256', 'a' * 64), ('recovered', 'unit_sha256', 'b' * 64),
                                   ('continued', 'producer_epoch', 4)):
            rows = dict(self.points, **{role: dict(self.points[role], **{field: value})})
            with self.subTest(role=role, field=field), self.assertRaises(ValueError):
                self.journal(checkpoints, units=list(rows.values()))

    def test_rejects_v1_archive_for_full_writer_proof(self):
        with self.assertRaisesRegex(ValueError, 'FIELD_JOURNAL_INTERVAL_BINDING'):
            self.journal(self.writer(), archive_version=1)

    def test_rejects_non_settlement_evm_block_height_jump(self):
        self.points['recovered'] = self.points['new']
        self.set_new_sample(2, self.points['new']['reference'], '1', '2')
        advanced = self.advance(self.points['new']['reference'], 102, '4', '3')
        self.points['continued'] = dict(self.points['continued'], reference=advanced)
        self.set_new_sample(3, advanced, '4', '3')
        self.replay()
        checkpoints = self.writer()
        rows = [self.points[role] for role in ('old', 'new', 'continued')]
        with self.assertRaisesRegex(ValueError, 'FIELD_JOURNAL_RECOVERY_BLOCK_GAP'):
            self.journal(checkpoints, units=rows)

    def test_rejects_wrong_parent_between_adjacent_evm_commits(self):
        advanced = self.advance(self.points['recovered']['reference'], 102, '4', '2')
        self.points['continued'] = dict(self.points['continued'], reference=advanced)
        self.set_new_sample(3, advanced, '4', '2')
        head = evm_block(102, '4', '2', advanced['block']['timestamp_ms'] // 1000)
        self.fixtures['new'].set_body(self.capture['new']['samples'][3]['head'], rpc_reply(head))
        self.replay()
        checkpoints = self.writer()
        with self.assertRaisesRegex(ValueError, 'FIELD_JOURNAL_RECOVERY_PARENT_MISMATCH'):
            self.journal(checkpoints)


if __name__ == '__main__':
    unittest.main()
