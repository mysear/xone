#!/usr/bin/env python3
"""Serve one Agave exporter's retention reads from two direct Parser mTLS peers."""

import argparse
from concurrent.futures import ThreadPoolExecutor, wait
import hmac
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import re
import ssl
import stat
import sys
import time


OWNER = 'chain-parser-rust'
SHARED_RECLAMATION_VERSION = 1
LOCAL_PATH = '/source-refs'
# The native reader allows 100 ms for its entire loopback round trip.
QUERY_BUDGET = 0.080
SHA256 = re.compile(r'[0-9a-f]{64}')
SOURCE_ID = re.compile(r'[a-zA-Z0-9_-]{1,128}')
BASE58 = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'
POLICY_FIELDS = {'version', 'owner_assignment_version', 'native_source_ids', 'consumers'}
CONSUMER_FIELDS = {'host', 'port', 'replica_id', 'ca_file', 'cert_file', 'key_file', 'token_file'}
REPORT_FIELDS = {'version', 'chain_key', 'genesis_hash', 'owner_service', 'owner_assignment_version',
                 'replica_id', 'instance_id_sha256', 'native_source_ids', 'protected_blockhashes', 'writer_watermark'}
REFERENCE_FIELDS = {'block', 'canonical_epoch', 'journal_seq', 'schema_version', 'adapter_set_hash',
                    'online_generation', 'scope_hash', 'writer_epoch', 'owner_service', 'owner_assignment_version'}
BLOCK_FIELDS = {'chain_key', 'number_or_slot', 'timestamp_ms', 'hash', 'parent_hash'}


def require(condition):
    if not condition:
        raise ValueError('Invalid Solana source reference configuration or evidence')


def fields(value, names):
    return isinstance(value, dict) and value.keys() == names


def uint(value, minimum=1, maximum=(1 << 64) - 1):
    return type(value) is int and minimum <= value <= maximum


def matches(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def blockhash(value):
    if not isinstance(value, str) or not 32 <= len(value) <= 44:
        return False
    number = 0
    for char in value:
        digit = BASE58.find(char)
        if digit < 0:
            return False
        number = number * 58 + digit
    return (number.bit_length() + 7) // 8 + len(value) - len(value.lstrip('1')) == 32


def bounded_file(path, limit):
    require(stat.S_ISREG(path.stat().st_mode))
    with path.open('rb') as handle:
        value = handle.read(limit + 1)
    require(0 < len(value) <= limit)
    return value


def token(path):
    value = bounded_file(path, 4096).decode('ascii').strip()
    require(bool(value) and all('!' <= char <= '~' for char in value))
    return 'Bearer ' + value


class Consumer:
    def __init__(self, raw, directory):
        require(fields(raw, CONSUMER_FIELDS))
        self.host, self.port, self.replica_id = (raw[key] for key in ('host', 'port', 'replica_id'))
        require(matches(re.compile(r'[a-zA-Z0-9.-]{1,253}'), self.host) and uint(self.port, 1, 65_535)
                and isinstance(self.replica_id, str) and bool(self.replica_id))
        ca, cert, key, auth = (directory / raw[name] for name in ('ca_file', 'cert_file', 'key_file', 'token_file'))
        self.tls = ssl.create_default_context(cafile=ca)
        self.tls.minimum_version = ssl.TLSVersion.TLSv1_2
        self.tls.load_cert_chain(cert, key, password=lambda: '')
        self.authorization = token(auth)
        self.connection = None

    def read(self, path, max_bytes, deadline):
        timeout = deadline - time.monotonic()
        if timeout <= 0:
            raise TimeoutError()
        if self.connection is None:
            self.connection = http.client.HTTPSConnection(self.host, self.port, context=self.tls, timeout=timeout)
        connection = self.connection
        connection.timeout = timeout
        if connection.sock is not None:
            connection.sock.settimeout(timeout)
        try:
            connection.request('GET', path, headers={'Authorization': self.authorization, 'Cache-Control': 'no-cache'})
            with connection.getresponse() as response:
                require(response.status == 200)
                body = response.read(max_bytes + 1)
            require(0 < len(body) <= max_bytes and time.monotonic() <= deadline)
            return json.loads(body)
        except (OSError, ValueError, http.client.HTTPException, RecursionError):
            connection.close()
            self.connection = None
            raise


class Bridge:
    def __init__(self, source_file, policy_file):
        source = json.loads(bounded_file(source_file, 4 << 20))
        policy = json.loads(bounded_file(policy_file, 128 << 10))
        require(isinstance(source, dict) and source.get('shared_reclamation') is True)
        endpoint = re.fullmatch(r'http://127\.0\.0\.1:([0-9]{1,5})/source-refs', source['refs_endpoint'])
        require(endpoint is not None and uint(int(endpoint[1]), 1, 65_535))
        self.port = int(endpoint[1])
        self.chain, self.genesis, self.max_bytes = (source[key] for key in ('chain_key', 'genesis_hash', 'max_bytes'))
        require(matches(re.compile(r'solana:[a-zA-Z0-9_-]{1,128}'), self.chain)
                and blockhash(self.genesis) and uint(self.max_bytes, 1, 32 << 20))
        local_token = Path(source['refs_token_file'])
        require(local_token.is_absolute())
        self.authorization = token(local_token)
        require(fields(policy, POLICY_FIELDS) and uint(policy['version'], 1, 1)
                and uint(policy['owner_assignment_version']))
        self.assignment = policy['owner_assignment_version']
        ids = policy['native_source_ids']
        require(isinstance(ids, list) and len(ids) == 2 and all(matches(SOURCE_ID, value) for value in ids)
                and ids[0] != ids[1] and source['source_id'] in ids)
        self.source_ids = sorted(ids)
        require(isinstance(policy['consumers'], list) and len(policy['consumers']) == 2)
        self.consumers = [Consumer(raw, policy_file.parent) for raw in policy['consumers']]
        require(len({(peer.host.lower().rstrip('.'), peer.port) for peer in self.consumers}) == 2
                and len({peer.replica_id for peer in self.consumers}) == 2)
        self.path = f'/internal/chains/{self.chain}/source-reclamation-refs'
        self.executor = ThreadPoolExecutor(max_workers=2)
        self.pending = ()

    def report(self, peer, report):
        require(fields(report, REPORT_FIELDS) and uint(report['version'], 1, 1)
                and report['chain_key'] == self.chain and report['genesis_hash'] == self.genesis
                and report['owner_service'] == OWNER and report['replica_id'] == peer.replica_id
                and uint(report['owner_assignment_version'], self.assignment, self.assignment)
                and report['native_source_ids'] == self.source_ids and matches(SHA256, report['instance_id_sha256']))
        refs = report['protected_blockhashes']
        require(isinstance(refs, list) and all(blockhash(value) for value in refs))
        watermark = report['writer_watermark']
        if watermark is None:
            return report['instance_id_sha256'], refs, None
        require(fields(watermark, {'source_id', 'reference'}) and watermark['source_id'] in self.source_ids)
        reference = watermark['reference']
        require(fields(reference, REFERENCE_FIELDS) and reference['owner_service'] == OWNER
                and uint(reference['owner_assignment_version'], self.assignment, self.assignment)
                and all(uint(reference[key]) for key in ('canonical_epoch', 'journal_seq', 'schema_version',
                                                        'online_generation', 'writer_epoch'))
                and all(matches(SHA256, reference[key]) for key in ('adapter_set_hash', 'scope_hash')))
        block = reference['block']
        require(fields(block, BLOCK_FIELDS) and block['chain_key'] == self.chain
                and uint(block['number_or_slot']) and uint(block['timestamp_ms'], 0)
                and blockhash(block['hash']) and blockhash(block['parent_hash']) and block['hash'] in refs)
        return report['instance_id_sha256'], refs, block['number_or_slot']

    def collect(self):
        refused = self.result([], 0, False)
        if any(not task.done() for task in self.pending):
            # A timed-out read may still be blocked in DNS or TLS. Do not queue more work.
            return refused
        deadline = time.monotonic() + QUERY_BUDGET
        self.pending = [self.executor.submit(peer.read, self.path, self.max_bytes, deadline) for peer in self.consumers]
        _, incomplete = wait(self.pending, timeout=max(0, deadline - time.monotonic()))
        if incomplete:
            return refused
        try:
            first, second = [self.report(peer, task.result()) for peer, task in zip(self.consumers, self.pending)]
            slots = [row[2] for row in (first, second) if row[2] is not None]
            require(first[0] != second[0] and len(slots) == 1)
            answer = self.result(sorted(set(first[1]) | set(second[1])), slots[0], True)
            require(len(answer) <= self.max_bytes and time.monotonic() <= deadline)
            return answer
        except (OSError, ValueError, TypeError, http.client.HTTPException, RecursionError):
            return refused

    def result(self, hashes, slot, allowed):
        return json.dumps(dict(chain_key=self.chain, protected_blockhashes=hashes, committed_slot=slot,
                               gc_permitted=allowed, shared_reclamation_version=SHARED_RECLAMATION_VERSION),
                          separators=(',', ':')).encode('ascii')


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    timeout = 0.1

    def do_GET(self):
        bridge = self.server.bridge
        if self.path != LOCAL_PATH:
            self.send_error(404)
        elif not hmac.compare_digest(self.headers.get('Authorization', '').encode('iso-8859-1'),
                                     bridge.authorization.encode('ascii')):
            self.send_error(401)
        else:
            body = bridge.collect()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.send_header('Content-Type', 'application/json')
            self.send_header('Cache-Control', 'no-store')
            self.send_header('Connection', 'close')
            self.end_headers()
            self.close_connection = True
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass

    def log_message(self, *_):
        # Endpoints and credentials are private deployment inputs.
        pass


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--source-config', type=Path, required=True)
    cli.add_argument('--consumers', type=Path, required=True)
    args = cli.parse_args()
    try:
        bridge = Bridge(args.source_config, args.consumers)
        with HTTPServer(('127.0.0.1', bridge.port), Handler) as server:
            server.bridge = bridge
            server.serve_forever()
    except (OSError, ValueError, TypeError, KeyError, RecursionError):
        print('Solana source reference bridge configuration or listener rejected.', file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        return 130
    return 0


if __name__ == '__main__':
    sys.exit(main())
