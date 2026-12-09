"""Verify exact HTTPS body observations are bound to one Linux candidate listener."""

from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_evm_body_runtime import body_receipt_path, read_body_wire, verify_body_runtime
from parser_runtime_receipt import SCOPE as RUNTIME_SCOPE
from parser_stage1_evm_body_sources import SCOPE, TIP_ROLES, validate_approval


CHAIN = 'evm:137'
MANIFEST = 'a' * 64
TARGETS = 'b' * 64
BODY = 'c' * 64
UNIT = 'd' * 64


class EVMBodyRuntimeTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        executable = dict(sha256='e' * 64, size_bytes=1024)
        self.candidate = dict(source=dict(commit='f' * 40), artifacts={'go-parser': executable},
                              build=dict(platform=dict(system='linux', machine='x86_64'), rust_profile='release'))
        observed = dict(version=1, scope=RUNTIME_SCOPE, manifest_sha256=MANIFEST, source_commit='f' * 40,
                        role='go-parser', machine='x86_64', executable=executable,
                        process=dict(pid=27, boot_id='01234567-89ab-cdef-0123-456789abcdef', start_ticks=100,
                                     network_namespace=42, pid_namespace=7, namespace_pid=27, socket_inode=17),
                        listener=dict(address='127.0.0.1', port=8062))
        self.before = dict(observed, observation_unix_ns=[950_000_000, 960_000_000])
        self.after = dict(deepcopy(observed), observation_unix_ns=[1_460_000_000, 1_470_000_000])
        self.policy = dict(before=self.pin('before', self.before), after=self.pin('after', self.after),
                           clock_uncertainty_ms=1, max_checkpoint_distance_ms=20)
        self.tips = {}
        self.wires = {}
        for sequence, role in enumerate(TIP_ROLES, 1):
            start = 1000 + sequence * 20
            tip = dict(reference=dict(journal_seq=sequence), unit_sha256=UNIT, observation_unix_ms=[start, start + 2])
            wire = dict(request=dict(path=body_receipt_path(CHAIN, sequence, UNIT)), started_unix_ms=start + 3,
                        unix_ms=start + 5, status=200, tls_peer_sha256='1' * 64, tls_peer_ip='127.0.0.1',
                        tls_peer_port=8062, body_sha256=BODY, body_bytes=512)
            self.tips[role] = tip
            self.wires[role] = (wire, read_body_wire(wire, tip, 512, BODY, CHAIN), '2' * 64)

    def pin(self, name, value):
        raw = json.dumps(value).encode()
        (self.root / name).write_bytes(raw)
        return dict(path=name, sha256=sha256(raw).hexdigest())

    def verify(self):
        return verify_body_runtime(self.root, self.policy, self.wires, self.candidate, MANIFEST)

    def set_up_accepted_sockets(self):
        process = dict(self.before['process'])
        del process['socket_inode']
        for index, role in enumerate(TIP_ROLES):
            wire = self.wires[role][0]
            wire.update(accepted_socket=dict(process=dict(process), socket_inode=30 + index,
                                             local=dict(address='127.0.0.1', port=8062),
                                             remote=dict(address='127.0.0.1', port=12340 + index)),
                        socket_observed_unix_ns=wire['started_unix_ms'] * 1_000_000 + 1)
            self.wires[role] = (wire, read_body_wire(wire, self.tips[role], 512, BODY, CHAIN), '2' * 64)

    def test_version_two_requires_full_runtime_policy(self):
        approval = dict(version=2, scope=SCOPE, manifest_sha256=MANIFEST, targets_sha256=TARGETS, chain_key=CHAIN,
                        sources={name: dict(operator=name, provider_sha256=char * 64)
                                 for name, char in (('primary', '1'), ('backup', '2'))},
                        checkpoints=dict.fromkeys(TIP_ROLES), interval={}, runtime=self.policy)
        validate_approval(approval, MANIFEST, TARGETS, {CHAIN})
        del approval['runtime']
        with self.assertRaisesRegex(ValueError, 'STAGE1_EVM_BODY_SOURCE_APPROVAL'):
            validate_approval(approval, MANIFEST, TARGETS, {CHAIN})

    def test_exact_receipt_path_hash_and_byte_count(self):
        role = TIP_ROLES[0]
        wire, _, _ = self.wires[role]
        for invalid in (dict(wire, request=dict(path=body_receipt_path(CHAIN, 2, UNIT))),
                        dict(wire, body_sha256='5' * 64), dict(wire, body_bytes=511), dict(wire, status=503)):
            with self.subTest(invalid=invalid), self.assertRaisesRegex(ValueError, 'HTTP_BINDING'):
                read_body_wire(invalid, self.tips[role], 512, BODY, CHAIN)

    def test_candidate_pins_and_same_process_bracket(self):
        self.assertEqual(self.verify()['executable_sha256'], 'e' * 64)
        self.assertIs(self.verify()['accepted_sockets_verified'], False)
        self.policy['after'] = self.pin('after', dict(self.after, manifest_sha256='3' * 64))
        with self.assertRaisesRegex(ValueError, 'runtime receipt candidate mismatch'):
            self.verify()
        self.after['process']['start_ticks'] += 1
        self.policy['after'] = self.pin('after', self.after)
        with self.assertRaisesRegex(ValueError, 'RUNTIME_CHANGED'):
            self.verify()

    def test_exact_accepted_sockets_must_cover_all_three_wires(self):
        self.set_up_accepted_sockets()
        self.assertIs(self.verify()['accepted_sockets_verified'], True)
        wire = self.wires['backup_continued'][0]
        del wire['accepted_socket']
        with self.assertRaisesRegex(ValueError, 'HTTP_BINDING'):
            read_body_wire(wire, self.tips['backup_continued'], 512, BODY, CHAIN)
        del wire['socket_observed_unix_ns']
        self.assertIs(self.verify()['accepted_sockets_verified'], False)

    def test_rejects_wrong_process_peer_time_or_a_reused_socket(self):
        role = 'backup_first'
        for defect, code in (('process', 'MISMATCH'), ('listener', 'MISMATCH'), ('clock', 'TIME'), ('reuse', 'REUSED')):
            with self.subTest(defect=defect):
                self.set_up_accepted_sockets()
                wire = self.wires[role][0]
                if defect == 'process':
                    wire['accepted_socket']['process']['start_ticks'] += 1
                elif defect == 'listener':
                    wire['accepted_socket']['local']['address'] = '127.0.0.2'
                elif defect == 'clock':
                    wire['socket_observed_unix_ns'] = (wire['unix_ms'] + 1) * 1_000_000
                else:
                    wire['accepted_socket'] = deepcopy(self.wires['primary'][0]['accepted_socket'])
                with self.assertRaisesRegex(ValueError, 'FIELD_EVM_BODY_SOURCE_ACCEPTED_SOCKET_' + code):
                    self.verify()

    def test_peer_bypass_and_uncertain_clock_rejected(self):
        wire, span, pin = self.wires['backup_first']
        self.wires['backup_first'] = (dict(wire, tls_peer_sha256='3' * 64), span, pin)
        with self.assertRaisesRegex(ValueError, 'RUNTIME_PEER'):
            self.verify()
        self.wires['backup_first'] = (wire, span, pin)
        self.policy['clock_uncertainty_ms'] = 50
        with self.assertRaisesRegex(ValueError, 'RUNTIME_PERIOD'):
            self.verify()

    def test_clock_skew_must_fit_checkpoint_and_native_listener(self):
        self.policy['max_checkpoint_distance_ms'] = 10
        with self.assertRaisesRegex(ValueError, 'CHECKPOINT_DISTANCE'):
            self.verify()
        self.policy['max_checkpoint_distance_ms'] = 20
        self.policy['after'] = self.pin('after', dict(self.after, observation_unix_ns=[1_050_000_000, 1_060_000_000]))
        with self.assertRaisesRegex(ValueError, 'RUNTIME_PERIOD'):
            self.verify()
