from email.message import Message
from hashlib import sha256
from io import BytesIO
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import parser_field_evm_body_capture as collector


URL = 'https://parser.example:8443/'
PIN = 'a' * 64
BODY = b'{ "verbatim": true }\n'
PEER = dict(tls_peer_ip='192.0.2.10', tls_peer_port=8443, tls_peer_sha256='c' * 64)


class Response(BytesIO):
    def __init__(self, body, status=200, headers=()):
        super().__init__(body)
        self.status = status
        self.headers = Message()
        for key, value in headers:
            self.headers[key] = value


class EVMBodyCollectorTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.token = self.root / 'token'
        self.token.write_text('fixture-token')
        self.output = self.root / 'output'
        self.context = Mock()
        self.tls = SimpleNamespace(context=Mock(return_value=self.context))

    def args(self, **overrides):
        return dict(dict(parser_url=URL, parser_url_sha256=sha256(URL.encode()).hexdigest(),
                         chain_key='evm:137', sequence=5, unit_sha256=PIN, parser_token_file=self.token,
                         parser_tls=self.tls, output_directory=self.output), **overrides)

    def make_connection(self, response):
        connection = Mock()
        connection.getresponse.return_value = response
        direct = self.enterContext(patch.object(collector, 'HTTPSConnection', return_value=connection))
        peer = self.enterContext(patch.object(collector, 'owner_tls_peer', return_value=PEER))
        return connection, direct, peer

    def test_retains_literal_response_and_same_verified_socket(self):
        connection, direct, peer = self.make_connection(Response(BODY, headers=[
            ('Content-Length', str(len(BODY))),
        ]))
        wire = collector.capture(**self.args())
        self.assertEqual((self.output / 'receipt.json').read_bytes(), BODY)
        self.assertEqual(json.loads((self.output / 'wire.json').read_text()), wire)
        self.assertEqual(set(wire), {
            'request', 'started_unix_ms', 'unix_ms', 'status', 'tls_peer_sha256', 'tls_peer_ip',
            'tls_peer_port', 'body_sha256', 'body_bytes',
        })
        self.assertEqual(wire['body_sha256'], sha256(BODY).hexdigest())
        self.assertEqual(wire['body_bytes'], len(BODY))
        self.assertLessEqual(wire['started_unix_ms'], wire['unix_ms'])
        self.assertEqual({key: wire[key] for key in PEER}, PEER)
        peer.assert_called_once_with(connection.sock)
        self.assertEqual(direct.call_args.args, ('parser.example', 8443))
        self.assertIs(direct.call_args.kwargs['context'], self.context)
        path = '/internal/chains/evm:137/committed-body-source/' + PIN + '?sequence=5'
        self.assertEqual(wire['request'], {'path': path})
        self.assertEqual(connection.request.call_args.args, ('GET', path))
        self.assertEqual(connection.request.call_args.kwargs['headers']['Authorization'], 'Bearer fixture-token')
        with self.assertRaisesRegex(ValueError, 'FIELD_EVM_BODY_CAPTURE_EXISTS'):
            collector.capture(**self.args())
        connection.request.assert_called_once()
        self.assertEqual((self.output / 'receipt.json').read_bytes(), BODY)

    def test_rejects_non_https_or_wrong_origin_before_opening_connection(self):
        with patch.object(collector, 'HTTPSConnection') as constructor:
            with self.assertRaisesRegex(ValueError, 'FIELD_EVM_BODY_CAPTURE_MTLS_REQUIRED'):
                collector.capture(**self.args(parser_url='http://127.0.0.1:8443'))
            with self.assertRaisesRegex(ValueError, 'approved URL digest'):
                collector.capture(**self.args(parser_url_sha256=PIN))
            constructor.assert_not_called()
        self.assertFalse(self.output.exists())

    def test_binds_exact_tls_socket_to_owner_before_sending_bearer(self):
        connection, _, peer = self.make_connection(Response(BODY))
        server, client = ('192.0.2.10', 8443), ('192.0.2.11', 12345)
        connection.sock.getpeername.return_value = server
        connection.sock.getsockname.return_value = client
        accepted = dict(process={'pid': 42}, socket_inode=61, local={'port': 8443}, remote={'port': 12345})

        def observe(pid, *, server_endpoint, client_endpoint):
            self.assertEqual((pid, server_endpoint, client_endpoint), (42, server, client))
            peer.assert_called_once_with(connection.sock)
            connection.request.assert_not_called()
            return accepted

        with patch.object(collector, 'capture_accepted_socket', side_effect=observe) as proof:
            wire = collector.capture(**self.args(owner_pid=42))
        proof.assert_called_once()
        connection.request.assert_called_once()
        self.assertEqual(wire['accepted_socket'], accepted)
        self.assertGreaterEqual(wire['socket_observed_unix_ns'], wire['started_unix_ms'] * 1_000_000)
        self.assertLess(wire['socket_observed_unix_ns'], (wire['unix_ms'] + 1) * 1_000_000)
        self.assertEqual(json.loads((self.output / 'wire.json').read_bytes()), wire)

    def test_failed_accepted_socket_proof_sends_no_http_and_publishes_nothing(self):
        connection, _, _ = self.make_connection(Response(BODY))
        with patch.object(collector, 'capture_accepted_socket', side_effect=OSError('fixture private data')):
            with self.assertRaisesRegex(ValueError, '^FIELD_EVM_BODY_CAPTURE_ACCEPTED_SOCKET$'):
                collector.capture(**self.args(owner_pid=42))
        connection.request.assert_not_called()
        connection.close.assert_called_once()
        self.assertEqual(list(self.root.iterdir()), [self.token])

    def test_redirect_and_short_response_leave_no_output(self):
        connection, constructor, _ = self.make_connection(Response(BODY, status=302, headers=[
            ('Location', 'https://redirect.example/credentials'),
        ]))
        with self.assertRaisesRegex(ValueError, 'FIELD_EVM_BODY_CAPTURE_HTTP_STATUS'):
            collector.capture(**self.args())
        constructor.assert_called_once()
        self.assertEqual(list(self.root.iterdir()), [self.token])
        connection.getresponse.return_value = Response(BODY, headers=[('Content-Length', str(len(BODY) + 1))])
        with self.assertRaisesRegex(ValueError, 'FIELD_EVM_BODY_CAPTURE_INCOMPLETE'):
            collector.capture(**self.args())
        self.assertEqual(list(self.root.iterdir()), [self.token])

    def test_bounded_body_without_content_length(self):
        self.make_connection(Response(BODY))
        with patch.object(collector, 'MAX_RECEIPT_BYTES', len(BODY) - 1):
            with self.assertRaisesRegex(ValueError, 'FIELD_EVM_BODY_CAPTURE_LIMIT'):
                collector.capture(**self.args())
        self.assertFalse(self.output.exists())
