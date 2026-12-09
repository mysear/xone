"""Check offline candidate receipts and bind a real Linux TCP listener to its process."""
from contextlib import redirect_stderr, redirect_stdout
from copy import deepcopy
from hashlib import sha256
import io
import ipaddress
import json
import os
from pathlib import Path
import platform
import select
import socket
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
import parser_runtime_receipt as runtime
from parser_build_manifest import file_identity
from test_parser_build_manifest import manifest


ROLE = 'go-parser'
OTHER_ROLE = 'rust-parser'
LOOPBACK = '127.0.0.1'


def artifact(path, document):
    raw = json.dumps(document, sort_keys=True).encode()
    path.write_bytes(raw)
    return sha256(raw).hexdigest()


class ParserRuntimeReceiptTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        directory = Path(temporary.name)
        self.candidate_path = directory / 'manifest.json'
        self.receipt_path = directory / 'receipt.json'
        self.candidate = deepcopy(manifest())
        self.candidate['build']['rust_profile'] = 'release'
        self.candidate['build']['platform']['machine'] = platform.machine()
        self.candidate_digest = artifact(self.candidate_path, self.candidate)

    def cli(self, *arguments, candidate_digest=None):
        command = ['parser_runtime_receipt.py', '--manifest', str(self.candidate_path), '--manifest-sha256',
                   candidate_digest or self.candidate_digest, *arguments]
        stdout, stderr = io.StringIO(), io.StringIO()
        with patch.object(sys, 'argv', command), redirect_stdout(stdout), redirect_stderr(stderr):
            code = runtime.main()
        return code, stdout.getvalue(), stderr.getvalue()

    def verify(self, digest, *, candidate_digest=None):
        return self.cli('verify', '--receipt', str(self.receipt_path), '--receipt-sha256', digest,
                        candidate_digest=candidate_digest)

    def offline_observation(self):
        identity = {key: self.candidate['artifacts'][ROLE][key] for key in ('sha256', 'size_bytes')}
        return dict(version=1, scope=runtime.SCOPE, manifest_sha256=self.candidate_digest,
                    source_commit=self.candidate['source']['commit'], role=ROLE, executable=identity,
                    machine=platform.machine(), process=dict(pid=27, boot_id='01234567-89ab-cdef-0123-456789abcdef',
                                                             start_ticks=100, network_namespace=42, pid_namespace=7,
                                                             namespace_pid=27, socket_inode=17),
                    listener=dict(address=LOOPBACK, port=8062),
                    observation_unix_ns=[100, 101])

    def assert_rejected(self, result, reason):
        code, stdout, stderr = result
        self.assertEqual((code, stdout), (1, ''))
        self.assertIn(reason, stderr)

    def test_router_workload_receipt_requires_exact_linux_container_identity(self):
        receipt = self.offline_observation()
        identity = {key: self.candidate['artifacts']['dex-router'][key] for key in ('sha256', 'size_bytes')}
        receipt.update(version=2, role='dex-router', executable=identity, container_id='3' * 64)
        digest = artifact(self.receipt_path, receipt)
        code, stdout, stderr = self.verify(digest)
        self.assertEqual((code, stderr), (0, ''))
        self.assertEqual(json.loads(stdout), receipt)
        altered = dict(receipt, container_id='unbound')
        self.assert_rejected(self.verify(artifact(self.receipt_path, altered)), 'invalid runtime container identity')

    def test_offline_receipt_rejects_tampering_and_wrong_candidate_role(self):
        receipt = self.offline_observation()
        digest = artifact(self.receipt_path, receipt)
        code, stdout, stderr = self.verify(digest)
        self.assertEqual((code, stderr), (0, ''))
        self.assertEqual(json.loads(stdout), receipt)

        altered = deepcopy(receipt)
        altered['listener']['port'] += 1
        artifact(self.receipt_path, altered)
        self.assert_rejected(self.verify(digest), 'runtime receipt SHA-256 did not match')

        altered = dict(receipt, role=OTHER_ROLE)
        self.assert_rejected(self.verify(artifact(self.receipt_path, altered)),
                             'running executable does not match candidate artifact')

        artifact(self.receipt_path, receipt)
        self.candidate['build']['jobs'] += 1
        changed = artifact(self.candidate_path, self.candidate)
        self.assert_rejected(self.verify(digest), 'build manifest SHA-256 did not match')
        self.assert_rejected(self.verify(digest, candidate_digest=changed), 'runtime receipt candidate mismatch')

    def test_offline_accepted_socket_binds_exact_process_and_server(self):
        process = self.offline_observation()['process']
        observation = dict(process={key: value for key, value in process.items() if key != 'socket_inode'},
                           socket_inode=18, local=dict(address=LOOPBACK, port=8062),
                           remote=dict(address=LOOPBACK, port=16000))
        self.assertEqual(runtime.validate_accepted_socket(observation, process, LOOPBACK, 8062), observation)
        with self.assertRaisesRegex(ValueError, 'process mismatch'):
            runtime.validate_accepted_socket(observation, dict(process, start_ticks=101), LOOPBACK, 8062)
        with self.assertRaisesRegex(ValueError, 'invalid accepted TCP inode'):
            runtime.validate_accepted_socket(dict(observation, socket_inode=process['socket_inode']),
                                             process, LOOPBACK, 8062)
        with self.assertRaisesRegex(ValueError, 'endpoint mismatch'):
            runtime.validate_accepted_socket(observation, process, LOOPBACK, 8063)
        mapped = dict(observation, local=dict(observation['local'], address='::ffff:127.0.0.1'))
        with self.assertRaisesRegex(ValueError, 'noncanonical accepted TCP address'):
            runtime.validate_accepted_socket(mapped, process, LOOPBACK, 8062)

    def test_accepted_socket_requires_unique_established_tuple_and_descriptor(self):
        process = self.receipt_path.parent / 'process'
        network = process / 'net'
        network.mkdir(parents=True)
        descriptors = process / 'fd'
        descriptors.mkdir()

        def endpoint(address, port):
            packed = ipaddress.ip_address(address).packed
            kernel = b''.join(int.from_bytes(packed[i:i + 4], 'big').to_bytes(4, sys.byteorder)
                              for i in range(0, len(packed), 4))
            return f'{kernel.hex().upper()}:{port:04X}'

        def entry(local, remote, state, inode):
            return f'0: {endpoint(*local)} {endpoint(*remote)} {state} 0 0 0 0 0 {inode}\n'

        server, client = ('127.0.0.1', 8062), ('127.0.0.1', 16000)
        mapped_server, mapped_client = ('::ffff:127.0.0.1', 8062), ('::ffff:127.0.0.1', 16000)
        native = 'header\n' + entry(client, server, '01', 71) + entry(server, client, '06', 72)
        (network / 'tcp').write_text(native)
        (network / 'tcp6').write_text('header\n' + entry(mapped_server, mapped_client, '01', 73))
        local, remote = runtime.connection_endpoint(server), runtime.connection_endpoint(client)
        self.assertEqual(runtime.connection_endpoint((*mapped_server, 0, 0)), local)
        with self.assertRaisesRegex(ValueError, 'invalid connected TCP endpoint scope'):
            runtime.connection_endpoint(('fe80::1', 8062, 0, 2))
        with self.assertRaisesRegex(ValueError, 'process does not hold a unique'):
            runtime.accepted_socket(process, local, remote)
        (descriptors / '7').symlink_to('socket:[73]')
        self.assertEqual(runtime.accepted_socket(process, local, remote), (73, '7'))

        alias = descriptors / '8'
        alias.symlink_to('socket:[73]')
        with self.assertRaisesRegex(ValueError, 'process does not hold a unique'):
            runtime.accepted_socket(process, local, remote)
        alias.unlink()
        (network / 'tcp').write_text(native + entry(server, client, '01', 74))
        with self.assertRaisesRegex(ValueError, 'accepted TCP socket is missing or ambiguous'):
            runtime.accepted_socket(process, local, remote)

        server6, client6 = ('2001:db8::1', 8062), ('2001:db8::2', 16000)
        (network / 'tcp6').write_text('header\n' + entry(server6, client6, '01', 73))
        self.assertEqual(runtime.accepted_socket(process, runtime.connection_endpoint(server6),
                                                 runtime.connection_endpoint(client6)), (73, '7'))

    @unittest.skipUnless(platform.system() == 'Linux', 'accepted socket capture requires Linux /proc')
    def test_linux_accepted_socket_belongs_to_accepting_process(self):
        listener = subprocess.Popen(
            [sys.executable, '-B', '-c',
             'import socket,sys\n'
             'with socket.socket() as listener:\n'
             '    listener.bind(("0.0.0.0", 0))\n'
             '    listener.listen()\n'
             '    print(listener.getsockname()[1], flush=True)\n'
             '    client, _ = listener.accept()\n'
             '    with client:\n'
             '        print("accepted", flush=True)\n'
             '        sys.stdin.buffer.read(1)\n'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )
        try:
            self.assertTrue(select.select([listener.stdout], [], [], 8)[0])
            port = int(listener.stdout.readline())
            with socket.create_connection((LOOPBACK, port), timeout=4) as client:
                self.assertTrue(select.select([listener.stdout], [], [], 8)[0])
                self.assertEqual(listener.stdout.readline(), b'accepted\n')
                endpoints = dict(server_endpoint=client.getpeername(), client_endpoint=client.getsockname())
                accepted = runtime.capture_accepted_socket(listener.pid, **endpoints)
                proc = Path('/proc')
                process = dict(pid=listener.pid, **runtime.process_identity(
                    proc, proc / str(listener.pid), runtime.listener_address('0.0.0.0'), port))
                self.assertEqual(runtime.validate_accepted_socket(accepted, process, LOOPBACK, port), accepted)
                self.assertEqual(accepted['remote'], dict(address=LOOPBACK, port=client.getsockname()[1]))
                with self.assertRaisesRegex(ValueError, 'process does not hold a unique'):
                    runtime.capture_accepted_socket(os.getpid(), **endpoints)
        finally:
            listener.stdin.close()
            try:
                listener.wait(timeout=4)
            except subprocess.TimeoutExpired:
                listener.kill()
                listener.wait(timeout=4)
            finally:
                listener.stdout.close()

    @unittest.skipUnless(platform.system() == 'Linux', 'live listener capture uses the Linux /proc filesystem')
    def test_linux_capture_requires_actual_listener_pid_and_candidate_role(self):
        executable = file_identity(Path(sys.executable).resolve())
        self.candidate['artifacts'][ROLE].update(executable)
        self.candidate_digest = artifact(self.candidate_path, self.candidate)
        listener = subprocess.Popen(
            [sys.executable, '-B', '-c',
             'import socket,sys\n'
             'with socket.socket() as listener:\n'
             '    listener.bind(("0.0.0.0", 0))\n'
             '    listener.listen()\n'
             '    print(listener.getsockname()[1], flush=True)\n'
             '    sys.stdin.buffer.read(1)\n'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )
        try:
            ready, _, _ = select.select([listener.stdout], [], [], 8)
            self.assertTrue(ready, 'Linux fixture did not announce its bound port')
            port = int(listener.stdout.readline())
            self.assertIsNone(listener.poll())
            address = ('--address', '0.0.0.0', '--port', str(port))
            code, stdout, stderr = self.cli('capture', '--role', ROLE, '--pid', str(listener.pid), *address)
            self.assertEqual((code, stderr), (0, ''))
            receipt = json.loads(stdout)
            self.assertEqual(receipt['role'], ROLE)
            self.assertEqual(receipt['process']['pid'], listener.pid)
            self.assertEqual(receipt['process']['namespace_pid'], listener.pid)
            self.assertGreater(receipt['process']['socket_inode'], 0)
            self.assertEqual(receipt['listener'], dict(address='0.0.0.0', port=port))
            self.assertEqual(receipt['executable'], executable)
            self.assert_rejected(self.cli('capture', '--role', ROLE, '--pid', str(os.getpid()), *address),
                                 'process does not hold the selected listener')
            self.assert_rejected(self.cli('capture', '--role', ROLE, '--pid', str(listener.pid),
                                          '--address', LOOPBACK, '--port', str(port)),
                                 'listener is missing or ambiguous')
            self.assert_rejected(self.cli('capture', '--role', OTHER_ROLE, '--pid', str(listener.pid), *address),
                                 'running executable does not match candidate artifact')
        finally:
            listener.stdin.close()
            try:
                listener.wait(timeout=4)
            except subprocess.TimeoutExpired:
                listener.kill()
                listener.wait(timeout=4)
            finally:
                listener.stdout.close()

        code, stdout, stderr = self.verify(artifact(self.receipt_path, receipt))
        self.assertEqual((code, stderr), (0, ''))
        self.assertEqual(json.loads(stdout), receipt)


if __name__ == '__main__':
    unittest.main()
