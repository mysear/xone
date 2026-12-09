"""Bind read-only Solana capture to a deployed candidate and its sealed WAL."""

import base64
from http.client import HTTPSConnection
import ipaddress
import json
import os
from pathlib import Path
import shutil
import stat
import time
from urllib.parse import urlsplit

from parser_build_manifest import MAX_MANIFEST_BYTES, is_hex, read_build_manifest, unique_object, verify_build_artifact
from parser_field_evidence import fields, owner_block, uint
from parser_field_release import approved_periods, PEER_FIELDS
from parser_field_sampler import endpoint, owner_tls_peer, request_deadline
from parser_runtime_receipt import listener_address, validate_receipt
from r01_public_catalog_solana_rebuild import canonical_json_digest, digest, require


PLAN_SCOPE = 'SOLANA_DEPLOYED_OWNER_CAPTURE'
PLAN_FIELDS = {'version', 'scope', 'manifest_sha256', 'chain_key', 'genesis_hash', 'owner_assignment_version',
               'owner_origin', 'listener_address', 'peer', 'owner_public_hash', 'topic_sha256', 'topic_id',
               'catalog_sha256', 'source', 'owner_rpc_origins', 'witness_origin', 'witness_sha256', 'after_sequence'}
BANK_PAIR_END = 'bank_pair_end'
REF_COUNTERS = {'owner_assignment_version', 'writer_epoch', 'online_generation', 'canonical_epoch', 'journal_seq'}
REF_FIELDS = {'block', 'schema_version', 'owner_service', 'scope_hash', 'adapter_set_hash', *REF_COUNTERS}
BLOCK_FIELDS = {'chain_key', 'number_or_slot', 'hash', 'parent_hash', 'timestamp_ms'}
SOURCE_FIELDS = {'archive_retention', 'catalog_discovery', 'failover_sources', 'endpoint', 'source_id', 'proto_commit',
                 'allow_loopback_plaintext', 'connect_timeout_ms', 'idle_timeout_ms', 'wal_ack_timeout_ms',
                 'reconnect_delay_ms', 'max_frame_bytes', 'max_wal_bytes', 'max_wal_records', 'max_replay_records',
                 'max_replay_slots', 'max_stream_bytes', 'max_stream_slots', 'max_stream_updates',
                 'max_manifest_bytes', 'max_catalog_pools', 'require_native_transaction_witness',
                 'require_native_receipt_witness', 'require_native_receipt_details_witness'}
FAILOVER_FIELDS = {'endpoint', 'source_id', 'allow_loopback_plaintext'}
WIRE_FIELDS = {*PEER_FIELDS, 'status', 'request', 'started_unix_ns', 'finished_unix_ns', 'body_base64'}
SOCKET_WIRE_FIELDS = {'accepted_socket', 'socket_observed_unix_ns'}
ATTACHMENT_FIELDS = {'version', 'plan_sha256', 'before', 'after', 'opening', 'closing', 'publication'}
CONFIG_FIELDS = {'release', 'public_hash', 'economic_hash'}
PLAN_LIMIT = 128 << 10
CONFIG_LIMIT = 4096
ATTACHMENT_LIMIT = 88 << 20


def read_pinned(path, expected, limit):
    from r01_public_catalog_solana_bank import read_bounded_bytes

    require(is_hex(expected), 'native-deployed-input-pin')
    raw = read_bounded_bytes(path, limit, 'native-deployed-input', no_follow=True)
    require(digest(raw) == expected, 'native-deployed-input-pin')
    return raw, json.loads(raw, object_pairs_hook=unique_object)


def origin_of(url):
    require(isinstance(url, str) and url.isascii() and '\\' not in url
            and all(32 < ord(char) < 127 for char in url), 'native-deployed-origin')
    host, port, _ = endpoint(url, digest(url.encode('ascii')))
    parts = urlsplit(url)
    return f'{parts.scheme}://{f"[{host}]" if ":" in host else host}:{port}'


def check_origin(url, *, https=False):
    require(isinstance(url, str) and urlsplit(url).path in ('', '/') and '?' not in url,
            'native-deployed-origin')
    require(not https or urlsplit(url).scheme == 'https', 'native-deployed-https-required')
    return origin_of(url)


def validate_plan(plan, manifest_sha256):
    import re

    require(isinstance(plan, dict) and plan.keys() in (PLAN_FIELDS, PLAN_FIELDS | {BANK_PAIR_END})
            and type(plan['version']) is int
            and plan['version'] == 1 and plan['scope'] == PLAN_SCOPE and plan['manifest_sha256'] == manifest_sha256
            and all(is_hex(plan[key]) for key in ('owner_public_hash', 'topic_sha256', 'witness_sha256',
                                                  'catalog_sha256', 'manifest_sha256'))
            and is_hex(plan['topic_id'], 32) and plan['topic_id'] != '0' * 32,
            'native-deployed-plan')
    require(isinstance(plan['chain_key'], str) and re.fullmatch(r'solana:[A-Za-z0-9_-]{1,128}', plan['chain_key'])
            and isinstance(plan['genesis_hash'], str) and bool(plan['genesis_hash'])
            and type(plan['owner_assignment_version']) is int and 0 < plan['owner_assignment_version'] < 1 << 64
            and type(plan['after_sequence']) is int and 0 <= plan['after_sequence'] < 1 << 64,
            'native-deployed-plan-chain')
    if BANK_PAIR_END in plan:
        reference = plan[BANK_PAIR_END]
        block = owner_block(reference, True)
        require(fields(reference, REF_FIELDS) and fields(block, BLOCK_FIELDS) and block['chain_key'] == plan['chain_key']
                and reference['owner_service'] == 'chain-parser-rust' and uint(reference['schema_version'], 1, 1)
                and all(uint(reference[key], 1) for key in REF_COUNTERS)
                and reference['owner_assignment_version'] == plan['owner_assignment_version']
                and reference['journal_seq'] - 1 > plan['after_sequence']
                and all(is_hex(reference[key]) for key in ('scope_hash', 'adapter_set_hash')),
                'native-deployed-bank-pair-end')
    owner_origin = check_origin(plan['owner_origin'], https=True)
    peer = plan['peer']
    require(isinstance(peer, dict) and peer.keys() == set(PEER_FIELDS) and is_hex(peer['tls_peer_sha256'])
            and not ipaddress.ip_address(peer['tls_peer_ip']).is_unspecified
            and type(peer['tls_peer_port']) is int and peer['tls_peer_port'] == urlsplit(owner_origin).port,
            'native-deployed-plan-peer')
    listener_address(plan['listener_address'])
    source = plan['source']
    require(isinstance(source, dict) and source.keys() <= SOURCE_FIELDS and 'endpoint' in source
            and source.get('require_native_receipt_details_witness') is True, 'native-deployed-plan-source')
    check_origin(source['endpoint'])
    backups = source.get('failover_sources', [])
    require(isinstance(backups, list) and len(backups) <= 7, 'native-deployed-plan-source')
    for backup in backups:
        require(isinstance(backup, dict) and backup.keys() == FAILOVER_FIELDS, 'native-deployed-plan-source')
        check_origin(backup['endpoint'])
    require(isinstance(plan['owner_rpc_origins'], list) and len(plan['owner_rpc_origins']) <= 32,
            'native-deployed-plan-source')
    for address in plan['owner_rpc_origins']:
        check_origin(address)
    check_origin(plan['witness_origin'], https=plan['chain_key'] == 'solana:mainnet-beta')
    return plan


class DeployedOwnerReader:
    def __init__(self, origin, token, tls, peer, observe_socket):
        self.origin = urlsplit(check_origin(origin, https=True))
        self.token = token
        self.context = tls.context()
        self.peer = peer
        self.observe_socket = observe_socket
        self.opening = self.closing = self.publication = None

    def exchange(self, path, timeout, limit):
        require(path.startswith('/internal/') and '\\' not in path and '#' not in path
                and all(32 < ord(char) < 127 for char in path), 'native-deployed-get-path')
        start = time.time_ns()
        with request_deadline(time.monotonic() + timeout) as remaining:
            connection = HTTPSConnection(self.origin.hostname, self.origin.port, timeout=remaining, context=self.context)
            try:
                connection.connect()
                peer = owner_tls_peer(connection.sock)
                require(peer == self.peer, 'native-deployed-tls-peer')
                accepted = self.observe_socket(server_endpoint=connection.sock.getpeername(),
                                               client_endpoint=connection.sock.getsockname())
                observed = time.time_ns()
                connection.request('GET', path, headers={'Authorization': f'Bearer {self.token}', 'Connection': 'close'})
                with connection.getresponse() as response:
                    require(not 300 <= response.status < 400, 'native-deployed-redirect')
                    body = response.read(limit + 1)
                    require(len(body) <= limit, 'native-deployed-response-size')
                    status = response.status
            finally:
                connection.close()
        finished = time.time_ns()
        return status, body, dict(request=path, status=status, started_unix_ns=start, finished_unix_ns=finished,
                                  accepted_socket=accepted, socket_observed_unix_ns=observed, **peer)

    @staticmethod
    def wire(metadata, body):
        return dict(metadata, body_base64=base64.b64encode(body).decode('ascii'))

    def __call__(self, path, timeout, limit):
        status, body, metadata = self.exchange(path, timeout, limit)
        if status == 200 and urlsplit(path).path.endswith(('/native-bank-pair', '/scope-handoff')):
            self.publication = self.wire(metadata, body)
        return status, body

    def sample_config(self, label):
        require(label in ('opening', 'closing'), 'native-deployed-config-label')
        status, body, metadata = self.exchange('/internal/config', 15, CONFIG_LIMIT)
        require(status == 200, 'native-deployed-config-response')
        setattr(self, label, self.wire(metadata, body))
        return json.loads(body, object_pairs_hook=unique_object)


def archive_config(directory, plan, catalog_path):
    from configuration import save_config

    raw, catalog = read_pinned(catalog_path, plan['catalog_sha256'], 32 << 20)
    require(isinstance(catalog, dict) and catalog.get('version') == 1 and catalog.get('chain_key') == plan['chain_key']
            and catalog.get('genesis_hash') == plan['genesis_hash'] and bool(catalog.get('pools')),
            'native-deployed-catalog')
    with (directory / 'catalog.json').open('xb') as output:
        output.write(raw)
    return save_config(directory, projected_config(directory, plan, catalog)), catalog


def projected_config(directory, plan, catalog):
    from configuration import config_for

    config = config_for('chain-parser-rust', directory, '', 1)
    config['history']['enabled'] = False
    config['journal']['source_urls'] = []
    config['state']['path'] = 'state'
    config['chains'] = [dict(key=plan['chain_key'], owner_service='chain-parser-rust',
                             assignment_version=plan['owner_assignment_version'], genesis_hash=plan['genesis_hash'],
                             rpc_urls=plan['owner_rpc_origins'], pools=catalog['pools'], confirmation_tag='finalized',
                             auto_reorg_window=128)]
    config['yellowstone'] = {plan['chain_key']: projected_stream(plan)}
    return config


def projected_stream(plan):
    source = dict(plan['source'], catalog_file='catalog.json', manifest_directory='.',
                  finalized_witness_rpc_urls=[plan['witness_origin']])
    if 'failover_sources' in source:
        source['failover_sources'] = [dict(row, manifest_directory='.') for row in source['failover_sources']]
    return source


def copy_sealed_pair(directory, banks):
    from dataclasses import replace

    archives = directory / 'sealed-wal'
    archives.mkdir()
    destinations = {}
    for bank in banks:
        if bank.segment in destinations:
            continue
        require(bank.segment.is_dir() and not bank.segment.is_symlink(), 'native-deployed-segment-directory')
        destination = archives / bank.segment.name
        size = bank.receipt['bytes']
        require(type(size) is int and 0 < size <= 4 << 30, 'native-deployed-segment-budget')
        remaining = size + (4 << 20)

        def copy_file(source, output):
            nonlocal remaining
            fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, 'rb') as stream, open(output, 'xb') as copy:
                info = os.fstat(stream.fileno())
                require(stat.S_ISREG(info.st_mode) and 0 <= info.st_size <= remaining, 'native-deployed-segment-budget')
                # Copy only the observed file size. An archive rotation or change must fail independent replay.
                left = info.st_size
                while left:
                    chunk = stream.read(min(left, 1 << 20))
                    require(bool(chunk), 'native-deployed-segment-changed')
                    copy.write(chunk)
                    left -= len(chunk)
                require(not stream.read(1), 'native-deployed-segment-changed')
                remaining -= info.st_size
            return output

        shutil.copytree(bank.segment, destination, symlinks=True, copy_function=copy_file)
        require(not any(path.is_symlink() for path in destination.rglob('*')), 'native-deployed-segment-symlink')
        destinations[bank.segment] = destination
    return tuple(replace(bank, segment=destinations[bank.segment]) for bank in banks)


def wire_body(wire, peer, path, limit, first, last, runtime):
    fields = WIRE_FIELDS if runtime is None else WIRE_FIELDS | SOCKET_WIRE_FIELDS
    require(isinstance(wire, dict) and wire.keys() == fields and wire['status'] == 200
            and wire['request'] == path and all(wire[key] == peer[key] for key in PEER_FIELDS)
            and type(wire['started_unix_ns']) is int and type(wire['finished_unix_ns']) is int
            and first <= wire['started_unix_ns'] <= wire['finished_unix_ns'] <= last
            and isinstance(wire['body_base64'], str) and len(wire['body_base64']) <= 4 * ((limit + 2) // 3),
            'native-deployed-wire')
    if runtime is not None:
        from parser_runtime_receipt import validate_accepted_socket

        observed = wire['socket_observed_unix_ns']
        require(type(observed) is int and wire['started_unix_ns'] <= observed <= wire['finished_unix_ns'],
                'native-deployed-socket-time')
        validate_accepted_socket(wire['accepted_socket'], runtime['process'], peer['tls_peer_ip'], peer['tls_peer_port'])
    body = base64.b64decode(wire['body_base64'], validate=True)
    require(len(body) <= limit, 'native-deployed-response-size')
    return json.loads(body, object_pairs_hook=unique_object)


def verify_attachment(directory, capture, owner, build, observations, records, expected_scope, expected_handoff):
    from r01_public_catalog_solana_bank import (
        MAX_PUBLICATION_PAIR_BYTES, committed_handoff_for_scope, committed_native_bank_pair_for_scope,
    )
    from urllib.parse import quote

    _, artifact = read_pinned(directory / 'owner-attachment.json', capture['deployed_owner']['sha256'], ATTACHMENT_LIMIT)
    require(isinstance(artifact, dict) and artifact.keys() == ATTACHMENT_FIELDS and type(artifact['version']) is int
            and artifact['version'] in (1, 2), 'native-deployed-attachment')
    _, plan = read_pinned(directory / 'deployment-plan.json', artifact['plan_sha256'], PLAN_LIMIT)
    candidate = read_build_manifest(directory / 'candidate-manifest.json', build['manifest_sha256'])
    validate_plan(plan, build['manifest_sha256'])
    _, catalog = read_pinned(directory / 'catalog.json', plan['catalog_sha256'], 32 << 20)
    require(plan['chain_key'] == capture['chain'] and plan['witness_sha256'] == capture['publication_witness_sha256']
            and build['source_commit'] == candidate['source']['commit']
            and build['rust_parser_sha256'] == candidate['artifacts']['rust-parser']['sha256']
            and build['rust_source_evidence_sha256'] == candidate['artifacts']['rust-source-evidence']['sha256'],
            'native-deployed-build-binding')
    require(owner == projected_config(directory, plan, catalog), 'native-deployed-config-projection')
    receipts = {label: validate_receipt(artifact[label], candidate, build['manifest_sha256'])
                for label in ('before', 'after')}
    for receipt in receipts.values():
        require(receipt['listener']['address'] == plan['listener_address'], 'native-deployed-runtime-listener')
    receipt_pins = {name: canonical_json_digest(value) for name, value in receipts.items()}
    (first, last, _, _), = approved_periods(
        [dict(plan['peer'], before_sha256=receipt_pins['before'], after_sha256=receipt_pins['after'])],
        {receipt_pins[name]: value for name, value in receipts.items()}, 'rust-parser')
    runtime = receipts['before'] if artifact['version'] == 2 else None
    opening = wire_body(artifact['opening'], plan['peer'], '/internal/config', CONFIG_LIMIT, first, last, runtime)
    closing = wire_body(artifact['closing'], plan['peer'], '/internal/config', CONFIG_LIMIT, first, last, runtime)
    require(isinstance(opening, dict) and opening.keys() == CONFIG_FIELDS and opening == closing
            and opening['public_hash'] == plan['owner_public_hash'], 'native-deployed-config-binding')
    route = f'/internal/chains/{quote(plan["chain_key"], safe="")}/'
    expected_end = plan.get(BANK_PAIR_END)
    if expected_handoff is None:
        route += 'native-bank-pair'
        if expected_end is not None:
            route += f'?ending={expected_end["journal_seq"]}'
        verify, expected = committed_native_bank_pair_for_scope, expected_scope
        cursor = plan['after_sequence']
    else:
        require(expected_end is None, 'native-deployed-bank-pair-handoff')
        verify, expected = committed_handoff_for_scope, expected_handoff
        route += 'scope-handoff'
        published_route = artifact['publication']['request']
        prefix = route + '?after='
        require(published_route.startswith(prefix) and published_route[len(prefix):].isascii()
                and published_route[len(prefix):].isdigit(), 'native-deployed-handoff-cursor')
        cursor = int(published_route[len(prefix):])
        require(cursor >= plan['after_sequence'], 'native-deployed-handoff-cursor')
        route = prefix + str(cursor)
    raw = wire_body(artifact['publication'], plan['peer'], route, MAX_PUBLICATION_PAIR_BYTES,
                    artifact['opening']['finished_unix_ns'], artifact['closing']['started_unix_ns'], runtime)
    _, seen, journal = verify(raw, plan['chain_key'], cursor, expected)
    require(seen == observations and journal == records and all(
        row['snapshot_ref']['journal_seq'] > plan['after_sequence'] for row in seen), 'native-deployed-publication-binding')
    require(expected_end is None or seen[-1]['snapshot_ref'] == expected_end, 'native-deployed-bank-pair-end')
    require(all(row['snapshot_ref']['owner_service'] == 'chain-parser-rust'
                and row['snapshot_ref']['owner_assignment_version'] == plan['owner_assignment_version']
                for row in seen), 'native-deployed-publication-assignment')
    return dict(approval_sha256=artifact['plan_sha256'], topic_sha256=plan['topic_sha256'], topic_id=plan['topic_id'],
                socket_bound=runtime is not None)


def capture_deployed(args, expected_scope, expected_handoff):
    from parser_field_sampler import ParserTLS, read_token
    from parser_runtime_receipt import capture_accepted_socket, capture_runtime, validate_accepted_socket
    from r01_public_catalog_solana_bank import (
        capture_deployed_parser_banks, finish_parser_capture, parser_capture_build_inputs,
        parser_capture_sources, parser_scope_pool_ids, read_bounded_bytes, require_parser_witness_independence,
    )

    require(1 <= args.timeout <= 3600 and (expected_scope is None) != (expected_handoff is None),
            'native-deployed-capture-options')
    raw_plan, plan = read_pinned(args.deployment_plan, args.deployment_plan_sha256, PLAN_LIMIT)
    validate_plan(plan, args.candidate_build_manifest_sha256)
    expected_end = plan.get(BANK_PAIR_END)
    require(expected_end is None or expected_handoff is None, 'native-deployed-bank-pair-handoff')
    raw_manifest, _ = read_pinned(args.candidate_build_manifest, args.candidate_build_manifest_sha256, MAX_MANIFEST_BYTES)
    candidate = read_build_manifest(args.candidate_build_manifest, args.candidate_build_manifest_sha256)
    auditor = args.auditor.resolve(strict=True)
    auditor_pin = verify_build_artifact(candidate, 'rust-source-evidence', auditor)
    witness = read_bounded_bytes(args.witness_endpoint_file, 8192, 'native-deployed-witness-file', no_follow=True)
    witness = witness.rstrip(b'\r\n').decode('ascii')
    require(digest(witness.encode()) == plan['witness_sha256'] and origin_of(witness) == origin_of(plan['witness_origin']),
            'native-deployed-witness-pin')
    require_parser_witness_independence(plan['chain_key'], plan['source'], witness, plan['owner_rpc_origins'])
    parser_capture_sources(plan['source'])
    directory, archives = args.output.resolve(), args.archives.resolve(strict=True)
    require(archives.is_dir() and not directory.is_relative_to(archives), 'native-deployed-archive-root')
    directory.mkdir(mode=0o700)
    config, catalog = archive_config(directory, plan, args.catalog)
    if expected_handoff is not None:
        require(isinstance(plan['source'].get('catalog_discovery'), dict)
                and parser_scope_pool_ids([pool['id'] for pool in catalog['pools']]) == expected_handoff['before'],
                'native-deployed-handoff-scope')
    build_inputs = parser_capture_build_inputs(config)
    started = time.monotonic()

    def runtime():
        return capture_runtime(candidate, plan['manifest_sha256'], 'rust-parser', args.owner_pid,
                               plan['listener_address'], plan['peer']['tls_peer_port'])

    before = runtime()

    def observe_socket(*, server_endpoint, client_endpoint):
        accepted = capture_accepted_socket(args.owner_pid, server_endpoint=server_endpoint, client_endpoint=client_endpoint)
        validate_accepted_socket(accepted, before['process'], plan['peer']['tls_peer_ip'], plan['peer']['tls_peer_port'])
        return accepted

    reader = DeployedOwnerReader(plan['owner_origin'], read_token(args.parser_token_file),
                                 ParserTLS(args.parser_tls_ca_file, args.parser_tls_cert_file, args.parser_tls_key_file),
                                 plan['peer'], observe_socket)
    opening = reader.sample_config('opening')
    require(opening.get('public_hash') == plan['owner_public_hash'], 'native-deployed-config-binding')
    banks, observations, records = capture_deployed_parser_banks(
        plan['chain_key'], archives, args.timeout, read_owner=reader,
        expected_scope=expected_scope, expected_handoff=expected_handoff, after_sequence=plan['after_sequence'],
        expected_end=expected_end)
    predecessor, bank = copy_sealed_pair(directory, banks)
    require(reader.sample_config('closing') == opening, 'native-deployed-config-binding')
    after = runtime()
    require(before['process'] == after['process'] and before['listener'] == after['listener'], 'native-deployed-runtime-changed')
    require(reader.publication is not None and parser_capture_build_inputs(config) == build_inputs,
            'native-deployed-capture-input-changed')
    for filename, raw in (('deployment-plan.json', raw_plan), ('candidate-manifest.json', raw_manifest)):
        with (directory / filename).open('xb') as target:
            target.write(raw)
    attachment = dict(version=2, plan_sha256=args.deployment_plan_sha256, before=before, after=after,
                      opening=reader.opening, closing=reader.closing, publication=reader.publication)
    wire = json.dumps(attachment, separators=(',', ':')).encode('ascii')
    require(len(wire) <= ATTACHMENT_LIMIT, 'native-deployed-attachment-size')
    with (directory / 'owner-attachment.json').open('xb') as target:
        target.write(wire)
    owner_build = dict(build_inputs, manifest_sha256=plan['manifest_sha256'], source_commit=candidate['source']['commit'],
                       rust_parser_sha256=before['executable']['sha256'], rust_source_evidence_sha256=auditor_pin)
    result = finish_parser_capture(directory, auditor, witness, config, plan['source'], plan['chain_key'],
                                   predecessor, bank, observations, records, started,
                                   expected_scope=expected_scope, expected_handoff=expected_handoff, owner_build=owner_build,
                                   candidate=candidate, deployed_owner={'sha256': digest(wire)})
    with (directory / 'references.json').open('x', encoding='utf-8') as output:
        json.dump([row['snapshot_ref'] for row in observations], output, indent=2)
        output.write('\n')
    return result
