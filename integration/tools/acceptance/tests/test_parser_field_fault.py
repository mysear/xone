"""Reverify pinned Linux process observations around a FIELD takeover."""

from copy import deepcopy
from pathlib import Path
import sys
import tempfile
import unittest

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
from parser_field_fault import NS_PER_MS, verify_process_fault
from parser_field_release import bind_instance
from parser_field_takeover import report_takeover
from parser_runtime_receipt import SCOPE, read_runtime_receipt
from test_parser_build_manifest import manifest
from test_parser_field_release import PEER_A, PEER_IP, PEER_PORT, owner_wires, peer
from test_parser_field_writer import EVENT, NONCE, takeover_capture
from test_parser_runtime_receipt import artifact


class ParserFieldFaultTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.approval_path = self.directory / 'fault-approval.json'
        self.capture_path = self.directory / 'capture.json'
        self.capture, _, self.sides, fixtures = takeover_capture()
        self.candidate = deepcopy(manifest())
        self.candidate['build']['rust_profile'] = 'release'
        self.manifest_pin = artifact(self.directory / 'manifest.json', self.candidate)
        self.receipts = {}

        # Leave room to observe the stop before acknowledging, and to observe
        # the new owner and resume the old one before the old-return requests.
        for role in ('old', 'new'):
            self.delay(*self.capture[role]['samples'][1:], self.capture[role]['closing'])
        self.delay(self.capture['old_return'])
        event = self.capture['event']
        event['acknowledged_ms'] = event['armed_ms'] + 140
        armed = fixtures['old'].wall_ms + event['armed_ms']
        qualified = max(wire['unix_ms'] for wire in self.capture['new']['samples'][1].values() if wire is not None)
        self.phases = dict(before=self.phase('RUNNING', armed + 30, armed + 36),
                           stopped=self.phase('STOPPED', armed + 75, armed + 82),
                           held=self.phase('STOPPED', qualified + 25, qualified + 31),
                           resumed=self.phase('RUNNING', qualified + 55, qualified + 61))
        event['receipt']['fault_evidence_sha256'] = artifact(self.phase_path('stopped'), self.phases['stopped'])

        old = self.capture['old']
        returned = self.capture['old_return']
        wires = owner_wires(old['opening'], *old['samples'], old['closing'], returned)
        for wire in wires:
            wire.update(peer(PEER_A))
        opened = min(wire['started_unix_ms'] for wire in wires) - 50
        closed = max(wire['unix_ms'] for wire in wires) + 50
        approved = dict(peer(PEER_A), before_sha256=self.put_receipt('opening', opened),
                        after_sha256=self.put_receipt('closing', closed))
        self.old_periods = bind_instance(self.sides['old'], old, [approved], self.receipts, returned=returned)
        self.replay_capture()

    @staticmethod
    def delay(*groups):
        for group in groups:
            for wire in group.values():
                if wire is not None:
                    for timestamp in ('started_ms', 'finished_ms', 'started_unix_ms', 'unix_ms'):
                        wire[timestamp] += 240

    def replay_capture(self):
        policy = dict(version=1, scope='FIELD', event_id=EVENT,
                      old_policy_sha256=self.capture['old']['policy_sha256'],
                      new_policy_sha256=self.capture['new']['policy_sha256'], max_takeover_ms=60_000)
        self.report = report_takeover(policy, self.sides, self.capture, self.capture['policy_sha256'])
        self.assertEqual(self.report['serving_observation_verdict'], 'PASS')
        self.assertIs(self.report['old_read_rejection_verified'], True)
        self.report['field_release_verified'] = True
        self.capture_pin = artifact(self.capture_path, self.capture)

    def runtime(self, started, finished):
        role = 'go-parser'
        executable = {key: self.candidate['artifacts'][role][key] for key in ('size_bytes', 'sha256')}
        return dict(version=1, scope=SCOPE, manifest_sha256=self.manifest_pin,
                    source_commit=self.candidate['source']['commit'], role=role, executable=executable,
                    machine=self.candidate['build']['platform']['machine'],
                    process=dict(pid=21, boot_id='01234567-89ab-cdef-0123-456789abcdef', start_ticks=121,
                                 network_namespace=33, pid_namespace=7, namespace_pid=21, socket_inode=221),
                    listener=dict(address=PEER_IP, port=PEER_PORT),
                    observation_unix_ns=[started * NS_PER_MS, finished * NS_PER_MS])

    def put_receipt(self, name, wall_ms):
        path = self.directory / f'{name}-runtime.json'
        pin = artifact(path, self.runtime(wall_ms, wall_ms + 1))
        self.receipts[pin] = read_runtime_receipt(path, pin, self.candidate, self.manifest_pin)
        return pin

    def phase(self, state, started, finished):
        return dict(version=1, scope='LINUX_PARSER_PROCESS_STATE', event_id=EVENT, nonce=NONCE, state=state,
                    thread_count=3, observation_unix_ns=[started * NS_PER_MS, finished * NS_PER_MS],
                    runtime=self.runtime(started, finished))

    def phase_path(self, name):
        return self.directory / f'{name}-phase.json'

    def pin(self, phases):
        entries = {}
        for name, document in phases.items():
            path = self.phase_path(name)
            entries[name] = dict(path=path.name, sha256=artifact(path, document))
        return artifact(self.approval_path, dict(version=1, manifest_sha256=self.manifest_pin,
                                                capture_sha256=self.capture_pin, event_id=EVENT, nonce=NONCE,
                                                observer_clock_uncertainty_ms=2, phases=entries))

    def verify(self, pin):
        return verify_process_fault(self.approval_path, pin, self.capture, self.report, self.manifest_pin,
                                    self.capture_pin, self.sides, self.candidate, self.old_periods, self.receipts)

    def test_verifies_same_old_runtime_and_four_pinned_phases(self):
        original = deepcopy(self.report)
        result = self.verify(self.pin(self.phases))
        self.assertIs(result['fault_execution_verified'], True)
        self.assertEqual(result['receipt_sha256']['stopped'], self.capture['event']['receipt']['fault_evidence_sha256'])
        self.assertEqual(self.report, original)
        self.assertEqual(self.report['verdict'], 'INCONCLUSIVE')

    def test_rejects_replaced_stop_proof_restarted_process_and_unpinned_bytes(self):
        changed = dict(self.phases, stopped=dict(self.phases['stopped'], thread_count=4))
        with self.assertRaisesRegex(ValueError, 'FIELD_FAULT_ACK_BINDING'):
            self.verify(self.pin(changed))

        restarted = deepcopy(self.phases)
        restarted['held']['runtime']['process']['start_ticks'] += 1
        with self.assertRaisesRegex(ValueError, 'FIELD_FAULT_OLD_RUNTIME_MISMATCH'):
            self.verify(self.pin(restarted))

        pin = self.pin(self.phases)
        path = self.phase_path('resumed')
        path.write_bytes(path.read_bytes() + b'\n')
        with self.assertRaises(ValueError):
            self.verify(pin)

    def test_rejects_held_before_complete_new_sample_and_resume_overlapping_old_request(self):
        new_wires = self.capture['new']['samples'][1]
        new_start = new_wires['status']['started_unix_ms']
        old_return = min(wire['started_unix_ms'] for wire in self.capture['old_return'].values())
        variants = (('held', self.phase('STOPPED', new_start, new_start + 1)),
                    ('resumed', self.phase('RUNNING', old_return - 15, old_return + 1)))
        for name, phase in variants:
            with self.subTest(phase=name), self.assertRaisesRegex(ValueError, 'FIELD_FAULT_EVENT_CLOCK'):
                self.verify(self.pin(dict(self.phases, **{name: phase})))


if __name__ == '__main__':
    unittest.main()
