#!/usr/bin/env python3
from configuration import (PARSER_FAULT_BINARIES, config_for, process_binary_key, sample_for,
                           save_config, service_command)
"""Synthetic EVM forks, real PG/Kafka and both independent router replicas.

The two loopback RPC endpoints validate protocol behavior, not independence of
real chain providers or production chain correctness.
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from http.client import HTTPException, HTTPSConnection
from pathlib import Path
import argparse
import base64
from contextlib import nullcontext
from types import SimpleNamespace
import hashlib
import json
import re
import secrets
import os
import shutil
import signal
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

from receipt_reference import EMPTY_ROOT, seal_receipts
from infrastructure import Infrastructure, ROOT, port
from smoke import http, quote, wait_scope
from kafka_smoke import wait

OUT = ROOT / 'integration/artifacts/local'
TOKEN0 = '0x' + '01' * 20
TOKEN1 = '0x' + '02' * 20
POOL = '0x' + '03' * 20
GENESIS = '0x' + '99' * 32


def process_binary_digests(commands):
    paths = sorted({Path(command[0]) for command in commands.values()})
    digests = {}
    for path in paths:
        with path.open('rb') as binary:
            digests[process_binary_key(path)] = hashlib.file_digest(binary, 'sha256').hexdigest()
    return digests


class Chain:
    pool_address = POOL
    pair_identity = None

    def __init__(self):
        self.head = 100
        self.branch = 0
        self.fork_start = 101
        self.disagree = False
        self.unavailable = False
        self.complex_block = None
        self.hold = False
        self.release = threading.Event()
        self.timestamp = int(time.time())

    def block(self, number, secondary=False):
        def digest(n):
            branch = self.branch if n >= self.fork_start else 0
            return '0x' + hashlib.sha256(f'{branch}/{n}'.encode()).hexdigest()
        block = {'number': hex(number), 'hash': GENESIS if number == 0 else digest(number),
                 'parentHash': digest(max(0, number - 1)), 'timestamp': hex(self.timestamp), 'transactions': []}
        if number > 0:
            block['transactions'] = ['0x' + hashlib.sha256(('tx/' + block['hash']).encode()).hexdigest()]
        block['receiptsRoot'] = self.receipt(block)[0] if number else EMPTY_ROOT
        if secondary and self.disagree and number != 0:
            block['hash'] = '0x' + 'ff' * 32
        return block

    def receipt(self, block):
        number = int(block['number'], 16)
        branch = self.branch if number >= self.fork_start else 0
        logs = []
        if branch != 2:
            price = (20 if number == 101 else 100) if branch == 0 else (30 if number == 101 else 40)
            logs = [{'blockHash': block['hash'], 'transactionHash': block['transactions'][0], 'transactionIndex': '0x0',
                     'logIndex': '0x0', 'removed': False, 'address': self.pool_address,
                     'topics': ['0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822', '0x' + '00' * 32, '0x' + '00' * 32],
                     'data': '0x' + f'{1:064x}{(1 if self.complex_block == number else 0):064x}{0:064x}{price:064x}'}]
        root, receipts = seal_receipts([{'blockHash': block['hash'], 'transactionHash': block['transactions'][0], 'transactionIndex': '0x0', 'logs': logs}])
        return root, receipts[0]

    def provider(self, secondary):
        chain = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                query = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                method, params = query['method'], query['params']
                error = None
                result = None
                if method == 'eth_chainId':
                    result = '0x7a69'
                elif method == 'eth_getBlockByNumber':
                    number = chain.head if params[0] in ['latest', 'safe', 'finalized'] else int(params[0], 16)
                    if params[0] == 'latest':
                        number = getattr(chain, 'latest', chain.head)
                    if chain.hold and number == chain.fork_start - 1 and chain.branch:
                        chain.release.wait(timeout=8)
                    result = chain.block(number, secondary)
                elif method == 'eth_getTransactionReceipt':
                    known = [chain.block(n) for n in range(1, chain.head + 1)]
                    block = next((b for b in known if params[0] in b['transactions']), None)
                    if block is not None:
                        result = chain.receipt(block)[1]
                elif method == 'eth_call' or (method == 'eth_getCode' and chain.pair_identity is not None):
                    anchor = params[1]
                    canonical = {chain.block(n)['hash']: n for n in range(chain.head + 1)}
                    if anchor.get('requireCanonical') is not True or anchor.get('blockHash') not in canonical:
                        error = {'code': -32000, 'message': 'not canonical'}
                    elif chain.pair_identity is not None and (method == 'eth_getCode' or params[0]['data'] != '0x0902f1ac'):
                        target = params[0] if method == 'eth_getCode' else params[0]['to']
                        selector = method if method == 'eth_getCode' else params[0]['data']
                        if target == chain.pool_address and selector in chain.pair_identity:
                            result = chain.pair_identity[selector]
                        else:
                            error = {'code': -32602, 'message': 'unrecorded pair identity request'}
                    else:
                        selector = params[0]['data']
                        if selector in ['0x0dfe1681', '0xd21220a7']:
                            result = '0x' + (TOKEN0 if selector == '0x0dfe1681' else TOKEN1)[2:].rjust(64, '0')
                        else:
                            number = canonical[anchor['blockHash']]
                            branch = chain.branch if number >= chain.fork_start else 0
                            result = '0x' + f'{1000000 + branch * 1000 + number:064x}{1000000:064x}{0:064x}'
                else:
                    error = {'code': -32601, 'message': 'unsupported fixture method'}
                if chain.unavailable:
                    error = {'code': -32001, 'message': 'fixture temporary outage'}
                response = {'jsonrpc': '2.0', 'id': query['id']}
                response.update({'error': error} if error else {'result': result})
                raw = json.dumps(response).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        return server


def await_condition(predicate, message, timeout=25):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if result := predicate():
                return result
        except (OSError, ValueError):
            pass
        time.sleep(.05)
    raise RuntimeError(message)


class RouterConsumptionEvidence:
    chain = 'evm:31337'
    topic = 'canonical.evm-31337.v1'
    route = f'/internal/chains/{chain}/replica-evidence'
    body_limit = 1 << 20

    def __init__(self, root, used_ports):
        from tls_authority_fixture import TLSAuthorityFixture

        authority = TLSAuthorityFixture(router_peer_tls=True)
        authority.directory, authority.peer_directory = root / 'pkifiles', root / 'router-peer-pki'
        for directory in (authority.directory, authority.peer_directory):
            directory.mkdir(mode=0o700)
        authority._certificates()
        self.server = authority.peer_tls_fields('server')
        client = authority.peer_tls_fields('client')
        self.ca_only = ssl.create_default_context(cafile=client['ca_file'])
        self.client = ssl.create_default_context(cafile=client['ca_file'])
        self.client.load_cert_chain(client['cert_file'], client['key_file'])
        self.used_ports = set(used_ports)
        self.listeners = {}
        self.latest = {}
        self.native_topic_id = None
        self.observations = []
        self.old_owner_checks = []
        self.privacy_checks = {}

    def configure(self, alias, config):
        listener_port = port()
        while listener_port in self.used_ports:
            listener_port = port()
        self.used_ports.add(listener_port)
        token = secrets.token_urlsafe(32)
        self.listeners[alias] = dict(port=listener_port, token=token, public_token=config['api']['auth_token'])
        config['api']['checkpoint_peer'] = dict(listen=f'127.0.0.1:{listener_port}', tls=self.server, auth_token=token)

    def read(self, alias, *, credential='private', certificate=True, host='localhost'):
        listener = self.listeners[alias]
        token = {'private': listener['token'], 'public': listener['public_token'], 'missing': None}[credential]
        headers = {'Authorization': f'Bearer {token}'} if token is not None else {}
        connection = HTTPSConnection(host, listener['port'], context=self.client if certificate else self.ca_only, timeout=2)
        started = time.time_ns()
        try:
            connection.request('GET', self.route, headers=headers)
            with connection.getresponse() as response:
                body = response.read(self.body_limit + 1)
                status = response.status
        except (OSError, HTTPException) as error:
            return dict(http_status=None, tls_reason=getattr(error, 'reason', None),
                        certificate_verify_code=getattr(error, 'verify_code', None))
        finally:
            connection.close()
        if len(body) > self.body_limit:
            raise RuntimeError(f'{alias} replica evidence exceeds response budget')
        return dict(method='GET', path=self.route, http_status=status, started_unix_ns=started,
                    finished_unix_ns=time.time_ns(), body_sha256=hashlib.sha256(body).hexdigest(),
                    body_base64=base64.b64encode(body).decode('ascii'), body=json.loads(body))

    def verify_private(self, alias, request):
        for credential in ('missing', 'public'):
            rejected = self.read(alias, credential=credential)
            if rejected['http_status'] != 401 or rejected['body'].get('error') != 'UNAUTHORIZED':
                raise RuntimeError(f'{alias} accepted {credential} bearer on the private replica evidence route')
        no_cert = self.read(alias, certificate=False)
        wrong_host = self.read(alias, host='127.0.0.1')
        public_status, _ = request(alias, self.route)
        if (no_cert['http_status'] is not None or no_cert['tls_reason'] not in (
                'TLSV13_ALERT_CERTIFICATE_REQUIRED', 'SSLV3_ALERT_BAD_CERTIFICATE', 'SSLV3_ALERT_HANDSHAKE_FAILURE')
                or wrong_host['http_status'] is not None or wrong_host['certificate_verify_code'] not in (62, 64)
                or public_status != 404):
            raise RuntimeError(f'{alias} replica evidence escaped its private mTLS listener')
        self.privacy_checks[alias] = dict(no_bearer_http_status=401, wrong_bearer_http_status=401,
                                           missing_certificate_tls_reason=no_cert['tls_reason'],
                                           wrong_hostname_verify_code=wrong_host['certificate_verify_code'],
                                           public_http_status=public_status)

    def ready(self, alias, phase, reference, request):
        def exact_sample():
            wire = self.read(alias)
            if wire['http_status'] != 200:
                return None
            body = wire['body']
            version = body.get('version')
            topic_id = body.get('topic_id')
            if (type(version) is not int or version not in (1, 2)
                    or version == 1 and 'topic_id' in body
                    or version == 2 and (not isinstance(topic_id, str)
                                         or re.fullmatch('[0-9a-f]{32}', topic_id) is None or topic_id == '0' * 32)):
                raise RuntimeError(f'{alias} returned malformed Kafka topic identity during {phase}')
            if self.latest and topic_id != self.native_topic_id:
                raise RuntimeError(f'{alias} changed Kafka topic identity during {phase}')
            observed = body.get('reference')
            previous = self.latest.get(alias)
            if previous is not None:
                previous_ref = previous['reference']
                fence_fields = ('journal_seq', 'writer_epoch', 'canonical_epoch', 'online_generation')
                if (not isinstance(observed, dict)
                        or any(type(observed.get(key)) is not int or observed[key] < previous_ref[key] for key in fence_fields)
                        or observed['journal_seq'] == previous_ref['journal_seq'] and observed != previous_ref):
                    raise RuntimeError(f'{alias} exposed a regressed replica reference during {phase}')
            return wire if observed == reference else None

        wire = await_condition(exact_sample, f'{alias} did not expose the exact private evidence during {phase}')
        body = wire['body']
        config_code, expected_config = request(alias, '/internal/config')
        cursor = body.get('cursor', {})
        if (body.get('chain_key') != self.chain or body.get('ready') is not True
                or body.get('readiness_scope') != 'LOCAL_QUOTE_SCOPE' or config_code != 200
                or not isinstance(expected_config.get('release'), str) or body.get('config') != expected_config
                or any(not isinstance(expected_config.get(key), str) or not re.fullmatch('[0-9a-f]{64}', expected_config[key])
                       for key in ('public_hash', 'economic_hash'))
                or cursor.get('topic') != self.topic or type(cursor.get('partition')) is not int or cursor['partition'] != 0
                or type(cursor.get('offset')) is not int or cursor['offset'] <= 0
                or not isinstance(body.get('quote_view_id'), str) or not body['quote_view_id']
                or type(body.get('graph_version')) is not int or body['graph_version'] < 0
                or type(body.get('scope_pool_count')) is not int or body['scope_pool_count'] < 1
                or not isinstance(body.get('history_gaps'), list)):
            raise RuntimeError(f'{alias} returned malformed private replica evidence during {phase}')
        previous = self.latest.get(alias)
        if previous is not None:
            old_offset = previous['cursor']['offset']
            if (reference == previous['reference'] and cursor['offset'] != old_offset
                    or reference != previous['reference'] and cursor['offset'] <= old_offset):
                raise RuntimeError(f'{alias} cursor did not track reference changes during {phase}')
        self.latest[alias] = body
        self.native_topic_id = body.get('topic_id')
        self.observations.append(dict(router=alias, phase=phase, wire=wire))

    def unavailable(self, alias, phase):
        wire = self.read(alias)
        if (wire['http_status'] != 503 or wire['body'].get('error') != 'CHAIN_NOT_READY'
                or not {'reference', 'cursor', 'snapshot_ref'}.isdisjoint(wire['body'])):
            raise RuntimeError(f'{alias} served private replica evidence during {phase}')
        self.observations.append(dict(router=alias, phase=phase, wire=wire))

    def report(self):
        return dict(scope='LOCAL_CONTROLLED_ROUTER_CONSUMPTION', transport='kafka',
                    private_listener='LOCAL_MTLS', router_checks=self.privacy_checks,
                    observations=self.observations, old_owner_checks=self.old_owner_checks,
                    native_topic_id=self.native_topic_id)


def run_parser_faults(chain, request, bootstrap_code, start, stop, processes, *, cold_start, router_consumption=None):
    chain_path = '/internal/chains/evm:31337'
    routers = ['router1', 'router2']
    checks = []

    def require(condition, reason):
        if not condition:
            raise RuntimeError(reason)

    def block_ref(height):
        raw = chain.block(height)
        return {'chain_key': 'evm:31337', 'number_or_slot': height, 'hash': raw['hash'],
                'parent_hash': raw['parentHash'], 'timestamp_ms': int(raw['timestamp'], 16) * 1000}

    def ready_ref(alias, block):
        code, body = request(alias, chain_path + '/status')
        reference = body.get('snapshot_ref', {})
        if code == 200 and body.get('ready') is True and reference.get('block') == block:
            return reference
        return None

    def expect_replicas(reference, phase):
        for alias in routers:
            await_condition(lambda: ready_ref(alias, reference['block']) == reference,
                            f'{alias} did not apply the exact Parser reference')
            if router_consumption is not None:
                router_consumption.ready(alias, phase, reference, request)

    def router_revoked(alias):
        code, body = request(alias, chain_path + '/status')
        return code == 503 and body.get('error') == 'CHAIN_NOT_READY' and 'snapshot_ref' not in body

    def other_chain_ready(alias):
        code, body = request(alias, '/internal/chains/solana:localnet/status')
        return code == 200 and body.get('ready') is True

    def require_other_chain_ready():
        for alias in routers:
            require(other_chain_ready(alias), f'{alias} withdrew the unaffected Solana scope')

    def owner_closed(alias):
        status_code, status_body = request(alias, chain_path + '/status')
        baseline_status, baseline_body = request(alias, chain_path + '/baseline')
        return (status_code == 200 and status_body.get('ready') is False
                and request(alias, '/health/ready')[0] == 503
                and baseline_status == 503 and baseline_body.get('error') == 'CHAIN_NOT_READY'
                and bootstrap_code(alias) == 503)

    def journal(alias, after):
        code, records = request(alias, chain_path + '/journal?after=' + str(after))
        require(code == 200 and isinstance(records, list), f'{alias} journal is unreadable')
        return records

    def capture_fenced_old_owner(phase):
        if router_consumption is not None:
            status, body = request('go', chain_path + '/status')
            baseline, baseline_body = request('go', chain_path + '/baseline')
            bootstrap = bootstrap_code('go')
            require(status == 200 and body.get('ready') is False and body.get('readiness_scope') == 'PARSER_STATE_SCOPE'
                    and baseline == bootstrap == 503 and baseline_body.get('error') == 'CHAIN_NOT_READY',
                    'resumed old owner served a fenced snapshot')
            router_consumption.old_owner_checks.append(dict(phase=phase, status_http_status=status, status=body,
                                                           baseline_http_status=baseline, baseline=baseline_body,
                                                           bootstrap_http_status=bootstrap))

    chain.head = 102
    before = await_condition(lambda: ready_ref('go', block_ref(102)), 'Parser did not commit block 102')
    expect_replicas(before, 'before_fault')
    if router_consumption is not None:
        for alias in routers:
            router_consumption.verify_private(alias, request)
    tail = journal('go', before['journal_seq'] - 2)
    require(len(tail) == 2 and [row['kind'] for row in tail] == ['BLOCK_COMMIT'] * 2
            and [row['reference']['block'] for row in tail] == [block_ref(101), block_ref(102)]
            and tail[-1]['reference'] == before
            and all(len(row['normalized_facts']['blocks']) == 1
                    and row['normalized_facts']['blocks'][0]['block'] == row['reference']['block']
                    and len(row['normalized_facts']['blocks'][0]['swaps']) == 1 for row in tail),
            'Parser journal did not persist the fixture block references and swap facts')
    checks.append('normal-owner-persists-consecutive-blocks-and-receipt-facts')

    chain.unavailable = True
    for alias in routers:
        await_condition(lambda: router_revoked(alias), f'{alias} kept serving the withdrawn EVM scope')
        if router_consumption is not None:
            router_consumption.unavailable(alias, 'source_revoked')
    await_condition(lambda: owner_closed('go'), 'Parser did not withdraw baseline and bootstrap during source failure')
    require_other_chain_ready()
    revoked_ref = dict(before, journal_seq=before['journal_seq'] + 1)

    def durable_revocation():
        records = journal('go', before['journal_seq'])
        if not records:
            return None
        require(len(records) == 1 and records[0]['kind'] == 'ONLINE_SCOPE_REVOKED'
                and records[0]['reference'] == revoked_ref,
                f'wrong durable scope revocation after sequence {before["journal_seq"]}: '
                f'{[(row["kind"], row["reference"]) for row in records]}')
        return records

    revoked_records = await_condition(durable_revocation, 'source failure did not persist the exact scope revocation')
    checks.append('durable-revocation-withdraws-the-affected-router-scopes-only')

    stop('go', kill=True)
    start('go')

    def closed_restart():
        code = processes['go'].poll()
        if code is not None:
            require(code != 0, 'outage restart exited successfully without serving')
            return 'rejected_startup'
        if request('go', '/health/startup')[0] == 200:
            require(owner_closed('go'), 'restart exposed a revoked Parser scope during the outage')
            require(journal('go', before['journal_seq']) == revoked_records,
                    'unready restart lost the persisted revocation')
            return 'alive_unready'
        return None

    outage_restart = await_condition(closed_restart, 'could not observe fail-closed outage restart', timeout=40)
    require(all(router_revoked(alias) for alias in routers), 'outage restart revived a Router scope')
    stop('go')
    chain.head = 106
    chain.unavailable = False
    start('go')
    recovered = await_condition(lambda: ready_ref('go', block_ref(106)),
                                'same-disk restart did not recover from the verified current head', timeout=40)
    expect_replicas(recovered, 'same_disk_recovery')
    recovered_records = journal('go', before['journal_seq'])
    require(len(recovered_records) == 2 and recovered_records[0] == revoked_records[0]
            and recovered_records[1]['kind'] == 'ONLINE_BASELINE_COMMIT'
            and recovered_records[1]['reference'] == recovered
            and recovered['journal_seq'] == revoked_ref['journal_seq'] + 1
            and recovered['canonical_epoch'] == before['canonical_epoch']
            and recovered['online_generation'] > before['online_generation']
            and recovered['writer_epoch'] > before['writer_epoch'],
            'same-disk recovery hid the durable revocation or invented a fork')
    _, current = request('go', chain_path + '/status')
    require(any(gap['from'] <= 103 and gap['to'] >= 105 for gap in current['history_gaps']),
            'same-disk recovery hid the skipped historical blocks')
    checks.append('same-disk-restart-preserves-revocation-and-recovers-current-head-with-history-gap')

    start('go-standby')
    await_condition(lambda: owner_closed('go-standby'), 'standby exposed state while the primary held the lease')
    takeover_started = time.monotonic()
    processes['go'].send_signal(signal.SIGSTOP)
    takeover = await_condition(lambda: ready_ref('go-standby', block_ref(106)),
                               'separate standby did not take over the expired lease', timeout=40)
    expect_replicas(takeover, 'promoted')
    require(takeover['writer_epoch'] > recovered['writer_epoch']
            and takeover['online_generation'] > recovered['online_generation']
            and takeover['canonical_epoch'] == recovered['canonical_epoch']
            and takeover['journal_seq'] > recovered['journal_seq'],
            'standby did not advance the owner fence on the same canonical branch')
    takeover_ms = round((time.monotonic() - takeover_started) * 1000)
    processes['go'].send_signal(signal.SIGCONT)
    await_condition(lambda: request('go', '/health/live')[0] == 200, 'old owner did not resume as a live process')
    require(owner_closed('go'), 'resumed old owner still exposes current state')
    require(journal('go', recovered['journal_seq']) == [], 'old owner appended records after losing the fence')
    if router_consumption is not None:
        capture_fenced_old_owner('old_resumed')
        expect_replicas(takeover, 'old_resumed')

    chain.head = 108
    final = await_condition(lambda: ready_ref('go-standby', block_ref(108)),
                            'new owner failed to extend the canonical journal')
    expect_replicas(final, 'new_owner_advanced')
    after_takeover = journal('go-standby', takeover['journal_seq'])
    require(len(after_takeover) == 2 and [row['kind'] for row in after_takeover] == ['BLOCK_COMMIT'] * 2
            and [row['reference']['block'] for row in after_takeover] == [block_ref(107), block_ref(108)]
            and final['journal_seq'] == takeover['journal_seq'] + 2
            and final['writer_epoch'] == takeover['writer_epoch']
            and final['online_generation'] == takeover['online_generation']
            and final['canonical_epoch'] == takeover['canonical_epoch']
            and after_takeover[-1]['reference'] == final,
            'new owner journal does not contain the fenced consecutive recovery blocks')
    require(owner_closed('go') and journal('go', recovered['journal_seq']) == [],
            'old owner resumed state or publication while the new owner advanced')
    capture_fenced_old_owner('new_owner_advanced')
    checks.append('old-process-resumes-fenced-while-only-the-new-owner-advances')

    stop('router1', kill=True)
    if router_consumption is not None:
        cold_start('router1', fenced_only=True)
        await_condition(lambda: other_chain_ready('router1'), 'cold Router could not restore the unaffected Solana scope')
        require(router_revoked('router1'), 'cold Router accepted a snapshot from the fenced old Go owner')
        router_consumption.unavailable('router1', 'cold_fenced_source')
        stop('router1', kill=True)
    cold_start('router1')
    expect_replicas(final, 'cold_router_restart')
    require_other_chain_ready()
    checks.append('cold-router-recovers-the-exact-new-owner-reference')
    chain.hold = True
    chain.fork_start = 107
    chain.branch = 1
    try:
        for alias in routers:
            await_condition(lambda: router_revoked(alias), f'{alias} kept serving the abandoned branch')
            if router_consumption is not None:
                router_consumption.unavailable(alias, 'fork_revoked')
        await_condition(lambda: owner_closed('go-standby'), 'new owner served state during rollback')
        require_other_chain_ready()
    finally:
        chain.hold = False
        chain.release.set()
    replacement = await_condition(lambda: ready_ref('go-standby', block_ref(108)),
                                  'new owner did not commit the replacement branch', timeout=40)
    expect_replicas(replacement, 'fork_replacement')
    rollback = journal('go-standby', final['journal_seq'])
    require([row['kind'] for row in rollback] == ['ONLINE_SCOPE_REVOKED', 'REORG_BEGIN', 'REORG_COMMIT']
            and [row['reference']['journal_seq'] for row in rollback] == [final['journal_seq'] + i for i in (1, 2, 3)]
            and rollback[-1]['reference'] == replacement
            and replacement['canonical_epoch'] == final['canonical_epoch'] + 1
            and replacement['writer_epoch'] == final['writer_epoch']
            and replacement['online_generation'] == final['online_generation'],
            'fork recovery did not publish the exact rollback and replacement fences')
    facts = rollback[-1]['normalized_facts']
    orphaned = [row['reference']['block'] for row in reversed(after_takeover)]
    require(facts['reverted_blocks'] == orphaned
            and [block['block'] for block in facts['blocks']] == [block_ref(107), block_ref(108)]
            and all(len(block['swaps']) == 1 and block['swaps'][0]['amount1_out'] == '40'
                    for block in facts['blocks']), 'fork recovery did not replace the orphaned receipt facts')
    require(owner_closed('go') and journal('go', recovered['journal_seq']) == [],
            'old owner regained publication authority during the new owner fork')
    capture_fenced_old_owner('fork_replacement')
    checks.append('fork-withdraws-both-router-scopes-and-replaces-orphaned-blocks')
    return {'checks': checks, 'scope': 'PARSER_STATE_READINESS_AND_FENCING',
            'outage_restart': outage_restart, 'takeover_ms': takeover_ms,
            'before_failure': before, 'revocation': revoked_ref, 'same_disk_recovery': recovered,
            'standby_takeover': takeover, 'final_reference': replacement,
            'persisted_revocation_record': revoked_records[0], 'post_takeover_records': after_takeover,
            'rollback_records': rollback,
            'unaffected_scope_source': 'fixture-parser-rust',
            'local_controlled_sources': True, 'independent_physical_failure_domains_verified': False}


def run(transport, *, parser_only=False, fault_binaries=None, parser_router_consumption=False):
    if parser_only and transport != 'kafka':
        raise RuntimeError('Parser-only fencing requires PostgreSQL and Kafka')
    if parser_router_consumption and not parser_only:
        raise RuntimeError('Router consumption evidence requires the Parser-only Kafka scenario')
    profile = 'synthetic-parser-faults-kafka' if parser_only else 'synthetic-evm-fork-' + transport
    report = {'profile': profile, 'production_ready': False, 'checks': []}
    if transport == 'kafka' and not parser_only:
        cargo = Path.home() / '.cargo/bin/cargo'
        reader_test = [str(cargo), '+1.90.0', 'test', '--locked', '-p', 'xone-quote-api', '--lib']
        env = os.environ.copy()
        env['PATH'] = str(cargo.parent) + os.pathsep + env['PATH']
        build_log = OUT / 'reorg-reader-build.log'
        with build_log.open('w') as stream:
            build = subprocess.run([*reader_test, '--no-run'], cwd=ROOT / 'dex-router',
                                   env=env, stdout=stream, stderr=subprocess.STDOUT, timeout=1800)
        if build.returncode:
            raise RuntimeError(f'Kafka reader recovery test build failed. See {build_log}')

    chain = Chain()
    providers = [chain.provider(False), chain.provider(True)]
    processes, logs = {}, {}
    try:
        with (Infrastructure() if transport == 'kafka' else nullcontext(SimpleNamespace(broker='127.0.0.1:9092', dsnfile=''))) as infra, tempfile.TemporaryDirectory(prefix='xone-reorg-') as folder:
            if transport == 'kafka' and not parser_only:
                env['XONE_TEST_KAFKA_BROKER'] = infra.broker
                command = [*reader_test, 'kafka_poll_failure_between_barrier_and_commit_resumes_exact_applied_cursor',
                           '--', '--nocapture']
                result = subprocess.run(command, cwd=ROOT / 'dex-router', env=env, capture_output=True, text=True, timeout=90)
                (OUT / 'reorg-reader-recovery.log').write_text(result.stdout + result.stderr)
                if result.returncode:
                    raise RuntimeError('Kafka reader recovery regression failed: ' + (result.stdout + result.stderr)[-3000:])
                report['checks'].append('kafka-poll-failure-after-begin-resumes-applied-cursor-and-matching-commit-without-restart')
            # Infrastructure startup is not simulated chain downtime. Anchor
            # the frozen RPC fixture only when services are about to start.
            chain.timestamp = int(time.time())
            root = Path(folder)
            token = secrets.token_urlsafe(32)
            names = {'go': 'chain-parser-go', 'rust': 'chain-parser-rust', 'router1': 'dex-router', 'router2': 'dex-router'}
            if parser_only:
                names['go-standby'] = 'chain-parser-go'
            ports = {alias: port() for alias in names}
            configs = {}
            sources = [f'http://127.0.0.1:{ports[a]}' for a in names if names[a] != 'dex-router']
            router_consumption = RouterConsumptionEvidence(root, ports.values()) if parser_router_consumption else None
            for alias, name in names.items():
                directory=root/alias
                service=config_for(name,directory,token,ports[alias])
                if name=='chain-parser-go':
                    service['chains'][0].update(genesis_hash=GENESIS,confirmation_tag='latest',auto_reorg_window=2,
                        rpc_urls=[f'http://127.0.0.1:{p.server_port}' for p in providers],
                        pools=[{'id':POOL,'protocol':'uniswap-v2','token0':TOKEN0,'token1':TOKEN1,
                                'fee_numerator':3,'fee_denominator':1000,'program_id':'','accounts':[]}])
                elif alias=='rust':sample_for('solana:localnet',directory/'fixtures',chain.timestamp*1000)
                service['journal'].update(transport=transport,source_urls=sources,poll_interval_ms=100,request_timeout_ms=10000)
                service['journal']['kafka'].update(brokers=[infra.broker],topics={'evm:31337':'canonical.evm-31337.v1','solana:localnet':'canonical.solana-localnet.v1'},replica_id=alias,transaction_timeout_ms=4000)
                service['control'].update(backend='disabled' if name=='dex-router' or transport!='kafka' else 'postgres',dsn_file='' if name=='dex-router' else str(infra.dsnfile),instance_id=alias,lease_ttl_ms=30000,renewal_ms=1000,min_commit_remaining_ms=7000)
                if parser_only:
                    service['journal']['kafka']['transaction_timeout_ms'] = 2000
                    service['control'].update(lease_ttl_ms=8000, renewal_ms=500, min_commit_remaining_ms=3000)
                service['logging']['level']='debug';service['startup']['max_baseline_age_ms']=120000
                if name == 'dex-router':
                    service['routing'].update(max_state_age_ms=120000, quote_ttl_ms=60000)
                    if router_consumption is not None:
                        router_consumption.configure(alias, service)
                configs[alias]=save_config(directory/'config',service)

            analysis_runs=0
            if transport=='kafka' and not parser_only:
                value=json.loads(configs['go'].read_text())
                value['service'].update(role='analytics',mode='journal')
                value['state']['path']=str(root/'analytics/state')
                value['chains'][0].update(analysis_interval_ms=60000,rpc_urls=[])
                value['control'].update(backend='disabled',dsn_file='')
                analysis_config=save_config(root/'analytics/config',value)

            def analyze(expect_success=True):
                nonlocal analysis_runs
                analysis_runs += 1
                process = subprocess.run([str(ROOT / 'chain-parser-go/bin/chain-parser-go'), '--config', str(analysis_config)],
                    cwd=ROOT / 'chain-parser-go', capture_output=True, text=True, timeout=20)
                (OUT / f'analytics-journal-{analysis_runs}.log').write_text(process.stdout + process.stderr)
                assert (process.returncode == 0) == expect_success, (process.returncode, process.stdout, process.stderr)
                checkpoint = json.loads((root / 'analytics/state/analytics/evm:31337.journal.json').read_text())
                (OUT / f'analytics-journal-{analysis_runs}.json').write_text(json.dumps(checkpoint, indent=2) + '\n')
                return checkpoint

            log_directory = OUT / root.name if parser_only else OUT
            log_directory.mkdir(parents=True, exist_ok=True)
            if parser_only:
                report['logs'] = str(log_directory)
            commands = {
                alias: service_command(name, configs[alias], root / alias / 'fixtures' if alias == 'rust' else None)
                for alias, name in names.items()
            }
            if parser_only:
                if fault_binaries is not None:
                    roles = {'chain-parser-go': 'go-parser', 'chain-parser-rust': 'rust-fixture-parser',
                             'dex-router': 'dex-router'}
                    for alias, name in names.items():
                        commands[alias][0] = str(fault_binaries[roles[name]])
                binary_digests = process_binary_digests(commands)

            def start(alias):
                name = names[alias]
                logs[alias] = (log_directory / f'reorg-{transport}-{alias}.log').open('ab')
                processes[alias] = subprocess.Popen(commands[alias], cwd=ROOT / name, stdout=logs[alias], stderr=subprocess.STDOUT)

            def cold_start(alias, *, fenced_only=False):
                config = json.loads(configs[alias].read_text())
                label = 'fenced-source' if fenced_only else 'fresh'
                fresh = root / alias / f'{label}-state'
                if fresh.exists() or config['journal'].get('checkpoint_store') is not None:
                    raise RuntimeError('cold Router must open without an existing state or checkpoint store')
                config['state']['path'] = str(fresh)
                if fenced_only:
                    target = config['journal']
                    target['source_urls'] = [base(owner) for owner in ('go', 'rust')]
                    target['source_auth_tokens'] = {url: target['source_auth_tokens'][url] for url in target['source_urls']}
                commands[alias][2] = str(save_config(root / alias / f'{label}-config', config))
                start(alias)

            def stop(alias, *, kill=False):
                process = processes.pop(alias, None)
                if process and process.poll() is None:
                    if parser_only:
                        process.send_signal(signal.SIGCONT)
                    if kill:
                        process.kill()
                    else:
                        process.terminate()
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
                if alias in logs:
                    logs.pop(alias).close()

            def base(alias):
                return f'http://127.0.0.1:{ports[alias]}'

            def status(alias):
                return http(base(alias) + '/internal/chains/evm:31337/status', token)

            def request(alias, path):
                return http(base(alias) + path, token)

            def bootstrap_code(alias):
                url = base(alias) + '/internal/chains/evm:31337/bootstrap'
                req = urllib.request.Request(url, headers={'Authorization': 'Bearer ' + token})
                try:
                    with urllib.request.urlopen(req, timeout=3) as response:
                        return response.status
                except urllib.error.HTTPError as error:
                    with error:
                        return error.code

            def evm_quote(alias):
                body = {'chainKey': 'evm:31337', 'kind': 'EXACT_IN', 'sellToken': TOKEN0, 'buyToken': TOKEN1,
                        'sellAmount': '10003', 'caller': TOKEN0, 'recipient': TOKEN1, 'slippageBps': 50, 'verification': 'FAST'}
                code, value = http(base(alias) + '/v1/quote', token, body)
                assert code == 200, (code, value)
                return value

            def assert_revoked(alias, old):
                await_condition(lambda: status(alias)[0] == 503, f'{alias} did not revoke')
                code, error = http(base(alias) + f'/v1/quotes/{old["quoteId"]}/build', token, {}, 'POST')
                assert code == 409 and error['error'] == 'SNAPSHOT_REORGED', (code, error)
                quote(base(alias), token, 'solana:localnet', 'B')

            try:
                for alias in ['go', 'rust']:
                    start(alias)
                    wait(base(alias) + '/health/ready')
                for alias in ['router1', 'router2']:
                    start(alias)
                    wait(base(alias) + '/health/live')
                    wait_scope(base(alias), token, 'evm:31337')
                    wait_scope(base(alias), token, 'solana:localnet')
                if parser_only:
                    try:
                        evidence = run_parser_faults(chain, request, bootstrap_code, start, stop, processes,
                                                     router_consumption=router_consumption,
                                                     cold_start=cold_start)
                    except Exception as error:
                        raise RuntimeError(f'{error} (logs: {log_directory})') from error
                    finally:
                        if router_consumption is not None:
                            raw = router_consumption.report()
                            (log_directory / 'router-consumption.json').write_text(json.dumps(raw, indent=2) + '\n')
                    if router_consumption is not None:
                        evidence['router_consumption'] = raw
                    if process_binary_digests(commands) != binary_digests:
                        raise RuntimeError('Parser fault process binary changed during the scenario')
                    report.update(evidence, passed=True,
                                  process_binaries_sha256=binary_digests,
                                  measured_at_unix_ms=int(time.time() * 1000),
                                  tool_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest())
                    return report
                before_outage = {a: evm_quote(a) for a in ['router1','router2']}
                chain.unavailable = True
                for alias in before_outage:
                    assert_revoked(alias, before_outage[alias])
                chain.unavailable = False
                for alias in before_outage:
                    wait_scope(base(alias),token,'evm:31337')
                    recovered = evm_quote(alias)
                    assert recovered['onlineGeneration'] > before_outage[alias]['onlineGeneration']
                    assert recovered['snapshotRef']['canonical_epoch'] == before_outage[alias]['snapshotRef']['canonical_epoch']
                report['checks'].append('temporary-source-outage-revokes-scope-but-recovery-does-not-invent-fork-epoch')
                chain.head = 102
                for alias in ['router1', 'router2']:
                    await_condition(lambda: status(alias)[1].get('snapshot_ref', {}).get('block', {}).get('number_or_slot') == 102, 'initial tail did not reach 102')
                if transport == 'kafka':
                    original_analysis = analyze()
                    candle = original_analysis['release']['candles'][0]
                    assert original_analysis['release']['publishable'] and candle['high_rational'] == '100' and candle['low_rational'] == '20' and candle['count'] == 2
                    duplicate = analyze()
                    assert duplicate == original_analysis
                    report['checks'].append('isolated-analytics-job-consumes-normalized-swaps-and-restart-is-idempotent')
                old = {a: evm_quote(a) for a in ['router1', 'router2']}
                chain.hold = True
                chain.branch = 1
                for alias in old:
                    assert_revoked(alias, old[alias])
                assert http(base('go') + '/internal/chains/evm:31337/bootstrap', token)[0] == 503
                report['checks'].append('scope-revocation-invalidates-both-router-quote-handles-before-recovery')
                if transport == 'kafka':
                    suspended = analyze()
                    assert not suspended['release']['publishable'] and not suspended['release']['candles']
                    report['checks'].append('analytics-durable-revocation-withholds-half-reorg-release')
                chain.release.set()
                chain.hold = False
                for alias in old:
                    wait_scope(base(alias), token, 'evm:31337')
                    fresh = evm_quote(alias)
                    assert fresh['snapshotRef']['canonical_epoch'] == old[alias]['snapshotRef']['canonical_epoch'] + 1
                    assert fresh['onlineGeneration'] == old[alias]['onlineGeneration']
                    assert fresh['snapshotRef']['journal_seq'] == old[alias]['snapshotRef']['journal_seq'] + 3
                report['checks'].append('two-block-undo-and-ordered-replacement-commit-preserve-generation')
                if transport == 'kafka':
                    corrected = analyze()
                    candle = corrected['release']['candles'][0]
                    assert corrected['release']['publishable'] and candle['high_rational'] == '40' and candle['low_rational'] == '30' and candle['count'] == 2
                    assert candle['revision'] > original_analysis['release']['candles'][0]['revision']
                    report['checks'].append('reorg-journal-removes-old-high-low-and-matches-independent-window-recomputation')
                previous = evm_quote('router1')
                chain.branch = 2
                await_condition(lambda: status('router1')[1].get('snapshot_ref', {}).get('canonical_epoch') == previous['snapshotRef']['canonical_epoch'] + 1, 'second fork did not complete')
                report['checks'].append('replacement-branch-undo-supports-second-fork')
                if transport == 'kafka':
                    empty = analyze()
                    candle = empty['release']['candles'][0]
                    assert empty['release']['publishable'] and candle['deleted'] and candle['count'] == 0
                    assert candle['revision'] > corrected['release']['candles'][0]['revision']
                    report['checks'].append('reorg-removing-all-trades-emits-explicit-window-delete-revision')
                for alias in old:
                    wait_scope(base(alias), token, 'evm:31337')
                before = {a: evm_quote(a) for a in old}
                chain.disagree = True
                chain.branch = 3
                chain.fork_start = 100
                for alias in before:
                    assert_revoked(alias, before[alias])
                stop('go')
                start('go')
                def unconfirmed_owner_is_closed():
                    if processes['go'].poll() is not None:
                        return processes['go'].returncode != 0
                    # Cancellation can leave the previous lease until expiry.
                    # A fenced standby is correct; data readiness is the gate.
                    return (http(base('go') + '/health/startup')[0] == 200
                            and http(base('go') + '/health/ready')[0] == 503
                            and http(base('go') + '/internal/chains/evm:31337/bootstrap', token)[0] == 503)
                await_condition(unconfirmed_owner_is_closed, 'unconfirmed restart became data ready')
                report['unconfirmed_restart_outcome'] = 'REJECTED' if processes['go'].poll() is not None else 'FENCED_STANDBY'
                for alias in before:
                    assert status(alias)[0] == 503
                report['checks'].append('provider-disagreement-and-parser-restart-cannot-clear-durable-revocation')
                stop('go')
                chain.disagree = False
                start('go')
                wait(base('go') + '/health/ready')
                for alias in before:
                    wait_scope(base(alias), token, 'evm:31337')
                    fresh = evm_quote(alias)
                    assert fresh['onlineGeneration'] > before[alias]['onlineGeneration']
                    assert fresh['snapshotRef']['canonical_epoch'] == before[alias]['snapshotRef']['canonical_epoch'] + 1
                report['checks'].append('qualified-head-first-recovery-advances-generation-and-confirmed-canonical-epoch')
                if transport == 'kafka':
                    recovered_analysis = analyze()
                    assert recovered_analysis['release']['publishable'] and recovered_analysis['release']['history_gaps']
                    assert recovered_analysis['state']['snapshot_ref']['online_generation'] > empty['state']['snapshot_ref']['online_generation']
                    report['checks'].append('analytics-head-first-recovery-discloses-history-gap-without-reading-online-kv')
                    last_cursor = recovered_analysis['state']['cursor']
                    chain.complex_block = chain.head + 1
                    chain.head += 1
                    for alias in before:
                        await_condition(lambda: status(alias)[1].get('snapshot_ref', {}).get('block', {}).get('number_or_slot') == chain.head, 'poison block did not reach router')
                    failed_analysis = analyze(expect_success=False)
                    assert not failed_analysis['release']['publishable'] and failed_analysis['state']['cursor'] == last_cursor
                    assert failed_analysis['release']['reason'] == 'ANALYTICS_COMPLEX_SWAP_UNSUPPORTED'
                    for alias in before:
                        evm_quote(alias)
                    report['checks'].append('analytics-poison-fact-stops-only-job-retains-cursor-and-durably-revokes-release')
                report['passed'] = True
            finally:
                chain.release.set()
                for alias in list(processes):
                    stop(alias)
    finally:
        for provider in providers:
            provider.shutdown()
            provider.server_close()
    report.update(measured_at_unix_ms=int(time.time() * 1000), tool_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest())
    return report


if __name__ == '__main__':
    OUT.mkdir(parents=True, exist_ok=True)
    parser = argparse.ArgumentParser()
    parser.add_argument('--transport', choices=['kafka', 'http-development'], default='kafka')
    parser.add_argument('--parser-only', action='store_true', help='exercise real PG/Kafka Parser and Router readiness fences')
    parser.add_argument('--parser-router-consumption', action='store_true',
                        help='retain private mTLS Router evidence from the Parser-only Kafka scenario')
    parser.add_argument('--fault-binary', action='append', nargs=2, default=[], metavar=('ROLE', 'FILE'),
                        help='use the named candidate executable in the Parser fault scenario')
    parser.add_argument('--output', type=Path, help='JSON report path')
    args = parser.parse_args()
    if args.parser_only and args.transport != 'kafka':
        parser.error('--parser-only requires --transport kafka')
    if args.parser_router_consumption and not args.parser_only:
        parser.error('--parser-router-consumption requires --parser-only')
    binaries = {role: Path(path).resolve() for role, path in args.fault_binary}
    if args.fault_binary and (not args.parser_only or len(binaries) != len(args.fault_binary)
                              or set(binaries) != PARSER_FAULT_BINARIES.keys()
                              or not all(path.is_file() for path in binaries.values())):
        parser.error('--fault-binary requires --parser-only and one executable for each Parser fault role')
    name = 'reorg-parser-only.json' if args.parser_only else ('reorg-smoke.json' if args.transport == 'kafka' else 'reorg-http-smoke.json')
    output = args.output or OUT / name
    output.parent.mkdir(parents=True, exist_ok=True)
    try:
        result = run(args.transport, parser_only=args.parser_only, fault_binaries=binaries or None,
                     parser_router_consumption=args.parser_router_consumption)
    except Exception as error:
        result = {'passed': False, 'production_ready': False, 'error_type': type(error).__name__, 'error': str(error)}
        output.write_text(json.dumps(result, indent=2) + '\n')
        if args.transport == 'kafka' and not args.parser_only:
            (OUT / 'analytics-journal-smoke.json').write_text(json.dumps(result, indent=2) + '\n')
        raise
    output.write_text(json.dumps(result, indent=2) + '\n')
    if args.transport == 'kafka' and not args.parser_only:
        analytics = dict(result)
        analytics['scope'] = 'normalized-v2-facts-isolated-analytics-job'
        analytics['checks'] = [c for c in result.get('checks', []) if 'analytics' in c or c.startswith('reorg-journal-') or c.startswith('reorg-removing-')]
        (OUT / 'analytics-journal-smoke.json').write_text(json.dumps(analytics, indent=2) + '\n')
    print(json.dumps(result, indent=2))
