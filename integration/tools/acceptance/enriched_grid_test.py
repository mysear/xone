#!/usr/bin/env python3
"""Bind 56 addressed plans to the fixed capability run and its offline VM comparison."""
import argparse
from copy import deepcopy
import json
from pathlib import Path

from grid_parity import digest, read, require
from quote_window_coverage import single_pool_amounts

# Canonical fixed inputs only. No quote IDs, deadlines, policy versions or local paths.
TEMPLATES = '65b500f6de50b867cc637b02d7d5ad149a8a3a8b1f1543cb0a92e21592fc5697'
REJECTIONS = '4cd45feb6dc6f3b3f1017b0bb3b3a8e932c50aafaeefbc5fd5fd8a653772afb9'
VM_ROWS = 'f521876668b129d4aaf5e1f73194bd197f210dbb16353ce9085194ec5dc9e44b'
# Five snapshots reconstructed independently from report.json and --pairs / balance
# evidence, incrementing generation and journal and updating the Uniswap adapter.
DERIVATIVES = '66104ff0a81e4a9b744bf5475b0b1397c967a7390d993982fe4e422e56c7607d'


def canonical(value):
    return digest(json.dumps(value, sort_keys=True, separators=(',', ':')).encode())


def fill(row, case, reference):
    q, req = row['response'], row['request']
    route, = q['routes']
    path = route.get('path', route)
    edge, = path['edges']
    _, _, sold, bought = single_pool_amounts(q, route, path, edge)
    require(row['http_status'] == 200 and q['snapshotRef'] == reference
            and q['chainKey'] == req['chainKey'] == case['chain']
            and q['kind'] == req['kind'] == case['kind']
            and path['tokens'] == [req['sellToken'], req['buyToken']]
            and edge['pool_id'] == case['pool_id'] and edge['zero_for_one'] is case['zero_for_one']
            and sold == case['reference_amount_in'] and bought == case['reference_amount_out'],
            'fixed fill mismatch')
    return edge['protocol']


def verify(grid, cap, cap_sha, vm):
    require(vm['scope'] == 'FIXED_EVM_OFFLINE_VM' and vm['grid_sha256'] == cap_sha
            and vm['independent_amount_parity_verified'] is True and vm['errors'] == []
            and vm['matched_rows'] == 56 and vm['matched_cells'] == 52
            and canonical(vm['rows']) == VM_ROWS, 'wrong VM reference or grid digest')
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
    gaps = {r['index']: r['request'] for r in cap['missing_execution_plans']}
    derived = {d['archive_id']: d for d in grid['derived_snapshots']}
    require(len(grid['derived_snapshots']) == 5 and canonical(derived) == DERIVATIVES,
            'wrong derived snapshot or proof')
    commitments = set()
    for i, (row, old, case) in enumerate(zip(grid['rows'], cap['rows'], vm['rows'], strict=True)):
        name, req, q = case['archive_id'], row['request'], row['response']
        require(row['archive_id'] == name and row['derived_snapshot'] is (name in derived)
                and req == gaps.get(i, old['request']), 'wrong archive or addressed request')
        ref = old['response']['snapshotRef']
        protocol = fill(old, case, ref)
        if name in derived:
            source = derived[name]
            require(source['original_snapshot_ref'] == ref, 'wrong parent snapshot')
            ref = source['snapshot']['reference']
            protocol = source['snapshot']['pools'][0]['protocol']
        require(fill(row, case, ref) == protocol, 'wrong profile')
        plan = row['execution_plan']
        context, alloc = plan['context'], plan['allocation']
        require(q.get('estimateOnly') is not True and q['quoteId'] and plan['snapshot'] == ref
                and all(context[k] == req[k] for k in ('caller', 'recipient'))
                and context['chain_key'] == req['chainKey'] and context['sell_token'] == req['sellToken']
                and context['buy_token'] == req['buyToken'] and context['slippage_bps'] == req['slippageBps']
                and alloc['routes'] == q['routes'] and plan['min_buy_amount'] == q['minBuyAmount']
                and plan['economic_policy_hash'] == q['economicPolicyHash']
                and context['deadline_ms'] == q['validity']['expiresAtMs'], 'plan binding mismatch')
        if req['kind'] == 'EXACT_IN':
            require(alloc['sell_amount'] == req['sellAmount'] == case['amount_in']
                    and alloc['gross_buy_amount'] == case['amount_out'], 'plan input mismatch')
        else:
            require(alloc['target_output'] == req['buyAmount'] == q['buyAmount'] == case['amount_out']
                    and alloc['required_input'] == case['amount_in']
                    and alloc['input_budget'] == req['maxSellAmount'] == q['inputBudget']
                    and plan['max_sell_amount'] == q['maxSellAmount'], 'plan target mismatch')
        key = canonical({k: v for k, v in plan.items() if k != 'plan_hash'})
        require(key == plan['plan_hash'] == q['planHash'] and key not in commitments,
                'wrong or duplicated plan commitment')
        commitments.add(key)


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
    print('Verified 56 addressed plans against fixed VM amounts and rejected 5 mutations.')


if __name__ == '__main__':
    main()
