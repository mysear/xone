"""Bind Linux process suspend and resume observations to one field takeover."""

from pathlib import Path

from parser_field_evidence import digest, fields, require, uint
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_runtime_receipt import validate_receipt


NS_PER_MS = 1_000_000
MAX_PHASE_BYTES = 8192
PHASE_STATES = {'before': 'RUNNING', 'stopped': 'STOPPED', 'held': 'STOPPED', 'resumed': 'RUNNING'}
APPROVAL_FIELDS = {'version', 'capture_sha256', 'manifest_sha256', 'event_id', 'nonce',
                   'observer_clock_uncertainty_ms', 'phases'}
PHASE_FIELDS = {'version', 'scope', 'event_id', 'nonce', 'state', 'thread_count', 'observation_unix_ns', 'runtime'}


def sampler_origin(capture, sides):
    # Takeover records one monotonic clock. Each exchange yields two bounds on
    # its UTC origin, allowing for the approved clock error and ms rounding.
    lower, upper = None, None
    for role in ('old', 'new'):
        side = capture[role]
        groups = [side['opening'], *side['samples'], side['closing']]
        if role == 'old':
            groups.append(capture['old_return'])
        margin = sides[role]['clock_uncertainty_ms'] + 2
        for group in groups:
            for wire in group.values():
                if wire is None:
                    continue
                for wall, monotonic in (('started_unix_ms', 'started_ms'), ('unix_ms', 'finished_ms')):
                    origin = wire[wall] - wire[monotonic]
                    low, high = origin - margin, origin + margin
                    lower = low if lower is None else max(lower, low)
                    upper = high if upper is None else min(upper, high)
    require(lower is not None and 0 < lower <= upper, 'FIELD_FAULT_INCONSISTENT_CAPTURE_CLOCK')
    return lower * NS_PER_MS, upper * NS_PER_MS


def read_phases(approval, directory, candidate, manifest_sha256):
    phases = {}
    hashes = {}
    for name, expected in PHASE_STATES.items():
        entry = approval['phases'][name]
        require(fields(entry, {'path', 'sha256'}) and isinstance(entry['path'], str) and bool(entry['path'])
                and digest(entry['sha256']) and entry['sha256'] not in hashes.values(), 'FIELD_FAULT_PHASE_INPUT')
        raw = pinned_json(directory / entry['path'], entry['sha256'], MAX_PHASE_BYTES)
        require(fields(raw, PHASE_FIELDS) and uint(raw['version'], 1, 1) and raw['scope'] == 'LINUX_PARSER_PROCESS_STATE'
                and raw['event_id'] == approval['event_id'] and raw['nonce'] == approval['nonce']
                and raw['state'] == expected and uint(raw['thread_count'], 1), 'FIELD_FAULT_PHASE_IDENTITY')
        runtime = validate_receipt(raw['runtime'], candidate, manifest_sha256)
        interval = raw['observation_unix_ns']
        require(isinstance(interval, list) and len(interval) == 2 and uint(interval[0], 1)
                and uint(interval[1], interval[0])
                and interval[0] <= runtime['observation_unix_ns'][0] <= runtime['observation_unix_ns'][1] <= interval[1],
                'FIELD_FAULT_PHASE_CLOCK')
        phases[name], hashes[name] = raw, entry['sha256']
    return phases, hashes


def bind_old_instance(phases, periods, receipts):
    started = phases['before']['observation_unix_ns'][0]
    finished = phases['resumed']['observation_unix_ns'][1]
    identity_fields = ('role', 'machine', 'executable', 'process', 'listener')
    for period in periods:
        if not period['opening_unix_ns'] <= started <= finished <= period['closing_unix_ns']:
            continue
        identity = receipts[period['before_sha256']]
        if all(all(row['runtime'][key] == identity[key] for key in identity_fields) for row in phases.values()):
            return
    raise ValueError('FIELD_FAULT_OLD_RUNTIME_MISMATCH')


def verify_process_fault(approval_path, approval_sha256, capture, report, manifest_sha256, capture_sha256, sides,
                         candidate, old_periods, receipts):
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True,
            'FIELD_FAULT_REQUIRES_BOUND_TAKEOVER')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    event = capture['event']
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1)
            and approval['capture_sha256'] == capture_sha256 and approval['manifest_sha256'] == manifest_sha256
            and approval['event_id'] == report['event_id'] and approval['nonce'] == event['nonce']
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and fields(approval['phases'], PHASE_STATES.keys()), 'FIELD_FAULT_APPROVAL')
    phases, hashes = read_phases(approval, approval_path.parent, candidate, manifest_sha256)
    require(hashes['stopped'] == event['receipt']['fault_evidence_sha256'], 'FIELD_FAULT_ACK_BINDING')
    times = {name: row['observation_unix_ns'] for name, row in phases.items()}
    ordered = list(times.values())
    require(all(a[1] <= b[0] for a, b in zip(ordered, ordered[1:])), 'FIELD_FAULT_PHASE_ORDER')
    bind_old_instance(phases, old_periods, receipts)

    armed, ack = event['armed_ms'], event['acknowledged_ms']
    samples = report['observations']['new']['samples']
    first = next((row for row in samples[1:] if row['started_ms'] >= ack and row['result'] == 'QUALIFIED'), None)
    require(first is not None, 'FIELD_FAULT_NEW_OWNER_UNWITNESSED')
    qualified = first['started_ms'] + first['sample_elapsed_ms']
    returned = report['old_return']['started_ms']
    lower, upper = sampler_origin(capture, sides)
    uncertainty = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    require(times['before'][0] - uncertainty >= upper + (armed + 1) * NS_PER_MS
            and times['stopped'][1] + uncertainty <= lower + ack * NS_PER_MS
            and times['held'][0] - uncertainty >= upper + (qualified + 1) * NS_PER_MS
            and times['resumed'][1] + uncertainty <= lower + returned * NS_PER_MS, 'FIELD_FAULT_EVENT_CLOCK')
    return dict(version=1, scope='FIELD_LINUX_PROCESS_SUSPEND', approval_sha256=approval_sha256,
                fault_execution_verified=True, receipt_sha256=hashes, observation_unix_ns=times)
