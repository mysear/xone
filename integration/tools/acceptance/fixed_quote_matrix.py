#!/usr/bin/env python3
"""Re-execute fixed pool references for addressed plans, never live admission."""
import argparse
from collections import Counter, defaultdict
import hashlib
import json
from pathlib import Path
import re
import subprocess

from configuration import ROOT
import enriched_grid_test
import grid_parity
import grid_parser_plans
from grid_parity import read, require
from quote_window_coverage import QUOTE_DIRECTIONS, protocol_family


# The dual-source recording pins the baseline report, which in turn pins the
# proof archive. This is a distinct sample, never a proof for block 136159243.
BSC_CALLS_SHA256 = 'd3f3e51dc8a7c1d5b531de733f13d3b09041b0c35d1907881a2aa8c414b67998'
BSC_OPTIONS = ('bsc_report', 'bsc_baseline_report', 'bsc_replay', 'bsc_expected_sha256', 'bsc_archive')


def targets():
    config, sha = read(ROOT / 'integration/config/chain-targets.json')
    chains = config['targets'].values()
    pairs = [(c['chain_key'], family) for c in chains for family in c['planned_protocols']]
    require(len({c['chain_key'] for c in chains}) == len(chains) == 8
            and len(set(pairs)) == len(pairs) == 16, 'unexpected launch inventory')
    return pairs, sha


def add_process_args(parser):
    parser.add_argument('--process-grid', type=Path, help='Rust fixed_parser_plan_grid output')
    parser.add_argument('--process-reports', type=Path, help='Go/Rust grid_parser_process replay directory')
    parser.add_argument('--factory-supplement', type=Path, help='original EIP-1186 factory proofs, if used')
    parser.add_argument('--require-evm-process', action='store_true',
                        help='require 56 verified Router HTTP replies on complete Parser baselines')


def process_inputs(args):
    grid, root = getattr(args, 'process_grid', None), getattr(args, 'process_reports', None)
    supplement = getattr(args, 'factory_supplement', None)
    if grid is None and root is None and supplement is None:
        return {}
    require(grid is not None and root is not None, 'supply --process-grid and --process-reports together')
    paths = [grid, root / 'manifest.json', root / 'parser-fields.json']
    if supplement is not None:
        paths.append(supplement)
    # Only visit known archive identifiers. The process verifier checks which
    # reports must exist, the binary identities and every report binding.
    for name in grid_parity.PINS:
        replay = name in grid_parser_plans.PROCESS_VIEWS and (root / name / 'report.json').exists()
        directory = (root if replay else args.evm_reports) / name
        paths.extend(directory / leaf for leaf in ('report.json', 'parser-binary', 'router-binary'))
    pins = {}
    for path in paths:
        with path.open('rb') as stream:
            pins[str(path)] = hashlib.file_digest(stream, 'sha256').hexdigest()
    for binary in ('parser-binary', 'router-binary'):
        hashes = {pin for path, pin in pins.items() if Path(path).name == binary}
        require(len(hashes) <= 1, f'mixed process builds: {binary}')
    return pins


def process_evidence(row):
    fields = ('archive_id', 'report_sha256', 'source')
    if row['source'] != 'MISSING':
        fields += ('plan_hash', 'process_quote_id', 'process_plan_hash',
                   'process_execution_binding_hash', 'process_policy_version')
    return {field: row[field] for field in fields}


def evm_targets():
    directions = {(kind, 'ZERO_FOR_ONE' if zero else 'ONE_FOR_ZERO') for kind, zero in QUOTE_DIRECTIONS}
    expected = {(chain, family, kind, direction) for chain, family in targets()[0] if chain.startswith('evm:')
                for kind, direction in directions}
    return directions, expected


def process_summary(cells, verification):
    """Join verified Parser plans to amount samples without substituting derived plans."""
    directions, expected = evm_targets()
    require(len(cells) == verification['expected_requests'] == 56
            and verification['production'] is False and verification['freshness_claimed'] is False,
            'wrong EVM process inventory or scope')
    requests, matched, strict = [], set(), set()
    identities = {field: set() for field in ('process_quote_id', 'process_plan_hash', 'process_execution_binding_hash')}
    versions = set()
    pools = defaultdict(dict)
    missing_pools = set(verification['missing_process_reports'])
    for i, (cell, evidence) in enumerate(zip(cells, verification['requests'], strict=True)):
        case, kind, direction = cell['case'], cell['kind'], cell['direction']
        chain, family = cell['chainKey'], protocol_family(cell['protocol'])
        key = chain, family, kind, direction
        source = evidence['source']
        require(key in expected and type(evidence['index']) is int and evidence['index'] == i
                and evidence['archive_id'] == case and cell['derived_snapshot'] is (case in grid_parser_plans.PROCESS_VIEWS)
                and evidence['block_hash'] == cell['hash'] and evidence['kind'] == kind
                and evidence['zero_for_one'] is (direction == 'ZERO_FOR_ONE'), 'process request mismatch')
        if case in missing_pools:
            require(cell['derived_snapshot'] and source == ('MISSING' if kind == 'EXACT_OUT' else 'ORIGINAL_EXACT_IN_ONLY'),
                    'wrong partial process source')
        else:
            require(source == ('PROCESS_REPLAY' if cell['derived_snapshot'] else 'ORIGINAL_COMPLETE'),
                    'invalid process source')
        if source != 'PROCESS_REPLAY':
            require(evidence['report_sha256'] == cell['report_sha256'], 'original report changed')
        if source == 'MISSING':
            require(not identities.keys() & evidence.keys() and 'process_policy_version' not in evidence,
                    'missing request claims HTTP evidence')
        else:
            require(evidence['sold'] == cell['amount_in'] and evidence['bought'] == cell['amount_out']
                    and evidence['plan_hash'], 'process amount or commitment mismatch')
            require(evidence.get('process_policy_version') == cell['policyVersion'], 'process HTTP policy mismatch')
            versions.add(cell['policyVersion'])
            for field, seen in identities.items():
                value = evidence.get(field)
                prefix = 'xo-' if field == 'process_quote_id' and kind == 'EXACT_OUT' else ''
                require(isinstance(value, str) and re.fullmatch(prefix + '[0-9a-f]{64}', value)
                        and value not in seen, 'missing, invalid or duplicate ' + field)
                seen.add(value)
            matched.add(key)
        pool = (case, chain, family, cell['pool'], cell['hash'])
        require((kind, direction) not in pools[pool], 'duplicate process direction')
        pools[pool][kind, direction] = source
        requests.append(dict(evidence, chain=chain, family=family, pool=cell['pool'], direction=direction))

    strict_plans = 0
    archives = {p[0] for p in pools}
    require(len(pools) == 14 and archives == grid_parity.PINS.keys() and archives >= missing_pools
            and len(missing_pools) == len(verification['missing_process_reports']), 'wrong process pools')
    for (case, chain, family, _, _), group in pools.items():
        require(set(group) == directions, 'incomplete process pool')
        if case not in missing_pools:
            require(len(set(group.values())) == 1, 'mixed process pool')
            strict_plans += len(group)
            strict.update((chain, family, kind, direction) for kind, direction in group)
    counts = Counter(row['source'] for row in requests)
    http_quotes = len(identities['process_quote_id'])
    require(len(versions) == 1 and dict(counts) == verification['sources']
            and verification['matched_plans'] == http_quotes == len(cells) - counts['MISSING']
            and verification['full_grid_complete'] is (not missing_pools), 'process count mismatch')
    missing = [dict(chain=c, family=f, kind=k, direction=d) for c, f, k, d in sorted(expected - matched)]
    return dict(verification, requests=requests, requests_sha256=enriched_grid_test.canonical(requests),
                status='PARTIAL' if missing_pools else 'COMPLETE',
                http_quotes=http_quotes, http_policy_version=versions.pop(), strict_http_quotes=strict_plans,
                strict_plans=strict_plans, expected_cells=len(expected), matched_cells=len(matched),
                strict_cells=len(strict), missing=missing)


def process_complete(summary):
    requests = summary.get('requests')
    return (isinstance(requests, list) and len(requests) == 56
            and summary.get('requests_sha256') == enriched_grid_test.canonical(requests)
            and summary.get('full_grid_complete') is True and summary.get('status') == 'COMPLETE'
            and summary.get('strict_http_quotes') == summary.get('http_quotes') == 56
            and summary.get('strict_plans') == summary.get('matched_plans') == 56
            and summary.get('strict_cells') == summary.get('matched_cells') == 52)


def cross_height_process(args, samples, process):
    """Count complete process groups only. Never merge requests from two BSC blocks."""
    from bsc_recent_quotes import recheck
    from bsc_recent_rpc import RecentRPC

    require(all(getattr(args, key, None) for key in BSC_OPTIONS), 'supply all five BSC evidence arguments')
    case = 'bsc-pancake-v2'
    require(process.get('missing_process_reports') == [case] and process['strict_cells'] == 48
            and process['strict_plans'] == 52 and process['full_grid_complete'] is False,
            'expected only the fixed BSC Pancake V2 process gap')
    calls, calls_sha = read(args.bsc_replay)
    require(calls_sha == args.bsc_expected_sha256 == BSC_CALLS_SHA256, 'unexpected BSC call archive')
    baseline, baseline_sha = read(args.bsc_baseline_report)
    report, report_sha = read(args.bsc_report)
    recheck(baseline, baseline_sha, report, report_sha, calls)
    for name in ('parser', 'router'):
        builds = {sha for path, sha in process['inputs_sha256'].items() if Path(path).name == name + '-binary'}
        require(builds == {report[name + '_sha256']}, f'BSC {name} build mismatch')
    block = RecentRPC(args.bsc_archive, report['archive_sha256']).block
    view, restart = report['views']
    pool, = view['snapshot']['pools']
    require(view['snapshot']['reference']['block'] == block and block['number_or_slot'] == 139490144,
            'unexpected BSC replay block')

    directions, expected = evm_targets()
    fixed = {(r['chain'], r['family'], r['kind'], r['direction']) for r in process['requests']
             if r['source'] in ('PROCESS_REPLAY', 'ORIGINAL_COMPLETE')}
    original = [s for s in samples if s['case'] == case]
    require(len(original) == len(directions) and all(
        s['height'] == 136159243 and s['pool'] == pool['pool_id'] and s['protocol'] == pool['protocol']
        and s['chainKey'] == block['chain_key'] for s in original), 'wrong fixed BSC pool')
    policies = {grid_parser_plans.policy_key(s) for s in original}
    current = {grid_parser_plans.policy_key(row['quote']['searchPolicyLimits'])
               for v in (view, restart) for row in v['rows']}
    require(len(policies) == 1 and current == policies, 'BSC process search policy mismatch')
    extra = {}
    for row in view['rows']:
        q = row['quote']
        direction = 'ZERO_FOR_ONE' if row['request']['sellToken'] == pool['token0'] else 'ONE_FOR_ZERO'
        key = q['chainKey'], protocol_family(pool['protocol']), q['kind'], direction
        require(key not in extra, 'duplicate BSC direction')
        extra[key] = dict(chain=key[0], family=key[1], kind=q['kind'], direction=direction,
                          sold=q['consumedIn'], bought=q['grossBuyAmount'], process_quote_id=q['quoteId'],
                          process_plan_hash=q['planHash'], process_execution_binding_hash=q['executionBindingHash'])
    require(len(fixed) == 48 and len(extra) == 4 and fixed | extra.keys() == expected,
            'incomplete cross-height EVM process coverage')
    return dict(scope='CROSS_HEIGHT_EVM_PROCESS', production=False, freshness_claimed=False,
                fixed_grid_complete=False, expected_cells=len(expected), matched_cells=len(fixed) + len(extra),
                fixed_strict_cells=len(fixed), fixed_requests_sha256=process['requests_sha256'],
                excluded_fixed_case=case, excluded_fixed_height=original[0]['height'],
                supplement=dict(block=block, pool=pool['pool_id'], quote_view_id=view['view'],
                                parser_sha256=report['parser_sha256'], router_sha256=report['router_sha256'],
                                report_sha256=report_sha, baseline_sha256=baseline_sha,
                                calls_sha256=calls_sha, archive_sha256=report['archive_sha256'],
                                requests=list(extra.values())))


def evm_plans(directory, reports, output, args=None):
    pins = process_inputs(args)
    cap_path = directory / 'fixed_evm_capability_grid.json'
    cap, cap_sha = read(cap_path)
    plans, sha = read(directory / 'fixed_enriched_plan_grid.json')
    # No supplied VM files. Rebuild the three references and retain the raw
    # evidence beside the matrix. The addressed replay includes five derived
    # snapshots whose same-block evidence is pinned by the enriched verifier.
    vm = grid_parity.evaluate(cap_path, reports, output, [])
    require(not vm['errors'], f"offline VM failed: {vm['errors'][:3]}")
    enriched_grid_test.verify(plans, cap, cap_sha, vm, archives=reports)
    require(len({grid_parser_plans.policy_key(row['response']['searchPolicyLimits'])
                 for data in (cap, plans) for row in data.get('rows', [])}) <= 1,
            'mixed search policies across capability and plan grids')
    cells = []
    for row, ref in zip(plans['rows'], vm['rows'], strict=True):
        q = row['response']
        block = q['snapshotRef']['block']
        profile, = q['protocolViewIds']
        cells.append(dict(
            case=ref['archive_id'], chainKey=q['chainKey'], protocol=profile.split('@')[0],
            kind=q['kind'], direction='ZERO_FOR_ONE' if ref['zero_for_one'] else 'ONE_FOR_ZERO',
            pool=ref['pool_id'], height=block['number_or_slot'], hash=block['hash'], quoteViewId=q['quoteViewId'],
            sell=row['request']['sellToken'], buy=row['request']['buyToken'],
            amount_in=q['consumedIn'], amount_out=q['grossBuyAmount'],
            reference_amount_in=ref['reference_amount_in'], reference_amount_out=ref['reference_amount_out'],
            policyVersion=q['searchPolicyLimits']['policyVersion'], searchPolicyHash=q['searchPolicyHash'],
            splitEvaluationPolicy=q['searchPolicyLimits']['splitEvaluationPolicy'],
            quoteId=q['quoteId'], planHash=q['planHash'], executionBindingHash=q['executionBindingHash'],
            derived_snapshot=row['derived_snapshot'], report_sha256=ref['report_sha256']))
    source = dict(scope=vm['scope'], plan_grid_sha256=sha, capability_grid_sha256=cap_sha,
                  engines=vm['evidence'], derived_snapshots=len(plans['derived_snapshots']))
    if pins:
        process_grid, grid_sha = read(args.process_grid)
        require(grid_sha == pins[str(args.process_grid)], 'process grid changed before replay')
        verification = grid_parser_plans.verify(process_grid, args.process_reports, reports, cap, cap_sha,
                                                plans, vm, getattr(args, 'factory_supplement', None))
        require(process_inputs(args) == pins, 'process inputs changed during replay')
        source['evm_process'] = dict(process_summary(cells, verification), inputs_sha256=pins)
        # Preserve the verified HTTP identities at the VM request they cover.
        # These come from the checked process reports, never a supplied summary.
        for cell, request in zip(cells, verification['requests'], strict=True):
            cell['process_evidence'] = process_evidence(request)
    return cells, source


def solana_plans(directory, catalog, bank_directory):
    from r01_public_catalog_solana_process import verify_quote_grid

    replay = verify_quote_grid(directory.resolve(), catalog=catalog.resolve(),
                               bank_directory=bank_directory.resolve(), bound_grid=True)
    require(replay['scope'] == 'FIXED_PUBLIC_ACCOUNTS_CONTROLLED_SBF'
            and replay['fresh_original_SBF_execution'] is True
            and replay['controlled_spl_settlement_cells'] == replay['bound_cells']
            == replay['matched_cells'] == len(replay['cells']) == 12,
            'expected twelve addressed original-program comparisons')
    return replay.pop('cells'), replay


def assemble(samples, sources, errors):
    pairs, sha = targets()
    directions = [(kind, 'ZERO_FOR_ONE' if zero else 'ONE_FOR_ZERO') for kind, zero in QUOTE_DIRECTIONS]
    by_pool = defaultdict(dict)
    policies, plans = set(), set()
    for row in samples:
        pair = row['chainKey'], protocol_family(row['protocol'])
        key = row['kind'], row['direction']
        require(pair in pairs and key in directions, 'unplanned chain, profile or direction')
        require(row['planHash'] not in plans, 'duplicate plan')
        plans.add(row['planHash'])
        policies.add(grid_parser_plans.policy_key(row))
        for field in ('amount_in', 'amount_out'):
            require(row[field] == row['reference_' + field] and int(row[field]) > 0, 'nonzero amount gap')
        height = row['slot'] if row['chainKey'].startswith('solana:') else row['height']
        require(type(height) is int and height > 0, 'invalid block height or slot')
        pool = (pair, row['pool'], height, row['hash'], row['quoteViewId'],
                row['searchPolicyHash'], row['protocol'], row['case'])
        require(key not in by_pool[pool], 'duplicate pool direction')
        by_pool[pool][key] = row

    # Keep both Ethereum V2 samples visible, but count the family only once.
    # Never splice partial deployments into a complete four-cell group.
    groups = defaultdict(list)
    for (pair, pool, *_), group in by_pool.items():
        if len(group) != len(directions):
            errors.append(f'incomplete pool: {pair} {pool}')
            continue
        groups[pair].append(group)
    if len(policies) > 1:
        errors.append('mixed search policy versions')
    matched, missing = [], []
    for pair in pairs:
        for kind, direction in directions:
            cell = dict(chain=pair[0], family=pair[1], kind=kind, direction=direction)
            if groups[pair]:
                matched.append(dict(cell, delta_in='0', delta_out='0',
                                    plans=[group[kind, direction] for group in groups[pair]]))
            else:
                missing.append(cell)
    return dict(scope='FIXED_OFFLINE_ADDRESSED_PLANS', production=False, freshness_claimed=False,
                historical_original_bank_verified=False, field_admission=False, solana_separate_slots=True,
                chain_targets_sha256=sha, expected_cells=len(pairs) * len(directions), matched_cells=len(matched),
                checked_plans=len(plans), policy_versions=sorted({v for v, _ in policies}), sources=sources,
                cells=matched, missing=missing, errors=errors, passed=not errors and not missing)


def run(args):
    samples, sources, errors = [], {}, []
    for label, verify, inputs in (
        ('evm', evm_plans, (args.evm_grid_dir, args.evm_reports, args.output, args)),
        ('solana', solana_plans, (args.solana_bound, args.catalog, args.bank_directory)),
    ):
        try:
            cells, source = verify(*inputs)
        except (*grid_parity.INVALID, subprocess.SubprocessError, StopIteration) as exc:
            errors.append(f'{label}: {exc}')
        else:
            samples.extend(cells)
            sources[label] = source
    supplied = any(getattr(args, name, None) is not None
                   for name in ('process_grid', 'process_reports', 'factory_supplement'))
    process = sources.get('evm', {}).pop('evm_process',
                                         dict(status='INVALID' if supplied else 'NOT_CHECKED', full_grid_complete=False))
    if getattr(args, 'require_evm_process', False) and not process_complete(process):
        errors.append('incomplete EVM process coverage: require 56 Router HTTP replies on complete Parser baselines')
    try:
        report = assemble(samples, sources, errors)
    except (KeyError, TypeError, ValueError) as exc:
        report = assemble([], sources, [*errors, f'invalid combined inventory: {exc}'])
    if any(getattr(args, key, None) is not None for key in BSC_OPTIONS):
        try:
            report['cross_height_evm_process'] = cross_height_process(args, samples, process)
        except (*grid_parity.INVALID, StopIteration) as exc:
            report['errors'].append(f'cross-height EVM process: {exc}')
            report['passed'] = False
    return dict(report, evm_process=process)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_process_args(parser)
    group = parser.add_argument_group('Optional separate BSC 139490144 coverage (never satisfies --require-evm-process)')
    for name in BSC_OPTIONS:
        group.add_argument('--' + name.replace('_', '-'), type=str if name == 'bsc_expected_sha256' else Path)
    for name in ('evm-grid-dir', 'evm-reports', 'solana-bound', 'catalog', 'bank-directory', 'output'):
        parser.add_argument('--' + name, type=Path, required=True)
    args = parser.parse_args()
    with args.output.open('x') as stream:
        report = run(args)
        json.dump(report, stream, indent=2)
        stream.write('\n')
    print(json.dumps({key: report[key] for key in ('scope', 'checked_plans', 'matched_cells',
                                                  'expected_cells', 'policy_versions', 'passed', 'errors')}))
    return 0 if report['passed'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
