#!/usr/bin/env python3
"""Reverify selected Router checkpoint pools against two independent EVM RPCs."""

import argparse
import os
from pathlib import Path
import re
import subprocess
from urllib.parse import urlsplit

from configuration import known_rpc_operator
from current_v2_evidence import canonical, provider_id, require, sha
from parser_field_sampler import endpoint, pinned_json
from parser_pool_witness import (MAX_WITNESS_BUNDLE_BYTES, SCOPE as FIXED_SCOPE, WitnessRPC,
                                 read_endpoint, trusted_pool_config, witness_call_limit)
from r02_public_factory_process import CASES


SCOPE = 'EVM_DELIVERED_DUAL_SOURCE_STATE'
FIELDS = {'version', 'scope', 'case', 'reference', 'sources'}
ACTIVE_SLIPSTREAM = 'slipstream-active-history-follow'
LEGACY_SLIPSTREAM = 'slipstream-history-follow'
MAX_SNAPSHOT_BYTES = 128 << 20


def case_for(case_name):
    if case_name in (ACTIVE_SLIPSTREAM, LEGACY_SLIPSTREAM):
        from slipstream_history_window import WINDOWS

        return WINDOWS[case_name].case
    require(isinstance(case_name, str) and case_name in CASES, 'DELIVERED_EVM_CASE')
    return CASES[case_name]


def checked_block(reference, case):
    block = reference.get('block') if isinstance(reference, dict) else None
    require(isinstance(block, dict)
            and set(block) == {'chain_key', 'number_or_slot', 'hash', 'parent_hash', 'timestamp_ms'}
            and block['chain_key'] == case.chain and reference.get('owner_service') == 'chain-parser-go'
            and all(type(block[key]) is int and block[key] > 0 for key in ('number_or_slot', 'timestamp_ms'))
            and all(isinstance(block[key], str) and re.fullmatch(r'0x[0-9a-f]{64}', block[key])
                    for key in ('hash', 'parent_hash')), 'DELIVERED_EVM_REFERENCE')
    return block


def independent_endpoints(witness_urls, owner_source_ids, *, retained_owner_sources_verified=False):
    """Owner identities are independently approved topology rows, not labels in a witness."""
    require(isinstance(witness_urls, (list, tuple)) and len(witness_urls) == 2
            and all(isinstance(url, str) and 0 < len(url) <= 8192 for url in witness_urls)
            and isinstance(owner_source_ids, (list, tuple)) and len(owner_source_ids) <= 64
            and (owner_source_ids or retained_owner_sources_verified),
            'DELIVERED_EVM_WITNESS_SOURCES')
    owner_digests, owner_operators = set(), set()
    for row in owner_source_ids:
        require(isinstance(row, dict) and isinstance(row.get('endpoint_sha256'), str)
                and re.fullmatch(r'[0-9a-f]{64}', row['endpoint_sha256']) and row['endpoint_sha256'] != '0' * 64
                and isinstance(row.get('operator'), str) and re.fullmatch(r'[a-z0-9][a-z0-9._:/-]{0,127}', row['operator']),
                'DELIVERED_EVM_OWNER_SOURCE')
        owner_digests.add(row['endpoint_sha256'])
        owner_operators.add(known_rpc_operator(row['operator'].rstrip('.')))
    operators = set()
    for url in witness_urls:
        digest = sha(url.encode())
        host, _, loopback = endpoint(url, digest)
        require(urlsplit(url).scheme == 'https' and not loopback and digest not in owner_digests,
                'DELIVERED_EVM_WITNESS_ENDPOINT')
        operators.add(known_rpc_operator(host))
    require(len(operators) == 2 and operators.isdisjoint(owner_operators), 'DELIVERED_EVM_WITNESS_OPERATORS')
    return [provider_id(url) for url in witness_urls]


def registered_pools(case, pools, pool_ids):
    registered = {case.static_pool['id'], case.new_pool}
    require(isinstance(pool_ids, (tuple, list)) and 1 <= len(pool_ids) <= len(registered)
            and all(isinstance(pool_id, str) and pool_id in registered for pool_id in pool_ids)
            and len(set(pool_ids)) == len(pool_ids) and list(pool_ids) == sorted(pool_ids),
            'DELIVERED_EVM_APPROVED_POOL_IDS')
    require(isinstance(pools, list) and pools, 'DELIVERED_EVM_POOL_SCOPE')
    indexed = {}
    for pool in pools:
        require(isinstance(pool, dict) and isinstance(pool.get('pool_id'), str)
                and pool['pool_id'] not in indexed and pool.get('chain_key') == case.chain,
                'DELIVERED_EVM_POOL_SCOPE')
        indexed[pool['pool_id']] = pool
    require(set(pool_ids) <= indexed.keys(), 'DELIVERED_EVM_POOL_MISSING')
    selected = [indexed[pool_id] for pool_id in pool_ids]
    for pool in selected:
        require(isinstance(pool.get('protocol'), str) and isinstance(pool.get('adapter_version'), str)
                and pool['adapter_version'], 'DELIVERED_EVM_POOL_IDENTITY')
        trusted_pool_config(case, pool)
    return selected


def witness_scope(case_name, case, reference, block, evidence):
    require(isinstance(evidence, dict), 'DELIVERED_EVM_WITNESS_SHAPE')
    if case_name in (ACTIVE_SLIPSTREAM, LEGACY_SLIPSTREAM) and set(evidence) == {'block', 'sources'}:
        require(canonical(evidence['block']) == canonical(block), 'DELIVERED_EVM_WITNESS_REFERENCE')
        return [case.new_pool], case_name == ACTIVE_SLIPSTREAM

    scope = evidence.get('scope')
    require(scope in (SCOPE, FIXED_SCOPE) and set(evidence) == (FIELDS | {'pool_ids'} if scope == SCOPE else FIELDS)
            and type(evidence['version']) is int and evidence['version'] == 1 and evidence['case'] == case_name,
            'DELIVERED_EVM_WITNESS_SHAPE')
    if scope == SCOPE:
        require(canonical(evidence['reference']) == canonical(reference), 'DELIVERED_EVM_WITNESS_REFERENCE')
        return evidence['pool_ids'], False
    retained = checked_block(evidence['reference'], case)
    require(canonical(retained) == canonical(block) and len(case.quote_successors) >= 2
            and block['number_or_slot'] == case.quote_height + len(case.quote_successors)
            and block['hash'] == case.quote_successors[-1], 'DELIVERED_EVM_WITNESS_REFERENCE')
    return sorted((case.static_pool['id'], case.new_pool)), False


def replay_witness(url, source, case, reference, selected, allow_multicall):
    if allow_multicall and 'oracle_multicall' in source:
        from slipstream_history_witness import verify_active_witness_source

        witness = verify_active_witness_source(url, source, reference['block'], case)
        state = read_endpoint(case, reference, selected, witness)
        witness.require_consumed()
        return state
    require(set(source) == {'source_id', 'records'} and isinstance(source['records'], list),
            'DELIVERED_EVM_WITNESS_RECORDS')
    witness = WitnessRPC(url, witness_call_limit(case), source['records'])
    return read_endpoint(case, reference, selected, witness)


def verify_delivered_evm_state(case_name, reference, pools, evidence, witness_urls, owner_source_ids):
    """Verify exact retained replies. An empty owner set requires a separately reverified fixed witness."""
    case = case_for(case_name)
    block = checked_block(reference, case)
    pool_ids, allow_multicall = witness_scope(case_name, case, reference, block, evidence)
    retained = evidence.get('scope') == FIXED_SCOPE or (
        case_name in (ACTIVE_SLIPSTREAM, LEGACY_SLIPSTREAM) and set(evidence) == {'block', 'sources'})
    ids = independent_endpoints(witness_urls, owner_source_ids, retained_owner_sources_verified=retained)
    selected = registered_pools(case, pools, pool_ids)
    sources = evidence['sources']
    require(isinstance(sources, list) and len(sources) == 2 and all(isinstance(source, dict) for source in sources)
            and [source.get('source_id') for source in sources] == ids, 'DELIVERED_EVM_WITNESS_SOURCE_BINDING')
    try:
        states = [replay_witness(url, source, case, reference, selected, allow_multicall)
                  for url, source in zip(witness_urls, sources, strict=True)]
    except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.TimeoutExpired) as error:
        code = ('DELIVERED_EVM_STATE_MISMATCH' if re.fullmatch(r'PARSER_POOL_WITNESS_STATE 0x[0-9a-f]{40}', str(error))
                else 'DELIVERED_EVM_WITNESS_REPLAY')
        raise ValueError(code) from error
    require(states[0] == states[1], 'DELIVERED_EVM_WITNESS_DISAGREEMENT')
    return [dict(pool_id=pool['pool_id'], protocol=pool['protocol'], adapter_version=pool['adapter_version'],
                 fields=sorted(values), state_sha256=sha(canonical(values).encode()))
            for pool, values in zip(selected, states[0], strict=True)]


def capture_delivered_evm_state(case_name, reference, pools, pool_ids, witness_urls, owner_source_ids):
    """Capture original replies over HTTPS. Release approval is supplied separately."""
    case = case_for(case_name)
    checked_block(reference, case)
    ids = independent_endpoints(witness_urls, owner_source_ids)
    selected = registered_pools(case, pools, pool_ids)
    witnesses = [WitnessRPC(url, witness_call_limit(case)) for url in witness_urls]
    states = [read_endpoint(case, reference, selected, witness) for witness in witnesses]
    require(states[0] == states[1], 'DELIVERED_EVM_WITNESS_DISAGREEMENT')
    return dict(version=1, scope=SCOPE, case=case_name, reference=reference, pool_ids=list(pool_ids),
                sources=[dict(source_id=id_, records=witness.records)
                         for id_, witness in zip(ids, witnesses, strict=True)])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--case', required=True)
    parser.add_argument('--pool-id', required=True, action='append')
    for kind in ('snapshot', 'witness-urls', 'owner-sources'):
        parser.add_argument(f'--{kind}', type=Path, required=True)
        parser.add_argument(f'--{kind}-sha256', required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    try:
        snapshot = pinned_json(args.snapshot, args.snapshot_sha256, MAX_SNAPSHOT_BYTES)
        urls = pinned_json(args.witness_urls, args.witness_urls_sha256, 32 << 10)
        owners = pinned_json(args.owner_sources, args.owner_sources_sha256, 32 << 10)
        require(not args.output.exists(), 'DELIVERED_EVM_OUTPUT_EXISTS')
        evidence = capture_delivered_evm_state(args.case, snapshot['reference'], snapshot['pools'],
                                              sorted(args.pool_id), urls, owners)
        raw = canonical(evidence).encode() + b'\n'
        require(len(raw) <= MAX_WITNESS_BUNDLE_BYTES, 'DELIVERED_EVM_WITNESS_BYTES')
        with os.fdopen(os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'wb') as output:
            output.write(raw)
    except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.TimeoutExpired):
        parser.exit(1, 'DELIVERED_EVM_WITNESS_CAPTURE_FAILED\n')
    print(canonical(dict(evidence_sha256=sha(raw), pool_ids=evidence['pool_ids'])))


if __name__ == '__main__':
    main()
