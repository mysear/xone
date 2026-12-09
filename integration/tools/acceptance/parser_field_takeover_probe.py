"""Direct numeric TCP observations for an old FIELD Parser during takeover."""

import errno
import ipaddress
import socket
import time

from parser_field_evidence import (
    MAX_SAMPLE_MS, SAMPLE_FIELDS, CaptureReader, canonical_peer_ip, fields, owner_status, require, uint,
)
from parser_runtime_receipt import validate_accepted_socket


TIMING_FIELDS = {'started_ms', 'finished_ms', 'started_unix_ms', 'unix_ms'}
PROBE_FIELDS = {'ip', 'port', 'outcome'} | TIMING_FIELDS
OUTCOMES = {
    errno.ECONNREFUSED: 'REFUSED',
    errno.ETIMEDOUT: 'TIMEOUT',
    errno.EHOSTUNREACH: 'HOST_UNREACHABLE',
    errno.ENETUNREACH: 'NETWORK_UNREACHABLE',
}
FAILURES = frozenset(OUTCOMES.values())


def _numeric_endpoint(ip, port, *, off_host=False):
    address = canonical_peer_ip(ip)
    require(address is not None and ip == address and uint(port, 1, 65535), 'TAKEOVER_OLD_REACHABILITY_PEER')
    numeric = ipaddress.ip_address(address)
    require(not numeric.is_unspecified and not numeric.is_multicast and address != '255.255.255.255'
            and not (numeric.version == 6 and numeric.is_link_local)
            and not (off_host and (numeric.is_loopback or numeric.is_link_local)),
            'TAKEOVER_OLD_REACHABILITY_PEER')
    if numeric.version == 6:
        return socket.AF_INET6, (address, port, 0, 0)
    return socket.AF_INET, (address, port)


def probe_owner_peer(ip, port, *, started, timeout_ms, off_host=False):
    """Connect to an observed numeric peer without sending application bytes."""
    family, sockaddr = _numeric_endpoint(ip, port, off_host=off_host)
    require(uint(timeout_ms, 1, MAX_SAMPLE_MS), 'TAKEOVER_OLD_REACHABILITY_TIMEOUT')
    opening = int((time.monotonic() - started) * 1000)
    now = time.time_ns() // 1_000_000
    try:
        with socket.socket(family, socket.SOCK_STREAM, socket.IPPROTO_TCP) as connection:
            connection.settimeout(timeout_ms / 1000)
            try:
                connection.connect(sockaddr)
                outcome = 'CONNECTED'
            except OSError as error:
                outcome = ('TIMEOUT' if isinstance(error, TimeoutError) and error.errno is None
                           else OUTCOMES.get(error.errno))
                if outcome is None:
                    raise ValueError('TAKEOVER_OLD_REACHABILITY_NO_NATIVE_RESULT') from None
            closing = int((time.monotonic() - started) * 1000)
            end = time.time_ns() // 1_000_000
    except OSError:
        raise ValueError('TAKEOVER_OLD_REACHABILITY_NO_NATIVE_RESULT') from None
    require(uint(opening) and uint(closing, opening) and uint(now, 1) and uint(end, now),
            'TAKEOVER_OLD_REACHABILITY_CLOCK')
    return dict(ip=ip, port=port, outcome=outcome, started_ms=opening, finished_ms=closing,
                started_unix_ms=now, unix_ms=end)


def probe_unavailable_sample(probe, chain_route):
    """The synthetic sample exposes no HTTP or RPC result from a direct socket probe."""
    require(isinstance(probe.get('outcome'), str) and probe['outcome'] in FAILURES,
            'TAKEOVER_OLD_REACHABILITY_OUTCOME')
    return dict.fromkeys(SAMPLE_FIELDS) | {'status': dict(
        request={'path': chain_route + '/status'}, status=None, failure='IO', body_base64=None,
        **{key: probe[key] for key in TIMING_FIELDS},
    )}


def _check_probe(probe, peer, max_sample_ms, wall_origin, clock):
    require(fields(probe, PROBE_FIELDS) and type(probe['port']) is int
            and (probe['ip'], probe['port']) == peer, 'TAKEOVER_OLD_REACHABILITY_PROBE')
    opening, closing = (probe[key] for key in ('started_ms', 'finished_ms'))
    now, end = (probe[key] for key in ('started_unix_ms', 'unix_ms'))
    require(uint(opening) and uint(closing, opening, opening + max_sample_ms + 1)
            and uint(now, 1) and uint(end, now) and abs((end - now) - (closing - opening)) <= clock + 2
            and abs(now - opening - wall_origin) <= 2 * clock + 2
            and abs(end - closing - wall_origin) <= 2 * clock + 2, 'TAKEOVER_OLD_REACHABILITY_CLOCK')


def _sample_wires(sample):
    wires = [wire for wire in sample.values() if wire is not None]
    require(bool(wires) and all(isinstance(wire, dict) and uint(wire.get('started_ms'))
                                and uint(wire.get('finished_ms'), wire['started_ms']) for wire in wires),
            'TAKEOVER_OLD_REACHABILITY_SAMPLE')
    return wires


def _has_no_http_or_witness(sample):
    status = sample['status']
    return (status['status'] is None and status['failure'] == 'IO'
            and all(wire is None for key, wire in sample.items() if key != 'status'))


def verify_old_reachability(capture, chain_route, max_sample_ms, clock_uncertainty_ms, return_index):
    """Rebind v3 numeric observations to the original authenticated old peer and rounds."""
    require(uint(capture.get('version'), 3, 3), 'TAKEOVER_OLD_REACHABILITY_VERSION')
    evidence = capture.get('old_reachability')
    require(fields(evidence, {'baseline', 'outages'}) and isinstance(evidence['outages'], list),
            'TAKEOVER_OLD_REACHABILITY_FIELDS')
    old, new = (capture[role]['samples'] for role in ('old', 'new'))
    require(isinstance(old, list) and isinstance(new, list) and len(old) == len(new)
            and uint(return_index, 1, len(old) - 1), 'TAKEOVER_OLD_REACHABILITY_SAMPLE')
    status = old[0]['status']
    reader = CaptureReader(clock_uncertainty_ms)
    body = reader.read(status, {'path': chain_route + '/status'})
    ready, _ = owner_status(status, body, chain_route.startswith('/internal/chains/solana:'))
    accepted = status.get('accepted_socket')
    require(ready is True and status['status'] == 200 and isinstance(accepted, dict),
            'TAKEOVER_OLD_REACHABILITY_BASELINE_STATUS')
    peer = status['tls_peer_ip'], status['tls_peer_port']
    _numeric_endpoint(*peer, off_host=True)
    # The release verifier additionally matches the accepted socket to the
    # approved before/after process receipts, including the PID and namespace.
    validate_accepted_socket(accepted, accepted.get('process'), *peer)
    wall_origin = status['started_unix_ms'] - status['started_ms']
    baseline = evidence['baseline']
    _check_probe(baseline, peer, max_sample_ms, wall_origin, clock_uncertainty_ms)
    initial_end = max(wire['finished_ms'] for sample in (old[0], new[0]) for wire in _sample_wires(sample))
    armed = capture['event']['armed_ms']
    require(baseline['outcome'] == 'CONNECTED' and initial_end <= baseline['started_ms']
            and uint(armed, baseline['finished_ms']), 'TAKEOVER_OLD_REACHABILITY_BASELINE_TIME')

    indexes = []
    for row in evidence['outages']:
        minimum = indexes[-1] + 1 if indexes else 1
        require(fields(row, {'sample_index', 'probe'}) and uint(row['sample_index'], minimum, return_index - 1),
                'TAKEOVER_OLD_REACHABILITY_OUTAGE_INDEX')
        index, probe = row['sample_index'], row['probe']
        _check_probe(probe, peer, max_sample_ms, wall_origin, clock_uncertainty_ms)
        before = max(wire['finished_ms'] for wire in _sample_wires(new[index - 1]))
        after = min(wire['started_ms'] for wire in _sample_wires(new[index]))
        require(max(armed, before) <= probe['started_ms'] <= probe['finished_ms'] <= after,
                'TAKEOVER_OLD_REACHABILITY_OUTAGE_TIME')
        require(old[index] == probe_unavailable_sample(probe, chain_route), 'TAKEOVER_OLD_REACHABILITY_OUTAGE_SAMPLE')
        indexes.append(index)
    require(indexes == [index for index, sample in enumerate(old) if _has_no_http_or_witness(sample)],
            'TAKEOVER_OLD_REACHABILITY_UNATTRIBUTED_SAMPLE')
    return dict(baseline=baseline, outage_sample_indexes=indexes)
