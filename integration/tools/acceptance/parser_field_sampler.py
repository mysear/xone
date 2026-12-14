#!/usr/bin/env python3
"""Collect normal Parser status against one approved RPC and replay the observations offline."""

import argparse
import base64
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from hashlib import sha256
from http.client import HTTPException, HTTPSConnection
import ipaddress
import json
from math import inf, nextafter
from pathlib import Path
import platform
import signal
import ssl
import stat
import sys
import time
from urllib import error, parse, request

from configuration import known_rpc_operator
from joint_quote_window import NoRedirect
from parser_build_manifest import file_identity, is_hex, require, unique_object
from parser_field_evidence import (MAX_BODY_BYTES, MAX_CAPTURE_BODY_BYTES, MAX_CAPTURE_BYTES, MAX_POLICY_BYTES,
                                   SOLANA_BLOCK_OPTIONS, canonical_peer_ip, quantity, report_capture, rpc_block, uint,
                                   validate_policy)
from parser_runtime_receipt import capture_accepted_socket


SOL_FINALIZED = {'commitment': 'finalized'}
SOL_HEADER = SOLANA_BLOCK_OPTIONS


def ready_height(owner):
    reference = owner.get('snapshot_ref')
    block = reference.get('block') if isinstance(reference, dict) else None
    if owner.get('ready') is True and isinstance(block, dict):
        return block.get('number_or_slot')
    return None


def pinned_json(path, digest, limit):
    return pinned_json_with_size(path, digest, limit)[0]


def pinned_json_with_size(path, digest, limit):
    require(is_hex(digest), 'an independently recorded lowercase SHA-256 is required')
    require(path.is_file() and not path.is_symlink(), 'evidence input must be a regular file')
    with path.open('rb') as stream:
        raw = stream.read(limit + 1)
    require(len(raw) <= limit and sha256(raw).hexdigest() == digest, 'evidence size or SHA-256 mismatch')
    return json.loads(raw, object_pairs_hook=unique_object), len(raw)


def normalized_host(host):
    host = host.rstrip('.')
    require(host and '%' not in host, 'endpoint hostname is required')
    try:
        addr = ipaddress.ip_address(host)
    except ValueError:
        # URL stacks can interpret legacy numeric DNS spellings as IP literals.
        tail = host.rsplit('.', 1)[-1]
        require(not tail.isdecimal() and not (tail.startswith('0x') and all(c in '0123456789abcdef' for c in tail[2:])),
                'endpoint has an ambiguous numeric host')
        loopback = host == 'localhost' or host.endswith('.localhost')
    else:
        if isinstance(addr, ipaddress.IPv6Address) and addr.ipv4_mapped is not None:
            addr = addr.ipv4_mapped
        host, loopback = str(addr), addr.is_loopback or addr.is_unspecified
    return host, loopback


def endpoint(raw, expected, *, parser=False):
    require(raw.isascii() and all(32 < ord(char) < 127 and char != '\\' for char in raw)
            and sha256(raw.encode()).hexdigest() == expected, 'endpoint does not match the approved URL digest')
    url = parse.urlsplit(raw)
    host, loopback = normalized_host(url.hostname or '')
    port = url.port
    require(url.scheme in {'http', 'https'} and port != 0
            and url.username is None and url.password is None and '#' not in raw,
            'endpoint must be an HTTP origin with no user information or fragment')
    require(not parser or url.path in ('', '/') and '?' not in raw, 'Parser endpoint must be a base URL')
    require(url.scheme == 'https' or loopback, 'plain HTTP is restricted to local endpoints')
    return host, port or (443 if url.scheme == 'https' else 80), loopback


def read_endpoint(path):
    with path.open('rb') as stream:
        value = stream.read(8193)
    require(0 < len(value) <= 8192, 'invalid endpoint file')
    return value.rstrip(b'\r\n').decode('ascii')


def read_token(path):
    if path is None:
        return None
    with path.open('rb') as stream:
        token = stream.read(8193).strip()
    require(len(token) <= 8192 and token and all(32 < byte < 127 for byte in token), 'invalid Parser bearer token file')
    return token.decode('ascii')


@dataclass(frozen=True, repr=False)
class ParserTLS:
    ca_file: Path
    cert_file: Path
    key_file: Path

    def context(self):
        # Start with an empty trust store. Only the supplied issuer can qualify
        # the Parser's HTTPS hostname, even when the host trust store differs.
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.minimum_version = ssl.TLSVersion.TLSv1_2
        context.hostname_checks_common_name = False
        try:
            for path in (self.ca_file, self.cert_file, self.key_file):
                require(Path(path).is_file(), 'invalid Parser TLS credentials')
            context.load_verify_locations(cafile=self.ca_file)
            # Unattended collection must never pause to ask for a password.
            context.load_cert_chain(self.cert_file, self.key_file, password=b'')
        except (OSError, TypeError, ValueError):
            raise ValueError('invalid Parser TLS credentials') from None
        return context


@dataclass(frozen=True)
class SampleWindow:
    start: float
    end: float
    start_unix_ms: int
    end_unix_ms: int
    last_sample: float | None = None


def add_parser_tls_arguments(command, prefix='parser'):
    command.add_argument(f'--{prefix}-tls-ca-file', type=Path)
    command.add_argument(f'--{prefix}-tls-cert-file', type=Path)
    command.add_argument(f'--{prefix}-tls-key-file', type=Path)


def parser_tls_from_args(args, prefix='parser'):
    name = prefix.replace('-', '_')
    files = tuple(getattr(args, f'{name}_tls_{part}_file', None) for part in ('ca', 'cert', 'key'))
    if all(path is None for path in files):
        return None
    require(all(path is not None for path in files), 'Parser TLS requires CA, certificate and key files together')
    return ParserTLS(*files)


def atomic_json(path, data):
    temporary = path.with_suffix('.tmp')
    with temporary.open('x', encoding='utf-8') as stream:
        temporary.chmod(stat.S_IRUSR | stat.S_IWUSR)
        json.dump(data, stream, separators=(',', ':'), allow_nan=False)
        stream.write('\n')
    temporary.replace(path)


def expired(_signal, _frame):
    raise TimeoutError


@contextmanager
def request_deadline(deadline):
    """Bound the whole request, including a peer that sends headers or body slowly."""
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError
    previous = signal.signal(signal.SIGALRM, expired)
    try:
        signal.setitimer(signal.ITIMER_REAL, remaining)
        yield remaining
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def owner_tls_peer(socket):
    try:
        if socket is None:
            raise ValueError
        leaf = socket.getpeercert(binary_form=True)
        host, port = socket.getpeername()[:2]
        ip = canonical_peer_ip(host)
        if not isinstance(leaf, bytes) or not leaf or ip is None or type(port) is not int or not 1 <= port <= 65535:
            raise ValueError
    except (OSError, TypeError, ValueError):
        raise OSError('Parser TLS peer identity unavailable') from None
    return {'tls_peer_sha256': sha256(leaf).hexdigest(), 'tls_peer_ip': ip, 'tls_peer_port': port}


class Sampler:
    def __init__(self, policy, parser_url, witness_url, token, *, started=None, parser_tls=None, owner_pid=None):
        if policy.get('scope') == 'FIELD' or parser_tls is not None:
            require(parse.urlsplit(parser_url).scheme == 'https', 'Parser TLS and FIELD collection require HTTPS')
        self.policy = policy
        self.parser_url = parser_url.rstrip('/')
        self.parser_origin = parse.urlsplit(self.parser_url)
        self.witness_url = witness_url
        self.token = token
        if owner_pid is not None:
            require(platform.system() == 'Linux' and type(owner_pid) is int and owner_pid > 0 and parser_tls is not None,
                    'Parser accepted socket observation requires a Linux owner PID and Parser mTLS')
        self.owner_pid = owner_pid
        self.solana = policy['chain_key'].startswith('solana:')
        self.chain_route = '/internal/chains/' + parse.quote(policy['chain_key'], safe=':')
        self.witness_opener = request.build_opener(request.ProxyHandler({}), NoRedirect())
        self.parser_opener = request.build_opener(request.ProxyHandler({}), NoRedirect())
        self.parser_context = None
        if self.parser_origin.scheme == 'https':
            self.parser_context = parser_tls.context() if parser_tls is not None else ssl.create_default_context()
            self.parser_context.minimum_version = ssl.TLSVersion.TLSv1_2
            self.parser_context.hostname_checks_common_name = False
            self.parser_context.set_alpn_protocols(['http/1.1'])
        self.started = time.monotonic() if started is None else started
        self.remaining_bytes = MAX_CAPTURE_BODY_BYTES

    def offset(self):
        return int((time.monotonic() - self.started) * 1000)

    def exchange(self, opener, url, wire_request, deadline, *, data=None, headers=None, owner_path=None):
        started = self.offset()
        started_unix_ms = time.time_ns() // 1_000_000
        http_status = None
        raw = None
        failure = None
        value = None
        peer = None
        socket_evidence = None
        try:
            with request_deadline(deadline) as remaining, ExitStack() as sockets:
                if owner_path is not None and self.parser_context is not None:
                    origin = self.parser_origin
                    if not owner_path.startswith('/') or owner_path.startswith('//'):
                        raise HTTPException('Parser owner path must be origin-form')
                    connection = HTTPSConnection(origin.hostname, origin.port, timeout=remaining,
                                                 context=self.parser_context)
                    sockets.callback(connection.close)
                    connection.connect()
                    # Read the verified leaf while this exact socket is still
                    # attached, including when the response will close it.
                    peer = owner_tls_peer(connection.sock)
                    if self.owner_pid is not None:
                        try:
                            accepted = capture_accepted_socket(self.owner_pid, server_endpoint=connection.sock.getpeername(),
                                                               client_endpoint=connection.sock.getsockname())
                        except (ValueError, OSError, IndexError, StopIteration):
                            raise OSError('could not bind Parser response to its accepted socket') from None
                        socket_evidence = dict(accepted_socket=accepted, socket_observed_unix_ns=time.time_ns())
                    connection.request('GET', origin.path + owner_path, headers={**(headers or {}), 'Connection': 'close'})
                    response = connection.getresponse()
                else:
                    message = request.Request(url, data=data, headers=headers or {}, method='POST' if data else 'GET')
                    try:
                        response = opener.open(message, timeout=remaining)
                    except error.HTTPError as response_error:
                        response = response_error
                with response:
                    http_status = response.code
                    limit = min(MAX_BODY_BYTES, self.remaining_bytes)
                    raw = response.read(limit + 1)
                    if len(raw) > limit:
                        raw, failure = None, 'LIMIT'
                    else:
                        self.remaining_bytes -= len(raw)
        except (OSError, HTTPException):
            raw, failure = None, 'IO'
            if peer is None:
                http_status = None
        finished = self.offset()
        unix_ms = time.time_ns() // 1_000_000
        if raw is not None:
            try:
                value = json.loads(raw, object_pairs_hook=unique_object)
            except (ValueError, RecursionError):
                pass
        captured = dict(request=wire_request, started_ms=started, finished_ms=finished, started_unix_ms=started_unix_ms,
                        unix_ms=unix_ms, status=http_status,
                        body_base64=None if raw is None else base64.b64encode(raw).decode('ascii'), failure=failure)
        if peer is not None:
            captured.update(peer)
        if socket_evidence is not None:
            captured.update(socket_evidence)
        return captured, value if http_status == 200 and isinstance(value, dict) else {}

    def owner_read(self, path, deadline):
        headers = {'Accept': 'application/json'}
        if self.token is not None:
            headers['Authorization'] = 'Bearer ' + self.token
        return self.exchange(self.parser_opener, self.parser_url + path, {'path': path}, deadline,
                             headers=headers, owner_path=path)

    def rpc_read(self, method, params, deadline):
        call = {'method': method, 'params': params}
        encoded = json.dumps({'jsonrpc': '2.0', 'id': 1, **call}, separators=(',', ':')).encode()
        captured, reply = self.exchange(self.witness_opener, self.witness_url, call, deadline, data=encoded,
                                        headers={'Content-Type': 'application/json', 'Accept': 'application/json'})
        if reply.get('jsonrpc') != '2.0' or type(reply.get('id')) is not int or reply['id'] != 1 or 'error' in reply:
            return captured, None
        return captured, reply.get('result')

    def identity(self, *, deadline=None):
        budget = time.monotonic() + self.policy['max_sample_ms'] / 1000
        deadline = budget if deadline is None else min(budget, deadline)
        config, _ = self.owner_read('/internal/config', deadline)
        source = chain_id = None
        if not self.solana:
            source, _ = self.owner_read(self.chain_route + '/source-evidence', deadline)
            chain_id, _ = self.rpc_read('eth_chainId', [], deadline)
        genesis, _ = (self.rpc_read('getGenesisHash', [], deadline) if self.solana
                      else self.rpc_read('eth_getBlockByNumber', ['0x0', False], deadline))
        return dict(config=config, source_evidence=source, chain_id=chain_id, genesis=genesis)

    def sample(self, *, deadline=None):
        budget = time.monotonic() + self.policy['max_sample_ms'] / 1000
        deadline = budget if deadline is None else min(budget, deadline)
        status, owner = self.owner_read(self.chain_route + '/status', deadline)
        height = ready_height(owner)
        head_slot = head = anchor = head_number = status_after = anchor_after = head_recheck = None
        if self.solana:
            head_slot, head_number = self.rpc_read('getSlot', [SOL_FINALIZED], deadline)
            if type(head_number) is int and 0 <= head_number < 1 << 64:
                head, head_block = self.rpc_read('getBlock', [head_number, SOL_HEADER], deadline)
                if not isinstance(head_block, dict):
                    head_number = None
        else:
            head, head_block = self.rpc_read('eth_getBlockByNumber', [self.policy['confirmation_tag'], False], deadline)
            if isinstance(head_block, dict):
                head_number = quantity(head_block.get('number'))
        if uint(head_number, 1) and uint(height, 1, head_number):
            anchor, _ = (self.rpc_read('getBlock', [height, SOL_HEADER], deadline) if self.solana
                         else self.rpc_read('eth_getBlockByNumber', [hex(height), False], deadline))
            status_after, owner_after = self.owner_read(self.chain_route + '/status', deadline)
            after_height = ready_height(owner_after)
            if uint(after_height, 1, head_number) and after_height not in (height, head_number):
                call = rpc_block(after_height if self.solana else hex(after_height), self.solana)
                anchor_after, _ = self.rpc_read(call['method'], call['params'], deadline)
            if self.policy['confirmation_tag'] in ('latest', 'safe'):
                head_recheck, _ = self.rpc_read('eth_getBlockByNumber', [hex(head_number), False], deadline)
        sample = dict(status=status, head_slot=head_slot, head=head, anchor=anchor,
                      status_after=status_after, head_recheck=head_recheck)
        if anchor_after is not None:
            sample['anchor_after'] = anchor_after
        return sample


def configured_sampler(policy, parser_url, witness_url, token_file, *, started=None, parser_tls=None, owner_pid=None):
    parser_host, parser_port, _ = endpoint(parser_url, policy['parser_url_sha256'], parser=True)
    witness_host, witness_port, witness_local = endpoint(witness_url, policy['witness_url_sha256'])
    require((parser_host, parser_port) != (witness_host, witness_port), 'Parser and witness must use separate endpoints')
    if policy['scope'] == 'FIELD':
        owner_hosts = [parser_host, *(normalized_host(host)[0] for host in policy['source_operators']['owner_hosts'])]
        require(not witness_local and known_rpc_operator(witness_host) not in map(known_rpc_operator, owner_hosts),
                'field witness must use an HTTPS host separate from the approved owner sources')
    return Sampler(policy, parser_url, witness_url, read_token(token_file), started=started, parser_tls=parser_tls,
                   owner_pid=owner_pid)


def wait_for_sample(window, scheduled):
    while True:
        now = time.monotonic()
        wall_ms = time.time_ns() // 1_000_000
        if max(now, scheduled) >= window.end or wall_ms >= window.end_unix_ms:
            return False
        delay = max(scheduled - now, (window.start_unix_ms - wall_ms) / 1000)
        if delay <= 0:
            return True
        time.sleep(min(delay, window.end - now))


def collect(args, policy, *, sampler=None, window=None):
    if sampler is None:
        sampler = configured_sampler(policy, args.parser_url, args.witness_url, args.parser_token_file,
                                     parser_tls=parser_tls_from_args(args), owner_pid=getattr(args, 'owner_pid', None))
    output = args.output
    output.mkdir(mode=0o700)
    if window is not None:
        time.sleep(max(0, window.start - policy['max_sample_ms'] / 1000 - time.monotonic()))
    opening = sampler.identity() if window is None else sampler.identity(deadline=window.start)
    capture = dict(version=1, policy_sha256=args.policy_sha256, opening=opening, samples=[])
    next_sample = window.start if window is not None else None
    for index in range(policy['sample_count']):
        if window is None:
            if index:
                time.sleep(policy['interval_ms'] / 1000)
            sample = sampler.sample()
        else:
            if window.last_sample is not None and index:
                scheduled = window.start + index * (window.last_sample - window.start) / (policy['sample_count'] - 1)
                next_sample = max(next_sample, scheduled)
            if not wait_for_sample(window, next_sample):
                break
            sample = sampler.sample(deadline=window.end)
            # Respect the policy's minimum spacing as recorded on the wire.
            next_offset = sample['status']['started_ms'] + policy['interval_ms']
            next_sample = nextafter(sampler.started + next_offset / 1000, inf)
        capture['samples'].append(sample)
    capture['closing'] = sampler.identity()
    capture_path = output / 'capture.json'
    atomic_json(capture_path, capture)
    require(len(capture['samples']) == policy['sample_count'], 'FIELD_SLO_COLLECTION_WINDOW_EXHAUSTED')
    report = report_capture(policy, capture, args.policy_sha256)
    report['capture_sha256'] = file_identity(capture_path)['sha256']
    atomic_json(output / 'report.json', report)
    return report


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    commands = cli.add_subparsers(dest='command', required=True)
    capture = commands.add_parser('collect')
    capture.add_argument('--parser-url', required=True)
    capture.add_argument('--parser-token-file', type=Path)
    capture.add_argument('--owner-pid', type=int, help='bind every Parser response to this Linux process before HTTP')
    add_parser_tls_arguments(capture)
    capture.add_argument('--witness-url', required=True)
    capture.add_argument('--output', type=Path, required=True)
    replay = commands.add_parser('replay')
    replay.add_argument('--capture', type=Path, required=True)
    replay.add_argument('--capture-sha256', required=True)
    for command in (capture, replay):
        command.add_argument('--policy', type=Path, required=True)
        command.add_argument('--policy-sha256', required=True)
    args = cli.parse_args()
    try:
        policy = pinned_json(args.policy, args.policy_sha256, MAX_POLICY_BYTES)
        validate_policy(policy)
        if args.command == 'collect':
            report = collect(args, policy)
        else:
            raw = pinned_json(args.capture, args.capture_sha256, MAX_CAPTURE_BYTES)
            report = report_capture(policy, raw, args.policy_sha256)
            report['capture_sha256'] = args.capture_sha256
    except (OSError, ValueError, RecursionError) as exc:
        # Endpoint errors and response bodies can include credentials.
        print(f'Parser field evidence rejected ({type(exc).__name__}).', file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0 if report['verdict'] == 'PASS' else 1


if __name__ == '__main__':
    sys.exit(main())
