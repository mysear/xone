#!/usr/bin/env python3
"""Reverify the same-release Parser sampling campaign for the eight launch chains."""

import argparse
import json
from pathlib import Path
import sys
from types import SimpleNamespace

from parser_build_manifest import read_build_manifest
from parser_field_evidence import RESULTS, digest, fields, require, sampling_statistics, uint, validate_policy
from parser_field_release import verify_release
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json


SCOPE = 'FIELD_PARSER_STEADY_STATE_SLO'
PREFLIGHT_SCOPE = SCOPE + '_PREFLIGHT'
APPROVAL_FIELDS = {'version', 'manifest_sha256', 'targets_sha256', 'window', 'chains'}
PREFLIGHT_FIELDS = APPROVAL_FIELDS | {'scope'}
PREFLIGHT_CHAIN_FIELDS = {'policy_sha256', 'max_sample_gap_ms', 'min_common_qualified_samples'}
APPROVAL_V2_FIELDS = {'version', 'preflight', 'captures'}
CAPTURE_FIELDS = {'capture_sha256', 'approval_sha256'}
WINDOW_FIELDS = {'start_unix_ms', 'end_unix_ms', 'min_common_overlap_ms'}
CHAIN_FIELDS = CAPTURE_FIELDS | {'policy_sha256', 'max_sample_gap_ms'}
INPUT_FIELDS = {'policy', 'capture', 'approval', 'runtime_receipts'}


def validate_release_window(approval, launch_chains, targets_sha256, expected_manifest_sha256):
    require(digest(approval['manifest_sha256']) and approval['targets_sha256'] == targets_sha256
            and (expected_manifest_sha256 is None or approval['manifest_sha256'] == expected_manifest_sha256),
            'FIELD_SLO_APPROVED_RELEASE_AND_TARGETS')
    window = approval['window']
    require(fields(window, WINDOW_FIELDS) and uint(window['start_unix_ms'], 1)
            and uint(window['end_unix_ms'], window['start_unix_ms'] + 1)
            and uint(window['min_common_overlap_ms'], 1, window['end_unix_ms'] - window['start_unix_ms']),
            'FIELD_SLO_APPROVED_WINDOW')
    require(fields(approval['chains'], launch_chains), 'FIELD_SLO_APPROVED_LAUNCH_CHAINS')
    return window['end_unix_ms'] - window['start_unix_ms']


def validate_approval(approval, launch_chains, targets_sha256, expected_manifest_sha256):
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1), 'FIELD_SLO_APPROVAL')
    duration = validate_release_window(approval, launch_chains, targets_sha256, expected_manifest_sha256)
    for row in approval['chains'].values():
        require(fields(row, CHAIN_FIELDS) and all(digest(row[key]) for key in CHAIN_FIELDS - {'max_sample_gap_ms'})
                and uint(row['max_sample_gap_ms'], 1, duration),
                'FIELD_SLO_APPROVED_CHAIN_POLICY')


def launch_targets():
    from launch_parser_windows import LAUNCH_CHAINS, TARGETS, read_object

    config, targets_sha256 = read_object(TARGETS, 128 << 10)
    targets = {value['chain_key']: value for value in config['targets'].values()}
    require(targets.keys() == LAUNCH_CHAINS, 'FIELD_SLO_LAUNCH_TARGETS')
    return targets, targets_sha256


def validate_preflight(plan, targets, targets_sha256, expected_manifest_sha256):
    require(fields(plan, PREFLIGHT_FIELDS) and uint(plan['version'], 1, 1) and plan['scope'] == PREFLIGHT_SCOPE,
            'FIELD_SLO_PREFLIGHT_FORMAT')
    duration = validate_release_window(plan, targets.keys(), targets_sha256, expected_manifest_sha256)
    for row in plan['chains'].values():
        require(fields(row, PREFLIGHT_CHAIN_FIELDS) and digest(row['policy_sha256'])
                and uint(row['max_sample_gap_ms'], 1, duration)
                and uint(row['min_common_qualified_samples'], 1), 'FIELD_SLO_PREFLIGHT_CHAIN')
    return plan


def read_slo_preflight(path, sha256):
    targets, targets_sha256 = launch_targets()
    return validate_preflight(pinned_json(path, sha256, MAX_POLICY_BYTES), targets, targets_sha256, None)


def resolve_campaign(approval, base, targets, targets_sha256, expected_manifest_sha256):
    if fields(approval, APPROVAL_V2_FIELDS) and uint(approval['version'], 2, 2):
        pin, captures = approval['preflight'], approval['captures']
        require(fields(pin, {'path', 'sha256'}) and isinstance(pin['path'], str) and bool(pin['path'])
                and digest(pin['sha256']) and isinstance(captures, dict) and captures.keys() <= targets.keys(),
                'FIELD_SLO_PREFLIGHT_APPROVAL')
        plan = validate_preflight(pinned_json(base / pin['path'], pin['sha256'], MAX_POLICY_BYTES),
                                  targets, targets_sha256, expected_manifest_sha256)
        entries = {}
        for chain, row in captures.items():
            require(fields(row, CAPTURE_FIELDS) and all(digest(value) for value in row.values()),
                    'FIELD_SLO_APPROVED_CAPTURE')
            entries[chain] = plan['chains'][chain] | row
        return plan['manifest_sha256'], plan['window'], entries, pin['sha256']
    validate_approval(approval, targets.keys(), targets_sha256, expected_manifest_sha256)
    return approval['manifest_sha256'], approval['window'], approval['chains'], None


def sampling_window(rows, window, clock, max_gap):
    first, last = rows[0], rows[-1]
    start, end = window['start_unix_ms'], window['end_unix_ms']
    gaps = []
    continuous_clock = True
    inside = True
    offsets = []
    for row in rows:
        started, finished = row['started_unix_ms'], row['sample_finished_unix_ms']
        inside &= started - clock >= start and finished + clock <= end
        elapsed = finished - started
        continuous_clock &= elapsed >= 0 and abs(elapsed - row['sample_elapsed_ms']) <= clock + 2
        offsets.extend((started - row['started_ms'], finished - row['started_ms'] - row['sample_elapsed_ms']))
    for before, after in zip(rows, rows[1:]):
        gap = after['started_ms'] - before['started_ms']
        wall_gap = after['started_unix_ms'] - before['started_unix_ms']
        continuous_clock &= min(gap, wall_gap) >= 0 and abs(gap - wall_gap) <= clock + 2
        gaps.append(max(gap, wall_gap + 2 * clock))
    continuous_clock &= max(offsets) - min(offsets) <= 2 * (clock + 2)
    coverage_start = first['sample_finished_unix_ms'] + clock
    coverage_end = last['started_unix_ms'] - clock
    start_edge_gap = coverage_start - start
    end_edge_gap = end - coverage_end
    return dict(coverage_start_unix_ms=coverage_start, coverage_end_unix_ms=coverage_end,
                max_observed_gap_ms=max(gaps, default=None), start_edge_gap_ms=start_edge_gap, end_edge_gap_ms=end_edge_gap,
                checks=dict(clock_consistent=continuous_clock, all_samples_inside_window=inside,
                            sample_spacing_met=bool(gaps) and max(gaps) <= max_gap,
                            window_edges_covered=max(start_edge_gap, end_edge_gap) <= max_gap))


def validate_slo_policy(policy, chain, target, entry):
    validate_policy(policy)
    require(policy['scope'] == 'FIELD' and policy['chain_key'] == chain and policy['genesis_hash'] == target['genesis_hash'],
            'FIELD_SLO_CHAIN_IDENTITY')
    if 'min_common_qualified_samples' in entry:
        require(policy['sample_count'] >= 4
                and uint(entry['min_common_qualified_samples'], 1, policy['sample_count'] - 2),
                'FIELD_SLO_PREFLIGHT_SAMPLE_COUNT')
    return policy


def verify_chain(chain, target, entry, paths, base, manifest_path, manifest_sha256, window):
    require(fields(paths, INPUT_FIELDS)
            and all(isinstance(paths[key], str) and paths[key] for key in INPUT_FIELDS - {'runtime_receipts'}),
            'FIELD_SLO_CAPTURE_INPUT')
    receipts = paths['runtime_receipts']
    require(isinstance(receipts, list) and bool(receipts)
            and all(isinstance(row, list) and len(row) == 2 and isinstance(row[0], str) and row[0] and digest(row[1])
                    for row in receipts), 'FIELD_SLO_RUNTIME_RECEIPTS')
    pinned = {key: base / paths[key] for key in ('policy', 'capture', 'approval')}
    policy = validate_slo_policy(pinned_json(pinned['policy'], entry['policy_sha256'], MAX_POLICY_BYTES),
                                 chain, target, entry)
    report = verify_release(SimpleNamespace(
        mode='sample', manifest=manifest_path, manifest_sha256=manifest_sha256, **pinned,
        policy_sha256=entry['policy_sha256'], capture_sha256=entry['capture_sha256'], approval_sha256=entry['approval_sha256'],
        runtime_receipt=[(base / path, sha256) for path, sha256 in receipts]))
    observed = report['observation']
    require(report['field_release_verified'] is True and report['manifest_sha256'] == manifest_sha256
            and report['capture_sha256'] == entry['capture_sha256'] and report['approval_sha256'] == entry['approval_sha256']
            and observed['scope'] == 'FIELD' and observed['chain_key'] == chain
            and observed['policy_sha256'] == entry['policy_sha256'] and len(observed['samples']) == policy['sample_count'],
            'FIELD_SLO_RELEASE_OBSERVATION')
    timing = sampling_window(observed['samples'], window, policy['clock_uncertainty_ms'], entry['max_sample_gap_ms'])
    counts = observed['counts']
    checks = dict(timing['checks'], no_false_ready=counts['FALSE_READY'] == 0,
                  min_qualified_samples_met=counts['QUALIFIED'] >= policy['min_qualified_samples'])
    timing['checks'] = checks
    if not checks['no_false_ready'] or counts['NOT_READY'] > policy['sample_count'] - policy['min_qualified_samples']:
        verdict = 'FAIL'
    elif observed['verdict'] == 'PASS' and all(checks.values()):
        verdict = 'PASS'
    else:
        verdict = 'INCONCLUSIVE'
    limits = {name: policy[name] for name in ('min_qualified_samples', 'max_state_age_ms', 'max_head_age_ms',
                                               'max_block_lag', 'max_sample_ms', 'clock_uncertainty_ms')}
    limits['max_sample_gap_ms'] = entry['max_sample_gap_ms']
    operators = policy['source_operators']
    source_approval = dict(owner_operators=sorted(set(operators['owner'])), witness_operator=operators['witness'],
                           witness_url_sha256=policy['witness_url_sha256'])
    return (dict(verdict=verdict, confirmation_tag=policy['confirmation_tag'], counts=counts, **timing,
                 approval_sha256=entry['approval_sha256'], policy_sha256=entry['policy_sha256'],
                 capture_sha256=entry['capture_sha256'], source_approval=source_approval, approved_limits=limits,
                 parser_accepted_sockets_verified=report.get('parser_accepted_sockets_verified') is True,
                 statistics=observed['sampling_statistics']),
            observed['samples'])


def common_window_observation(chain, result, samples, window, minimum):
    clock = result['approved_limits']['clock_uncertainty_ms']
    max_gap = result['approved_limits']['max_sample_gap_ms']
    start, end = window['start_unix_ms'], window['end_unix_ms']
    contained = [row for row in samples if row['started_unix_ms'] - clock >= start
                 and row['sample_finished_unix_ms'] + clock <= end]
    count = len(contained)
    required = result['approved_limits']['min_qualified_samples']
    # Preserve the campaign's approved minimum success fraction in the common cohort.
    required_here = max(minimum, (required * count + len(samples) - 1) // len(samples))
    counts = {outcome: sum(row['result'] == outcome for row in contained) for outcome in RESULTS}
    timing = sampling_window(contained, window, clock, max_gap) if contained else None
    trusted = result['checks']['clock_consistent'] and result['checks']['all_samples_inside_window']
    checks = dict(adequate_attempts=count >= required_here, qualified_samples_met=counts['QUALIFIED'] >= required_here,
                  continuous_sampling=trusted and timing is not None and all(timing['checks'].values()))
    if checks['continuous_sampling'] and checks['adequate_attempts'] and counts['NOT_READY'] > count - required_here:
        verdict = 'FAIL'
    else:
        verdict = 'PASS' if all(checks.values()) else 'INCONCLUSIVE'
    return dict(verdict=verdict, required_qualified_samples=required_here, counts=counts, checks=checks,
                timing=timing, statistics=sampling_statistics(contained, count, chain.startswith('solana:')))


def verify_campaign(approval_path, approval_sha256, inputs_path, manifest_path, *, expected_manifest_sha256=None):
    from launch_parser_windows import read_object

    targets, targets_sha256 = launch_targets()
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    manifest_sha256, window, entries, preflight_sha256 = resolve_campaign(
        approval, approval_path.parent, targets, targets_sha256, expected_manifest_sha256)
    candidate = read_build_manifest(manifest_path, manifest_sha256)
    inputs, _ = read_object(inputs_path, 512 << 10)
    require(inputs.keys() <= targets.keys() and (preflight_sha256 is None or inputs.keys() == entries.keys()),
            'FIELD_SLO_CAPTURE_CHAINS')
    chains, samples = {}, {}
    for chain in sorted(inputs):
        chains[chain], samples[chain] = verify_chain(chain, targets[chain], entries[chain], inputs[chain],
                                                      inputs_path.parent, manifest_path, manifest_sha256, window)
    missing = sorted(targets.keys() - chains.keys())
    common = None
    overlap = 0
    if not missing:
        start = max(row['coverage_start_unix_ms'] for row in chains.values())
        end = min(row['coverage_end_unix_ms'] for row in chains.values())
        if end > start:
            common = dict(start_unix_ms=start, end_unix_ms=end)
            overlap = end - start
            for chain, row in chains.items():
                row['common_window'] = common_window_observation(
                    chain, row, samples[chain], common, entries[chain].get('min_common_qualified_samples', 1))
    overlap_met = overlap >= window['min_common_overlap_ms']
    if (any(row['verdict'] == 'FAIL' for row in chains.values())
            or overlap_met and any(row['common_window']['verdict'] == 'FAIL' for row in chains.values())):
        verdict = 'FAIL'
    elif overlap_met and all(row['verdict'] == row['common_window']['verdict'] == 'PASS' for row in chains.values()):
        verdict = 'PASS'
    else:
        verdict = 'INCONCLUSIVE'
    return dict(version=2 if preflight_sha256 else 1, scope=SCOPE, verdict=verdict, approval_sha256=approval_sha256,
                preflight_sha256=preflight_sha256, targets_sha256=targets_sha256, manifest_sha256=manifest_sha256,
                source=candidate['source'], approved_window=window, chains=chains, missing_chains=missing,
                common_window=common, common_observation_ms=overlap)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--approval', required=True, type=Path)
    cli.add_argument('--approval-sha256', required=True)
    cli.add_argument('--inputs', required=True, type=Path)
    cli.add_argument('--manifest', required=True, type=Path)
    args = cli.parse_args()
    try:
        result = verify_campaign(args.approval, args.approval_sha256, args.inputs, args.manifest)
    except (OSError, ValueError, TypeError, KeyError, RecursionError) as error:
        reason = str(error)
        print(reason if reason.startswith('FIELD_SLO_') else 'Parser steady-state SLO evidence rejected.', file=sys.stderr)
        return 2
    print(json.dumps(result, indent=2, allow_nan=False))
    return 0 if result['verdict'] == 'PASS' else 1


if __name__ == '__main__':
    sys.exit(main())
