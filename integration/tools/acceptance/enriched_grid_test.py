#!/usr/bin/env python3
"""Bind 56 addressed plans to the fixed capability run and its offline VM comparison."""
import argparse
from copy import deepcopy
import json
import os
from pathlib import Path

from grid_commitment import FixedReplayPolicy, verify_grid_commitment
from grid_parity import PINS, digest, fixed_input_digest, parse_json, read, require
from quote_window_coverage import single_pool_amounts

# Canonical fixed inputs only. No quote IDs, deadlines, policy versions or local paths.
TEMPLATES = '65b500f6de50b867cc637b02d7d5ad149a8a3a8b1f1543cb0a92e21592fc5697'
# Original addressed requests and HTTP 404 bodies, including the state-specific reason.
REJECTIONS = '8e60fd1c46463104765f3c955ac2e58d8e6cd56254063a5f12458adc10a214b0'
VM_ROWS = 'f521876668b129d4aaf5e1f73194bd197f210dbb16353ce9085194ec5dc9e44b'
REPLAY_VM_ROWS = 'c67807e2839096280f10e810ba1ab5ca55e02cf23568eca0bd78bfd24d94eff4'
# {archive_id: protocol@adapter_version} from the 14 original parser baselines.
ORIGINAL_PROFILES = '23c26b76627269f12072562512d24e74e9560dd033f128fb1aec0ed65b13c5d6'
# Ordered fixed /43 capability views and full routes, including factory and
# funding fields, common to the approved /192 and /197 captures. Both grids
# follow the pinned VM archive, mode and direction order.
ORIGINAL_ROUTES = 'e87d7bcb80179c9aedfe2562b518c16eac938427391a10a8db8b5f4f53a0d11b'
ENRICHED_ROUTES = '5416464b684838f41fcc2579ee52fc9f55985f6885a355b786bcdd23f9e8c45c'
# Five snapshots reconstructed independently from report.json and --pairs / balance
# evidence, incrementing generation and journal and updating the Uniswap adapter.
DERIVATIVES = '66104ff0a81e4a9b744bf5475b0b1397c967a7390d993982fe4e422e56c7607d'
# Report hashes in the original pair and balance proof bundles. Reconstruct
# those exact bytes only after binding the current bundles to the current run.
ORIGINAL_REPORTS = {
    'base-aerodrome-v2': '2d38007c491c1ed2d18c75f1c378ce74e74ac042a1c15e5fa6b885edb48f98b0',
    'optimism-velodrome-v2': '021d7910b958745dd196b3caff3420f732be5b8603a6c6ac851ced647a85840a',
    'ethereum-uniswap-v2': 'b545e852ec94aeaa3e2903507280fe1f7e265e66975a3fa1962eba079061b4f7',
    'ethereum-uniswap-v2-dai-weth': 'b42e662c2a85a00cd27b5ddd9b06cdede010d296c5289004aac88e723d48e32e',
    'bsc-pancake-v2': 'be0be976279d5fa70f980ae980147aacebc4723930ebc106618af07ad7d176a0',
}


def canonical(value):
    return digest(json.dumps(value, sort_keys=True, separators=(',', ':')).encode())


def report_directory(archives):
    directory = archives or os.getenv('XONE_GRID_REPORTS')
    require(directory, 'regenerated proof requires fixed archive reports')
    return Path(directory)


def report_hashes(archives, names):
    hashes = {}
    for name in names:
        report, hashes[name] = read(archives / name / 'report.json')
        fixed_input_digest(name, report)
    return hashes


def proof_path(archives, kind):
    return Path(os.getenv('XONE_GRID_' + kind.upper() + 'S', archives.parent / (kind + 's.json')))


def original_proofs(rows, archives, hashes):
    result = deepcopy(rows)
    for kind in ('pair', 'balance'):
        key = kind + '_evidence'
        parents = [row for row in result if key in row]
        if not parents:
            continue
        raw = proof_path(archives, kind).read_bytes()
        bundle_sha = digest(raw)
        proofs = parse_json(raw)['rows']
        by_id = {proof['archive_id']: proof for proof in proofs}
        require(len(by_id) == len(proofs), 'duplicate proof')
        for name, proof in by_id.items():
            require(proof['report_sha256'] == hashes[name], 'proof from another report')
            field = b'"report_sha256":"' + hashes[name].encode() + b'"'
            require(raw.count(field) == 1, 'ambiguous proof digest')
            raw = raw.replace(field, b'"report_sha256":"' + ORIGINAL_REPORTS[name].encode() + b'"')
        for parent in parents:
            name = parent['archive_id']
            require(parent[key + '_sha256'] == bundle_sha and canonical(parent[key]) == canonical(by_id[name]),
                    'wrong derived proof or bundle')
            parent[key]['report_sha256'] = ORIGINAL_REPORTS[name]
            parent[key + '_sha256'] = digest(raw)
    return result


def fill(row, case, reference, pool=None):
    q, req = row['response'], row['request']
    route, = q['routes']
    path = route.get('path', route)
    edge, = path['edges']
    token0, token1, sold, bought = single_pool_amounts(q, route, path, edge)
    profile, = q['protocolViewIds']
    protocol, adapter = profile.split('@')
    require(protocol == edge['protocol'] and canonical([adapter]) == reference['adapter_set_hash']
            and q['quoteViewId'] == canonical(reference), 'wrong adapter or quote view')
    if pool is not None:
        require(pool['pool_id'] == edge['pool_id'] and pool['protocol'] == protocol
                and pool['adapter_version'] == adapter
                and (token0, token1) == (pool['token0'], pool['token1']),
                'wrong snapshot pool or direction')
    require(row['http_status'] == 200 and q['snapshotRef'] == reference
            and q['chainKey'] == req['chainKey'] == case['chain']
            and q['kind'] == req['kind'] == case['kind']
            and path['tokens'] == [req['sellToken'], req['buyToken']]
            and edge['pool_id'] == case['pool_id'] and edge['zero_for_one'] is case['zero_for_one']
            and sold == case['reference_amount_in'] and bought == case['reference_amount_out'],
            'fixed fill mismatch')
    return edge['protocol']


def verify_gap(gap, old, case, source):
    # The pinned same-block proof determines which state was absent on the
    # original parser baseline. Do not trust the replay's own classification.
    pair = 'pair_evidence' in source
    proof = source['pair_evidence' if pair else 'balance_evidence']
    reason = 'MISSING_V2_SWAP_STATE' if pair else 'MISSING_RAW_BALANCES'
    require(proof['report_sha256'] == case['report_sha256']
            and proof['block_hash'] == old['response']['snapshotRef']['block']['hash']
            and proof['pool'] == case['pool_id'] and case['kind'] == 'EXACT_OUT'
            and gap['archive_id'] == case['archive_id'] and gap['index'] == case['index']
            and gap['http_status'] == 404 and gap['reason'] == reason
            and gap['response'] == {'error': 'NO_ROUTE', 'reason': reason},
            'wrong ExactOut rejection or proof')
    require(old['response'].get('estimateOnly') is True and 'execution_plan' not in old
            and 'quoteId' not in old['response'] and 'planHash' not in old['response']
            and 'executionBinding' not in old['response'] and 'executionBindingHash' not in old['response']
            and old['request'] == {k: v for k, v in gap['request'].items() if k not in ('caller', 'recipient')},
            'wrong addressless fallback')


def verify(grid, cap, cap_sha, vm, *, archives=None):
    require(vm['scope'] == 'FIXED_EVM_OFFLINE_VM' and vm['grid_sha256'] == cap_sha
            and vm['independent_amount_parity_verified'] is True and vm['errors'] == []
            and vm['matched_rows'] == 56 and vm['matched_cells'] == 52,
            'wrong VM reference or grid digest')
    hashes = None
    if archives is not None or canonical(vm['rows']) != VM_ROWS:
        archives = report_directory(archives)
        hashes = report_hashes(archives, PINS)
        require(all(row['report_sha256'] == hashes[row['archive_id']] for row in vm['rows'])
                and canonical([dict(row, report_sha256='0' * 64) for row in vm['rows']]) == REPLAY_VM_ROWS,
                'wrong VM row or archive report')
    require(grid['source'] == 'LOCAL_ENRICHED_EVM_PLAN_REPLAY' and grid['plan_replay'] is True
            and grid['parser_output'] is False and grid['execution_plan_rows'] == 56
            and cap['source'] == 'FIXED_EVM_PARSER_ARCHIVE' and cap['capability_replay'] is True
            and cap['execution_plan_rows'] == 46, 'incorrect replay scope')
    for report in (grid, cap):
        require(report['production'] is False and report['freshness_claimed'] is False
                and report['offline'] is True and report['errors'] == []
                and len(report['rows']) == report['expected_requests'] == report['single_pool_cells'] == 56
                and report['mixed_routes'] == 0, 'incomplete or mislabeled grid')
    require(canonical([[r['request'], r['response']['snapshotRef']] for r in cap['rows']]) == TEMPLATES
            and canonical(cap['missing_execution_plans']) == REJECTIONS, 'wrong original requests')
    gaps = {r['index']: r for r in cap['missing_execution_plans']}
    derived = {d['archive_id']: d for d in grid['derived_snapshots']}
    fixed = grid['derived_snapshots']
    if hashes and canonical(derived) != DERIVATIVES:
        fixed = original_proofs(fixed, archives, hashes)
    require(len(fixed) == 5 and canonical({row['archive_id']: row for row in fixed}) == DERIVATIVES,
            'wrong derived snapshot or proof')
    commitments, profiles, views = set(), {}, {}
    for i, (row, old, case) in enumerate(zip(grid['rows'], cap['rows'], vm['rows'], strict=True)):
        name, req, q = case['archive_id'], row['request'], row['response']
        require(row['archive_id'] == name and row['derived_snapshot'] is (name in derived)
                and req == gaps.get(i, old)['request'], 'wrong archive or addressed request')
        require((i in gaps) == (name in derived and case['kind'] == 'EXACT_OUT'),
                'missing or unexpected ExactOut rejection')
        if i in gaps:
            verify_gap(gaps[i], old, case, derived[name])
        ref = old['response']['snapshotRef']
        protocol = fill(old, case, ref)
        profile, = old['response']['protocolViewIds']
        require(profiles.setdefault(name, profile) == profile, 'inconsistent archive profile')
        if i not in gaps:
            require(isinstance(old.get('execution_plan'), dict), 'missing original plan')
            verify_grid_commitment(old['request'], old['response'], old['execution_plan'])
        pool = None
        if name in derived:
            source = derived[name]
            require(source['original_snapshot_ref'] == ref, 'wrong parent snapshot')
            ref = source['snapshot']['reference']
            pool, = source['snapshot']['pools']
            protocol = pool['protocol']
        require(fill(row, case, ref, pool) == protocol, 'wrong profile')
        for response in (old['response'], q):
            require(views.setdefault(response['quoteViewId'], response['protocolViewIds'])
                    == response['protocolViewIds'], 'inconsistent protocol view')
        verify_grid_commitment(req, q, row['execution_plan'])
        require(q['planHash'] not in commitments, 'duplicated plan commitment')
        commitments.add(q['planHash'])
    require(canonical(profiles) == ORIGINAL_PROFILES, 'unexpected original protocol or adapter')
    policy = FixedReplayPolicy()
    for report, expected in ((cap, ORIGINAL_ROUTES), (grid, ENRICHED_ROUTES)):
        fixed = []
        for case, row in zip(vm['rows'], report['rows'], strict=True):
            q = row['response']
            fixed.append([case['archive_id'], case['kind'], case['zero_for_one'], q['routes'],
                          q['protocolViewIds'], policy.route_pin(q), q['graphVersion']])
        require(canonical(fixed) == expected, 'fixed routes or protocol views changed')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('enriched_grid', 'capability_grid', 'vm_parity_json'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    grid, _ = read(args.enriched_grid)
    cap, cap_sha = read(args.capability_grid)
    vm, _ = read(args.vm_parity_json)
    verify(grid, cap, cap_sha, vm)
    for mutation in ('amount', 'caller', 'snapshot', 'duplicate', 'missing'):
        bad = deepcopy(grid)
        rows = bad['rows']
        if mutation == 'amount':
            rows[1]['response']['requiredSellAmount'] = '1'
        elif mutation == 'caller':
            rows[0]['execution_plan']['context']['caller'] = ''
        elif mutation == 'snapshot':
            bad['derived_snapshots'][0]['snapshot']['reference']['online_generation'] += 1
        elif mutation == 'duplicate':
            rows[1] = rows[0]
        else:
            rows.pop()
        try:
            verify(bad, cap, cap_sha, vm)
        except ValueError:
            continue
        raise AssertionError(f'accepted {mutation} mutation')
    for mutation in ('missing reason', 'wrong reason', 'unexpected plan'):
        bad = deepcopy(cap)
        gap = bad['missing_execution_plans'][0]
        if mutation == 'missing reason':
            del gap['response']['reason']
        elif mutation == 'wrong reason':
            gap['response']['reason'] = ('MISSING_V2_SWAP_STATE' if gap['reason'] == 'MISSING_RAW_BALANCES'
                                         else 'MISSING_RAW_BALANCES')
        else:
            bad['rows'][gap['index']]['execution_plan'] = grid['rows'][gap['index']]['execution_plan']
        try:
            verify(grid, bad, cap_sha, vm)
        except ValueError:
            continue
        raise AssertionError(f'accepted {mutation} mutation')
    print('Verified 56 addressed plans, 10 state-specific rejections and rejected 8 mutations.')


if __name__ == '__main__':
    main()
