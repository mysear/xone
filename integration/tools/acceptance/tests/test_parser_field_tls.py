import argparse
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from parser_field_sampler import (ParserTLS, add_parser_tls_arguments,
                                  configured_sampler, parser_tls_from_args)


@contextmanager
def endpoint_fixture(root, client_mode, *, server_identity='server'):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, _format, *_args):
            pass

        def reply(self, body):
            requests.append((self.path, self.headers.get('Authorization'), bool(self.connection.getpeercert())))
            self.send_response(302 if self.path == '/redirect' else 200)
            if self.path == '/redirect':
                self.send_header('Location', self.server.redirect)
            if self.path == '/truncated':
                self.send_header('Transfer-Encoding', 'chunked')
                self.end_headers()
                self.wfile.write(b'a\r\nxyz')
                return
            self.end_headers()
            self.wfile.write(json.dumps(body).encode())

        def do_GET(self):
            self.reply({'owner': True})

        def do_POST(self):
            self.rfile.read(int(self.headers['Content-Length']))
            self.reply({'jsonrpc': '2.0', 'id': 1, 'result': '0x1'})

    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(root / f'{server_identity}.pem', root / f'{server_identity}.key')
    context.load_verify_locations(cafile=root / 'ca.pem')
    context.verify_mode = client_mode
    requests = []
    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        server.socket = context.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server, f'https://localhost:{server.server_port}', requests
        finally:
            server.shutdown()
            thread.join()


def fixture_policy(parser_url, witness_url, scope='LOCAL_CONTROLLED'):
    return {
        'scope': scope, 'chain_key': 'evm:1',
        'parser_url_sha256': sha256(parser_url.encode()).hexdigest(),
        'witness_url_sha256': sha256(witness_url.encode()).hexdigest(),
        'source_operators': {'owner_hosts': []},
    }


class ParserFieldTLS(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.root = Path(temp.name)

        def openssl(*args):
            subprocess.run(['openssl', *args], cwd=cls.root, check=True, stdout=subprocess.PIPE,
                           stderr=subprocess.PIPE, timeout=10)

        for name in ('ca', 'untrusted'):
            openssl('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1', '-subj', f'/CN={name}',
                    '-keyout', f'{name}.key', '-out', f'{name}.pem',
                    '-addext', 'basicConstraints=critical,CA:TRUE', '-addext', 'keyUsage=critical,keyCertSign,cRLSign')
        for name, common_name, extensions in (
                ('server', 'localhost', 'extendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost\n'),
                ('server-without-san', 'localhost', 'extendedKeyUsage=serverAuth\n'),
                ('client', 'fixture-client', 'extendedKeyUsage=clientAuth\n')):
            (cls.root / f'{name}.ext').write_text(extensions)
            openssl('req', '-newkey', 'rsa:2048', '-nodes', '-subj', f'/CN={common_name}',
                    '-keyout', f'{name}.key', '-out', f'{name}.csr')
            openssl('x509', '-req', '-in', f'{name}.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial',
                    '-days', '1', '-extfile', f'{name}.ext', '-out', f'{name}.pem')
        cls.profile = ParserTLS(cls.root / 'ca.pem', cls.root / 'client.pem', cls.root / 'client.key')
        cls.token = 'fixture-owner-bearer'
        cls.token_file = cls.root / 'token'
        cls.token_file.write_text(cls.token)

    def test_owner_credentials_stay_on_the_approved_tls_endpoint(self):
        # The fixture witness can verify the owner client identity if it is leaked.
        # The process-wide default trust is used only by the independent witness.
        with (endpoint_fixture(self.root, ssl.CERT_REQUIRED) as (owner, parser_url, owner_requests),
              endpoint_fixture(self.root, ssl.CERT_OPTIONAL) as (_, witness_url, witness_requests),
              patch.dict(os.environ, SSL_CERT_FILE=str(self.profile.ca_file),
                         https_proxy='http://127.0.0.1:1', http_proxy='http://127.0.0.1:1', no_proxy='')):
            owner.redirect = witness_url + '/unexpected'
            policy = fixture_policy(parser_url, witness_url)
            sampler = configured_sampler(policy, parser_url, witness_url, self.token_file, parser_tls=self.profile)
            record, value = sampler.owner_read('/internal/config', time.monotonic() + 2)
            self.assertEqual(record['status'], 200)
            expected_der = ssl.PEM_cert_to_DER_cert((self.root / 'server.pem').read_text(encoding='ascii'))
            self.assertEqual(record['tls_peer_sha256'], sha256(expected_der).hexdigest())
            self.assertEqual(record['tls_peer_ip'], '127.0.0.1')
            self.assertEqual(record['tls_peer_port'], owner.server_port)
            self.assertEqual(value, {'owner': True})
            self.assertEqual(owner_requests, [('/internal/config', 'Bearer ' + self.token, True)])
            record, _ = sampler.owner_read('/redirect', time.monotonic() + 2)
            self.assertEqual(record['status'], 302)
            self.assertEqual(witness_requests, [])
            record, value = sampler.owner_read('/truncated', time.monotonic() + 2)
            self.assertEqual((record['status'], record['failure'], record['body_base64'], value), (200, 'IO', None, {}))
            self.assertEqual(record['tls_peer_sha256'], sha256(expected_der).hexdigest())
            record, chain_id = sampler.rpc_read('eth_chainId', [], time.monotonic() + 2)
            self.assertEqual(record['status'], 200)
            self.assertTrue(all(key not in record for key in ('tls_peer_sha256', 'tls_peer_ip', 'tls_peer_port')))
            self.assertEqual(chain_id, '0x1')
            self.assertEqual(witness_requests, [('/', None, False)])

    def test_private_ca_and_hostname_fail_closed_without_trust_fallback(self):
        with (endpoint_fixture(self.root, ssl.CERT_REQUIRED) as (owner, parser_url, owner_requests),
              patch.dict(os.environ, SSL_CERT_FILE=str(self.profile.ca_file))):
            wrong_ca = ParserTLS(self.root / 'untrusted.pem', self.profile.cert_file, self.profile.key_file)
            for url, profile in ((parser_url, wrong_ca),
                                 (f'https://127.0.0.1:{owner.server_port}', self.profile),
                                 (parser_url, None)):
                witness_url = 'https://independent.test'
                sampler = configured_sampler(fixture_policy(url, witness_url), url, witness_url, self.token_file,
                                             parser_tls=profile)
                record, value = sampler.owner_read('/internal/config', time.monotonic() + 2)
                self.assertIsNone(record['status'])
                self.assertEqual(record['failure'], 'IO')
                self.assertEqual(value, {})
            self.assertEqual(owner_requests, [])

    def test_owner_socket_binding_precedes_every_http_request(self):
        witness = 'https://independent.test'
        with (endpoint_fixture(self.root, ssl.CERT_REQUIRED) as (owner, parser_url, requests),
              patch('parser_field_sampler.platform.system', return_value='Linux'),
              patch('parser_field_sampler.capture_accepted_socket') as observe):
            connected = {'socket_inode': 927}

            def before_bearer(pid, *, server_endpoint, client_endpoint):
                self.assertEqual(pid, 42)
                self.assertEqual(server_endpoint, ('127.0.0.1', owner.server_port))
                self.assertEqual(client_endpoint[0], '127.0.0.1')
                self.assertNotEqual(client_endpoint[1], owner.server_port)
                self.assertEqual(requests, [])
                if observe.call_count == 1:
                    raise ValueError('not owned by the selected process')
                return connected

            observe.side_effect = before_bearer
            sampler = configured_sampler(fixture_policy(parser_url, witness), parser_url, witness, self.token_file,
                                         parser_tls=self.profile, owner_pid=42)
            rejected, _ = sampler.owner_read('/internal/config', time.monotonic() + 2)
            self.assertEqual((rejected['status'], rejected['failure']), (None, 'IO'))
            self.assertNotIn('accepted_socket', rejected)
            accepted, _ = sampler.owner_read('/internal/config', time.monotonic() + 2)
            self.assertEqual(accepted['accepted_socket'], connected)
            self.assertGreaterEqual(accepted['socket_observed_unix_ns'], accepted['started_unix_ms'] * 1_000_000)
            self.assertEqual(requests, [('/internal/config', 'Bearer ' + self.token, True)])

    def test_parser_certificate_must_prove_the_host_in_san(self):
        with endpoint_fixture(self.root, ssl.CERT_REQUIRED, server_identity='server-without-san') as (_, parser_url, calls):
            witness_url = 'https://independent.test'
            sampler = configured_sampler(fixture_policy(parser_url, witness_url), parser_url, witness_url,
                                         self.token_file, parser_tls=self.profile)
            record, value = sampler.owner_read('/internal/config', time.monotonic() + 2)
            self.assertIsNone(record['status'])
            self.assertEqual(record['failure'], 'IO')
            self.assertEqual(value, {})
            self.assertEqual(calls, [])

    def test_preflight_groups_files_and_rejects_plaintext(self):
        command = argparse.ArgumentParser()
        for prefix in ('parser', 'old-parser', 'new-parser'):
            add_parser_tls_arguments(command, prefix)
        available = ['--old-parser-tls-ca-file', str(self.profile.ca_file), '--old-parser-tls-cert-file',
                     str(self.profile.cert_file), '--old-parser-tls-key-file', str(self.profile.key_file)]
        options = command.parse_args(available)
        self.assertIsNone(parser_tls_from_args(options, 'new-parser'))
        self.assertIsNone(parser_tls_from_args(SimpleNamespace()))
        self.assertEqual(parser_tls_from_args(options, 'old-parser'), self.profile)
        with self.assertRaisesRegex(ValueError, 'requires CA, certificate and key files together'):
            parser_tls_from_args(command.parse_args(['--parser-tls-ca-file', str(self.profile.ca_file)]))
        for profile in (ParserTLS(self.root / 'secret-missing-ca.pem', self.profile.cert_file, self.profile.key_file),
                        ParserTLS(self.profile.ca_file, self.profile.cert_file, self.root / 'server.key')):
            with self.assertRaisesRegex(ValueError, '^invalid Parser TLS credentials$') as error:
                profile.context()
            self.assertTrue(error.exception.__suppress_context__)
        witness_url = 'https://independent.test'
        insecure_url = 'http://127.0.0.1:8011'
        for scope, profile in (('LOCAL_CONTROLLED', self.profile), ('FIELD', None)):
            with self.assertRaisesRegex(ValueError, 'require HTTPS'):
                configured_sampler(fixture_policy(insecure_url, witness_url, scope), insecure_url, witness_url,
                                   None, parser_tls=profile)
        # Existing deployments with a separately controlled HTTPS termination
        # can still collect FIELD evidence without an owner certificate profile.
        https_owner = 'https://parser.test'
        self.assertIsNotNone(configured_sampler(fixture_policy(https_owner, witness_url, 'FIELD'),
                                                https_owner, witness_url, None))
