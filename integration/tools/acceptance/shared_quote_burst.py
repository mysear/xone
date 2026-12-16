"""Preconnect local HTTP clients and issue a single batch from the barrier action."""
import base64
import hashlib
from http.client import HTTPResponse
import json
import socket
import threading
import time
from urllib.parse import urlsplit

from grid_parity import require


class QuoteBurst:
    def __init__(self, router, scope, action):
        url = urlsplit(router)
        require(url.port and router == f'http://127.0.0.1:{url.port}', 'BURST_LOCAL_ROUTER')
        self.router = router
        self.port = url.port
        self.action = action
        # Give the longest calculation a head start, and dispatch BSC last.
        self.order = sorted(scope, key=lambda k: (k != 'evm:8453', k == 'evm:56'))
        self.pending = {}
        self.lock = threading.Lock()

    def release(self):
        require(self.pending.keys() == set(self.order), 'BURST_INCOMPLETE')
        if self.action:
            self.action()
        for key in self.order:
            client, packet, timing = self.pending[key]
            timing['requested_ms'] = time.time_ns() // 1_000_000
            timing['started_ns'] = time.monotonic_ns()
            client.sendall(packet)

    def post(self, url, token, body, wait, timeout=10):
        path = {'EXACT_IN': '/v1/quote', 'EXACT_OUT': '/v1/quote-exact-out'}[body['kind']]
        require(url == self.router + path and body.get('caller') and body.get('recipient'),
                'BURST_BOUND_QUOTE')
        require(token and token.isascii() and token.isprintable(), 'BURST_TOKEN')
        payload = json.dumps(body).encode()
        packet = (f'POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{self.port}\r\n'
                  f'Authorization: Bearer {token}\r\nContent-Type: application/json\r\n'
                  f'Content-Length: {len(payload)}\r\nConnection: close\r\n\r\n').encode() + payload
        key = body['chainKey']
        timing = {}
        with socket.create_connection(('127.0.0.1', self.port), timeout) as client:
            with self.lock:
                require(key in self.order and key not in self.pending, 'BURST_CHAIN')
                self.pending[key] = client, packet, timing
            wait()
            with HTTPResponse(client) as response:
                response.begin()
                raw = response.read(32 * 1024 * 1024 + 1)
                require(len(raw) <= 32 * 1024 * 1024 and not response.length, 'BURST_BODY')
                value = json.loads(raw)
                end = time.monotonic_ns()
                timing.update(finished_ns=end, elapsed_ns=end - timing['started_ns'],
                              received_ms=time.time_ns() // 1_000_000)
                return response.status, value, raw, timing

    def solana(self, url, token, body, wait, **kwargs):
        status, value, raw, timing = self.post(url, token, body, wait, **kwargs)
        return dict(http_status=status, body=value, body_sha256=hashlib.sha256(raw).hexdigest(),
                    raw_body_base64=base64.b64encode(raw).decode(), timing=timing)
