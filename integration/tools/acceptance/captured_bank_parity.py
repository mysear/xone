#!/usr/bin/env python3
"""Replay a pinned local Agave restart grid and its caller-bound plans."""
import argparse
import json
from pathlib import Path

from bank_grid_oracle import Oracle
from bank_grid_parity import CALLER, RECIPIENT, FAILURES, amounts, bind_plan, canonical
from grid_commitment import verify_grid_commitment, verify_search_policy
from grid_parity import digest, parse_json, read, require
from live_bank_quote_parity import pools_by_protocol, requests, stage


def pinned(path, expected):
    raw = path.read_bytes()
    require(digest(raw) == expected, f'{path.name} digest mismatch')
    return parse_json(raw)


def grid_rows(grid, snapshot_sha256, quotes_sha256, planned):
    metadata = dict(source='SOLANA_LOCALNET_CAPTURED_BANK', offline=True, production=False,
                    freshness_claimed=False, expected_requests=16, single_pool_cells=12,
                    mixed_routes=4, errors=[], snapshot_sha256=snapshot_sha256,
                    quotes_sha256=quotes_sha256)
    if planned:
        metadata.update(plan_replay=True, execution_plan_rows=16)
    rows = grid['rows']
    require(canonical({k: v for k, v in grid.items() if k != 'rows'}) == canonical(metadata)
            and isinstance(rows, list) and len(rows) == 16, 'wrong captured grid or source')
    return rows


def verify_estimate(row):
    quote = row['response']
    net, other = 'netBuyAmountEstimate', 'netSellAmountEstimate'
    if row['request']['kind'] == 'EXACT_OUT':
        net, other = other, net
    require(quote['estimateOnly'] is True and quote[net] is None and other not in quote
            and quote['feeAdjustedAmount'] is None and quote['unavailableReason'] == 'AMOUNT_ESTIMATE_ONLY'
            and canonical(quote['verification']) == canonical(dict(
                level='INDICATIVE', reason='AMOUNT_ESTIMATE', success=False)),
            'invalid estimate fee or verification disclosure')
    require('execution_plan' not in row and not {'planHash', 'quoteId', 'executionBinding'} & quote.keys(),
            'estimate contains a plan')


def verify_pair(original, estimate, plan, snapshot):
    ref = original['response']['snapshotRef']
    base = snapshot['reference']
    same = canonical(ref) == canonical(base)
    require(all(ref[k] == base[k] for k in ('owner_assignment_version', 'scope_hash', 'adapter_set_hash'))
            and ref['block']['number_or_slot'] >= base['block']['number_or_slot']
            and (ref['journal_seq'] > base['journal_seq'] or
                 (same and canonical(original['owner_snapshot']['pools']) == canonical(snapshot['pools']))),
            'incompatible archived owner record')
    raw = original['request']
    for row, req in ((estimate, raw), (plan, dict(raw, caller=CALLER, recipient=RECIPIENT))):
        require(row['http_status'] == 200 and 'error' not in row and 'error' not in row['response']
                and canonical(row['request']) == canonical(req)
                and canonical(row['request_source_ref']) == canonical(ref)
                and row['reference_kind'] == ('LOCALNET_PREVIOUS_ROUTER' if same else 'ROUTER_ONLY'),
                'wrong replay request or archived source')
    e, q = estimate['response'], plan['response']
    verify_estimate(original)
    verify_estimate(estimate)
    for key in ('routes', 'protocolViewIds', 'snapshotRef', 'quoteViewId', 'graphVersion',
                'grossBuyAmount', 'economicPolicyHash', 'searchPolicyHash'):
        require(canonical(e[key]) == canonical(q[key]), f'estimate and plan disagree on {key}')
    if same:
        previous = original['response']
        sold = 'requiredSellAmount' if raw['kind'] == 'EXACT_OUT' else 'consumedIn'
        require(e['grossBuyAmount'] == previous['grossBuyAmount']
                and e[sold] == previous[sold], 'same-Bank amounts changed')
    verify_search_policy(raw, e)
    request = plan['request']
    route, = q['routes']
    path = route if request['kind'] == 'EXACT_OUT' else route['path']
    actual = amounts(request, q, route, path, planned=True)
    bind_plan(request, q, plan['execution_plan'])
    verify_grid_commitment(request, q, plan['execution_plan'])
    return actual


def evaluate(directory, snapshot_sha256, quotes_sha256, estimates, plans):
    try:
        snapshot = pinned(directory / 'restarted-snapshot.json', snapshot_sha256)
        originals = pinned(directory / 'restarted-quotes.json', quotes_sha256)
        expected = requests(pools_by_protocol(snapshot))
        raw, raw_hash = read(estimates)
        bound, bound_hash = read(plans)
        rows = grid_rows(raw, snapshot_sha256, quotes_sha256, False)
        addressed = grid_rows(bound, snapshot_sha256, quotes_sha256, True)
        require(isinstance(originals, list) and len(originals) == 16, 'wrong archive inventory')
        values = [verify_pair(source, row, plan, snapshot)
                  for source, row, plan in zip(originals, rows, addressed, strict=True)]
        policy, = {row['response']['searchPolicyHash'] for row in rows}
        oracle = Oracle()
        # Source responses can come from later slots. Never use their amounts
        # as the reference for the replay at the pinned restart snapshot.
        stage(originals, expected, oracle)
        result = stage([dict(row, owner_snapshot=snapshot) for row in rows], expected, oracle)
        for case, plan, value in zip(result['rows'], addressed, values, strict=True):
            require(case['reference'] == value, 'native plan amount mismatch')
            case.update(plan_hash=plan['response']['planHash'],
                        execution_binding_hash=plan['response']['executionBindingHash'])
        require(result['matched_hops'] == 20, 'missing native hops')
        return dict(scope='SOLANA_LOCALNET_CAPTURED_BANK_PARITY', passed=True, production=False,
                    freshness_claimed=False, offline=True, matched_plans=len(addressed),
                    snapshot_sha256=snapshot_sha256, quotes_sha256=quotes_sha256,
                    estimates_sha256=raw_hash, plans_sha256=bound_hash, search_policy_hash=policy,
                    policy_version=rows[0]['response']['searchPolicyLimits']['policyVersion'], **result)
    except (KeyError, TypeError, IndexError, AttributeError) as exc:
        raise ValueError(f'malformed captured Bank evidence: {exc}') from exc


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('directory', 'estimates', 'plans', 'output'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--snapshot-sha256', required=True)
    parser.add_argument('--quotes-sha256', required=True)
    args = parser.parse_args()
    try:
        report = evaluate(args.directory, args.snapshot_sha256, args.quotes_sha256, args.estimates, args.plans)
        with args.output.open('x') as stream:
            json.dump(report, stream, indent=2)
            stream.write('\n')
    except FAILURES as exc:
        parser.exit(1, f'captured Bank: {exc}\n')
    print(json.dumps({k: report[k] for k in ('scope', 'matched_cells', 'matched_hops', 'matched_plans', 'passed')}))


if __name__ == '__main__':
    main()
