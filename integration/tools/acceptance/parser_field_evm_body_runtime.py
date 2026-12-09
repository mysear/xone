"""Bind exact EVM source receipts and Kafka observations to an approved Go listener."""

from parser_field_evidence import (
    ACCEPTED_SOCKET_FIELDS, TLS_PEER_FIELDS, canonical_peer_ip, digest, fields, matches, require, uint,
)
from parser_field_release import NS_PER_MS, approved_periods
from parser_field_router import approved_input
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_runtime_receipt import read_runtime_receipt, validate_accepted_socket


MAX_RECEIPT_BYTES = 64 << 20  # The Go private response cap.
BODY_RUNTIME_ROLES = ('primary', 'backup_first', 'backup_continued')
RUNTIME_FIELDS = {'before', 'after', 'clock_uncertainty_ms', 'max_checkpoint_distance_ms'}
WIRE_FIELDS = TLS_PEER_FIELDS | {'request', 'started_unix_ms', 'unix_ms', 'status', 'body_sha256', 'body_bytes'}


def body_receipt_path(chain, sequence, unit_sha256):
    require(matches(r'evm:[1-9][0-9]{0,19}', chain) and uint(int(chain[4:]), 1) and uint(sequence, 1)
            and digest(unit_sha256) and unit_sha256 != '0' * 64, 'FIELD_EVM_BODY_SOURCE_REQUEST')
    return f'/internal/chains/{chain}/committed-body-source/{unit_sha256}?sequence={sequence}'


def approved_runtime_policy(policy):
    require(fields(policy, RUNTIME_FIELDS) and uint(policy['clock_uncertainty_ms'], 0, 1000)
            and uint(policy['max_checkpoint_distance_ms'], 1, 60_000), 'FIELD_EVM_BODY_SOURCE_RUNTIME_POLICY')


def read_body_wire(wire, tip, receipt_bytes, receipt_pin, chain):
    path = body_receipt_path(chain, tip['reference']['journal_seq'], tip['unit_sha256'])
    require((fields(wire, WIRE_FIELDS) or fields(wire, WIRE_FIELDS | ACCEPTED_SOCKET_FIELDS))
            and fields(wire['request'], {'path'}) and wire['request']['path'] == path
            and uint(wire['status'], 200, 200) and wire['body_sha256'] == receipt_pin
            and uint(wire['body_bytes'], 1, MAX_RECEIPT_BYTES) and wire['body_bytes'] == receipt_bytes,
            'FIELD_EVM_BODY_SOURCE_HTTP_BINDING')
    require(uint(wire['started_unix_ms'], 1) and uint(wire['unix_ms'], wire['started_unix_ms']),
            'FIELD_EVM_BODY_SOURCE_HTTP_TIME')
    ip = canonical_peer_ip(wire['tls_peer_ip'])
    require(ip is not None and ip == wire['tls_peer_ip'] and digest(wire['tls_peer_sha256'])
            and wire['tls_peer_sha256'] != '0' * 64 and uint(wire['tls_peer_port'], 1, 65535),
            'FIELD_EVM_BODY_SOURCE_HTTP_PEER')
    start, end = tip['observation_unix_ms']
    return min(start, wire['started_unix_ms']), max(end, wire['unix_ms'])


def bind_body_runtime(wires, policy, receipts, pins):
    approved_runtime_policy(policy)
    require(fields(wires, set(BODY_RUNTIME_ROLES)), 'FIELD_EVM_BODY_SOURCE_RUNTIME_CHECKPOINTS')
    before_pin, after_pin = pins
    first = wires['primary'][0]
    peers = {key: first[key] for key in TLS_PEER_FIELDS}
    period = dict(peers, before_sha256=before_pin, after_sha256=after_pin)
    (opening, closing, _, receipt), = approved_periods([period], receipts, 'go-parser')
    # Allow observer/runtime clock uncertainty and millisecond rounding on both sides.
    margin = 2 * policy['clock_uncertainty_ms'] + 1
    last_end = 0
    samples = {}
    sockets = set()
    for name in BODY_RUNTIME_ROLES:
        wire, span, pin = wires[name]
        start, end = span
        low, high = start - margin, end + margin
        require(all(wire[key] == value for key, value in peers.items()), 'FIELD_EVM_BODY_SOURCE_RUNTIME_PEER')
        require(opening <= low * NS_PER_MS and high * NS_PER_MS <= closing and last_end <= low,
                'FIELD_EVM_BODY_SOURCE_RUNTIME_PERIOD')
        require(high - low <= policy['max_checkpoint_distance_ms'], 'FIELD_EVM_BODY_SOURCE_CHECKPOINT_DISTANCE')
        if not ACCEPTED_SOCKET_FIELDS.isdisjoint(wire):
            socket_start = wire['started_unix_ms'] * NS_PER_MS
            socket_end = (wire['unix_ms'] + 1) * NS_PER_MS - 1
            require(ACCEPTED_SOCKET_FIELDS <= wire.keys()
                    and uint(wire['socket_observed_unix_ns'], socket_start, socket_end),
                    'FIELD_EVM_BODY_SOURCE_ACCEPTED_SOCKET_TIME')
            try:
                accepted = validate_accepted_socket(wire['accepted_socket'], receipt['process'],
                                                    wire['tls_peer_ip'], wire['tls_peer_port'])
            except ValueError:
                raise ValueError('FIELD_EVM_BODY_SOURCE_ACCEPTED_SOCKET_MISMATCH') from None
            remote = accepted['remote']
            key = (accepted['socket_inode'], remote['address'], remote['port'])
            require(key not in sockets, 'FIELD_EVM_BODY_SOURCE_ACCEPTED_SOCKET_REUSED')
            sockets.add(key)
        samples[name] = dict(wire_sha256=pin, observation_unix_ms=[start, end])
        last_end = high
    return dict(scope='FIELD_EVM_COMMITTED_BODY_OWNER_RUNTIME', executable_sha256=receipt['executable']['sha256'],
                observation_unix_ns=[opening, closing], before_sha256=before_pin, after_sha256=after_pin,
                accepted_sockets_verified=len(sockets) == len(BODY_RUNTIME_ROLES), checkpoints=samples)


def verify_body_runtime(root, policy, wires, candidate, manifest_sha256):
    approved_runtime_policy(policy)
    inputs = [approved_input(root, policy[name]) for name in ('before', 'after')]
    require(inputs[0][1] != inputs[1][1] and all(path.is_file() and not path.is_symlink() for path, _ in inputs),
            'FIELD_EVM_BODY_SOURCE_RUNTIME_RECEIPTS')
    receipts = {pin: read_runtime_receipt(path, pin, candidate, manifest_sha256) for path, pin in inputs}
    return bind_body_runtime(wires, policy, receipts, [pin for _, pin in inputs])


def read_body_wire_input(root, approved, tip, receipt_file, chain):
    path, pin = approved_input(root, approved)
    wire = pinned_json(path, pin, MAX_POLICY_BYTES)
    span = read_body_wire(wire, tip, receipt_file.stat().st_size, tip['receipt_sha256'], chain)
    return wire, span, pin
