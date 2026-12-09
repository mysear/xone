import copy
from contextlib import ExitStack, contextmanager
from hashlib import sha256
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest


BRIDGE = Path(__file__).resolve().parents[1] / 'source_refs_bridge.py'
CHAIN = 'solana:localnet'
GENESIS = '5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d'
SOURCE_IDS = ['primary', 'backup']
ASSIGNMENT = 7
EXPORTER_TOKEN = 'local-exporter-fixture-bearer'
UPSTREAM_PATH = f'/internal/chains/{CHAIN}/source-reclamation-refs'
FIRST_PROTECTED = 'EdqM52SpXCn5c1uozuvuH5o9Tcr41kYeCWz4Ymu6ngbt'
SECOND_PROTECTED = '5Ba2vn7EcuaYvrhJBtUPZu8BYGFwNKjJwG8xFYskpme4'
SHARED_PROTECTED = 'C6PwziMJmFumAZXBEwTPr3SxQe13KrT36SYdGddnLrZF'
FIRST_BANK = '7eopWJzvNCTxPwiwkRoa5VNrsahgh3W4yKRSz56dt3ou'
SECOND_BANK = 'ATHCtXZ2cTqgV4374QYHmmJ3kRk1JoXuH1dr95rSupTD'


def writer_watermark(slot, epoch, blockhash, parent):
    return {
        'reference': {
            'block': {
                'chain_key': CHAIN, 'number_or_slot': slot, 'hash': blockhash,
                'parent_hash': parent, 'timestamp_ms': 1780000000000 + slot,
            },
            'canonical_epoch': 1, 'journal_seq': slot, 'schema_version': 1,
            'adapter_set_hash': 'a' * 64, 'online_generation': epoch, 'scope_hash': 'b' * 64,
            'writer_epoch': epoch, 'owner_service': 'chain-parser-rust',
            'owner_assignment_version': ASSIGNMENT,
        },
        'source_id': 'primary',
    }


def make_pki(directory, client_name):
    directory.mkdir()

    def openssl(*args):
        subprocess.run(['openssl', *args], cwd=directory, check=True, capture_output=True, timeout=10)

    key_options = ('-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes')
    openssl('req', '-x509', *key_options, '-days', '1', '-subj', f'/CN={client_name}-ca',
            '-keyout', 'ca.key', '-out', 'ca.pem',
            '-addext', 'basicConstraints=critical,CA:TRUE',
            '-addext', 'keyUsage=critical,keyCertSign,cRLSign')
    for name, cn, usage, san in (
            ('server', 'localhost', 'serverAuth', 'subjectAltName=DNS:localhost\n'),
            ('client', client_name, 'clientAuth', '')):
        (directory / f'{name}.ext').write_text(
            'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n'
            f'extendedKeyUsage={usage}\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n' + san)
        openssl('req', *key_options, '-subj', f'/CN={cn}', '-keyout', f'{name}.key', '-out', f'{name}.csr')
        openssl('x509', '-req', '-in', f'{name}.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key',
                '-CAcreateserial', '-days', '1', '-extfile', f'{name}.ext', '-out', f'{name}.pem')


def private_text(path, content):
    path.touch(mode=0o600, exist_ok=False)
    path.write_text(content)


class Consumer:
    def __init__(self, directory, replica, protected, watermark):
        self.replica = replica
        self.directory = directory
        self.token = f'{replica}-local-independent-bearer'
        self.identity = sha256(replica.encode()).hexdigest()
        self.body = {
            'version': 1, 'chain_key': CHAIN, 'genesis_hash': GENESIS,
            'owner_service': 'chain-parser-rust', 'owner_assignment_version': ASSIGNMENT,
            'replica_id': self.replica, 'instance_id_sha256': self.identity,
            'native_source_ids': sorted(SOURCE_IDS), 'protected_blockhashes': protected,
            'writer_watermark': watermark,
        }
        self.lock = threading.Lock()
        self.requests = []
        self.status = 200
        self.pause = None

    def change_response(self, status=200, *, pause=None, **changes):
        with self.lock:
            self.body.update(changes)
            self.status = status
            self.pause = pause

    def request_snapshot(self):
        with self.lock:
            return list(self.requests)

    def settings(self, *, host='localhost', client=None, token_name='token'):
        client = client or self
        return {
            'host': host, 'port': self.port, 'replica_id': self.replica,
            'ca_file': f'{self.replica}/ca.pem',
            'cert_file': f'{client.replica}/client.pem', 'key_file': f'{client.replica}/client.key',
            'token_file': f'{self.replica}/{token_name}',
        }

    @contextmanager
    def serve(self):
        make_pki(self.directory, self.replica)
        private_text(self.directory / 'token', self.token + '\n')
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.minimum_version = ssl.TLSVersion.TLSv1_2
        tls.load_verify_locations(cafile=self.directory / 'ca.pem')
        tls.load_cert_chain(self.directory / 'server.pem', self.directory / 'server.key')
        tls.verify_mode = ssl.CERT_REQUIRED
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                peer = self.connection.getpeercert()
                common_name = next((value for row in peer.get('subject', [])
                                    for name, value in row if name == 'commonName'), None)
                authorized = (common_name == fixture.replica
                              and self.headers.get('Authorization') == f'Bearer {fixture.token}')
                with fixture.lock:
                    fixture.requests.append((self.path, authorized))
                    status, body, pause = fixture.status, copy.deepcopy(fixture.body), fixture.pause
                if self.path != UPSTREAM_PATH:
                    status, body = 404, {}
                elif not authorized:
                    status, body = 401, {}
                if pause is not None:
                    pause.wait(1)
                data = json.dumps(body).encode()
                try:
                    self.send_response(status)
                    self.send_header('Content-Type', 'application/json')
                    self.send_header('Content-Length', str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError, ssl.SSLError):
                    pass  # A deliberately slow fixture may outlive the consumer request.

        with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
            self.port = server.server_port
            server.socket = tls.wrap_socket(server.socket, server_side=True)
            thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': 0.02})
            thread.start()
            try:
                yield self
            finally:
                server.shutdown()
                thread.join()


def bridge_get(port, *, token=EXPORTER_TOKEN, route='/source-refs'):
    conn = HTTPConnection('127.0.0.1', port, timeout=2)
    try:
        conn.request('GET', route, headers={'Authorization': f'Bearer {token}'} if token else {})
        with conn.getresponse() as response:
            data = response.read()
            try:
                body = json.loads(data)
            except json.JSONDecodeError:
                body = None
            return response.status, body
    finally:
        conn.close()


@unittest.skipUnless(shutil.which('openssl'), 'OpenSSL required for real local TLS fixture')
class SourceRefsBridgeProcess(unittest.TestCase):
    def setUp(self):
        resources = ExitStack()
        self.addCleanup(resources.close)
        self.root = Path(resources.enter_context(tempfile.TemporaryDirectory()))
        self.policy = self.root / 'policy'
        self.policy.mkdir()
        self.before = writer_watermark(100, 2, FIRST_BANK, FIRST_PROTECTED)
        self.after = writer_watermark(101, 3, SECOND_BANK, FIRST_BANK)
        self.first_refs = [FIRST_PROTECTED, SHARED_PROTECTED, FIRST_BANK]
        self.second_refs = [SECOND_PROTECTED, SHARED_PROTECTED]
        self.first = resources.enter_context(Consumer(
            self.policy / 'replica-a', 'replica-a', self.first_refs, self.before).serve())
        self.second = resources.enter_context(Consumer(
            self.policy / 'replica-b', 'replica-b', self.second_refs, None).serve())

    @contextmanager
    def bridge(self, label, *, second_settings=None):
        directory = self.root / label
        directory.mkdir()
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as pending:
            pending.bind(('127.0.0.1', 0))
            port = pending.getsockname()[1]
        private_text(directory / 'token', EXPORTER_TOKEN + '\n')
        source = directory / 'source.json'
        source.write_text(json.dumps({
            'chain_key': CHAIN, 'genesis_hash': GENESIS, 'source_id': 'primary',
            'max_bytes': 1048576, 'shared_reclamation': True,
            'refs_endpoint': f'http://127.0.0.1:{port}/source-refs',
            'refs_token_file': str(directory / 'token'),
        }))
        policy = self.policy / f'{label}.json'
        policy.write_text(json.dumps({
            'version': 1, 'owner_assignment_version': ASSIGNMENT, 'native_source_ids': SOURCE_IDS,
            'consumers': [self.first.settings(), second_settings or self.second.settings()],
        }))
        process = subprocess.Popen(
            [sys.executable, str(BRIDGE), '--source-config', str(source), '--consumers', str(policy)],
            cwd=directory, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        try:
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    self.fail(f'bridge startup exited with {process.returncode}: {process.stderr.read(1500)}')
                try:
                    status, _ = bridge_get(port, token=None)
                except ConnectionRefusedError:
                    time.sleep(0.02)
                else:
                    self.assertEqual(status, 401)
                    break
            else:
                self.fail('bridge never opened its loopback listener')
            yield port
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=3)
            process.stderr.close()

    def assert_denied(self, status, body):
        self.assertEqual(status, 200, body)
        self.assertIs(body['gc_permitted'], False, body)
        self.assertEqual(body['shared_reclamation_version'], 1)
        self.assertEqual(body['committed_slot'], 0)
        self.assertEqual(body['protected_blockhashes'], [])

    def assert_authorized(self, port, slot, *, additional=(), settle=False):
        deadline = time.monotonic() + 2
        while True:
            status, body = bridge_get(port)
            if not settle or status != 200 or body['gc_permitted'] or time.monotonic() >= deadline:
                break
            time.sleep(0.025)
        self.assertEqual(status, 200, body)
        self.assertEqual(set(body), {'chain_key', 'protected_blockhashes', 'committed_slot',
                                     'gc_permitted', 'shared_reclamation_version'})
        self.assertEqual(body['chain_key'], CHAIN)
        self.assertIs(body['gc_permitted'], True)
        self.assertEqual(body['shared_reclamation_version'], 1)
        self.assertEqual(body['committed_slot'], slot)
        self.assertCountEqual(body['protected_blockhashes'], set(self.first_refs + self.second_refs) | set(additional))

    def test_joint_references_and_writer_handoff_through_real_mtls(self):
        with self.bridge('handoff') as port:
            self.assertEqual(self.first.request_snapshot(), [])
            self.assertEqual(self.second.request_snapshot(), [])
            self.assertEqual(bridge_get(port, token='bad-exporter-token')[0], 401)
            self.assertEqual(bridge_get(port, route='/source-refs/not-a-route')[0], 404)
            self.assertEqual(self.first.request_snapshot(), [])
            self.assertEqual(self.second.request_snapshot(), [])
            self.assert_authorized(port, 100)
            self.assertEqual(self.first.request_snapshot(), [(UPSTREAM_PATH, True)])
            self.assertEqual(self.second.request_snapshot(), [(UPSTREAM_PATH, True)])

            # An overlapping claim during promotion must never authorize a deletion.
            self.second.change_response(writer_watermark=self.after, protected_blockhashes=self.second_refs + [SECOND_BANK])
            self.assert_denied(*bridge_get(port))
            self.first.change_response(writer_watermark=None)
            self.assert_authorized(port, 101, additional=[SECOND_BANK])

            # The current writer must protect its own watermark even when its peer also has that Bank.
            self.first.change_response(protected_blockhashes=self.first_refs + [SECOND_BANK])
            self.second.change_response(protected_blockhashes=self.second_refs)
            self.assert_denied(*bridge_get(port))

            self.second.change_response(writer_watermark=None, protected_blockhashes=self.second_refs + [SECOND_BANK])
            self.assert_denied(*bridge_get(port))

    def test_unavailable_or_wrongly_identified_consumer_prevents_reclamation(self):
        with self.bridge('unavailable') as port:
            self.assert_authorized(port, 100)
            self.second.change_response(status=503)
            self.assert_denied(*bridge_get(port))
            pause = threading.Event()
            previous = len(self.second.request_snapshot())
            try:
                self.second.change_response(pause=pause)
                self.assert_denied(*bridge_get(port))
                self.assertEqual(self.second.request_snapshot()[previous:], [(UPSTREAM_PATH, True)])
            finally:
                pause.set()
            self.second.change_response()
            self.assert_authorized(port, 100, settle=True)
            self.second.change_response(instance_id_sha256=self.first.identity)
            self.assert_denied(*bridge_get(port))
            self.second.change_response(instance_id_sha256=self.second.identity, chain_key='solana:wrong')
            self.assert_denied(*bridge_get(port))
            self.second.change_response(chain_key=CHAIN)
            self.assert_authorized(port, 100)

    def test_bad_upstream_bearer_client_certificate_and_server_san_are_denied(self):
        private_text(self.second.directory / 'wrong-token', 'different-upstream-bearer\n')
        for label, settings, expected in (
                ('bad-upstream-bearer', self.second.settings(token_name='wrong-token'), [(UPSTREAM_PATH, False)]),
                ('bad-upstream-client-cert', self.second.settings(client=self.first), []),
                ('bad-upstream-server-san', self.second.settings(host='127.0.0.1'), [])):
            with self.subTest(label=label):
                previous = len(self.second.request_snapshot())
                with self.bridge(label, second_settings=settings) as port:
                    self.assert_denied(*bridge_get(port))
                self.assertEqual(self.second.request_snapshot()[previous:], expected)


if __name__ == '__main__':
    unittest.main()
