#!/usr/bin/env python3
"""Collect an approved eight-chain Parser SLO campaign centrally or one owner node at a time."""

import argparse
import json
import multiprocessing
from pathlib import Path
import sys
from threading import BrokenBarrierError
import time
from types import SimpleNamespace

from launch_parser_windows import LAUNCH_CHAINS, TARGETS, read_object
from parser_build_manifest import file_identity, require
from parser_field_evidence import MAX_CAPTURE_BYTES, MAX_POLICY_BYTES, fields
from parser_field_sampler import ParserTLS, SampleWindow, atomic_json, collect, configured_sampler, pinned_json
from parser_field_slo import read_slo_preflight, validate_slo_policy


SCOPE = 'FIELD_PARSER_STEADY_STATE_SLO_COLLECTION'
INPUT_FIELDS = {'policy', 'parser_url_file', 'witness_url_file', 'parser_token_file',
                'parser_tls_ca_file', 'parser_tls_cert_file', 'parser_tls_key_file'}
MAX_INPUT_BYTES = 128 << 10
MAX_ENDPOINT_BYTES = 8192
NS_PER_MS = 1_000_000


def read_inputs(path, plan, *, selected_chain=None):
    raw, _ = read_object(path, MAX_INPUT_BYTES)
    require(fields(raw, LAUNCH_CHAINS), 'FIELD_SLO_COLLECTION_INPUT_CHAINS')
    config, digest = read_object(TARGETS, MAX_INPUT_BYTES)
    require(digest == plan['targets_sha256'], 'FIELD_SLO_COLLECTION_TARGETS')
    targets = {row['chain_key']: row for row in config['targets'].values()}
    result = {}
    for chain, row in raw.items():
        local = selected_chain is None or chain == selected_chain
        require(fields(row, INPUT_FIELDS) or (not local and fields(row, {'policy'})), 'FIELD_SLO_COLLECTION_INPUT')
        if not local:
            row = {'policy': row['policy']}
        require(all(
            (key == 'parser_token_file' and value is None)
            or (isinstance(value, str) and bool(value) and '\0' not in value)
            for key, value in row.items()), 'FIELD_SLO_COLLECTION_INPUT')
        paths = {key: path.parent / value if value is not None else None for key, value in row.items()}
        require(all(value is None or value.is_file() for value in paths.values()), 'FIELD_SLO_COLLECTION_INPUT')
        entry = plan['chains'][chain]
        policy = pinned_json(paths['policy'], entry['policy_sha256'], MAX_POLICY_BYTES)
        validate_slo_policy(policy, chain, targets[chain], entry)
        result[chain] = policy, entry['policy_sha256'], paths
    return result


def sample_windows(plan, inputs):
    # These monotonic deadlines are shared by all child processes on this host.
    wall_ms = time.time_ns() / NS_PER_MS
    monotonic = time.monotonic()
    clock = max(policy['clock_uncertainty_ms'] for policy, _, _ in inputs.values())
    margin = clock + 1
    approved = plan['window']
    start, end = approved['start_unix_ms'] + margin, approved['end_unix_ms'] - margin
    require(wall_ms < approved['start_unix_ms'] and end - start >= approved['min_common_overlap_ms'],
            'FIELD_SLO_COLLECTION_WINDOW_NOT_AVAILABLE')
    require(all((policy['sample_count'] - 1) * policy['interval_ms'] < end - start
                for policy, _, _ in inputs.values()), 'FIELD_SLO_COLLECTION_WINDOW_TOO_SHORT')
    # Replay starts coverage after the first response and ends it before the
    # final request. Keep both shared targets inside the approved window and
    # account for the replay clock allowance when bounding their separation.
    common_min = approved['min_common_overlap_ms'] + 2 * clock
    limits = {}
    for chain, (policy, _, _) in inputs.items():
        max_gap = plan['chains'][chain]['max_sample_gap_ms']
        uncertainty = policy['clock_uncertainty_ms']
        intervals = policy['sample_count'] - 1
        require(margin + uncertainty <= max_gap, 'FIELD_SLO_COLLECTION_WINDOW_INFEASIBLE')
        lower = max(common_min, intervals * policy['interval_ms'],
                    approved['end_unix_ms'] - start + uncertainty - max_gap)
        upper = min(end - start - 1, intervals * (max_gap - 2 * uncertainty))
        require(lower <= upper, 'FIELD_SLO_COLLECTION_WINDOW_INFEASIBLE')
        limits[chain] = lower, upper
    shared_max = min(upper for _, upper in limits.values())
    shared_min = max((lower for lower, _ in limits.values() if lower <= shared_max), default=common_min)
    # The midpoint leaves room both for the coverage lost to request latency
    # and for wake-up delays before the maximum gap or deadline is reached.
    shared_span = (shared_min + shared_max) // 2
    first_sample = monotonic + (start - wall_ms) / 1000
    deadline = monotonic + (end - wall_ms) / 1000
    return {chain: SampleWindow(first_sample, deadline, start, end,
                                last_sample=first_sample + max(lower, shared_span) / 1000)
            for chain, (lower, _) in limits.items()}


def read_endpoint(path):
    with path.open('rb') as stream:
        value = stream.read(MAX_ENDPOINT_BYTES + 1)
    require(0 < len(value) <= MAX_ENDPOINT_BYTES, 'FIELD_SLO_COLLECTION_ENDPOINT')
    return value.rstrip(b'\r\n').decode('ascii')


def collect_worker(path, policy, policy_sha256, paths, window, barrier, *, owner_pid=None):
    try:
        tls = ParserTLS(*(paths[f'parser_tls_{part}_file'] for part in ('ca', 'cert', 'key')))
        sampler = configured_sampler(policy, read_endpoint(paths['parser_url_file']),
                                     read_endpoint(paths['witness_url_file']), paths['parser_token_file'],
                                     parser_tls=tls, owner_pid=owner_pid)
        # Let no worker begin sending requests until all participants have validated
        # their endpoint pins and local credentials.
        remaining = window.start - time.monotonic()
        require(remaining > 0, 'FIELD_SLO_COLLECTION_WINDOW_NOT_AVAILABLE')
        barrier.wait(timeout=remaining)
        collect(SimpleNamespace(output=path, policy_sha256=policy_sha256), policy, sampler=sampler, window=window)
    except (OSError, ValueError, TypeError, KeyError, RecursionError, BrokenBarrierError):
        barrier.abort()
        # Never propagate TLS paths, RPC URL values or response errors to stderr.
        raise SystemExit(1) from None


def capture_name(chain):
    return chain.replace(':', '-') + '/capture.json'


def collect_all(preflight_path, preflight_sha256, inputs_path, output, *, chain=None, owner_pid=None):
    require((chain is None and owner_pid is None)
            or (chain in LAUNCH_CHAINS and type(owner_pid) is int and owner_pid > 0),
            'FIELD_SLO_COLLECTION_OWNER_MODE')
    plan = read_slo_preflight(preflight_path, preflight_sha256)
    inputs = read_inputs(inputs_path, plan, selected_chain=chain)
    windows = sample_windows(plan, inputs)
    selected = tuple(inputs) if chain is None else (chain,)
    output.mkdir(mode=0o700)
    context = multiprocessing.get_context('spawn')
    barrier = context.Barrier(len(selected))
    workers = {}
    deadline = max(windows[key].end + inputs[key][0]['max_sample_ms'] / 1000 for key in selected) + 10
    try:
        for key in selected:
            policy, policy_sha256, paths = inputs[key]
            process = context.Process(target=collect_worker,
                                      args=(output / Path(capture_name(key)).parent, policy, policy_sha256,
                                            paths, windows[key], barrier), kwargs={'owner_pid': owner_pid})
            process.start()
            workers[key] = process
        for process in workers.values():
            process.join(timeout=max(0, deadline - time.monotonic()))
    finally:
        active = [process for process in workers.values() if process.is_alive()]
        for process in active:
            process.terminate()
        for process in active:
            process.join(timeout=1)
            if process.is_alive():
                process.kill()
                process.join()

    captures = {}
    for chain, process in sorted(workers.items()):
        name = capture_name(chain)
        path = output / name
        retained = path.is_file() and path.stat().st_size <= MAX_CAPTURE_BYTES
        completed = process.exitcode == 0 and retained
        row = {'status': 'COLLECTED' if completed else 'INCOMPLETE'}
        if retained:
            row.update(path=name, sha256=file_identity(path)['sha256'])
        captures[chain] = row
        process.close()
    complete = len(captures) == len(selected) and all(row['status'] == 'COLLECTED' for row in captures.values())
    result = dict(version=1, scope=SCOPE, preflight_sha256=preflight_sha256, complete=complete, captures=captures)
    atomic_json(output / 'capture-index.json', result)
    return result


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--preflight', type=Path, required=True)
    cli.add_argument('--preflight-sha256', required=True)
    cli.add_argument('--inputs', type=Path, required=True)
    cli.add_argument('--output', type=Path, required=True)
    cli.add_argument('--chain', choices=sorted(LAUNCH_CHAINS), help='collect only this approved chain on its owner node')
    cli.add_argument('--owner-pid', type=int, help='Linux PID of the selected Parser owner (requires --chain)')
    args = cli.parse_args()
    try:
        result = collect_all(args.preflight, args.preflight_sha256, args.inputs, args.output,
                             chain=args.chain, owner_pid=args.owner_pid)
    except (OSError, ValueError, TypeError, KeyError, RecursionError) as error:
        if str(error) == 'FIELD_SLO_COLLECTION_WINDOW_INFEASIBLE':
            print('Approved Parser SLO sample policy cannot cover the required window and spacing.', file=sys.stderr)
        elif str(error) == 'FIELD_SLO_COLLECTION_OWNER_MODE':
            print('Single-chain collection requires both --chain and a positive --owner-pid.', file=sys.stderr)
        else:
            print('Parser SLO collection inputs or schedule rejected.', file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        return 130
    print(json.dumps(result, indent=2))
    return 0 if result['complete'] else 1


if __name__ == '__main__':
    sys.exit(main())
