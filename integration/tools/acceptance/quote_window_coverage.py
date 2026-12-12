#!/usr/bin/env python3
"""Summarize observed quote coverage against the launch-chain plan."""
import argparse
import hashlib
import json
from pathlib import Path

from configuration import ROOT


FIELDS = ('chain', 'height', 'blockhash', 'pool_id', 'protocol', 'quote_kind',
          'zero_for_one', 'route_hops', 'report_location', 'route_protocols', 'snapshot_ref_sha256')
MAX_REPORT_BYTES = 128 << 20
QUOTE_DIRECTIONS = tuple((kind, direction) for kind in ('EXACT_IN', 'EXACT_OUT')
                         for direction in (True, False))
PROFILE_FAMILIES = {
    'Uniswap V2': {'uniswap-v2', 'uniswap-v2-complete'},
    'Uniswap V3': {'uniswap-v3'},
    'Aerodrome V2': {'aerodrome-v2-volatile', 'aerodrome-v2-stable'},
    'Slipstream': {'aerodrome-slipstream', 'aerodrome-slipstream-context'},
    'Pancake V2': {'pancake-v2'},
    'Pancake V3': {'pancake-v3', 'pancake-v3-bsc-lm-v4', 'pancake-v3-lm-context'},
    'Velodrome variants': {'velodrome-v2-volatile', 'velodrome-v2-stable'},
    'LFJ Liquidity Book': {'lfj-lb-v21'},
}
SOLANA_FAMILIES = {
    'Raydium CPMM': 'raydium-cpmm',
    'Raydium CLMM': 'raydium-clmm',
    'Orca': 'orca-whirlpools',
}
# The historical route summary accepts protocol prefixes. For the launch
# matrix, count only the swap profiles actually implemented by the Router.
SOLANA_SWAP_PROFILES = {
    'raydium-cpmm-creator', 'raydium-cpmm-legacy',
    'raydium-clmm-static', 'raydium-clmm-rewards', 'raydium-clmm-token-fee',
    'raydium-clmm-bitmap', 'raydium-clmm-custom-seed', 'raydium-clmm-dynamic',
    'raydium-clmm-limit-orders', 'raydium-clmm-advanced',
    'orca-whirlpools-static', 'orca-whirlpools-rewards', 'orca-whirlpools-adaptive',
    'orca-whirlpools-adaptive-rewards', 'orca-whirlpools-adaptive-dynamic',
    'orca-whirlpools-adaptive-token2022',
}


def single_pool_amounts(quote, route, path, edge):
    """Return ordered token identities and delivered atoms for one direct fill."""
    snapshot = quote['snapshotRef']
    block = snapshot['block']
    solana = block['chain_key'].startswith('solana:')
    tokens = path.get('tokens')
    if (quote.get('chainKey') != block['chain_key'] or 'error' in quote
            or len(quote['routes']) != 1 or len(path['edges']) != 1
            or type(edge['zero_for_one']) is not bool
            or not isinstance(tokens, list) or len(tokens) != 2 or tokens[0] == tokens[1]
            or edge.get('to') != tokens[1] or edge.get('from_token', tokens[0]) != tokens[0]
            or route.get('to', tokens[1]) != tokens[1]
            or quote.get('sellToken', tokens[0]) != tokens[0] or quote.get('buyToken', tokens[1]) != tokens[1]
            or not all(isinstance(v, str) and v.strip()
                       for v in (*tokens, edge['pool_id'], block['hash']))
            or type(block['number_or_slot']) is not int or block['number_or_slot'] <= 0
            or snapshot.get('owner_service') != ('chain-parser-rust' if solana else 'chain-parser-go')
            or not all(type(snapshot.get(key)) is int and snapshot[key] > 0
                       for key in ('journal_seq', 'writer_epoch', 'canonical_epoch',
                                   'online_generation', 'owner_assignment_version', 'schema_version'))
            or not all(isinstance(snapshot.get(key), str) and len(snapshot[key]) == 64
                       and all(c in '0123456789abcdef' for c in snapshot[key])
                       for key in ('scope_hash', 'adapter_set_hash'))):
        return ()
    sold = quote.get('consumedIn' if quote['kind'] == 'EXACT_IN' else 'requiredSellAmount')
    bought = quote.get('grossBuyAmount')
    maximum = (1 << (64 if solana else 256)) - 1
    if not all(isinstance(amount, str) and len(amount) <= 78 and amount.isascii()
               and amount.isdecimal() and not amount.startswith('0') and int(amount) <= maximum
               for amount in (sold, bought)):
        return ()
    if quote['kind'] == 'EXACT_IN':
        if quote.get('sellAmount') != sold or quote.get('refund') != '0':
            return ()
    else:
        target = quote.get('buyAmount')
        if (path.get('amounts') != [sold, bought] or quote.get('consumedIn', sold) != sold
                or target != path.get('target_output', bought) or not isinstance(target, str)
                or not target.isascii() or not target.isdecimal() or target.startswith('0')
                or len(target) > 78 or int(target) > int(bought)):
            return ()
    if any((item.get('amount_in'), item.get('amount_out')) != (sold, bought)
           for item in (route, path)):
        return ()
    token0, token1 = tokens if edge['zero_for_one'] else reversed(tokens)
    return token0, token1, sold, bought


def verify_route_settlements(quote):
    kind = quote['kind']
    routes = quote['routes']
    traces = {trace['routeIndex']: trace for trace in quote.get('routeSettlements', [])}
    if len(traces) != len(quote.get('routeSettlements', [])) or any(
            type(index) is not int or not 0 <= index < len(routes) for index in traces):
        raise ValueError('duplicate or invalid route settlement index')
    for index, route in enumerate(routes):
        path = route['path'] if kind == 'EXACT_IN' else route
        edges, tokens = path['edges'], path['tokens']
        if len(edges) < 2:
            continue
        if kind == 'EXACT_IN':
            if index not in traces:
                raise ValueError('missing ExactIn multihop settlement')
            trace = traces[index]
            amounts, units = trace['amounts'], trace['amountUnits']
            if trace['tokens'] != tokens:
                raise ValueError('settlement token path mismatch')
        else:
            amounts = route['amounts']
            units = route.get('amount_units', []) or ['token-atom'] * len(amounts)
        if (len(amounts) != len(edges) + 1 or len(units) != len(amounts) or len(tokens) != len(amounts)
                or amounts[0] != route['amount_in'] or amounts[-1] != route['amount_out']
                or units[0] != 'token-atom' or units[-1] != 'token-atom'
                or any(unit not in ('token-atom', 'bentobox-share') for unit in units)
                or any(edge['to'] != token for edge, token in zip(edges, tokens[1:]))):
            raise ValueError('multihop settlement endpoints, units or tokens do not match the route')
        maximum = (1 << (64 if quote['snapshotRef']['block']['chain_key'].startswith('solana:') else 256)) - 1
        def valid_amount(amount):
            return (isinstance(amount, str) and len(amount) <= 78 and amount.isascii()
                    and amount.isdecimal() and 0 < int(amount) <= maximum)
        if any(not valid_amount(amount) for amount in amounts):
            raise ValueError('multihop settlement amount is outside the chain integer range')
        if kind == 'EXACT_OUT':
            intermediate = dict(zip(tokens[1:-1], amounts[1:-1], strict=True))
            if any(token not in intermediate or not valid_amount(surplus)
                   or int(intermediate[token]) + int(surplus) > maximum
                   for token, surplus in route.get('intermediate_surplus', {}).items()):
                raise ValueError('invalid ExactOut intermediate surplus')


def observed_quote_coverage(report, *, require_route_settlements=False, include_matrix=False):
    coverage = set()

    def visit(value, location=(), successful=True):
        if isinstance(value, list):
            for index, item in enumerate(value):
                visit(item, (*location, str(index)), successful)
            return
        if not isinstance(value, dict):
            return
        if 'http_status' in value and value['http_status'] != 200:
            successful = False
        if 'status' in value and 'body' in value and value['status'] != 200:
            successful = False
        kind = value.get('kind')
        snapshot = value.get('snapshotRef')
        if kind in ('EXACT_IN', 'EXACT_OUT') and isinstance(snapshot, dict) and value.get('routes'):
            if require_route_settlements:
                verify_route_settlements(value)
            block = snapshot['block']
            snapshot_digest = hashlib.sha256(
                json.dumps(snapshot, sort_keys=True, separators=(',', ':')).encode()
            ).hexdigest()
            for route in value['routes']:
                path = route['path'] if kind == 'EXACT_IN' else route
                protocols = tuple(sorted({edge['protocol'] for edge in path['edges']}))
                for edge in path['edges']:
                    amounts = single_pool_amounts(value, route, path, edge) if include_matrix and successful else ()
                    coverage.add((block['chain_key'], block['number_or_slot'], block['hash'],
                                  edge['pool_id'], edge['protocol'], kind, edge['zero_for_one'],
                                  len(path['edges']), '/'.join(location), protocols, snapshot_digest, amounts))
            return
        for name, item in value.items():
            visit(item, (*location, name), successful)

    visit(report)
    return [dict(zip(FIELDS + ('token0', 'token1', 'sold_atoms', 'bought_atoms'), (*row[:-1], *row[-1])))
            for row in sorted(coverage)]


def matches_profile(family, profile):
    if family in SOLANA_FAMILIES:
        prefix = SOLANA_FAMILIES[family]
        return profile == prefix or profile.startswith(prefix + '-')
    return profile in PROFILE_FAMILIES[family]


def missing_directions(observations, *, minimum_hops=1):
    observed = {(row['quote_kind'], row['zero_for_one']) for row in observations
                if row['route_hops'] >= minimum_hops}
    return [{'kind': kind, 'zero_for_one': direction}
            for kind, direction in QUOTE_DIRECTIONS if (kind, direction) not in observed]


def protocol_family(profile):
    return next((family for family in (*PROFILE_FAMILIES, *SOLANA_FAMILIES)
                 if matches_profile(family, profile)), profile)


def complete_deployment_snapshots(observations):
    snapshots = {}
    for row in observations:
        digest = row.get('snapshot_ref_sha256')
        if digest:
            key = (row['height'], row['blockhash'], digest)
            snapshots.setdefault(key, set()).add((row['quote_kind'], row['zero_for_one']))
    return [{'height': height, 'blockhash': blockhash, 'snapshot_ref_sha256': digest}
            for (height, blockhash, digest), directions in sorted(snapshots.items())
            if all(direction in directions for direction in QUOTE_DIRECTIONS)]


def same_snapshot_cells(chain, family, observations):
    # Select one coherent group, never the union of the most complete groups.
    groups = {}
    for row in observations:
        if (not row.get('sold_atoms') or not row.get('snapshot_ref_sha256')
                or row['chain'] != chain or not matches_profile(family, row['protocol'])
                or (family in SOLANA_FAMILIES and row['protocol'] not in SOLANA_SWAP_PROFILES)):
            continue
        key = tuple(row[field] for field in ('height', 'blockhash', 'snapshot_ref_sha256',
                                            'protocol', 'pool_id', 'token0', 'token1'))
        groups.setdefault(key, {}).setdefault((row['quote_kind'], row['zero_for_one']), row)
    selected = groups[max(groups, key=lambda key: (len(groups[key]), key))] if groups else {}
    cells = []
    for kind, direction in QUOTE_DIRECTIONS:
        row = selected.get((kind, direction))
        cells.append({'chain': chain, 'planned_protocol': family, 'kind': kind,
                      'zero_for_one': direction, 'observed': row is not None,
                      'evidence': {key: row.get(key) for key in (
                          'height', 'blockhash', 'snapshot_ref_sha256', 'protocol', 'pool_id',
                          'token0', 'token1', 'sold_atoms', 'bought_atoms', 'report', 'report_location'
                      )} if row else None})
    return cells


def summarize(targets, observations):
    rows = []
    cells = []
    cross_protocol_combinations = []
    solana_native_routes = []
    deployments = []
    for target in targets.values():
        chain = target['chain_key']
        planned_families = set(target['planned_protocols'])
        chain_rows = [row for row in observations if row['chain'] == chain]
        cross_protocol = [
            row for row in chain_rows if row['route_hops'] >= 2
            and len(planned_families.intersection(
                protocol_family(profile) for profile in row.get('route_protocols', ())
            )) >= 2
        ]
        probes = [target.get('public_pool_probe', {}),
                  *target.get('additional_public_pool_probes', {}).values()]
        configured_profiles = {probe['protocol'] for probe in probes if 'protocol' in probe}
        for protocol, pool_id in sorted({(probe['protocol'], probe['pool']) for probe in probes
                                         if 'protocol' in probe and 'pool' in probe}):
            pool_rows = [row for row in chain_rows
                         if row['protocol'] == protocol and row['pool_id'] == pool_id]
            deployments.append({
                'chain': chain, 'profile': protocol, 'pool_id': pool_id,
                'distinct_blocks': len({(row['height'], row['blockhash']) for row in pool_rows}),
                'missing_directions': missing_directions(pool_rows),
                'same_snapshot_bidirectional': complete_deployment_snapshots(pool_rows),
            })
        for family in target['planned_protocols']:
            rows_for_family = [row for row in chain_rows if matches_profile(family, row['protocol'])]
            cells.extend(same_snapshot_cells(chain, family, rows_for_family))
            cross_protocol_rows = [row for row in cross_protocol if matches_profile(family, row['protocol'])]
            configured_for_family = {profile for profile in configured_profiles
                                     if matches_profile(family, profile)}
            observed_profiles = {row['protocol'] for row in rows_for_family}
            profiles = []
            for profile in sorted(configured_for_family | observed_profiles):
                profile_rows = [row for row in rows_for_family if row['protocol'] == profile]
                profiles.append({
                    'profile': profile,
                    'configured_public_probe': profile in configured_for_family,
                    'distinct_banks': len({(row['height'], row['blockhash']) for row in profile_rows}),
                    'missing_directions': missing_directions(profile_rows),
                    'missing_multihop_directions': missing_directions(profile_rows, minimum_hops=2),
                    'missing_cross_protocol_directions': missing_directions(
                        [row for row in cross_protocol_rows if row['protocol'] == profile],
                        minimum_hops=2),
                    'directions': [
                        {'kind': kind, 'zero_for_one': zero_for_one,
                         'route_hops': sorted({row['route_hops'] for row in profile_rows
                                              if row['quote_kind'] == kind and row['zero_for_one'] == zero_for_one})}
                        for kind, zero_for_one in QUOTE_DIRECTIONS
                    ],
                })
            rows.append({'chain': chain, 'planned_protocol': family, 'profiles': profiles,
                         'unobserved_public_probe_profiles': sorted(configured_for_family - observed_profiles),
                         'missing_directions': missing_directions(rows_for_family),
                         'missing_cross_protocol_directions': missing_directions(
                             cross_protocol_rows, minimum_hops=2),
                         'missing_multihop_directions': missing_directions(rows_for_family, minimum_hops=2)})
            if len(planned_families) > 1:
                cross_protocol_combinations.append(rows[-1])
            if chain.startswith('solana:'):
                native_rows = [row for row in rows_for_family if row.get('native_route_matches_live') is True]
                by_pool = {}
                for row in native_rows:
                    by_pool.setdefault(row['pool_id'], []).append(row)
                solana_native_routes.append({
                    'chain': chain,
                    'planned_protocol': family,
                    'missing_directions': missing_directions(native_rows),
                    'same_bank_bidirectional': [
                        {'pool_id': pool_id, **snapshot}
                        for pool_id, pool_rows in sorted(by_pool.items())
                        for snapshot in complete_deployment_snapshots(pool_rows)
                    ],
                })
    observed = sum(cell['observed'] for cell in cells)
    return {'scope': 'OBSERVED_QUOTE_ROUTE_COVERAGE', 'combinations': rows,
            'same_snapshot_matrix': {
                'scope': 'SINGLE_POOL_QUOTE_COVERAGE_ONLY',
                'independent_amount_parity_verified': False,
                'expected_cells': len(cells), 'observed_cells': observed,
                'complete': bool(cells) and observed == len(cells), 'cells': cells,
            },
            'configured_deployments': deployments,
            'configured_deployment_coverage_complete': bool(deployments)
            and all(deployment['same_snapshot_bidirectional'] for deployment in deployments),
            'bidirectional_coverage_complete': bool(rows)
            and all(not row['missing_directions'] for row in rows),
            'bidirectional_multihop_coverage_complete': bool(rows)
            and all(not row['missing_multihop_directions'] for row in rows),
            'bidirectional_cross_protocol_coverage_complete': bool(cross_protocol_combinations)
            and all(not row['missing_cross_protocol_directions'] for row in cross_protocol_combinations),
            'solana_native_routes': solana_native_routes,
            'solana_native_route_coverage_complete': bool(solana_native_routes)
            and all(row['same_bank_bidirectional'] for row in solana_native_routes)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--require-same-snapshot-coverage', action='store_true',
                        help='require both modes and directions on one direct pool and snapshot per family')
    parser.add_argument('reports', nargs='+', type=Path, help='preserved EVM window or Solana same-Bank reports')
    args = parser.parse_args()
    targets = json.loads((ROOT / 'integration/config/chain-targets.json').read_text())['targets']
    observations = []
    for path in args.reports:
        with path.open('rb') as report:
            raw = report.read(MAX_REPORT_BYTES + 1)
        if len(raw) > MAX_REPORT_BYTES:
            parser.error(f'report exceeds size limit: {path}')
        try:
            payload = json.loads(raw)
            if isinstance(payload, dict) and 'live_router_quotes' in payload:
                # Use the same report validator as the live launcher so
                # unselected Banks cannot make offline coverage look complete.
                from launch_quote_windows import window_coverage

                block = payload['owner_replay']['bank_evidence']['selected']['block']
                if not block['chain_key'].startswith('solana:'):
                    raise ValueError('live Router Bank evidence must identify a Solana chain')
                rows = window_coverage(payload, block['chain_key'])
            elif isinstance(payload, dict) and 'consecutive_windows' in payload:
                from launch_quote_windows import window_coverage

                rows = window_coverage(payload, payload['snapshot_ref']['block']['chain_key'])
            else:
                rows = observed_quote_coverage(payload, include_matrix=True)
        except (KeyError, TypeError, ValueError) as error:
            parser.error(f'invalid quote evidence in {path}: {error}')
        for row in rows:
            row['report'] = str(path)
        observations.extend(rows)
    result = summarize(targets, observations)
    print(json.dumps(result, indent=2))
    return int(args.require_same_snapshot_coverage and not result['same_snapshot_matrix']['complete'])


if __name__ == '__main__':
    raise SystemExit(main())
