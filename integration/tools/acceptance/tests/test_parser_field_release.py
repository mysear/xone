"""Bind field responses to separately approved Linux process observations."""
from copy import deepcopy
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest


TESTS = Path(__file__).resolve().parent
sys.path[:0] = [str(TESTS.parent), str(TESTS)]
from parser_field_release import bind_instance, verify_release
from parser_field_takeover import RETURN_ROUTES, return_paths, verify_old_return
from parser_runtime_receipt import SCOPE, read_runtime_receipt
from test_parser_build_manifest import manifest
from test_parser_field_evidence import EvidenceFixture
from test_parser_runtime_receipt import artifact


PEER_A = 'a' * 64
PEER_B = 'b' * 64
PEER_IP = '127.0.0.1'
PEER_PORT = 9443
NS_PER_MS = 1_000_000


def peer(digest):
    return dict(tls_peer_sha256=digest, tls_peer_ip=PEER_IP, tls_peer_port=PEER_PORT)


def owner_wires(*sections):
    return [wire for section in sections for wire in section.values()
            if wire is not None and 'path' in wire['request'] and wire['status'] is not None]


def field_fixture(*, solana=False):
    fixture = EvidenceFixture(solana=solana)
    fixture.policy.update(scope='FIELD', source_operators=dict(owner=['fixture-owner'], owner_hosts=['owner.test'],
                                                               witness='fixture-witness'))
    return fixture


class ParserFieldReleaseTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.candidate = deepcopy(manifest())
        self.candidate['build']['rust_profile'] = 'release'
        self.manifest_path = self.directory / 'manifest.json'
        self.manifest_pin = artifact(self.manifest_path, self.candidate)
        self.receipts = {}
        self.receipt_paths = {}

    def put_receipt(self, role, pid, wall_ms, *, address='0.0.0.0', port=PEER_PORT, socket_inode=None):
        executable = {key: self.candidate['artifacts'][role][key] for key in ('size_bytes', 'sha256')}
        start = wall_ms * NS_PER_MS
        record = dict(version=1, scope=SCOPE, manifest_sha256=self.manifest_pin,
                      source_commit=self.candidate['source']['commit'], role=role, executable=executable,
                      machine=self.candidate['build']['platform']['machine'],
                      process=dict(pid=pid, boot_id='01234567-89ab-cdef-0123-456789abcdef', start_ticks=pid + 100,
                                   network_namespace=33, pid_namespace=7, namespace_pid=pid,
                                   socket_inode=socket_inode or pid + 200),
                      listener=dict(address=address, port=port), observation_unix_ns=[start, start + NS_PER_MS])
        path = self.directory / f'process-{role}-{pid}-{wall_ms}-{address}-{port}-{record["process"]["socket_inode"]}.json'
        digest = artifact(path, record)
        self.receipts[digest] = read_runtime_receipt(path, digest, self.candidate, self.manifest_pin)
        self.receipt_paths[digest] = path
        return digest

    def approval(self, wires, role, pid, cert=PEER_A, *, address='0.0.0.0', socket_inode=None):
        for wire in wires:
            wire.update(peer(cert))
        before = min(wire['started_unix_ms'] for wire in wires) - 25
        after = max(wire['unix_ms'] for wire in wires) + 25
        return dict(**peer(cert), before_sha256=self.put_receipt(role, pid, before, address=address, socket_inode=socket_inode),
                    after_sha256=self.put_receipt(role, pid, after, address=address, socket_inode=socket_inode))

    def single(self):
        fixture = field_fixture()
        capture = fixture.capture()
        wires = owner_wires(capture['opening'], *capture['samples'], capture['closing'])
        approved = self.approval(wires, 'go-parser', 21)
        self.assertEqual(fixture.report(capture)['verdict'], 'PASS')
        return fixture, capture, approved, wires

    def test_approved_restart_binds_two_epochs_around_io_without_http_response(self):
        fixture = field_fixture()
        initial = fixture.capture()
        fixture.offset += fixture.policy['interval_ms']
        disconnected = fixture.capture()['samples'][0]
        disconnected['status'].update(status=None, body_base64=None, failure='IO')
        disconnected.update(anchor=None, status_after=None)
        fixture.offset += fixture.policy['interval_ms']
        restarted = fixture.capture()
        newer = dict(fixture.reference, writer_epoch=3, journal_seq=2)
        for name in ('status', 'status_after'):
            fixture.set_body(restarted['samples'][0][name], fixture.ready(newer))
        capture = dict(initial, samples=[initial['samples'][0], disconnected, restarted['samples'][0]],
                       closing=restarted['closing'])
        fixture.policy['sample_count'] = 3
        before = self.approval(owner_wires(capture['opening'], capture['samples'][0]), 'go-parser', 21)
        after = self.approval(owner_wires(capture['samples'][2], capture['closing']), 'go-parser', 35,
                              PEER_B, address=PEER_IP)
        self.assertEqual(fixture.report(capture)['counts']['QUALIFIED'], 2)
        epochs = bind_instance(fixture.policy, capture, [before, after], self.receipts)
        self.assertIsInstance(epochs, list)
        self.assertEqual([epoch['before_sha256'] for epoch in epochs], [before['before_sha256'], after['before_sha256']])
        with self.assertRaises(ValueError):
            bind_instance(fixture.policy, capture, [before], self.receipts)

    def test_rejects_wrong_process_role_listener_or_insufficient_time(self):
        fixture, capture, approved, wires = self.single()
        after = max(wire['unix_ms'] for wire in wires) + 25
        first = min(wire['started_unix_ms'] for wire in wires)
        wrong_role = self.approval(wires, 'rust-parser', 21)
        wrong_port = dict(approved,
                          before_sha256=self.put_receipt('go-parser', 21, first - 25, port=PEER_PORT + 1),
                          after_sha256=self.put_receipt('go-parser', 21, after, port=PEER_PORT + 1))
        alternatives = {
            'process changed': dict(approved, after_sha256=self.put_receipt('go-parser', 22, after)),
            'listener changed': dict(approved, after_sha256=self.put_receipt('go-parser', 21, after, address=PEER_IP)),
            'wrong role on both receipts': wrong_role,
            'wrong port on both receipts': wrong_port,
            'first response not strictly bracketed': dict(approved, before_sha256=self.put_receipt('go-parser', 21, first)),
        }
        self.assertEqual(len(bind_instance(fixture.policy, capture, [approved], self.receipts)), 1)
        for label, alternative in alternatives.items():
            with self.subTest(label=label), self.assertRaises(ValueError):
                bind_instance(fixture.policy, capture, [alternative], self.receipts)

    def test_all_returned_http_responses_need_an_approved_process_and_tls_peer(self):
        fixture = field_fixture(solana=True)
        capture = fixture.capture()
        fixture.offset += fixture.policy['interval_ms']
        chain_route = '/internal/chains/' + fixture.policy['chain_key']
        returned = {key: fixture.wire({'path': path}, {'live': True} if key == 'live' else {'error': 'CHAIN_NOT_READY'},
                                      status=200 if key == 'live' else 503)
                    for key, path in zip(RETURN_ROUTES, return_paths(chain_route), strict=True)}
        base_wires = owner_wires(capture['opening'], *capture['samples'], capture['closing'])
        base = self.approval(base_wires, 'rust-parser', 21)
        full = self.approval(base_wires + owner_wires(returned), 'rust-parser', 21)
        self.assertEqual(fixture.report(capture)['verdict'], 'PASS')
        self.assertTrue(verify_old_return(returned, fixture.policy)['read_rejection'])
        self.assertEqual(len(bind_instance(fixture.policy, capture, [full], self.receipts, returned=returned)), 1)
        with self.assertRaises(ValueError):
            bind_instance(fixture.policy, capture, [base], self.receipts, returned=returned)

        for key, changed in (('tls_peer_sha256', PEER_B), ('tls_peer_ip', '127.0.0.2'), ('tls_peer_port', PEER_PORT + 1)):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_TLS_PEER_MISMATCH'):
                mismatched = deepcopy(returned)
                mismatched['bootstrap'][key] = changed
                bind_instance(fixture.policy, capture, [full], self.receipts, returned=mismatched)

        incomplete = deepcopy(returned)
        incomplete['bootstrap'].update(failure='IO', body_base64=None)
        self.assertFalse(verify_old_return(incomplete, fixture.policy)['read_rejection'])
        self.assertEqual(len(bind_instance(fixture.policy, capture, [full], self.receipts, returned=incomplete)), 1)

        no_peer = deepcopy(incomplete)
        no_peer['bootstrap']['failure'] = 'LIMIT'
        for key in peer(PEER_A):
            no_peer['bootstrap'].pop(key)
        self.assertFalse(verify_old_return(no_peer, fixture.policy)['read_rejection'])
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_MISSING_TLS_PEER'):
            bind_instance(fixture.policy, capture, [full], self.receipts, returned=no_peer)

        no_response = deepcopy(no_peer)
        no_response['bootstrap']['status'] = None
        self.assertFalse(verify_old_return(no_response, fixture.policy)['read_rejection'])
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_OLD_RETURN_RESPONSES_REQUIRED'):
            bind_instance(fixture.policy, capture, [full], self.receipts, returned=no_response)

    def test_config_and_sample_status_need_a_response(self):
        fixture, capture, approved, _ = self.single()
        for group, wire_name in (('opening', 'config'), ('closing', 'config'), ('samples', 'status')):
            modified = deepcopy(capture)
            section = modified[group][0] if group == 'samples' else modified[group]
            section[wire_name].update(status=None, body_base64=None, failure='IO')
            for key in peer(PEER_A):
                section[wire_name].pop(key)
            if group == 'samples':
                section.update(anchor=None, status_after=None)
            with self.subTest(group=group), self.assertRaises(ValueError):
                bind_instance(fixture.policy, modified, [approved], self.receipts)

    def test_sample_approval_is_bound_to_capture_and_field_policy(self):
        fixture, capture, approved, wires = self.single()
        args = SimpleNamespace(mode='sample', policy=self.directory / 'policy.json', capture=self.directory / 'capture.json',
                               manifest=self.manifest_path, manifest_sha256=self.manifest_pin,
                               approval=self.directory / 'approval.json',
                               runtime_receipt=[(str(path), digest) for digest, path in self.receipt_paths.items()])

        def seal():
            args.policy_sha256 = artifact(args.policy, fixture.policy)
            capture['policy_sha256'] = args.policy_sha256
            args.capture_sha256 = artifact(args.capture, capture)
            args.approval_sha256 = artifact(args.approval, dict(
                version=1, capture_sha256=args.capture_sha256, manifest_sha256=self.manifest_pin,
                instances={'parser': [approved]},
            ))

        seal()
        report = verify_release(args)
        self.assertIs(report['field_release_verified'], True)
        self.assertIs(report['parser_accepted_sockets_verified'], False)
        self.assertEqual(report['instances']['parser'][0]['before_sha256'], approved['before_sha256'])
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_APPROVAL_BINDING'):
            verify_release(SimpleNamespace(**dict(vars(args), capture_sha256='0' * 64)))

        process = self.receipts[approved['before_sha256']]['process']
        identity = {key: value for key, value in process.items() if key != 'socket_inode'}
        for index, wire in enumerate(wires):
            wire.update(accepted_socket=dict(process=identity.copy(), socket_inode=1000 + index,
                                             local=dict(address=PEER_IP, port=PEER_PORT),
                                             remote=dict(address=PEER_IP, port=30123 + index)),
                        socket_observed_unix_ns=wire['started_unix_ms'] * NS_PER_MS)
        seal()
        self.assertIs(verify_release(args)['parser_accepted_sockets_verified'], True)
        last_proof = wires[-1]['accepted_socket']
        wires[-1]['accepted_socket'] = wires[0]['accepted_socket']
        seal()
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_ACCEPTED_SOCKET_REUSED'):
            verify_release(args)
        wires[-1]['accepted_socket'] = last_proof
        last_proof['process']['network_namespace'] += 1
        seal()
        with self.assertRaisesRegex(ValueError, 'accepted TCP socket process mismatch'):
            verify_release(args)
        wires[-1].pop('accepted_socket')
        wires[-1].pop('socket_observed_unix_ns')
        seal()
        self.assertIs(verify_release(args)['parser_accepted_sockets_verified'], False)

        fixture.policy['scope'] = 'LOCAL_CONTROLLED'
        del fixture.policy['source_operators']
        seal()
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_REQUIRES_FIELD_SCOPE'):
            verify_release(args)

    def test_takeover_release_requires_independent_instances_and_a_common_wall_clock(self):
        sides = {role: field_fixture() for role in ('old', 'new')}
        sides['new'].policy['parser_url_sha256'] = '9' * 64
        sides['new'].reference.update(writer_epoch=3, journal_seq=2)
        cursor = 0

        def take(role, read):
            nonlocal cursor
            fixture = sides[role]
            fixture.offset = cursor
            result = read(fixture)
            cursor = fixture.offset + 110
            return result

        def sample(role, ready):
            result = take(role, lambda fixture: fixture.capture()['samples'][0])
            if not ready:
                sides[role].set_body(result['status'], {'ready': False, 'readiness_scope': 'PARSER_STATE_SCOPE'})
                result.update(status_after=None, anchor=None)
            return result

        def old_return(fixture):
            bodies = ({'live': True}, {'ready': False, 'readiness_scope': 'PARSER_STATE_SCOPE'},
                      {'error': 'CHAIN_NOT_READY'}, {'error': 'BOOTSTRAP_NOT_READY'})
            return {key: fixture.wire({'path': path}, body, code)
                    for key, path, body, code in zip(RETURN_ROUTES, return_paths('/internal/chains/evm:8453'),
                                                     bodies, (200, 200, 503, 503), strict=True)}

        capture = dict(version=1)
        for role, fixture in sides.items():
            fixture.policy['sample_count'] = 3
            capture[role] = dict(version=1, opening=take(role, lambda instance: instance.bracket()), samples=[])
        for index in range(3):
            capture['old']['samples'].append(sample('old', index == 0))
            if index == 2:
                capture['old_return'] = take('old', old_return)
            capture['new']['samples'].append(sample('new', index > 0))
            if index == 0:
                armed = cursor - 5
        for role in sides:
            capture[role]['closing'] = take(role, lambda fixture: fixture.bracket())
        nonce = '2' * 32
        capture['event'] = dict(armed_ms=armed, acknowledged_ms=armed + 1, nonce=nonce,
                                receipt=dict(version=1, event_id='controlled-stop', nonce=nonce,
                                             fault_evidence_sha256='7' * 64))

        def wires(role):
            side = capture[role]
            sections = [side['opening'], *side['samples'], side['closing']]
            return owner_wires(*sections, *([capture['old_return']] if role == 'old' else []))

        approved = {'old': [self.approval(wires('old'), 'go-parser', 21)],
                    'new': [self.approval(wires('new'), 'go-parser', 35, PEER_B)]}
        paths = {name: self.directory / (name + '.json') for name in ('policy', 'old_policy', 'new_policy', 'capture', 'approval')}
        args = SimpleNamespace(mode='takeover', manifest=self.manifest_path, manifest_sha256=self.manifest_pin, **paths)
        for role, fixture in sides.items():
            capture[role]['policy_sha256'] = artifact(paths[role + '_policy'], fixture.policy)
        args.policy_sha256 = artifact(args.policy, dict(version=1, scope='FIELD', event_id='controlled-stop',
                                                       old_policy_sha256=capture['old']['policy_sha256'],
                                                       new_policy_sha256=capture['new']['policy_sha256'], max_takeover_ms=60_000))
        capture['policy_sha256'] = args.policy_sha256

        def seal():
            args.capture_sha256 = artifact(args.capture, capture)
            args.approval_sha256 = artifact(args.approval, dict(version=1, capture_sha256=args.capture_sha256,
                                                               manifest_sha256=self.manifest_pin, instances=approved))
            args.runtime_receipt = [(str(self.receipt_paths[digest]), digest)
                                    for rows in approved.values() for row in rows
                                    for digest in (row['before_sha256'], row['after_sha256'])]

        seal()
        report = verify_release(args)
        self.assertIs(report['field_release_verified'], True)
        self.assertEqual(report['observation']['serving_observation_verdict'], 'PASS')
        self.assertEqual(report['observation']['verdict'], 'INCONCLUSIVE')

        ec2_node_fault = (self.directory / 'unread-ec2-approval.json', 'e' * 64)
        with self.assertRaisesRegex(ValueError, '^FIELD_EC2_NODE_REQUIRES_PLACEMENT_AND_JOURNAL$'):
            verify_release(SimpleNamespace(**dict(vars(args), ec2_node_fault=ec2_node_fault)))
        ebs_volume_fault = (self.directory / 'unread-ebs-approval.json', 'e' * 64)
        with self.assertRaisesRegex(ValueError, '^FIELD_EBS_VOLUME_REQUIRES_NVME_PLACEMENT_AND_JOURNAL$'):
            verify_release(SimpleNamespace(**dict(vars(args), ebs_volume_fault=ebs_volume_fault)))
        zone_fault = (self.directory / 'unread-zone-approval.json', 'e' * 64)
        with self.assertRaisesRegex(ValueError, '^FIELD_ZONE_REQUIRES_PLACEMENT_AND_JOURNAL$'):
            verify_release(SimpleNamespace(**dict(vars(args), zone_fault=zone_fault)))

        approved['new'] = [self.approval(wires('new'), 'go-parser', 21, PEER_B, socket_inode=335)]
        seal()
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_TAKEOVER_INSTANCE_REUSED'):
            verify_release(args)

        for section in (capture['new']['opening'], *capture['new']['samples'], capture['new']['closing']):
            for wire in section.values():
                if wire is not None:
                    wire['started_unix_ms'] += 100
                    wire['unix_ms'] += 100
        approved['new'] = [self.approval(wires('new'), 'go-parser', 35, PEER_B)]
        seal()
        with self.assertRaisesRegex(ValueError, 'FIELD_RELEASE_WIRE_CLOCK'):
            verify_release(args)

    def test_rejects_process_and_ec2_fault_evidence_for_the_same_ack(self):
        args = SimpleNamespace(mode='takeover',
                               process_fault=(self.directory / 'unread-process-approval.json', 'f' * 64),
                               ec2_node_fault=(self.directory / 'unread-ec2-approval.json', 'e' * 64))
        with self.assertRaisesRegex(ValueError, '^FIELD_EC2_NODE_CONFLICTING_ACK$'):
            verify_release(args)

    def test_capacity_requires_zonal_and_router_evidence_before_opening_any_files(self):
        pins = (self.directory / 'unread-capacity-approval.json', 'b' * 64)
        for supplied in ({}, {'zone_fault': pins}, {'router_consumption': pins}):
            args = SimpleNamespace(mode='takeover', capacity=pins, **supplied)
            with self.subTest(supplied=supplied), self.assertRaisesRegex(ValueError, '^FIELD_CAPACITY_REQUIRES_ZONE_AND_ROUTER$'):
                verify_release(args)

    def test_dependency_evidence_requires_workload_capacity_before_opening_any_files(self):
        pins = (self.directory / 'unread-dependencies-approval.json', 'b' * 64)
        args = SimpleNamespace(mode='takeover', zone_fault=pins, router_consumption=pins, dependencies=pins)
        with self.assertRaisesRegex(ValueError, '^FIELD_DEPENDENCIES_REQUIRE_CAPACITY$'):
            verify_release(args)

    def test_archive_recovery_requires_zonal_and_router_evidence_before_opening_any_files(self):
        pins = (self.directory / 'unread-archive-approval.json', 'b' * 64)
        for supplied in ({}, {'zone_fault': pins}, {'router_consumption': pins}, {
                'mode': 'sample', 'zone_fault': pins, 'router_consumption': pins}):
            args = SimpleNamespace(**(dict(mode='takeover', archive_recovery=pins) | supplied))
            with self.subTest(supplied=supplied), self.assertRaisesRegex(ValueError, '^FIELD_ARCHIVE_REQUIRES_ZONE_AND_ROUTER$'):
                verify_release(args)

    def test_rejects_ebs_and_other_fault_evidence_for_the_same_ack(self):
        pins = (self.directory / 'unread-approval.json', 'e' * 64)
        for other in ('ec2_node_fault', 'process_fault', 'zone_fault'):
            args = SimpleNamespace(mode='takeover', ebs_volume_fault=pins, **{other: pins})
            with self.subTest(other=other), self.assertRaisesRegex(ValueError, '^FIELD_EC2_NODE_CONFLICTING_ACK$'):
                verify_release(args)


if __name__ == '__main__':
    unittest.main()
