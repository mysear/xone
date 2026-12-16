"""Audit the retained amounts in each eight-chain update wave, independently of timing."""
import re

from grid_parity import require
from joint_quote_window import atoms, audit_search_policy, digest
from quote_window_coverage import QUOTE_DIRECTIONS
from r01_fixed_evm_replay import DEPLOYMENTS
from r01_public_catalog_solana_process import (DEFAULT_LABELS, SPECS, FixedBankRPC, archived_live_bank_inputs,
                                               quote_grid_request, quote_grid_wave_request)
from shared_replay_latency import SCOPE, SOLANA
from shared_solana_case import estimate_request_hash
import shared_update_active as active


MOVING = (active.BASE, active.BSC)
# Side of the original fixed ExactIn in each retained V3 deployment.
FIXED = {'evm:1': ('ethereum', False), 'evm:10': ('optimism', False),
         'evm:137': ('polygon', True), 'evm:42161': ('arbitrum', True),
         'evm:43114': ('avalanche', True)}
V3 = {entry.chain: entry for entry in DEPLOYMENTS if entry.name.endswith('-uniswap-v3')}


def _active_rows(rows, snapshots, views, requests, fills, *, wave=None):
    # verify_rows selects the snapshot per response, including mixed-height
    # waves, and checks the route settlements against independent pool math.
    indices = active.verify_rows(rows, snapshots, views, active.wave_requests(requests, wave), fills)
    for row, index in zip(rows, indices, strict=True):
        q = row['quote']
        require(q['kind'] == row['kind'] and q['planHash'] == row['plan_hash']
                and q['requestHash'] == row['request_hash'] and q['quoteId'] == row['quote_id']
                and q['verification']['level'] == 'INDICATIVE' and q['verification']['success'] is False,
                'UPDATE_QUALITY_IDENTITY')
        audit_search_policy(q)
        # Both one-hop profiles explicitly request maxHops=1 and no statePolicy.
        binding = active.pancake._binding(row['request'], q, snapshots[index])
        identity = dict(request_hash=q['requestHash'], plan_hash=q['planHash'],
                        execution_binding_hash=binding, expires=q['validity']['expiresAtMs'])
        if 'routeSettlementHash' in q:
            identity['route_settlement_hash'] = q['routeSettlementHash']
        prefix = 'xo-' if q['kind'] == 'EXACT_OUT' else ''
        require(q['quoteId'] == prefix + digest(identity), 'UPDATE_QUALITY_QUOTE_ID')


def _fixed_evm(key, state, number, row):
    name, forward = FIXED[key]
    entry = V3[name]
    paid, received = row['amount_in'], row['amount_out']
    require(row['chain'] == key and row['archive_id'] == entry.name and row['family'] == 'Uniswap V3'
            and state['reference']['block']['number_or_slot'] == entry.height
            and state['reference']['scope_hash'] == digest([row['pool_id']])
            and row['recipient'] == f'0x{0xbeef + number:040x}', 'UPDATE_QUALITY_FIXED_CASE')
    require(atoms(paid) > 0 and atoms(received) > 0
            and paid == row['reference_amount_in'] and received == row['reference_amount_out']
            and row['delta_amount_in'] == row['delta_amount_out'] == '0'
            and (received if row['zero_for_one'] == forward else paid) == entry.amount,
            'UPDATE_QUALITY_FIXED_AMOUNT')
    return row['pool_id'], row['report_sha256'], paid, received


def _bank(case):
    # Reopen the pinned recapture once per report. The case and per-wave
    # labels come from the same report and cannot authenticate each other.
    require(case in DEFAULT_LABELS, 'UPDATE_QUALITY_SOLANA_CASE')
    with archived_live_bank_inputs() as inputs:
        fixture = FixedBankRPC(case, **inputs)
        block = dict(chain_key=SOLANA, number_or_slot=fixture.slot, hash=fixture.block['blockhash'],
                     parent_hash=fixture.block['previousBlockhash'], timestamp_ms=fixture.block['blockTime'] * 1000)
        return case, block, fixture.manifest['pool']


def _solana(bank, state, row, *, wave=None):
    case, block, pool = bank
    require(state['label'] == case and state['slot'] == block['number_or_slot']
            and state['reference']['block'] == block and state['reference']['scope_hash'] == digest([pool['pool']])
            and row['quote_view_id'] == state['view'] and row['graph_version'] == state['graph_version'],
            'UPDATE_QUALITY_SOLANA_VIEW')
    protocols = row['protocol_view_ids']
    require(isinstance(protocols, dict) and len(protocols) == 1, 'UPDATE_QUALITY_SOLANA_PROTOCOL')
    adapter, view = next(iter(protocols.items()))
    profile, _, version = adapter.partition('@')
    require(profile == SPECS[case][1] and version and state['reference']['adapter_set_hash'] == digest([version])
            and isinstance(view, str) and re.fullmatch('[0-9a-f]{64}', view),
            'UPDATE_QUALITY_SOLANA_PROTOCOL')
    req = quote_grid_wave_request(quote_grid_request(pool, row['zero_for_one'], row['kind'] == 'EXACT_OUT'), wave)
    require(row['sell_token'] == req['sellToken'] and row['buy_token'] == req['buyToken']
            and row['estimate_request_hash'] == estimate_request_hash(req), 'UPDATE_QUALITY_SOLANA_REQUEST')
    paid, received = row['native_amount_in'], row['native_amount_out']
    require(type(paid) is type(received) is int and 0 < paid < 2**64 and 0 < received < 2**64
            and row['amount_in'] == str(paid) and row['amount_out'] == str(received)
            and (str(paid) == req['sellAmount'] if row['kind'] == 'EXACT_IN'
                 else str(received) == req['buyAmount'] and paid <= int(req['maxSellAmount'])),
            'UPDATE_QUALITY_SOLANA_AMOUNT')
    return paid, received


def audit_quality(report):
    """Count addressed quotes only. Compact fixed rows retain references, not raw VM outputs."""
    require(report['production_ready'] is False and report['waves'], 'UPDATE_QUALITY_SCOPE')
    window = report['active']
    exact_out_first = report.get('exact_out_first', False)
    require(type(exact_out_first) is bool, 'UPDATE_QUALITY_ORDER')
    distinct = report.get('distinct_requests', False)
    require(type(distinct) is bool, 'UPDATE_QUALITY_DISTINCT')
    cases = {}
    for key in MOVING:
        snapshots, views = window['snapshots'][key], window['views'][key]
        require(len(snapshots) == 3 and views == [digest(s['reference']) for s in snapshots],
                'UPDATE_QUALITY_VIEWS')
        requests = active._requests(key, snapshots[0], exact_out_first=exact_out_first)
        cases[key] = snapshots, views, requests, [active._fills(key, s, requests) for s in snapshots]

    bank = _bank(report['solana_case'])
    counts = dict.fromkeys(sorted(SCOPE), 0)
    retained = {}
    for number, wave in enumerate(report['waves']):
        request_wave = number if distinct else None
        observations = wave['observations']
        require(observations.keys() == SCOPE, 'UPDATE_QUALITY_CHAINS')
        for key, state in observations.items():
            rows = state['rows']
            require(state['reference']['block']['chain_key'] == key and state['view'] == digest(state['reference'])
                    and len(rows) == 4
                    and all(type(r['zero_for_one']) is bool for r in rows)
                    and {(r['kind'], r['zero_for_one']) for r in rows} == set(QUOTE_DIRECTIONS),
                    'UPDATE_QUALITY_GRID')
            if exact_out_first:
                require([r['kind'] for r in rows] == ['EXACT_OUT'] * 2 + ['EXACT_IN'] * 2,
                        'UPDATE_QUALITY_ORDER')
            if key in cases:
                _active_rows(rows, *cases[key], wave=request_wave)
            else:
                for row in rows:
                    cell = key, row['kind'], row['zero_for_one']
                    value = (_solana(bank, state, row, wave=request_wave) if key == SOLANA
                             else _fixed_evm(key, state, number, row))
                    require(retained.setdefault(cell, value) == value, 'UPDATE_QUALITY_REFERENCE_DRIFT')
            counts[key] += len(rows)
    return dict(scope='LOCAL_ARCHIVED_ADDRESSED_QUOTES', production_ready=False,
                waves=len(report['waves']), active_recomputed=sum(counts[k] for k in MOVING),
                fixed_evm_matched=sum(counts[k] for k in FIXED), solana_matched=counts[SOLANA],
                per_chain=counts, passed=True)
