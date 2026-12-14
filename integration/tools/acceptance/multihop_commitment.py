#!/usr/bin/env python3
"""Check Ethereum two-hop FAST commitments against a separate offline pair replay."""
import argparse
from pathlib import Path

from enriched_grid_test import canonical, original_proofs, report_directory, report_hashes
from grid_commitment import verify_grid_commitment
from grid_parity import INVALID, read, require

# Ethereum 26511767. Pin the original /192 four cases independently of live
# deadlines, policy revisions, quote IDs and plan hashes. The 37 bps cases
# change only the request limits, never the selected path or token amounts.
PARENTS = '458fdebc93634c5397919a4435eda464045d84593eafd729b523bfd05d7143a2'
SNAPSHOT = '12cfae146f339749b395960f96e04813641762737ba0f1d712dcd4810d1a93a4'
CASES = 'a86a6d8dc82e1295d8287b8a702fff50936a8ca9c98669072518e3bb0c9dea90'
VM_ROWS = '7c17118ca7908280e1ebc2e3f3bc1af614927ca763e62239f8f575e17bb162a8'
# SHA256 of the two Solidity sources concatenated by grid_v2_multihop.cjs.
# Only the current harness can enforce caller-side limits.
LEGACY_HELPER = 'fd3c267170b32972bbf97929ffcd5c4851af89d9b1bb5b3ed9918dbae6041d4a'
PROTECTED_HELPER = '59fcd48d4b4b9179d2d9ae6ba37659f4d3903979d59eec3a00bc4b8d5ba143a0'
BASE_CHECKS = [
    'block', 'balance', 'bridge', 'duplicate', 'order', 'budget', 'recipient',
    'exact_in_token', 'exact_in_amount', 'exact_in_hash', 'exact_out_token', 'exact_out_amount',
    'exact_out_hash',
]
PROTECTION_CHECKS = [
    'protection_missing', 'protection_duplicate', 'protection_bps', 'protection_floor',
    'protection_ceiling', 'protection_clip', 'protection_unused', 'protection_refund',
]


def case(row):
    q = row['response']
    return [row['request'], q['protocolViewIds'], q['routes'], row['amounts']]


def check_quote(row, grid, replay, policy):
    q, req = row['response'], row['request']
    require(row['http_status'] == 200 and q['snapshotRef'] == grid['snapshot']['reference']
            and q['searchPolicyHash'] == policy and q['graphVersion'] == 1, 'mixed quote view or policy')
    verify_grid_commitment(req, q, row['execution_plan'])
    amounts = (q['routes'][0] if req['kind'] == 'EXACT_OUT' else q['routeSettlements'][0])['amounts']
    require(amounts == row['amounts'] == replay['amounts'] and q['planHash'] == replay['plan_hash']
            and q['executionBinding']['touchedPoolIds'] == replay['pools'], 'VM plan or settlement')


def check_protection(index, row, replay, original, control):
    req, views, routes, amounts = case(original)
    sold, mid, bought = amounts
    out = req['kind'] == 'EXACT_OUT'
    request = dict(req, slippageBps=37)
    budget = maximum = int(sold)
    minimum = int(bought)
    if out:
        ceiling = (int(sold) * 10037 + 9999) // 10000
        budget = ceiling + (1 if index % 3 == 1 else -1)
        maximum = min(ceiling, budget)
        request['maxSellAmount'] = str(budget)
    else:
        minimum = minimum * 9963 // 10000
    require(canonical(case(row)) == canonical([request, views, routes, amounts]), 'protection case')
    # The quoted swaps and both adjacent invariant failures stay identical.
    # Separately test each caller guard at the boundary and one atom beyond.
    boundary = [str(maximum), mid, str(minimum)]
    worse = [str(maximum + 1), mid, bought] if out else [sold, mid, str(minimum - 1)]
    selector = '0xd56956c9' if out else '0xff182f68'  # MaxSellExceeded(), MinBuyMissed()
    expected = dict(control, index=index, plan_hash=row['response']['planHash'],
                    input_budget=str(budget), caller_spent=sold, caller_unspent=str(budget - int(sold)),
                    min_buy_amount=str(minimum), max_sell_amount=str(maximum), boundary_amounts=boundary,
                    protection_rejected=dict(amounts=worse, revert=selector))
    require(canonical(replay) == canonical(expected), 'VM protection or caller balance')


def verify(grid, grid_sha, vm, *, require_protection=False, reports=None):
    require(grid['source'] == 'LOCAL_ETH_MULTIHOP_PLAN_REPLAY' and grid['offline'] is True
            and grid['production'] is False and grid['parser_output'] is False
            and grid['freshness_claimed'] is False and grid['errors'] == [], 'offline scope')
    parents = grid['parents']
    if canonical(parents) != PARENTS:
        directory = report_directory(reports)
        hashes = report_hashes(directory, ('ethereum-uniswap-v2', 'ethereum-uniswap-v2-dai-weth', 'bsc-pancake-v2'))
        parents = original_proofs(parents, directory, hashes)
    elif reports is not None:
        hashes = report_hashes(reports, ('ethereum-uniswap-v2', 'ethereum-uniswap-v2-dai-weth'))
        require(all(p['pair_evidence']['report_sha256'] == hashes[p['archive_id']] for p in parents),
                'wrong historical report')
    require(canonical(parents) == PARENTS and canonical(grid['snapshot']) == SNAPSHOT,
            'wrong archive or derived snapshot')
    require(vm['grid_sha256'] == grid_sha and vm['engine'] == 'ORIGINAL_UNISWAP_V2_TWO_PAIR_OFFLINE_EVM'
            and vm['transactions_submitted'] is False and vm['simulated_caller_funding'] is True
            and vm['token_model'] == 'STANDARD_TRANSFER_PROVEN_POOL_BALANCES'
            and vm['block'] == grid['snapshot']['reference']['block'], 'VM source or scope')
    archives = []
    for parent in grid['parents']:
        proof = parent['pair_evidence']
        require(proof['state_root'] == vm['state_root'], 'VM state root')
        archives.append(dict(id=parent['archive_id'], archive_sha256=proof['archive_sha256'],
                             report_sha256=proof['report_sha256'], evidence_sha256=canonical(proof)))
    require(vm['archives'] == archives, 'VM archives')
    rows, controls = grid['rows'], vm['rows']
    require(canonical([case(row) for row in rows]) == CASES, 'fixed requests, views, routes or amounts')
    require(canonical([{k: v for k, v in row.items() if k != 'plan_hash'} for row in controls]) == VM_ROWS,
            'VM swaps, balances or adjacent rejections')
    policy = rows[0]['response']['searchPolicyHash']
    for row, replay in zip(rows, controls):
        check_quote(row, grid, replay, policy)
    rejections = []
    for row in rows[1::2]:
        req = dict(row['request'], maxSellAmount=str(int(row['amounts'][0]) - 1))
        rejections.append(dict(request=req, http_status=400, response=dict(error='EXACT_OUT_MAX_INPUT')))
    require(canonical(grid['rejections']) == canonical(rejections), 'underfunded ExactOut')
    if not require_protection and 'protection_rows' not in grid and 'protection_rows' not in vm:
        require(vm.get('helper_source_sha256') in (LEGACY_HELPER, PROTECTED_HELPER)
                and vm.get('negative_checks') == BASE_CHECKS, 'VM helper or negative checks')
        return 4
    for data in (grid, vm):
        require(isinstance(data.get('protection_rows'), list) and len(data['protection_rows']) == 6,
                'six protection cases required')
    require(vm.get('helper_source_sha256') == PROTECTED_HELPER
            and vm.get('negative_checks') == BASE_CHECKS + PROTECTION_CHECKS, 'VM helper or negative checks')
    for index, row in enumerate(grid['protection_rows']):
        base = (index // 3) * 2 + int(index % 3 != 0)
        replay = vm['protection_rows'][index]
        check_quote(row, grid, replay, policy)
        check_protection(index, row, replay, rows[base], controls[base])
    return 10


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('grid', type=Path)
    parser.add_argument('vm', type=Path)
    parser.add_argument('--require-protection', action='store_true')
    args = parser.parse_args()
    try:
        grid, grid_sha = read(args.grid)
        vm, _ = read(args.vm)
        count = verify(grid, grid_sha, vm, require_protection=args.require_protection)
    except INVALID as exc:
        parser.error(str(exc))
    print(f'Verified {count} Ethereum two-hop FAST commitments and VM settlements.')
