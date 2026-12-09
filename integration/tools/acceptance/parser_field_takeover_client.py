"""Read-only stdio client for a takeover observer on an approved Parser host."""

import json
import os
from pathlib import Path
import selectors
import signal
import stat
import subprocess
import time

from parser_field_evidence import (
    ACCEPTED_SOCKET_FIELDS, BRACKET_FIELDS, MAX_CAPTURE_BYTES, SAMPLE_FIELDS, TLS_PEER_FIELDS, WIRE_FIELDS,
    digest, fields, invalid_json_constant, json_object, require, uint, validate_policy,
)


MAX_COMMAND_BYTES = 32 << 10
MAX_REPLY_BYTES = 12 << 20
STARTUP_TIMEOUT_S = 10
TRANSPORT_ALLOWANCE_S = 1
HELLO_FIELDS = {'offset_ms', 'sampler_policy_sha256', 'endpoint_sha256'}
OLD_RETURN_FIELDS = {'live', 'status', 'baseline', 'bootstrap'}


class ObserverUnavailable(ValueError):
    """The observer transport could not deliver a reply."""


def _decode(raw):
    return json.loads(raw, object_pairs_hook=json_object, parse_constant=invalid_json_constant)


def _valid_command(argv):
    return (isinstance(argv, list) and 0 < len(argv) <= 256
            and all(isinstance(arg, str) and arg and len(arg) <= MAX_COMMAND_BYTES
                    and not any(char in arg for char in '\0\r\n') for arg in argv))


def read_observer_command(path: Path) -> list[str]:
    """Read operator-supplied argv without invoking a shell or printing arguments."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        with os.fdopen(fd, 'rb') as stream:
            metadata = os.fstat(stream.fileno())
            require(stat.S_ISREG(metadata.st_mode) and 0 < metadata.st_size <= MAX_COMMAND_BYTES,
                    'TAKEOVER_OBSERVER_COMMAND')
            raw = stream.read(MAX_COMMAND_BYTES + 1)
        require(0 < len(raw) <= MAX_COMMAND_BYTES, 'TAKEOVER_OBSERVER_COMMAND')
        argv = _decode(raw)
        require(_valid_command(argv), 'TAKEOVER_OBSERVER_COMMAND')
    except (OSError, ValueError, RecursionError):
        raise ValueError('TAKEOVER_OBSERVER_COMMAND') from None
    return argv


def _wait(pipe, events, deadline):
    with selectors.DefaultSelector() as selector:
        selector.register(pipe, events)
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not selector.select(remaining):
            raise ObserverUnavailable('TAKEOVER_OBSERVER_TIMEOUT')


def _write(pipe, data, deadline):
    pending = memoryview(data)
    while pending:
        _wait(pipe, selectors.EVENT_WRITE, deadline)
        try:
            sent = os.write(pipe.fileno(), pending)
        except BlockingIOError:
            continue
        if sent == 0:
            raise ObserverUnavailable('TAKEOVER_OBSERVER_TRANSPORT')
        pending = pending[sent:]


def _read(pipe, deadline):
    raw = bytearray()
    try:
        while len(raw) < MAX_REPLY_BYTES:
            _wait(pipe, selectors.EVENT_READ, deadline)
            try:
                chunk = os.read(pipe.fileno(), min(64 << 10, MAX_REPLY_BYTES - len(raw)))
            except BlockingIOError:
                continue
            if not chunk:
                raise ObserverUnavailable('TAKEOVER_OBSERVER_TRANSPORT')
            raw.extend(chunk)
            if b'\n' in chunk:
                require(chunk.count(b'\n') == 1 and chunk.endswith(b'\n'), 'TAKEOVER_OBSERVER_FRAME')
                return raw
    except (ObserverUnavailable, OSError):
        if raw:
            raise ValueError('TAKEOVER_OBSERVER_FRAME') from None
        raise
    raise ValueError('TAKEOVER_OBSERVER_FRAME_LIMIT')


class RemoteTakeoverSampler:
    def __init__(self, argv, policy, policy_sha256, *, started):
        require(_valid_command(argv), 'TAKEOVER_OBSERVER_COMMAND')
        require(digest(policy_sha256) and policy_sha256 != '0' * 64, 'TAKEOVER_OBSERVER_POLICY')
        self.argv = argv.copy()
        self.policy = validate_policy(policy)
        self.policy_sha256 = policy_sha256
        self.started = started
        self.chain_route = '/internal/chains/' + policy['chain_key']
        self.solana = policy['chain_key'].startswith('solana:')
        self.endpoint_sha256 = None
        self.process = None
        self._request_id = 0
        self._received_bytes = 0
        self._shift_ms = 0
        self._shift_bounds_ms = (0, 0)
        self._last_remote_ms = 0

    def offset(self):
        return int((time.monotonic() - self.started) * 1000)

    def __enter__(self):
        require(self.process is None and self._request_id == 0, 'TAKEOVER_OBSERVER_ALREADY_OPENED')
        return self._open()

    def reconnect(self):
        """Reopen a closed observer with its original identity and remaining capture budget."""
        require(self.process is None and self.endpoint_sha256 is not None, 'TAKEOVER_OBSERVER_RECONNECT_STATE')
        self._request_id = 0
        self._shift_ms = 0
        self._shift_bounds_ms = (0, 0)
        self._last_remote_ms = 0
        return self._open()

    def _open(self):
        try:
            try:
                self.process = subprocess.Popen(self.argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                                stderr=subprocess.DEVNULL, bufsize=0, start_new_session=True)
                os.set_blocking(self.process.stdin.fileno(), False)
                os.set_blocking(self.process.stdout.fileno(), False)
            except (OSError, ValueError):
                raise ValueError('TAKEOVER_OBSERVER_START') from None
            # Process startup is bounded separately. Only an already running
            # observer has a transport round trip suitable for clock alignment.
            first, _, _ = self._hello(max(STARTUP_TIMEOUT_S, self.policy['max_sample_ms'] / 1000))
            require(self.endpoint_sha256 is None or first['endpoint_sha256'] == self.endpoint_sha256,
                    'TAKEOVER_OBSERVER_RECONNECT_ENDPOINT')
            second, sent, received = self._hello(self.policy['max_sample_ms'] / 1000)
            require(first['endpoint_sha256'] == second['endpoint_sha256']
                    and first['offset_ms'] <= second['offset_ms'], 'TAKEOVER_OBSERVER_HELLO_CHANGED')
            require(received[0] - sent[0] <= 2 * self.policy['clock_uncertainty_ms'] + 1,
                    'TAKEOVER_OBSERVER_CLOCK_ALIGNMENT')
            # Each clock truncates independently. A valid translation can be
            # one millisecond outside the interval formed by rounded offsets.
            remote_ms = second['offset_ms']
            self._shift_bounds_ms = sent[0] - remote_ms - 1, received[0] - remote_ms + 1
            self._shift_ms = (sent[0] + received[0]) // 2 - remote_ms
            self._last_remote_ms = second['offset_ms']
            self.endpoint_sha256 = second['endpoint_sha256']
        except BaseException:
            self.close()
            raise
        return self

    def __exit__(self, *_exc):
        self.close()

    def close(self):
        child, self.process = self.process, None
        if child is None:
            return
        child.stdin.close()
        child.stdout.close()
        try:
            child.wait(timeout=0.5)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.wait()

    def _mark(self):
        return self.offset(), time.time_ns() // 1_000_000

    def _exchange(self, op, timeout):
        require(self.process is not None, 'TAKEOVER_OBSERVER_NOT_OPEN')
        self._request_id += 1
        request = json.dumps({'id': self._request_id, 'op': op}, separators=(',', ':')).encode() + b'\n'
        deadline = time.monotonic() + timeout
        sent = self._mark()
        try:
            _write(self.process.stdin, request, deadline)
            raw = _read(self.process.stdout, deadline)
        except OSError:
            raise ObserverUnavailable('TAKEOVER_OBSERVER_TRANSPORT') from None
        received = self._mark()
        self._received_bytes += len(raw)
        require(self._received_bytes <= MAX_CAPTURE_BYTES, 'TAKEOVER_OBSERVER_CAPTURE_LIMIT')
        try:
            reply = _decode(raw)
        except (ValueError, RecursionError):
            raise ValueError('TAKEOVER_OBSERVER_FRAME') from None
        require(time.monotonic() <= deadline, 'TAKEOVER_OBSERVER_TIMEOUT')
        require(fields(reply, {'id', 'result'}) and uint(reply['id'], self._request_id, self._request_id),
                'TAKEOVER_OBSERVER_REPLY_ID')
        require(received[0] >= sent[0] and abs((received[1] - sent[1]) - (received[0] - sent[0])) <= 2,
                'TAKEOVER_OBSERVER_LOCAL_CLOCK')
        return reply['result'], sent, received

    def _hello(self, timeout):
        hello, sent, received = self._exchange('hello', timeout)
        require(fields(hello, HELLO_FIELDS) and uint(hello['offset_ms'])
                and hello['sampler_policy_sha256'] == self.policy_sha256
                and digest(hello['endpoint_sha256']) and hello['endpoint_sha256'] != '0' * 64,
                'TAKEOVER_OBSERVER_HELLO')
        return hello, sent, received

    def _group(self, op, expected, mandatory):
        # The node-local sampler can use its full budget and still return IO
        # observations. The extra time is for transporting that group only.
        timeout = self.policy['max_sample_ms'] / 1000 + TRANSPORT_ALLOWANCE_S
        group, sent, received = self._exchange(op, timeout)
        extra = {'anchor_after'} if op == 'sample' else set()
        require((fields(group, expected) or bool(extra) and fields(group, expected | extra))
                and all(group[key] is not None for key in mandatory), 'TAKEOVER_OBSERVER_GROUP')
        wires = [wire for wire in group.values() if wire is not None]
        clock = self.policy['clock_uncertainty_ms']
        wall_margin = 2 * clock + 2
        for wire in wires:
            require((fields(wire, WIRE_FIELDS) or fields(wire, WIRE_FIELDS | TLS_PEER_FIELDS)
                     or fields(wire, WIRE_FIELDS | TLS_PEER_FIELDS | ACCEPTED_SOCKET_FIELDS))
                    and uint(wire['started_ms'], self._last_remote_ms)
                    and uint(wire['finished_ms'], wire['started_ms'])
                    and uint(wire['started_unix_ms'], max(1, sent[1] - wall_margin))
                    and uint(wire['unix_ms'], wire['started_unix_ms'], received[1] + wall_margin),
                    'TAKEOVER_OBSERVER_WIRE')
        ordered = sorted(wires, key=lambda wire: (wire['started_ms'], wire['finished_ms']))
        require(all(left['finished_ms'] <= right['started_ms'] for left, right in zip(ordered, ordered[1:])),
                'TAKEOVER_OBSERVER_WIRE_ORDER')
        # Independent truncation can make the worker interval a millisecond
        # wider than the coordinator interval even when the request fits.
        lower, upper = self._shift_bounds_ms
        lower = max(lower, sent[0] - ordered[0]['started_ms'] - 1)
        upper = min(upper, received[0] - ordered[-1]['finished_ms'] + 1)
        require(lower <= upper, 'TAKEOVER_OBSERVER_WIRE_TIME')
        shift = max(lower, min(self._shift_ms, upper))
        local_origin = sent[1] - sent[0]
        for wire in ordered:
            start, end = wire['started_ms'] + shift, wire['finished_ms'] + shift
            require(abs(wire['unix_ms'] - wire['started_unix_ms'] - (end - start)) <= clock + 2
                    and abs(wire['started_unix_ms'] - local_origin - start) <= wall_margin
                    and abs(wire['unix_ms'] - local_origin - end) <= wall_margin, 'TAKEOVER_OBSERVER_WIRE_TIME')
        self._last_remote_ms = ordered[-1]['finished_ms']
        for wire in wires:
            # Both endpoints of an actual remote wire lie inside the local
            # request. Clamp only the possible one-ms rounding at its edges.
            for key in ('started_ms', 'finished_ms'):
                wire[key] = min(received[0], max(sent[0], wire[key] + shift))
        return group

    def identity(self):
        mandatory = {'config', 'genesis'} if self.solana else BRACKET_FIELDS
        return self._group('identity', BRACKET_FIELDS, mandatory)

    def sample(self):
        return self._group('sample', SAMPLE_FIELDS, {'status'})

    def old_return(self):
        return self._group('old_return', OLD_RETURN_FIELDS, OLD_RETURN_FIELDS)
