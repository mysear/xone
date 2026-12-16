import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import sys
import threading
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from shared_evm_replay import timed_quote
from shared_quote_burst import QuoteBurst
from shared_update_replay import synced


class Echo(BaseHTTPRequestHandler):
    def do_POST(self):
        raw = self.rfile.read(int(self.headers['Content-Length']))
        self.send_response(200 if self.headers['Authorization'] == 'Bearer local' else 403)
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *args):
        pass


class BurstTests(unittest.TestCase):
    def test_preconnected_clients_keep_per_request_timing_and_raw_response(self):
        with ThreadingHTTPServer(('127.0.0.1', 0), Echo) as server:
            thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': .02})
            thread.start()
            try:
                router = f'http://127.0.0.1:{server.server_port}'
                scope = ['evm:56', 'solana:mainnet-beta', 'evm:8453']
                actions = []
                burst = QuoteBurst(router, scope, lambda: actions.append(time.monotonic_ns()))

                def observe(key, wait):
                    body = dict(kind='EXACT_OUT', chainKey=key, caller='from', recipient='to')
                    if key == scope[1]:
                        response = burst.solana(router + '/v1/quote-exact-out', 'local', body, wait)
                        raw = base64.b64decode(response['raw_body_base64'])
                        self.assertEqual(hashlib.sha256(raw).hexdigest(), response['body_sha256'])
                        self.assertEqual(json.loads(raw), body)
                        self.assertEqual(response['http_status'], 200)
                        return response['timing']
                    reply, timing = timed_quote(router, 'local', body, burst=burst, wait=wait)
                    self.assertEqual(reply, dict(status=200, body=body))
                    return timing

                with ThreadPoolExecutor(max_workers=3) as pool:
                    rows = synced(pool, scope, observe, burst.release)
                self.assertEqual(len(actions), 1)
                starts = [rows[key]['started_ns'] for key in reversed(scope)]
                self.assertEqual(starts, sorted(starts))
                self.assertLessEqual(actions[0], starts[0])
                for timing in rows.values():
                    self.assertLessEqual(starts[-1], timing['finished_ns'])
                    self.assertEqual(timing['elapsed_ns'], timing['finished_ns'] - timing['started_ns'])
            finally:
                server.shutdown()
                thread.join()

    def test_reject_nonlocal_or_incomplete_batches(self):
        with self.assertRaisesRegex(ValueError, 'BURST_LOCAL_ROUTER'):
            QuoteBurst('http://example.org:80', ['evm:56'], None)
        burst = QuoteBurst('http://127.0.0.1:1234', ['evm:56'], None)
        with self.assertRaisesRegex(ValueError, 'BURST_INCOMPLETE'):
            burst.release()
        with self.assertRaisesRegex(ValueError, 'BURST_BOUND_QUOTE'):
            burst.post(burst.router + '/v1/quote', 'local', dict(kind='EXACT_IN'), None)
