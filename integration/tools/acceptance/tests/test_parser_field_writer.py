"""Check independent committed checkpoints against retained FIELD owner responses."""

from copy import deepcopy
from pathlib import Path
import sys
import tempfile
import unittest

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_takeover import RETURN_ROUTES, report_takeover, return_paths
from parser_field_writer import verify_writer_checkpoints
from test_parser_field_release import field_fixture
from test_parser_runtime_receipt import artifact


ROLES = ('old', 'new')
EVENT = 'field-takeover'
NONCE = '1' * 32
MANIFEST_PIN = '2' * 64
TOPIC_ID = '3' * 32
TOPIC_PIN = '4' * 64


def takeover_capture():
    fixtures = {role: field_fixture() for role in ROLES}
    fixtures['new'].policy['parser_url_sha256'] = '9' * 64
    fixtures['new'].reference.update(writer_epoch=3, journal_seq=2, online_generation=2)
    cursor = 0

    def take(role, read):
        nonlocal cursor
        fixture = fixtures[role]
        fixture.offset = cursor
        result = read(fixture)
        cursor = fixture.offset + 110
        return result

    def sample(role, ready):
        result = take(role, lambda fixture: fixture.capture()['samples'][0])
        if not ready:
            fixtures[role].set_body(result['status'], {'ready': False, 'readiness_scope': 'PARSER_STATE_SCOPE'})
            result.update(anchor=None, status_after=None)
        return result

    def old_return(fixture):
        bodies = ({'live': True}, {'ready': False, 'readiness_scope': 'PARSER_STATE_SCOPE'},
                  {'error': 'CHAIN_NOT_READY'}, {'error': 'BOOTSTRAP_NOT_READY'})
        paths = return_paths('/internal/chains/evm:8453')
        return {key: fixture.wire({'path': path}, body, status)
                for key, path, body, status in zip(RETURN_ROUTES, paths, bodies, (200, 200, 503, 503), strict=True)}

    policy_pin = 'e' * 64
    policy = dict(version=1, scope='FIELD', event_id=EVENT, old_policy_sha256='a' * 64,
                  new_policy_sha256='b' * 64, max_takeover_ms=60_000)
    capture = dict(version=1, policy_sha256=policy_pin)
    for role, fixture in fixtures.items():
        fixture.policy['sample_count'] = 3
        capture[role] = dict(version=1, policy_sha256=policy[role + '_policy_sha256'],
                             opening=take(role, lambda instance: instance.bracket()), samples=[])
    for index in range(3):
        capture['old']['samples'].append(sample('old', index == 0))
        if index == 2:
            capture['old_return'] = take('old', old_return)
        capture['new']['samples'].append(sample('new', index > 0))
        if index == 0:
            armed = cursor - 5
    for role in ROLES:
        capture[role]['closing'] = take(role, lambda fixture: fixture.bracket())
    capture['event'] = dict(armed_ms=armed, acknowledged_ms=armed + 1, nonce=NONCE,
                            receipt=dict(version=1, event_id=EVENT, nonce=NONCE, fault_evidence_sha256='6' * 64))
    sides = {role: fixture.policy for role, fixture in fixtures.items()}
    report = report_takeover(policy, sides, capture, policy_pin)
    report['field_release_verified'] = True
    return capture, report, sides, fixtures


class ParserFieldWriterTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.capture, self.report, self.sides, fixtures = takeover_capture()
        self.assertEqual(self.report['serving_observation_verdict'], 'PASS')
        self.assertEqual(self.report['verdict'], 'INCONCLUSIVE')
        self.capture_pin = artifact(self.root / 'capture.json', self.capture)
        self.approval_path = self.root / 'writer-approval.json'
        self.ack_wall_ms = fixtures['old'].wall_ms + self.capture['event']['acknowledged_ms']
        self.sample_times = {}
        self.checkpoints = {}
        for role, index, holder, unit, offset in (('old', 0, 'a' * 64, '7' * 64, 10),
                                                  ('new', 1, 'b' * 64, '8' * 64, 30)):
            wire = self.capture[role]['samples'][index]['status']
            observed = wire['started_unix_ms']
            self.sample_times[role] = observed
            self.checkpoints[role] = dict(
                version=1, scope='PARSER_COMMITTED_CHECKPOINT', reference=deepcopy(fixtures[role].reference),
                holder_sha256=holder, topic_id=TOPIC_ID, topic_sha256=TOPIC_PIN, partition=0,
                begin_offset=offset, next_offset=offset + 10, unit_kind='ONLINE_BASELINE_COMMIT',
                unit_sha256=unit, observation_unix_ms=[observed - 12, observed + 12],
            )

    def pin(self, checkpoints, **overrides):
        instances = {}
        for role, checkpoint in checkpoints.items():
            path = self.root / f'{role}-checkpoint.json'
            instances[role] = dict(holder_sha256=self.checkpoints[role]['holder_sha256'], path=path.name,
                                   sha256=artifact(path, checkpoint))
        approval = dict(version=1, manifest_sha256=MANIFEST_PIN, capture_sha256=self.capture_pin,
                        event_id=EVENT, nonce=NONCE, max_sample_distance_ms=50,
                        observer_clock_uncertainty_ms=2, topic_id=TOPIC_ID, topic_sha256=TOPIC_PIN,
                        instances=instances)
        approval.update(overrides)
        return artifact(self.approval_path, approval)

    def verify(self, pin):
        return verify_writer_checkpoints(self.approval_path, pin, self.capture, self.report,
                                         MANIFEST_PIN, self.capture_pin, self.sides)

    def test_checks_exact_old_and_new_checkpoints_without_promoting_fault_or_journal(self):
        result = self.verify(self.pin(self.checkpoints))
        self.assertIs(result['writer_checkpoint_evidence_verified'], True)
        self.assertEqual(result['checkpoints']['old']['matched_sample_index'], 0)
        self.assertEqual(result['checkpoints']['new']['matched_sample_index'], 1)
        self.assertIs(self.report['fault_execution_verified'], False)
        self.assertIs(self.report['writer_journal_verified'], False)
        self.assertEqual(self.report['verdict'], 'INCONCLUSIVE')

    def test_rejects_diff_refs_wrong_topics_overlapping_offsets_and_altered_bytes(self):
        wrong_block = deepcopy(self.checkpoints['new']['reference'])
        wrong_block['block']['hash'] = '0x' + 'd' * 64
        variants = (('reference', wrong_block), ('topic_id', 'd' * 32), ('begin_offset', 19))
        for key, replacement in variants:
            with self.subTest(field=key), self.assertRaises(ValueError):
                altered = dict(self.checkpoints, new=dict(self.checkpoints['new'], **{key: replacement}))
                self.verify(self.pin(altered))

        original_pin = self.pin(self.checkpoints)
        path = self.root / 'old-checkpoint.json'
        path.write_bytes(path.read_bytes() + b'\n')
        with self.assertRaises(ValueError):
            self.verify(original_pin)

    def test_rejects_checkpoints_across_ack_or_outside_approved_sampling_distance(self):
        for role, times in (('old', [self.ack_wall_ms + 20, self.ack_wall_ms + 25]),
                            ('old', [self.ack_wall_ms - 12, self.ack_wall_ms - 1]),
                            ('new', [self.ack_wall_ms - 25, self.ack_wall_ms - 20]),
                            ('new', [self.ack_wall_ms + 1, self.ack_wall_ms + 12])):
            with self.subTest(role=role), self.assertRaises(ValueError):
                altered = dict(self.checkpoints, **{role: dict(self.checkpoints[role], observation_unix_ms=times)})
                self.verify(self.pin(altered, max_sample_distance_ms=1500))

        shifted = [self.sample_times['new'] + 80, self.sample_times['new'] + 85]
        altered = dict(self.checkpoints, new=dict(self.checkpoints['new'], observation_unix_ms=shifted))
        with self.assertRaises(ValueError):
            self.verify(self.pin(altered))


if __name__ == '__main__':
    unittest.main()
