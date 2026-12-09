#!/usr/bin/env python3
"""Observe a Parser serving handoff on one clock and reverify the original responses offline."""

import argparse
from contextlib import ExitStack, contextmanager
import json
from pathlib import Path
import secrets
import sys
import time

from parser_build_manifest import file_identity, unique_object
from parser_field_evidence import (CaptureReader, bracket, digest, fields, matches, owner_status, report_capture,
                                   require, sample_report, uint, validate_policy)
from parser_field_sampler import (MAX_CAPTURE_BYTES, MAX_POLICY_BYTES, add_parser_tls_arguments, atomic_json,
                                  configured_sampler, endpoint, parser_tls_from_args, pinned_json)


ROLES = ('old', 'new')
RETURN_ROUTES = ('live', 'status', 'baseline', 'bootstrap')
RECEIPT_FIELDS = {'version', 'event_id', 'nonce', 'fault_evidence_sha256'}
MAX_RECEIPT_BYTES = 4096
MAX_OLD_PEER_PROBE_MS = 1_000
POLICY_FIELDS = {'version', 'scope', 'event_id', 'old_policy_sha256', 'new_policy_sha256', 'max_takeover_ms'}


def read_policies(args):
    policy = pinned_json(args.policy, args.policy_sha256, MAX_POLICY_BYTES)
    require((fields(policy, POLICY_FIELDS) and uint(policy['version'], 1, 1)
             or fields(policy, POLICY_FIELDS | {'post_return_samples'}) and uint(policy['version'], 2, 2))
            and policy['scope'] in ('LOCAL_CONTROLLED', 'FIELD')
            and matches(r'[A-Za-z0-9][A-Za-z0-9._-]{0,127}', policy['event_id'])
            and uint(policy['max_takeover_ms'], 1, 3_600_000), 'TAKEOVER_POLICY')
    sides = {role: validate_policy(pinned_json(getattr(args, role + '_policy'), policy[role + '_policy_sha256'],
                                             MAX_POLICY_BYTES)) for role in ROLES}
    old, new = (sides[role] for role in ROLES)
    require(old['scope'] == new['scope'] == policy['scope'] and old['parser_url_sha256'] != new['parser_url_sha256']
            and all(old[key] == new[key] for key in ('chain_key', 'genesis_hash', 'confirmation_tag', 'witness_url_sha256',
                                                     'assignment_version', 'scope_hash', 'adapter_set_hash',
                                                     'interval_ms', 'sample_count'))
            and old['sample_count'] >= 3, 'TAKEOVER_SIDE_POLICIES')
    if policy['version'] == 2:
        require(uint(policy['post_return_samples'], 2, old['sample_count'] - 2), 'TAKEOVER_POST_RETURN_SAMPLES')
    require(old['sample_count'] * (old['max_sample_ms'] + new['max_sample_ms'] + old['interval_ms']) <= 3_600_000,
            'TAKEOVER_WINDOW_LIMIT')
    if policy['scope'] == 'FIELD':
        require(old['source_operators']['witness'] == new['source_operators']['witness'], 'TAKEOVER_WITNESS_OPERATOR')
    return policy, sides


def valid_receipt(receipt, event_id, nonce):
    return (fields(receipt, RECEIPT_FIELDS) and uint(receipt['version'], 1, 1) and receipt['event_id'] == event_id
            and receipt['nonce'] == nonce and digest(receipt['fault_evidence_sha256']))


def read_receipt(path, event_id, nonce):
    try:
        if path.is_symlink() or not path.is_file():
            return None
        with path.open('rb') as stream:
            raw = stream.read(MAX_RECEIPT_BYTES + 1)
        if len(raw) <= MAX_RECEIPT_BYTES:
            receipt = json.loads(raw, object_pairs_hook=unique_object)
            if valid_receipt(receipt, event_id, nonce):
                return receipt
    except (OSError, ValueError, RecursionError):
        pass
    return None


def return_paths(chain_route):
    return ('/health/live', chain_route + '/status', chain_route + '/baseline', chain_route + '/bootstrap')


def observe_old_return(sampler):
    deadline = time.monotonic() + sampler.policy['max_sample_ms'] / 1000
    return {key: sampler.owner_read(path, deadline)[0] for key, path in zip(RETURN_ROUTES, return_paths(sampler.chain_route))}


def elapsed(group):
    wires = [wire for wire in group.values() if wire is not None]
    return min(wire['started_ms'] for wire in wires), max(wire['finished_ms'] for wire in wires)


def verify_old_return(evidence, policy):
    require(fields(evidence, set(RETURN_ROUTES)), 'TAKEOVER_OLD_RETURN_FIELDS')
    reader = CaptureReader(policy['clock_uncertainty_ms'])
    chain_route = '/internal/chains/' + policy['chain_key']
    bodies = {key: reader.read(evidence[key], {'path': path})
              for key, path in zip(RETURN_ROUTES, return_paths(chain_route))}
    solana = policy['chain_key'].startswith('solana:')
    live = (evidence['live']['status'] == 200 and isinstance(bodies['live'], dict) and bodies['live'].get('live') is True)
    ready, _ = owner_status(evidence['status'], bodies['status'], solana)
    ref = bodies['baseline'].get('reference') if isinstance(bodies['baseline'], dict) else None
    served_snapshot = (evidence['baseline']['status'] == 200 and isinstance(ref, dict)
                       and ref.get('owner_assignment_version') == policy['assignment_version']
                       and ref.get('scope_hash') == policy['scope_hash'])
    declined = True
    for key, error in (('baseline', 'CHAIN_NOT_READY'), ('bootstrap', 'BOOTSTRAP_NOT_READY')):
        body = bodies[key]
        declined = (declined and evidence[key]['status'] == 503 and isinstance(body, dict)
                    and (matches(r'[A-Z][A-Z0-9_]{0,127}', body.get('error')) if solana else body.get('error') == error))
    window = elapsed(evidence)
    return {'started_ms': window[0], 'finished_ms': window[1], 'live': live, 'ready': ready,
            'served_current': ready is True or served_snapshot,
            'read_rejection': live and ready is False and declined and window[1] - window[0] <= policy['max_sample_ms']}


def ordered_rounds(capture, old_return, post_return_samples=1):
    old, new = (capture[role] for role in ROLES)
    groups = [old['opening'], new['opening']]
    for index, (left, right) in enumerate(zip(old['samples'], new['samples'], strict=True)):
        groups.append(left)
        if index == len(old['samples']) - post_return_samples:
            groups.append(capture['old_return'])
        groups.append(right)
    groups.extend((old['closing'], new['closing']))
    ranges = [elapsed(group) for group in groups]
    require(all(previous[1] <= following[0] for previous, following in zip(ranges, ranges[1:])),
            'TAKEOVER_SHARED_CLOCK_ORDER')
    return elapsed(new['samples'][0])[1], old_return['started_ms']


def transition(report, old, new, event, old_return, budget, *, followup=False, timing_uncertainty_ms=0):
    before = old['samples'][0]
    if old['binding_errors'] or new['binding_errors'] or old['confirmation_policy'] != new['confirmation_policy']:
        return 'INCONCLUSIVE', 'INSTANCE_OR_CONFIRMATION_IDENTITY_UNBOUND'
    if old['counts']['FALSE_READY'] or new['counts']['FALSE_READY']:
        return 'FAIL', 'FALSE_READY_OBSERVED'
    if before['result'] != 'QUALIFIED' or new['samples'][0]['result'] != 'NOT_READY':
        return 'INCONCLUSIVE', 'PRE_FAULT_ROLES_UNPROVEN'
    report['old_fence'] = before['owner_fence']
    acknowledged = event['acknowledged_ms']
    if acknowledged is None:
        return 'INCONCLUSIVE', 'FAULT_RECEIPT_MISSING'
    first = next((index for index, row in enumerate(new['samples']) if row['result'] == 'QUALIFIED'), None)
    if first is None:
        return 'INCONCLUSIVE', 'NEW_OWNER_NOT_WITNESSED'
    candidate = new['samples'][first]
    if any(row['ready'] is True for row in old['samples'][first + 1:]):
        return 'FAIL', 'OLD_OWNER_STILL_READY'
    if old_return['served_current'] and old_return['started_ms'] >= candidate['started_ms'] + candidate['sample_elapsed_ms']:
        return 'FAIL', 'OLD_OWNER_STILL_SERVING'
    if any(row['started_ms'] < acknowledged and (row['ready'] is True or row.get('ready_after') is True)
           for row in new['samples']):
        return 'INCONCLUSIVE', 'NEW_OWNER_PRECEDES_FAULT_ACKNOWLEDGMENT'
    fence = candidate['owner_fence']
    report['new_fence'] = fence
    prior_fences = [row[key] for row in old['samples'][:first + 1] for key in ('owner_fence', 'owner_fence_after')
                    if row.get(key) is not None]
    if any(fence['writer_epoch'] <= prior['writer_epoch'] or fence['journal_seq'] <= prior['journal_seq']
           for prior in prior_fences):
        return 'FAIL', 'NEW_OWNER_FENCE_NOT_ADVANCED'
    if (any(fence['canonical_epoch'] != prior['canonical_epoch'] for prior in prior_fences)
            or candidate['owner_number_or_slot'] < before['owner_number_or_slot']
            or candidate['owner_number_or_slot'] == before['owner_number_or_slot']
            and candidate['owner_block_hash'] != before['owner_block_hash']):
        return 'INCONCLUSIVE', 'CANONICAL_CONTINUITY_UNPROVEN'
    finished = candidate['started_ms'] + candidate['sample_elapsed_ms']
    # Millisecond offsets are truncated; round the resulting upper bound outward.
    report['first_qualified_upper_ms'] = finished - event['armed_ms'] + 1 + timing_uncertainty_ms
    if first == len(new['samples']) - 1 or old_return['started_ms'] < finished:
        return 'INCONCLUSIVE', 'OLD_RETURN_PRECEDES_VERIFIED_TAKEOVER'
    if not old_return['read_rejection']:
        return 'INCONCLUSIVE', 'OLD_READ_REJECTION_UNPROVEN'
    report['old_read_rejection_verified'] = True
    if any(row['result'] != 'QUALIFIED' or row['owner_fence']['writer_epoch'] != fence['writer_epoch']
           or row['owner_fence']['canonical_epoch'] != fence['canonical_epoch'] for row in new['samples'][first:]):
        return 'INCONCLUSIVE', 'NEW_OWNER_SERVING_NOT_STABLE'
    final = new['samples'][-1]
    if followup:
        final = next((row for row in new['samples'][first:]
                      if row['started_ms'] >= old_return['finished_ms']), None)
        if final is None:
            return 'INCONCLUSIVE', 'POST_RETURN_NEW_OWNER_UNOBSERVED'
    final_end = final['started_ms'] + final['sample_elapsed_ms']
    report['serving_handoff_upper_ms'] = (max(old_return['finished_ms'], final_end) - event['armed_ms']
                                         + 1 + timing_uncertainty_ms)
    if report['serving_handoff_upper_ms'] > budget:
        return 'INCONCLUSIVE', 'SAMPLING_UPPER_BOUND_EXCEEDS_BUDGET'
    return 'PASS', None


def report_takeover(policy, sides, capture, policy_sha256):
    capture_fields = {'version', 'policy_sha256', 'old', 'new', 'event', 'old_return'}
    observer_fields = capture_fields | {'observer_timing_uncertainty_ms'}
    remote_clock = max(sides[role]['clock_uncertainty_ms'] for role in ROLES) + 2
    require((fields(capture, capture_fields) and uint(capture['version'], 1, 1)
             or (fields(capture, observer_fields) and uint(capture['version'], 2, 2)
                 or fields(capture, observer_fields | {'old_reachability'}) and uint(capture['version'], 3, 3))
             and uint(capture['observer_timing_uncertainty_ms'], remote_clock, remote_clock))
            and capture['policy_sha256'] == policy_sha256, 'TAKEOVER_CAPTURE')
    reports = {role: report_capture(sides[role], capture[role], policy[role + '_policy_sha256']) for role in ROLES}
    old_return = verify_old_return(capture['old_return'], sides['old'])
    followup = policy['version'] == 2
    post_return_samples = policy.get('post_return_samples', 1)
    if followup:
        require(uint(post_return_samples, 2, len(capture['new']['samples']) - 2), 'TAKEOVER_POST_RETURN_SAMPLES')
    baseline_end, observed_end = ordered_rounds(capture, old_return, post_return_samples)
    event = capture['event']
    require(fields(event, {'armed_ms', 'nonce', 'acknowledged_ms', 'receipt'}), 'TAKEOVER_EVENT_FIELDS')
    armed, acknowledged, receipt = event['armed_ms'], event['acknowledged_ms'], event['receipt']
    if armed is None:
        require(event['nonce'] is None and acknowledged is None and receipt is None, 'TAKEOVER_UNARMED_EVENT')
    else:
        require(uint(armed, baseline_end, observed_end) and matches(r'[0-9a-f]{32}', event['nonce']), 'TAKEOVER_ARMED_EVENT')
        require(acknowledged is None and receipt is None or uint(acknowledged, armed, observed_end)
                and valid_receipt(receipt, policy['event_id'], event['nonce']), 'TAKEOVER_FAULT_RECEIPT')
    old_reachability = None
    if capture['version'] == 3:
        from parser_field_takeover_probe import verify_old_reachability

        side = sides['old']
        old_reachability = verify_old_reachability(capture, '/internal/chains/' + side['chain_key'],
                                                    side['max_sample_ms'], side['clock_uncertainty_ms'],
                                                    len(capture['old']['samples']) - post_return_samples)
    report = dict(version=1, scope=policy['scope'], policy_sha256=policy_sha256, event_id=policy['event_id'],
                  chain_key=sides['old']['chain_key'], fault_evidence_sha256=receipt['fault_evidence_sha256'] if receipt else None,
                  fault_armed_ms=armed, fault_acknowledged_ms=acknowledged, max_takeover_ms=policy['max_takeover_ms'],
                  old_fence=None, new_fence=None, first_qualified_upper_ms=None, serving_handoff_upper_ms=None,
                  old_read_rejection_verified=False,
                  old_unreachable_samples=sum(sample['status']['status'] is None for sample in capture['old']['samples']),
                  old_return=old_return, fault_execution_verified=False, field_release_verified=False, writer_journal_verified=False,
                  physical_fault_domains_verified=False, observations=reports)
    if old_reachability is not None:
        report['old_reachability'] = old_reachability
    report['verdict'], report['reason'] = transition(report, reports['old'], reports['new'], event, old_return,
                                                     policy['max_takeover_ms'], followup=followup,
                                                     timing_uncertainty_ms=capture.get('observer_timing_uncertainty_ms', 0))
    report['serving_observation_verdict'] = report['verdict']
    if policy['scope'] == 'FIELD' and report['verdict'] == 'PASS':
        report['verdict'], report['reason'] = 'INCONCLUSIVE', 'FAULT_EXECUTION_ATTESTATION_REQUIRED'
    return report


def observed_sample(sampler, capture, index):
    reader = CaptureReader(sampler.policy['clock_uncertainty_ms'])
    _, errors = bracket(reader, capture['opening'], sampler.policy, sampler.solana, sampler.chain_route)
    row = sample_report(reader, capture['samples'][index], sampler.policy, sampler.chain_route, sampler.solana)
    return row['result'] if not errors else 'INCONCLUSIVE'


@contextmanager
def takeover_samplers(args, policy, sides, started):
    commands = {role: getattr(args, role + '_observer_command', None) for role in ROLES}
    direct = [getattr(args, 'witness_url', None)]
    for role in ROLES:
        direct.extend(getattr(args, role + '_' + suffix, None) for suffix in (
            'parser_url', 'token_file', 'parser_tls_ca_file', 'parser_tls_cert_file', 'parser_tls_key_file'))
    if any(commands.values()):
        require(all(commands.values()) and not any(direct), 'TAKEOVER_COLLECT_MODE')
        from parser_field_takeover_client import RemoteTakeoverSampler, read_observer_command

        argv = {role: read_observer_command(commands[role]) for role in ROLES}
        with ExitStack() as stack:
            samplers = {
                role: stack.enter_context(RemoteTakeoverSampler(argv[role], sides[role], policy[role + '_policy_sha256'],
                                                                 started=started))
                for role in ROLES
            }
            require(len({sampler.endpoint_sha256 for sampler in samplers.values()}) == 2,
                    'TAKEOVER_DISTINCT_PARSER_ENDPOINTS')
            yield samplers, True
        return
    require(getattr(args, 'witness_url', None) and all(getattr(args, role + '_parser_url', None) for role in ROLES),
            'TAKEOVER_COLLECT_MODE')
    samplers = {
        role: configured_sampler(sides[role], getattr(args, role + '_parser_url'), args.witness_url,
                                 getattr(args, role + '_token_file'), started=started,
                                 parser_tls=parser_tls_from_args(args, role + '-parser'))
        for role in ROLES
    }
    require(len({endpoint(getattr(args, role + '_parser_url'), sides[role]['parser_url_sha256'], parser=True)[:2]
                 for role in ROLES}) == 2, 'TAKEOVER_DISTINCT_PARSER_ENDPOINTS')
    yield samplers, False


def collect(args, policy, sides):
    if getattr(args, 'probe_old_owner', False):
        require(all(getattr(args, role + '_observer_command', None) for role in ROLES), 'TAKEOVER_OLD_REACHABILITY_MODE')
    with takeover_samplers(args, policy, sides, time.monotonic()) as (samplers, distributed):
        return collect_samples(args, policy, sides, samplers, distributed=distributed)


def measure_old_peer(old, peer):
    from parser_field_takeover_probe import probe_owner_peer

    return probe_owner_peer(peer['ip'], peer['port'], started=old.started,
                            timeout_ms=min(MAX_OLD_PEER_PROBE_MS, old.policy['max_sample_ms']), off_host=True)


def collect_old_sample(old, baseline):
    from parser_field_takeover_client import ObserverUnavailable
    from parser_field_takeover_probe import probe_unavailable_sample

    if old.process is not None:
        try:
            return old.sample(), None
        except ObserverUnavailable:
            old.close()
    probe = measure_old_peer(old, baseline)
    if probe['outcome'] == 'CONNECTED':
        try:
            old.reconnect()
            return old.sample(), None
        except ObserverUnavailable:
            raise ValueError('TAKEOVER_OLD_REACHABILITY_CONNECTED_OBSERVER_UNAVAILABLE') from None
    return probe_unavailable_sample(probe, old.chain_route), probe


def collect_samples(args, policy, sides, samplers, *, distributed):
    args.output.mkdir(mode=0o700)
    capture = dict(version=1, policy_sha256=args.policy_sha256,
                   event=dict(armed_ms=None, nonce=None, acknowledged_ms=None, receipt=None))
    if distributed:
        clock_margin = max(sides[role]['clock_uncertainty_ms'] for role in ROLES) + 2
        capture.update(version=2, observer_timing_uncertainty_ms=clock_margin)
    for role in ROLES:
        capture[role] = dict(version=1, policy_sha256=policy[role + '_policy_sha256'],
                             opening=samplers[role].identity(), samples=[])
    for role in ROLES:
        capture[role]['samples'].append(samplers[role].sample())
    old = samplers['old']
    event = capture['event']
    reachability = None
    if tuple(observed_sample(samplers[role], capture[role], 0) for role in ROLES) == ('QUALIFIED', 'NOT_READY'):
        if getattr(args, 'probe_old_owner', False):
            status = capture['old']['samples'][0]['status']
            require(status.get('accepted_socket') is not None and 'tls_peer_ip' in status and 'tls_peer_port' in status,
                    'TAKEOVER_OLD_REACHABILITY_BASELINE')
            baseline = measure_old_peer(old, {'ip': status['tls_peer_ip'], 'port': status['tls_peer_port']})
            require(baseline['outcome'] == 'CONNECTED', 'TAKEOVER_OLD_REACHABILITY_BASELINE')
            reachability = dict(baseline=baseline, outages=[])
            capture.update(version=3, old_reachability=reachability)
        event.update(armed_ms=old.offset(), nonce=secrets.token_hex(16))
        atomic_json(args.output / 'armed.json', dict(version=1, event_id=policy['event_id'], nonce=event['nonce']))
    count = sides['old']['sample_count']
    return_index = count - policy.get('post_return_samples', 1)
    notified = False
    returned_marker = None
    for index in range(1, count):
        time.sleep(sides['old']['interval_ms'] / 1000)
        if event['armed_ms'] is not None and event['receipt'] is None:
            receipt = read_receipt(args.output / 'fault-ack.json', policy['event_id'], event['nonce'])
            if receipt is not None:
                event.update(acknowledged_ms=old.offset(), receipt=receipt)
        if reachability is not None and index < return_index:
            sample, probe = collect_old_sample(old, reachability['baseline'])
            if probe is not None:
                reachability['outages'].append(dict(sample_index=index, probe=probe))
        else:
            if reachability is not None and old.process is None:
                old.reconnect()
            sample = old.sample()
        capture['old']['samples'].append(sample)
        if index == return_index:
            capture['old_return'] = old.old_return() if distributed else observe_old_return(old)
            if index < count - 1 and verify_old_return(capture['old_return'], sides['old'])['read_rejection']:
                returned_marker = args.output / 'returned-qualified.json'
        capture['new']['samples'].append(samplers['new'].sample())
        if ((not notified or returned_marker is not None) and index < count - 1 and event['receipt'] is not None
                and observed_sample(samplers['new'], capture['new'], index) == 'QUALIFIED'):
            marker = dict(version=1, event_id=policy['event_id'], nonce=event['nonce'], sample_index=index)
            if not notified:
                atomic_json(args.output / 'new-qualified.json', marker)
                notified = True
            if returned_marker is not None:
                atomic_json(returned_marker, marker)
                returned_marker = None
    for role in ROLES:
        capture[role]['closing'] = samplers[role].identity()
    capture_path = args.output / 'capture.json'
    atomic_json(capture_path, capture)
    report = report_takeover(policy, sides, capture, args.policy_sha256)
    report['capture_sha256'] = file_identity(capture_path)['sha256']
    atomic_json(args.output / 'report.json', report)
    return report


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    commands = cli.add_subparsers(dest='mode', required=True)
    capture = commands.add_parser('collect')
    for role in ROLES:
        capture.add_argument('--' + role + '-parser-url')
        capture.add_argument('--' + role + '-token-file', type=Path)
        capture.add_argument('--' + role + '-observer-command', type=Path, help='JSON argv for a node-local observer')
        add_parser_tls_arguments(capture, role + '-parser')
    capture.add_argument('--witness-url')
    capture.add_argument('--probe-old-owner', action='store_true',
                         help='verify independent TCP unreachability during old observer loss')
    capture.add_argument('--output', required=True, type=Path)
    replay = commands.add_parser('replay')
    replay.add_argument('--capture', required=True, type=Path)
    replay.add_argument('--capture-sha256', required=True)
    for command in (capture, replay):
        command.add_argument('--policy', required=True, type=Path)
        command.add_argument('--policy-sha256', required=True)
        for role in ROLES:
            command.add_argument('--' + role + '-policy', required=True, type=Path)
    args = cli.parse_args()
    try:
        policy, sides = read_policies(args)
        if args.mode == 'collect':
            report = collect(args, policy, sides)
        else:
            recorded = pinned_json(args.capture, args.capture_sha256, 2 * MAX_CAPTURE_BYTES)
            report = report_takeover(policy, sides, recorded, args.policy_sha256)
            report['capture_sha256'] = args.capture_sha256
    except (OSError, ValueError, RecursionError) as exc:
        if str(exc) == 'TAKEOVER_COLLECT_MODE':
            print('Provide both observer command files or both Parser URLs and a witness URL.', file=sys.stderr)
        elif matches(r'TAKEOVER_(OBSERVER|OLD_REACHABILITY)_[A-Z_]{1,64}', str(exc)):
            print(f'Parser takeover evidence rejected ({exc}).', file=sys.stderr)
        else:
            print(f'Parser takeover evidence rejected ({type(exc).__name__}).', file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0 if report['verdict'] == 'PASS' else 1


if __name__ == '__main__':
    sys.exit(main())
