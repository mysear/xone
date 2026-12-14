"""Deployed Solana reads are pinned mTLS requests to an already-running owner."""

import base64
from contextlib import contextmanager
import copy
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch
from urllib.parse import quote

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from parser_field_sampler import ParserTLS
from parser_runtime_receipt import SCOPE as RUNTIME_SCOPE
from parser_solana_deployed import DeployedOwnerReader, PLAN_SCOPE, projected_config, verify_attachment
from parser_stage1_solana_retained_pair import OBSERVATION_SCOPE, SCOPE as KAFKA_PAIR_SCOPE, validate_pair_observation
import r01_public_catalog_solana_bank as bank
from test_parser_build_manifest import manifest
import test_r01_public_catalog_solana_bank as fixtures


CHAIN = 'solana:localnet'
TOKEN = 'controlled-deployed-owner-token'
CONFIG = {'release': 'fixture-r88', 'public_hash': 'a' * 64, 'economic_hash': 'b' * 64}
CONFIG_ROUTE = '/internal/config'
CHAIN_ROUTE = f'/internal/chains/{quote(CHAIN, safe="")}'
PAIR_ROUTE = f'{CHAIN_ROUTE}/native-bank-pair'
HANDOFF_ROUTE = f'{CHAIN_ROUTE}/scope-handoff?after=17'


def encode(document):
    return json.dumps(document, separators=(',', ':')).encode()


def write_json(path, document):
    raw = encode(document)
    path.write_bytes(raw)
    return sha256(raw).hexdigest()


def publication_fixture(directory):
    fixture = fixtures.NativeArchiveWitnessTests('test_configured_failover_bank_replays_with_its_pinned_endpoint')
    _, _, reports, saved = fixture.parser_source_capture(directory, 'primary')
    observations = saved['published_banks']
    records = []
    for sequence, row, report in zip((5, 6), observations, reports, strict=True):
        reference = row['snapshot_ref']
        reference['journal_seq'] = sequence
        pools = report['bank_evidence']['selected']['pools']
        record_id = f'{CHAIN}/{reference["online_generation"]}/{sequence}'
        records.append(dict(reference=reference, kind='ONLINE_BASELINE_COMMIT', record_id=record_id,
                            pools=pools, payload_hash=bank.canonical_json_digest(pools)))
    return reports, dict(observations=observations, journal=records)


@contextmanager
def deployed_endpoint(root):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            peer = sha256(self.connection.getpeercert(binary_form=True)).hexdigest()
            self.server.requests.append((self.path, self.headers.get('Authorization'), peer))
            status, body, headers = self.server.responses.get(self.path, (404, b'', {}))
            if self.headers.get('Authorization') != f'Bearer {TOKEN}':
                status, body, headers = 401, b'', {}
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            for name, value in headers.items():
                self.send_header(name, value)
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError, ssl.SSLError):
                pass

    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(root / 'server.pem', root / 'server.key')
    context.load_verify_locations(cafile=root / 'ca.pem')
    context.verify_mode = ssl.CERT_REQUIRED
    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        server.socket = context.wrap_socket(server.socket, server_side=True)
        server.requests = []
        server.responses = {CONFIG_ROUTE: (200, encode(CONFIG), {})}
        thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': 0.02})
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


@unittest.skipUnless(shutil.which('openssl'), 'OpenSSL required for real mTLS')
class DeployedOwnerReaderTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.root = Path(temp.name)

        def openssl(*args):
            subprocess.run(['openssl', *args], cwd=cls.root, capture_output=True, timeout=10, check=True)

        key_options = ('-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes')
        openssl('req', '-x509', *key_options, '-days', '1', '-subj', '/CN=Deployed local fixture CA',
                '-keyout', 'ca.key', '-out', 'ca.pem',
                '-addext', 'basicConstraints=critical,CA:TRUE',
                '-addext', 'keyUsage=critical,keyCertSign,cRLSign')
        for name, common_name, extensions in (
                ('server', 'localhost', 'extendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost\n'),
                ('client', 'read-only-owner-client', 'extendedKeyUsage=clientAuth\n')):
            (cls.root / f'{name}.ext').write_text(extensions)
            openssl('req', *key_options, '-subj', f'/CN={common_name}', '-keyout', f'{name}.key', '-out', f'{name}.csr')
            openssl('x509', '-req', '-in', f'{name}.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial',
                    '-days', '1', '-extfile', f'{name}.ext', '-out', f'{name}.pem')
        cls.tls = ParserTLS(cls.root / 'ca.pem', cls.root / 'client.pem', cls.root / 'client.key')
        cls.server_sha = sha256(ssl.PEM_cert_to_DER_cert((cls.root / 'server.pem').read_text())).hexdigest()
        cls.client_sha = sha256(ssl.PEM_cert_to_DER_cert((cls.root / 'client.pem').read_text())).hexdigest()

    def reader(self, server, *, observe_socket=None, **overrides):
        peer = dict(tls_peer_sha256=self.server_sha, tls_peer_ip='127.0.0.1', tls_peer_port=server.server_port)
        peer.update(overrides)
        if observe_socket is None:
            def observe_socket(*, server_endpoint, client_endpoint):
                self.assertEqual(server_endpoint, ('127.0.0.1', server.server_port))
                self.assertEqual(client_endpoint[0], '127.0.0.1')
                return dict(server_port=server_endpoint[1], client_port=client_endpoint[1])
        return DeployedOwnerReader(f'https://localhost:{server.server_port}', TOKEN, self.tls, peer, observe_socket), peer

    def assert_wire(self, wire, path, body, peer):
        self.assertEqual(wire['status'], 200)
        self.assertEqual(wire['request'], path)
        self.assertEqual(base64.b64decode(wire['body_base64'], validate=True), body)
        self.assertGreater(wire['started_unix_ns'], 0)
        self.assertLessEqual(wire['started_unix_ns'], wire['socket_observed_unix_ns'])
        self.assertLessEqual(wire['socket_observed_unix_ns'], wire['finished_unix_ns'])
        self.assertEqual(wire['accepted_socket']['server_port'], peer['tls_peer_port'])
        for key, value in peer.items():
            self.assertEqual(wire[key], value)
        self.assertNotIn(TOKEN, json.dumps(wire))

    def test_real_mtls_records_configuration_bracket_and_last_publication(self):
        with deployed_endpoint(self.root) as server:
            reader, peer = self.reader(server)
            self.assertEqual(reader.sample_config('opening'), CONFIG)
            first = encode({'considered': 7})
            last = b'{"considered": 8}\n'
            server.responses[PAIR_ROUTE] = 200, first, {}
            self.assertEqual(reader(PAIR_ROUTE, 1, 4096), (200, first))
            self.assert_wire(reader.publication, PAIR_ROUTE, first, peer)
            server.responses[HANDOFF_ROUTE] = 200, last, {}
            self.assertEqual(reader(HANDOFF_ROUTE, 1, 4096), (200, last))
            self.assertEqual(reader.sample_config('closing'), CONFIG)
            self.assert_wire(reader.opening, CONFIG_ROUTE, encode(CONFIG), peer)
            self.assert_wire(reader.publication, HANDOFF_ROUTE, last, peer)
            self.assert_wire(reader.closing, CONFIG_ROUTE, encode(CONFIG), peer)
            self.assertLessEqual(reader.opening['finished_unix_ns'], reader.publication['started_unix_ns'])
            self.assertLessEqual(reader.publication['finished_unix_ns'], reader.closing['started_unix_ns'])
            self.assertEqual(server.requests, [(path, f'Bearer {TOKEN}', self.client_sha)
                                               for path in (CONFIG_ROUTE, PAIR_ROUTE, HANDOFF_ROUTE, CONFIG_ROUTE)])

    def test_wrong_tls_peer_and_non_origin_paths_refuse_without_sending_bearer(self):
        with deployed_endpoint(self.root) as server:
            for change in ({'tls_peer_sha256': '0' * 64}, {'tls_peer_ip': '127.0.0.2'},
                           {'tls_peer_port': server.server_port % 65535 + 1}):
                with self.subTest(peer=change), self.assertRaises(ValueError):
                    reader, _ = self.reader(server, **change)
                    reader.sample_config('opening')
            reader, _ = self.reader(server)
            for route in (f'https://localhost:{server.server_port}{CONFIG_ROUTE}', '//localhost/internal/config',
                          'internal/config', f'{CONFIG_ROUTE}#not-sent'):
                with self.subTest(route=route), self.assertRaises(ValueError):
                    reader(route, 1, 4096)
            self.assertEqual(server.requests, [])

    def test_redirects_and_large_responses_refuse(self):
        with deployed_endpoint(self.root) as server, deployed_endpoint(self.root) as destination:
            reader, _ = self.reader(server)
            redirect = f'https://localhost:{destination.server_port}{CONFIG_ROUTE}'
            server.responses[CONFIG_ROUTE] = 302, b'{}', {'Location': redirect}
            with self.assertRaises(ValueError):
                reader.sample_config('opening')
            self.assertEqual(destination.requests, [])
            server.responses[PAIR_ROUTE] = 200, b'x' * 1024, {}
            with self.assertRaises(ValueError):
                reader(PAIR_ROUTE, 1, 64)
            self.assertEqual([path for path, _, _ in server.requests], [CONFIG_ROUTE, PAIR_ROUTE])

    def test_wrong_process_refuses_after_tls_before_sending_bearer(self):
        with deployed_endpoint(self.root) as server:
            def wrong_process(*, server_endpoint, client_endpoint):
                self.assertEqual(server_endpoint[1], server.server_port)
                self.assertGreater(client_endpoint[1], 0)
                raise ValueError('process does not hold the accepted TCP socket')

            reader, _ = self.reader(server, observe_socket=wrong_process)
            with self.assertRaisesRegex(ValueError, 'does not hold the accepted TCP socket'):
                reader.sample_config('opening')
            self.assertEqual(server.requests, [])


class DeployedSolanaArchiveTests(unittest.TestCase):
    def temporary_archive(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        return Path(temp.name)

    def test_stale_predecessor_is_skipped_before_exact_cross_segment_pair(self):
        archives = self.temporary_archive()
        reports, fresh = publication_fixture(archives)
        records = fresh['journal']
        locator = []
        for row, report in zip(fresh['observations'], reports, strict=True):
            block = row['snapshot_ref']['block']
            segment = archives / report['commit_id']
            segment.mkdir()
            (segment / 'OWNER_SEGMENT.json').write_bytes(encode(dict(
                version=1, checksum=report['checksum'], commit=dict(chain=CHAIN, commit_id=segment.name,
                    bank=dict(slot=block['number_or_slot']), blockhash=block['hash']))))
            locator.extend((segment.name, report['checksum'], str(block['number_or_slot']), block['hash']))
        # A terminal sequence above the floor cannot qualify its stale predecessor.
        stale = copy.deepcopy(fresh)
        for sequence, row, record in zip((3, 4), stale['observations'], stale['journal'], strict=True):
            row['snapshot_ref']['journal_seq'] = sequence
            record['reference'] = row['snapshot_ref']
            record['record_id'] = f'{CHAIN}/{row["snapshot_ref"]["online_generation"]}/{sequence}'
        sealed_route = f'{CHAIN_ROUTE}/history-native-bank-pair/' + '/'.join(locator)
        calls = []

        def owner(path, timeout, limit):
            calls.append(path)
            self.assertGreater(timeout, 0)
            self.assertGreater(limit, 0)
            if calls == [PAIR_ROUTE]:
                return 200, encode(stale)
            if calls == [PAIR_ROUTE, PAIR_ROUTE]:
                return 200, encode(fresh)
            self.assertEqual(calls, [PAIR_ROUTE, PAIR_ROUTE, sealed_route])
            return 200, encode(reports)

        with (patch.object(bank, 'capture_process', side_effect=AssertionError('attach cannot start the owner')),
              patch('r01_public_catalog_solana_process.read_http', side_effect=AssertionError('no baseline fallback'))):
            sealed, observed, journal = bank.capture_deployed_parser_banks(
                CHAIN, archives, 2, read_owner=owner, expected_scope=[records[0]['pools'][0]['pool_id']], after_sequence=3)
        self.assertEqual([row.slot for row in sealed], [42, 44])
        self.assertEqual([row['snapshot_ref']['journal_seq'] for row in observed], [5, 6])
        self.assertEqual([row['observation_method'] for row in observed], ['committed_native_bank_pair'] * 2)
        self.assertEqual(journal, records)
        self.assertEqual(calls, [PAIR_ROUTE, PAIR_ROUTE, sealed_route])

    def test_missing_native_publication_route_has_no_legacy_fallback(self):
        archives = self.temporary_archive()
        for expected_handoff, request in ((None, PAIR_ROUTE), ({'before': [], 'after': []}, HANDOFF_ROUTE)):
            with self.subTest(request=request):
                calls = []

                def owner(path, _timeout, _limit):
                    calls.append(path)
                    self.assertEqual(path, request)
                    return 404, b''

                with (patch.object(bank, 'capture_process', side_effect=AssertionError('attach cannot start the owner')),
                      patch('r01_public_catalog_solana_process.read_http', side_effect=AssertionError('no baseline fallback')),
                      self.assertRaisesRegex(ValueError, 'native-capture-owner-kafka-publication-route')):
                    bank.capture_deployed_parser_banks(CHAIN, archives, 2, read_owner=owner,
                                                       expected_handoff=expected_handoff, after_sequence=17)
                self.assertEqual(calls, [request])

    def test_pinned_pair_refuses_a_response_with_the_right_sequence_but_wrong_bank(self):
        archives = self.temporary_archive()
        _, pair = publication_fixture(archives)
        expected = copy.deepcopy(pair['observations'][-1]['snapshot_ref'])
        expected['block']['hash'] = pair['observations'][0]['snapshot_ref']['block']['hash']
        calls = []

        def owner(path, _timeout, _limit):
            calls.append(path)
            return 200, encode(pair)

        with self.assertRaisesRegex(ValueError, 'native-capture-bank-pair-end'):
            bank.capture_deployed_parser_banks(
                CHAIN, archives, 1, read_owner=owner, expected_end=expected, after_sequence=4)
        self.assertEqual(calls, [f'{PAIR_ROUTE}?ending={expected["journal_seq"]}'])


class DeployedSolanaAttachmentTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        _, self.publication = publication_fixture(self.directory)
        self.records = self.publication['journal']
        self.scope = [row['pool_id'] for row in self.records[0]['pools']]
        self.observations = [dict(row, observation_method='committed_native_bank_pair')
                             for row in self.publication['observations']]
        candidate = manifest()
        candidate['build']['rust_profile'] = 'release'
        candidate_pin = write_json(self.directory / 'candidate-manifest.json', candidate)
        self.build = dict(manifest_sha256=candidate_pin, source_commit=candidate['source']['commit'],
                          rust_parser_sha256=candidate['artifacts']['rust-parser']['sha256'],
                          rust_source_evidence_sha256=candidate['artifacts']['rust-source-evidence']['sha256'])
        catalog = dict(version=1, chain_key=CHAIN, genesis_hash='localnet', pools=[{'id': pool} for pool in self.scope])
        catalog_pin = write_json(self.directory / 'catalog.json', catalog)
        peer = dict(tls_peer_sha256='c' * 64, tls_peer_ip='192.0.2.15', tls_peer_port=8443)
        self.plan = dict(version=1, scope=PLAN_SCOPE, manifest_sha256=candidate_pin, chain_key=CHAIN,
                         genesis_hash=catalog['genesis_hash'], owner_assignment_version=1,
                         owner_origin='https://owner.fixture.test:8443', listener_address='0.0.0.0', peer=peer,
                         owner_public_hash=CONFIG['public_hash'], topic_sha256='d' * 64, topic_id='e' * 32,
                         catalog_sha256=catalog_pin, source=dict(endpoint='https://source.fixture.test:10000',
                             source_id='primary', require_native_receipt_details_witness=True),
                         owner_rpc_origins=['https://owner-rpc.fixture.test:8899'],
                         witness_origin='https://witness.fixture.test:8899', witness_sha256='f' * 64, after_sequence=4)
        self.owner = projected_config(self.directory, self.plan, catalog)
        role = 'rust-parser'
        identity = {key: candidate['artifacts'][role][key] for key in ('size_bytes', 'sha256')}
        before = dict(version=1, scope=RUNTIME_SCOPE, manifest_sha256=candidate_pin,
                      source_commit=candidate['source']['commit'], role=role, executable=identity,
                      machine=candidate['build']['platform']['machine'],
                      process=dict(pid=27, boot_id='01234567-89ab-cdef-0123-456789abcdef', start_ticks=100,
                                   network_namespace=42, pid_namespace=7, namespace_pid=27, socket_inode=17),
                      listener=dict(address=self.plan['listener_address'], port=peer['tls_peer_port']),
                      observation_unix_ns=[100, 110])
        after = dict(copy.deepcopy(before), observation_unix_ns=[320, 330])
        identity = {key: value for key, value in before['process'].items() if key != 'socket_inode'}

        def wire(path, payload, started, finished):
            socket = dict(process=copy.deepcopy(identity), socket_inode=started,
                          local=dict(address=peer['tls_peer_ip'], port=peer['tls_peer_port']),
                          remote=dict(address='192.0.2.16', port=20000 + started))
            return dict(peer, request=path, status=200, started_unix_ns=started, finished_unix_ns=finished,
                        socket_observed_unix_ns=started + 1, accepted_socket=socket,
                        body_base64=base64.b64encode(encode(payload)).decode('ascii'))

        self.attachment = dict(version=2, before=before, after=after,
                               opening=wire(CONFIG_ROUTE, CONFIG, 120, 130),
                               publication=wire(PAIR_ROUTE, self.publication, 200, 210),
                               closing=wire(CONFIG_ROUTE, CONFIG, 300, 310))

    def verify(self, *, attachment=None, plan=None, owner=None, build=None):
        plan_pin = write_json(self.directory / 'deployment-plan.json', self.plan if plan is None else plan)
        document = dict(self.attachment if attachment is None else attachment, plan_sha256=plan_pin)
        pin = write_json(self.directory / 'owner-attachment.json', document)
        capture = dict(chain=CHAIN, publication_witness_sha256=self.plan['witness_sha256'], deployed_owner={'sha256': pin})
        return verify_attachment(self.directory, capture, self.owner if owner is None else owner,
                                 self.build if build is None else build, self.observations, self.records, self.scope, None)

    def test_candidate_bracket_and_kafka_physical_topic_join(self):
        verified = self.verify()
        self.assertEqual(verified, dict(approval_sha256=sha256(encode(self.plan)).hexdigest(),
                                        topic_sha256=self.plan['topic_sha256'], topic_id=self.plan['topic_id'],
                                        socket_bound=True))
        capture_pin = '1' * 64
        refs = [row['snapshot_ref'] for row in self.observations]
        window = dict(owner_kafka_topic_sha256=verified['topic_sha256'], owner_kafka_topic_id=verified['topic_id'],
                      independent_capture_manifest_sha256=capture_pin, capture_manifest_sha256=capture_pin,
                      owner_kafka_publications_verified=True, owner_journal_transport='kafka', snapshot_refs=refs)
        approval = dict(version=1, scope=KAFKA_PAIR_SCOPE, topic_id=verified['topic_id'], capture_manifest_sha256=capture_pin,
                        observation={}, first_unit={}, second_unit={})
        units = [dict(begin_offset=i * 3, next_offset=(i + 1) * 3, reference=ref, unit_kind='ONLINE_BASELINE_COMMIT',
                      unit_sha256=str(i + 2) * 64, producer_epoch=0, producer_id=7) for i, ref in enumerate(refs)]
        receipt = dict(version=1, scope=OBSERVATION_SCOPE, topic_id=verified['topic_id'], topic_sha256=verified['topic_sha256'],
                       partition=0, observation_unix_ms=[100, 110], units=units)
        self.assertEqual(validate_pair_observation(approval, receipt, window), units)
        other_topic = '8' * 32
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_KAFKA_PAIR_TOPIC'):
            validate_pair_observation(approval, dict(receipt, topic_id=other_topic), window)
        with self.assertRaisesRegex(ValueError, 'STAGE1_SOLANA_KAFKA_PAIR_APPROVAL'):
            validate_pair_observation(dict(approval, topic_id=other_topic), dict(receipt, topic_id=other_topic), window)

    def test_rejects_reapproved_tls_socket_or_window_tampering(self):
        for section, field, value, code in (
                ('publication', 'tls_peer_sha256', '9' * 64, 'native-deployed-wire'),
                ('publication', 'started_unix_ns', 129, 'native-deployed-wire'),
                ('closing', 'finished_unix_ns', 321, 'native-deployed-wire'),
                ('after', 'process', dict(self.attachment['after']['process'], socket_inode=18),
                 'FIELD_RELEASE_RUNTIME_CHANGED')):
            with self.subTest(section=section, field=field), self.assertRaisesRegex(ValueError, code):
                changed = copy.deepcopy(self.attachment)
                changed[section][field] = value
                self.verify(attachment=changed)

    def test_requires_each_recorded_tls_socket_to_belong_to_the_bracketed_pid(self):
        for section in ('opening', 'publication', 'closing'):
            with self.subTest(section=section):
                changed = copy.deepcopy(self.attachment)
                socket = changed[section]['accepted_socket']
                socket['process']['network_namespace'] += 1
                with self.assertRaisesRegex(ValueError, 'accepted TCP socket process mismatch'):
                    self.verify(attachment=changed)
        changed = copy.deepcopy(self.attachment)
        changed['publication']['accepted_socket']['local']['address'] = '192.0.2.17'
        with self.assertRaisesRegex(ValueError, 'accepted TCP socket endpoint mismatch'):
            self.verify(attachment=changed)
        changed = copy.deepcopy(self.attachment)
        changed['publication']['socket_observed_unix_ns'] = 211
        with self.assertRaisesRegex(ValueError, 'native-deployed-socket-time'):
            self.verify(attachment=changed)

    def test_legacy_attachment_replays_without_a_socket_binding(self):
        legacy = copy.deepcopy(self.attachment)
        legacy['version'] = 1
        for key in ('opening', 'publication', 'closing'):
            legacy[key].pop('accepted_socket')
            legacy[key].pop('socket_observed_unix_ns')
        self.assertFalse(self.verify(attachment=legacy)['socket_bound'])

    def test_rejects_different_candidate_or_config_projection(self):
        with self.assertRaisesRegex(ValueError, 'native-deployed-build-binding'):
            self.verify(build=dict(self.build, rust_parser_sha256='1' * 64))
        owner = copy.deepcopy(self.owner)
        owner['yellowstone'][CHAIN]['source_id'] = 'different-source'
        with self.assertRaisesRegex(ValueError, 'native-deployed-config-projection'):
            self.verify(owner=owner)
        owner = copy.deepcopy(self.owner)
        owner['api']['auth_token'] = TOKEN
        with self.assertRaisesRegex(ValueError, 'native-deployed-config-projection'):
            self.verify(owner=owner)
        with self.assertRaisesRegex(ValueError, 'native-deployed-plan'):
            self.verify(plan=dict(self.plan, topic_id='0' * 32))

    def test_rejects_publications_from_a_different_assignment(self):
        plan = dict(self.plan, owner_assignment_version=2)
        catalog = json.loads((self.directory / 'catalog.json').read_bytes())
        owner = projected_config(self.directory, plan, catalog)
        with self.assertRaisesRegex(ValueError, 'native-deployed-publication-assignment'):
            self.verify(plan=plan, owner=owner)

    def test_pinned_pair_binds_the_same_reference_in_the_plan_request_and_journal(self):
        first, end = (row['snapshot_ref'] for row in self.observations)
        first['block'].update(hash=bank.b58encode(b'a' * 32), parent_hash=bank.b58encode(b'b' * 32))
        end['block'].update(hash=bank.b58encode(b'c' * 32), parent_hash=first['block']['hash'])
        for row in self.observations:
            block = row['snapshot_ref']['block']
            row['owner_source']['finalized_witness'].update(
                blockhash=block['hash'], previous_blockhash=block['parent_hash'])
        plan = dict(self.plan, bank_pair_end=end)
        attachment = copy.deepcopy(self.attachment)
        attachment['publication']['request'] = f'{PAIR_ROUTE}?ending={end["journal_seq"]}'
        attachment['publication']['body_base64'] = base64.b64encode(encode(self.publication)).decode('ascii')
        self.assertTrue(self.verify(plan=plan, attachment=attachment)['socket_bound'])
        with self.assertRaisesRegex(ValueError, 'native-deployed-wire'):
            self.verify(plan=plan)
        other = dict(end, online_generation=end['online_generation'] + 1)
        with self.assertRaisesRegex(ValueError, 'native-deployed-bank-pair-end'):
            self.verify(plan=dict(plan, bank_pair_end=other), attachment=attachment)
        with self.assertRaisesRegex(ValueError, 'native-deployed-bank-pair-end'):
            self.verify(plan=dict(plan, after_sequence=end['journal_seq'] - 1), attachment=attachment)


if __name__ == '__main__':
    unittest.main()
