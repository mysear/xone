#!/usr/bin/env python3
"""Reverify the same-release Parser sampling campaign for the eight launch chains."""

import argparse
import json
from pathlib import Path
import sys
from types import SimpleNamespace

from parser_build_manifest import read_build_manifest
from parser_field_evidence import digest, fields, require, uint, validate_policy
from parser_field_release import verify_release
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json


SCOPE = 'FIELD_PARSER_STEADY_STATE_SLO'
APPROVAL_FIELDS = {'version', 'manifest_sha256', 'targets_sha256', 'window', 'chains'}
WINDOW_FIELDS = {'start_unix_ms', 'end_unix_ms', 'min_common_overlap_ms'}
CHAIN_FIELDS = {'policy_sha256', 'capture_sha256', 'approval_sha256', 'max_sample_gap_ms'}
INPUT_FIELDS = {'policy', 'capture', 'approval', 'runtime_receipts'}


def validate_approval(approval, launch_chains, targets_sha256, expected_manifest_sha256):
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1)
            and digest(approval['manifest_sha256']) and approval['targets_sha256'] == targets_sha256
            and (expected_manifest_sha256 is None or approval['manifest_sha256'] == expected_manifest_sha256),
            'FIELD_SLO_APPROVED_RELEASE_AND_TARGETS')
    window = approval['window']
    require(fields(window, WINDOW_FIELDS) and uint(window['start_unix_ms'], 1)
            and uint(window['end_unix_ms'], window['start_unix_ms'] + 1)
            and uint(window['min_common_overlap_ms'], 1, window['end_unix_ms'] - window['start_unix_ms']),
            'FIELD_SLO_APPROVED_WINDOW')
    chains = approval['chains']
    require(fields(chains, launch_chains), 'FIELD_SLO_APPROVED_LAUNCH_CHAINS')
    for row in chains.values():
        require(fields(row, CHAIN_FIELDS) and all(digest(row[key]) for key in CHAIN_FIELDS - {'max_sample_gap_ms'})
                and uint(row['max_sample_gap_ms'], 1, window['end_unix_ms'] - window['start_unix_ms']),
                'FIELD_SLO_APPROVED_CHAIN_POLICY')


def sampling_window(rows, window, clock, max_gap):
    first, last = rows[0], rows[-1]
    start, end = window['start_unix_ms'], window['end_unix_ms']
    gaps = []
    continuous_clock = True
    inside = True
    for row in rows:
        started, finished = row['started_unix_ms'], row['sample_finished_unix_ms']
        inside &= started - clock >= start and finished + clock <= end
        elapsed = finished - started
        continuous_clock &= elapsed >= 0 and abs(elapsed - row['sample_elapsed_ms']) <= clock + 2
    for before, after in zip(rows, rows[1:]):
        gap = after['started_ms'] - before['started_ms']
        wall_gap = after['started_unix_ms'] - before['started_unix_ms']
        continuous_clock &= min(gap, wall_gap) >= 0 and abs(gap - wall_gap) <= clock + 2
        gaps.append(max(gap, wall_gap + 2 * clock))
    coverage_start = first['unix_ms'] + clock
    coverage_end = last['started_unix_ms'] - clock
    start_edge_gap = coverage_start - start
    end_edge_gap = end - coverage_end
    return dict(coverage_start_unix_ms=coverage_start, coverage_end_unix_ms=coverage_end,
                max_observed_gap_ms=max(gaps, default=None), start_edge_gap_ms=start_edge_gap, end_edge_gap_ms=end_edge_gap,
                checks=dict(clock_consistent=continuous_clock, all_samples_inside_window=inside,
                            sample_spacing_met=bool(gaps) and max(gaps) <= max_gap,
                            window_edges_covered=max(start_edge_gap, end_edge_gap) <= max_gap))


def verify_chain(chain, target, entry, paths, base, manifest_path, manifest_sha256, window):
    require(fields(paths, INPUT_FIELDS)
            and all(isinstance(paths[key], str) and paths[key] for key in INPUT_FIELDS - {'runtime_receipts'}),
            'FIELD_SLO_CAPTURE_INPUT')
    receipts = paths['runtime_receipts']
    require(isinstance(receipts, list) and bool(receipts)
            and all(isinstance(row, list) and len(row) == 2 and isinstance(row[0], str) and row[0] and digest(row[1])
                    for row in receipts), 'FIELD_SLO_RUNTIME_RECEIPTS')
    pinned = {key: base / paths[key] for key in ('policy', 'capture', 'approval')}
    policy = validate_policy(pinned_json(pinned['policy'], entry['policy_sha256'], MAX_POLICY_BYTES))
    require(policy['scope'] == 'FIELD' and policy['chain_key'] == chain and policy['genesis_hash'] == target['genesis_hash'],
            'FIELD_SLO_CHAIN_IDENTITY')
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
    return dict(verdict=verdict, confirmation_tag=policy['confirmation_tag'], counts=counts, **timing,
                approval_sha256=entry['approval_sha256'], policy_sha256=entry['policy_sha256'],
                capture_sha256=entry['capture_sha256'], approved_limits=limits, statistics=observed['sampling_statistics'])


def verify_campaign(approval_path, approval_sha256, inputs_path, manifest_path, *, expected_manifest_sha256=None):
    from launch_parser_windows import LAUNCH_CHAINS, TARGETS, read_object

    config, targets_sha256 = read_object(TARGETS, 128 << 10)
    targets = {value['chain_key']: value for value in config['targets'].values()}
    require(targets.keys() == LAUNCH_CHAINS, 'FIELD_SLO_LAUNCH_TARGETS')
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    validate_approval(approval, LAUNCH_CHAINS, targets_sha256, expected_manifest_sha256)
    manifest_sha256 = approval['manifest_sha256']
    candidate = read_build_manifest(manifest_path, manifest_sha256)
    inputs, _ = read_object(inputs_path, 512 << 10)
    require(inputs.keys() <= LAUNCH_CHAINS, 'FIELD_SLO_CAPTURE_CHAINS')
    window = approval['window']
    chains = {chain: verify_chain(chain, targets[chain], approval['chains'][chain], inputs[chain], inputs_path.parent,
                                  manifest_path, manifest_sha256, window) for chain in sorted(inputs)}
    missing = sorted(LAUNCH_CHAINS - chains.keys())
    overlap = 0
    if chains and not missing:
        overlap = max(0, min(row['coverage_end_unix_ms'] for row in chains.values())
                      - max(row['coverage_start_unix_ms'] for row in chains.values()))
    if any(row['verdict'] == 'FAIL' for row in chains.values()):
        verdict = 'FAIL'
    elif not missing and overlap >= window['min_common_overlap_ms'] and all(row['verdict'] == 'PASS' for row in chains.values()):
        verdict = 'PASS'
    else:
        verdict = 'INCONCLUSIVE'
    return dict(version=1, scope=SCOPE, verdict=verdict, approval_sha256=approval_sha256, targets_sha256=targets_sha256,
                manifest_sha256=manifest_sha256, source=candidate['source'], approved_window=window, chains=chains,
                missing_chains=missing, common_observation_ms=overlap)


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
