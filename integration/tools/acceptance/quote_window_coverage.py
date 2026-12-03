#!/usr/bin/env python3
"""Summarize observed quote coverage against the launch-chain plan."""
import argparse
import json
from pathlib import Path

from configuration import ROOT


FIELDS = ('chain', 'height', 'blockhash', 'pool_id', 'protocol', 'quote_kind',
          'zero_for_one', 'route_hops', 'report_location', 'route_protocols')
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


def observed_quote_coverage(report):
    coverage = set()

    def visit(value, location=()):
        if isinstance(value, list):
            for index, item in enumerate(value):
                visit(item, (*location, str(index)))
            return
        if not isinstance(value, dict):
            return
        kind = value.get('kind')
        snapshot = value.get('snapshotRef')
        if kind in ('EXACT_IN', 'EXACT_OUT') and isinstance(snapshot, dict) and value.get('routes'):
            block = snapshot['block']
            for route in value['routes']:
                path = route['path'] if kind == 'EXACT_IN' else route
                protocols = tuple(sorted({edge['protocol'] for edge in path['edges']}))
                for edge in path['edges']:
                    coverage.add((block['chain_key'], block['number_or_slot'], block['hash'],
                                  edge['pool_id'], edge['protocol'], kind, edge['zero_for_one'],
                                  len(path['edges']), '/'.join(location), protocols))
            return
        for name, item in value.items():
            visit(item, (*location, name))

    visit(report)
    return [dict(zip(FIELDS, row)) for row in sorted(coverage)]


def matches_profile(family, profile):
    if family in SOLANA_FAMILIES:
        prefix = SOLANA_FAMILIES[family]
        return profile == prefix or profile.startswith(prefix + '-')
    return profile in PROFILE_FAMILIES[family]


def summarize(targets, observations):
    rows = []
    for target in targets.values():
        chain = target['chain_key']
        for family in target['planned_protocols']:
            rows_for_family = [row for row in observations if row['chain'] == chain
                               and matches_profile(family, row['protocol'])]
            observed = {(row['quote_kind'], row['zero_for_one']) for row in rows_for_family}
            missing = [{'kind': kind, 'zero_for_one': direction}
                       for kind, direction in QUOTE_DIRECTIONS
                       if (kind, direction) not in observed]
            multihop = {(row['quote_kind'], row['zero_for_one']) for row in rows_for_family
                        if row['route_hops'] > 1}
            missing_multihop = [{'kind': kind, 'zero_for_one': direction}
                                for kind, direction in QUOTE_DIRECTIONS
                                if (kind, direction) not in multihop]
            profiles = []
            for profile in sorted({row['protocol'] for row in rows_for_family}):
                profile_rows = [row for row in rows_for_family if row['protocol'] == profile]
                profiles.append({
                    'profile': profile,
                    'distinct_banks': len({(row['height'], row['blockhash']) for row in profile_rows}),
                    'directions': [
                        {'kind': kind, 'zero_for_one': zero_for_one,
                         'route_hops': sorted({row['route_hops'] for row in profile_rows
                                              if row['quote_kind'] == kind and row['zero_for_one'] == zero_for_one})}
                        for kind, zero_for_one in QUOTE_DIRECTIONS
                    ],
                })
            rows.append({'chain': chain, 'planned_protocol': family, 'profiles': profiles,
                         'missing_directions': missing,
                         'missing_multihop_directions': missing_multihop})
    return {'scope': 'OBSERVED_QUOTE_ROUTE_COVERAGE', 'combinations': rows,
            'bidirectional_coverage_complete': bool(rows)
            and all(not row['missing_directions'] for row in rows),
            'bidirectional_multihop_coverage_complete': bool(rows)
            and all(not row['missing_multihop_directions'] for row in rows)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('reports', nargs='+', type=Path, help='preserved EVM window or Solana same-Bank reports')
    args = parser.parse_args()
    targets = json.loads((ROOT / 'integration/config/chain-targets.json').read_text())['targets']
    observations = []
    for path in args.reports:
        with path.open('rb') as report:
            raw = report.read(MAX_REPORT_BYTES + 1)
        if len(raw) > MAX_REPORT_BYTES:
            parser.error(f'report exceeds size limit: {path}')
        observations.extend(observed_quote_coverage(json.loads(raw)))
    print(json.dumps(summarize(targets, observations), indent=2))


if __name__ == '__main__':
    main()
