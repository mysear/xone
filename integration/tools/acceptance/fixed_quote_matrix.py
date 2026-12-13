#!/usr/bin/env python3
"""Re-execute fixed pool references for addressed plans, never live admission."""
import argparse
from collections import defaultdict
import json
from pathlib import Path

from configuration import ROOT
import enriched_grid_test
import grid_parity
from grid_parity import read, require
from quote_window_coverage import QUOTE_DIRECTIONS, protocol_family


def targets():
    config, sha = read(ROOT / 'integration/config/chain-targets.json')
    chains = config['targets'].values()
    pairs = [(c['chain_key'], family) for c in chains for family in c['planned_protocols']]
    require(len({c['chain_key'] for c in chains}) == len(chains) == 8
            and len(set(pairs)) == len(pairs) == 16, 'unexpected launch inventory')
    return pairs, sha


def evm_plans(directory, reports, output):
    cap_path = directory / 'fixed_evm_capability_grid.json'
    cap, cap_sha = read(cap_path)
    plans, sha = read(directory / 'fixed_enriched_plan_grid.json')
    # No supplied VM files. Rebuild the three references and retain the raw
    # evidence beside the matrix. The addressed replay includes five derived
    # snapshots whose same-block evidence is pinned by the enriched verifier.
    vm = grid_parity.evaluate(cap_path, reports, output, [])
    require(not vm['errors'], f"offline VM failed: {vm['errors'][:3]}")
    enriched_grid_test.verify(plans, cap, cap_sha, vm)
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
            quoteId=q['quoteId'], planHash=q['planHash'], executionBindingHash=q['executionBindingHash'],
            derived_snapshot=row['derived_snapshot'], report_sha256=ref['report_sha256']))
    return cells, dict(scope=vm['scope'], plan_grid_sha256=sha, capability_grid_sha256=cap_sha,
                       engines=vm['evidence'], derived_snapshots=len(plans['derived_snapshots']))


def solana_plans(directory, catalog, bank_directory):
    from r01_public_catalog_solana_process import verify_quote_grid

    replay = verify_quote_grid(directory.resolve(), catalog=catalog.resolve(),
                               bank_directory=bank_directory.resolve(), bound_grid=True)
    require(replay['scope'] == 'FIXED_PUBLIC_ACCOUNTS_CONTROLLED_SBF'
            and replay['fresh_original_SBF_execution'] is True
            and replay['bound_cells'] == replay['matched_cells'] == len(replay['cells']) == 12,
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
        policies.add(row['policyVersion'])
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
                checked_plans=len(plans), policy_versions=sorted(policies), sources=sources,
                cells=matched, missing=missing, errors=errors, passed=not errors and not missing)


def run(args):
    samples, sources, errors = [], {}, []
    for label, verify, inputs in (
        ('evm', evm_plans, (args.evm_grid_dir, args.evm_reports, args.output)),
        ('solana', solana_plans, (args.solana_bound, args.catalog, args.bank_directory)),
    ):
        try:
            cells, source = verify(*inputs)
        except grid_parity.INVALID as exc:
            errors.append(f'{label}: {exc}')
        else:
            samples.extend(cells)
            sources[label] = source
    try:
        return assemble(samples, sources, errors)
    except (KeyError, TypeError, ValueError) as exc:
        return assemble([], sources, [*errors, f'invalid combined inventory: {exc}'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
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
