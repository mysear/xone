"""Check fault receipts against a controlled, two-thread Linux TCP listener."""

import json
import os
from pathlib import Path
import platform
import select
import signal
import subprocess
import sys
import tempfile
import time
import unittest


TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
from parser_build_manifest import file_identity
from test_parser_build_manifest import manifest
from test_parser_runtime_receipt import artifact


ADDRESS = '127.0.0.1'
ROLE = 'go-parser'
LISTENER = '''
import ctypes
import errno
import os
import socket
import sys
import threading

# Give the owning test and its CLI child /proc read access when Yama is active.
prctl = ctypes.CDLL(None, use_errno=True).prctl
allow_parent = prctl(0x59616d61, ctypes.c_ulong(os.getppid()), 0, 0, 0)
if allow_parent != 0 and ctypes.get_errno() != errno.EINVAL:
    raise OSError(ctypes.get_errno(), 'PR_SET_PTRACER')

started, hold = threading.Event(), threading.Event()
def sleep_until_exit():
    started.set()
    hold.wait()

threading.Thread(target=sleep_until_exit, daemon=True).start()
if not started.wait(5):
    raise RuntimeError('fixture worker did not start')
with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    listener.listen()
    print(listener.getsockname()[1], flush=True)
    sys.stdin.buffer.read(1)
'''


@unittest.skipUnless(platform.system() == 'Linux', 'fault receipts require Linux /proc')
class ParserFaultReceiptProcessTests(unittest.TestCase):
    def cli(self, pid, port, state):
        return subprocess.run(
            [sys.executable, '-B', str(TOOLS / 'parser_fault_receipt.py'),
             '--manifest', str(self.manifest_path), '--manifest-sha256', self.manifest_sha,
             '--armed', str(self.armed_path), '--armed-sha256', self.armed_sha,
             '--role', ROLE, '--pid', str(pid), '--address', ADDRESS, '--port', str(port), '--state', state],
            capture_output=True, text=True, timeout=10,
        )

    def observe(self, listener, port, state):
        result = self.cli(listener.pid, port, state)
        self.assertEqual(result.returncode, 0, result.stderr)
        receipt = json.loads(result.stdout)
        self.assertEqual((receipt['version'], receipt['scope']), (1, 'LINUX_PARSER_PROCESS_STATE'))
        self.assertEqual((receipt['event_id'], receipt['nonce']), (self.armed['event_id'], self.armed['nonce']))
        self.assertEqual((receipt['state'], receipt['thread_count']), (state, 2))
        runtime = receipt['runtime']
        self.assertEqual((runtime['manifest_sha256'], runtime['role']), (self.manifest_sha, ROLE))
        self.assertEqual(runtime['listener'], {'address': ADDRESS, 'port': port})
        self.assertEqual(runtime['executable'], self.executable)
        process = runtime['process']
        proc = Path('/proc') / str(listener.pid)
        boot_id = Path('/proc/sys/kernel/random/boot_id').read_text().strip()
        self.assertEqual((process['pid'], process['namespace_pid'], process['boot_id']),
                         (listener.pid, listener.pid, boot_id))
        self.assertEqual(process['pid_namespace'], (proc / 'ns/pid').stat().st_ino)
        self.assertEqual(process['network_namespace'], (proc / 'ns/net').stat().st_ino)
        self.assertGreater(process['socket_inode'], 0)
        before, after = receipt['observation_unix_ns']
        start, finish = runtime['observation_unix_ns']
        self.assertLessEqual(before, start)
        self.assertLessEqual(start, finish)
        self.assertLessEqual(finish, after)
        return receipt

    def wait_for_signal_state(self, listener, options, expected, signal_name):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            pid, status = os.waitpid(listener.pid, options | os.WNOHANG)
            if pid == listener.pid:
                self.assertTrue(expected(status), f'listener did not report {signal_name}: {status}')
                return
            time.sleep(0.01)
        self.fail(f'listener did not report {signal_name}')

    def assert_rejected(self, result, reason=None):
        self.assertEqual((result.returncode, result.stdout), (1, ''))
        if reason is not None:
            self.assertIn(reason, result.stderr)

    def test_linux_listener_is_stopped_held_and_resumed_on_the_same_socket(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            candidate = manifest()
            candidate['build']['rust_profile'] = 'release'
            candidate['build']['platform']['machine'] = platform.machine()
            self.executable = file_identity(Path(sys.executable).resolve())
            candidate['artifacts'][ROLE].update(self.executable)
            self.manifest_path = root / 'manifest.json'
            self.manifest_sha = artifact(self.manifest_path, candidate)
            self.armed = dict(version=1, event_id='controlled-linux-listener', nonce='1c' * 16)
            self.armed_path = root / 'armed.json'
            self.armed_sha = artifact(self.armed_path, self.armed)

            listener = subprocess.Popen([sys.executable, '-B', '-c', LISTENER],
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            try:
                ready, _, _ = select.select([listener.stdout], [], [], 8)
                self.assertTrue(ready, 'fixture did not report its loopback listener')
                port = int(listener.stdout.readline())
                self.assertIsNone(listener.poll())
                running = self.observe(listener, port, 'RUNNING')

                listener.send_signal(signal.SIGSTOP)
                self.wait_for_signal_state(listener, os.WUNTRACED, os.WIFSTOPPED, 'SIGSTOP')
                stopped = self.observe(listener, port, 'STOPPED')
                self.assert_rejected(self.cli(listener.pid, port, 'RUNNING'), 'PARSER_FAULT_THREAD_STATE_MISMATCH')
                held = self.observe(listener, port, 'STOPPED')

                listener.send_signal(signal.SIGCONT)
                self.wait_for_signal_state(listener, os.WCONTINUED, os.WIFCONTINUED, 'SIGCONT')
                resumed = self.observe(listener, port, 'RUNNING')
                self.assert_rejected(self.cli(listener.pid, port, 'STOPPED'), 'PARSER_FAULT_THREAD_STATE_MISMATCH')
                self.assert_rejected(self.cli(os.getpid(), port, 'RUNNING'), 'process does not hold the selected listener')

                receipts = (running, stopped, held, resumed)
                for receipt in receipts[1:]:
                    self.assertEqual(receipt['runtime']['process'], running['runtime']['process'])
                    self.assertEqual(receipt['runtime']['listener'], running['runtime']['listener'])
                for before, after in zip(receipts, receipts[1:]):
                    self.assertLess(before['observation_unix_ns'][1], after['observation_unix_ns'][0])
            finally:
                if listener.poll() is None:
                    listener.send_signal(signal.SIGCONT)
                listener.stdin.close()
                try:
                    listener.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    listener.kill()
                    listener.wait(timeout=4)
                finally:
                    listener.stdout.close()


if __name__ == '__main__':
    unittest.main()
