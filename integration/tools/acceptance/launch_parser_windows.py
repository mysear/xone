#!/usr/bin/env python3
"""Reverify retained launch Parser windows and map their observed coverage."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from functools import partial
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
from threading import Event
import time

from configuration import PARSER_FAULT_BINARIES, ROOT, process_binary_key
from current_v2_evidence import pairs, provider_id, require, sha
from launch_quote_windows import run_case
from parser_build_manifest import read_build_manifest, verify_build_artifact
from r01_public_catalog_solana_bank import MAX_PARSER_CAPTURE_EVIDENCE_BYTES, canonical_json_digest
from r02_public_factory_process import CASES, V3_FACTORY_PARSER_DECODERS, archived_factory_sources, probe_archive_digests


TOOLS = Path(__file__).resolve().parent
TARGETS = ROOT / 'integration/config/chain-targets.json'
EVM_CASES = {
    **dict.fromkeys(V3_FACTORY_PARSER_DECODERS, ()),
    'avalanche-lfj-follow': ('--lfj-v21-state-proof',),
    'slipstream-swaps-follow': ('--slipstream-state-proof',),
}
SPECIALIZED_EVM_CASES = {'avalanche-lfj-follow', 'slipstream-swaps-follow'}
BASE_SLIPSTREAM_ACTIVE_CASE = 'slipstream-active-history-follow'
BASE_SLIPSTREAM_FIXED_CASE = 'slipstream-swaps-follow'
PARSER_BANK_SCOPE = 'PARSER_ONLY_CONSECUTIVE_FROZEN_BANKS_WITH_FINALIZED_RPC_RECEIPT_WITNESSES'
PARSER_HANDOFF_SCOPE = 'PARSER_ONLY_FROZEN_BANK_SCOPE_HANDOFF_WITH_FINALIZED_RPC_RECEIPT_WITNESSES'
MAX_SOLANA_SCOPE_BYTES = 5 << 20
BSC_PARLIA_SCOPE = 'OFFLINE_PARLIA_OWNER_FINALITY'
BSC_OWNER_SAMPLE = 'BSC_PARLIA_COMMITTED_OWNER_SAMPLE'
PARSER_FAULT_SCOPE = 'PARSER_STATE_READINESS_AND_FENCING'
PARSER_FAULT_CHECKS = {
    'normal-owner-persists-consecutive-blocks-and-receipt-facts',
    'durable-revocation-withdraws-the-affected-router-scopes-only',
    'same-disk-restart-preserves-revocation-and-recovers-current-head-with-history-gap',
    'old-process-resumes-fenced-while-only-the-new-owner-advances',
    'cold-router-recovers-the-exact-new-owner-reference',
    'fork-withdraws-both-router-scopes-and-replaces-orphaned-blocks',
}
PROFILES = {
    'Uniswap V2': {'uniswap-v2', 'uniswap-v2-complete'},
    'Uniswap V3': {'uniswap-v3'},
    'Aerodrome V2': {'aerodrome-v2-stable', 'aerodrome-v2-volatile'},
    'Slipstream': {'aerodrome-slipstream', 'aerodrome-slipstream-context'},
    'Pancake V2': {'pancake-v2'},
    'Pancake V3': {'pancake-v3'},
    'Raydium CPMM': {'raydium-cpmm', 'raydium-cpmm-creator', 'raydium-cpmm-legacy'},
    'Raydium CLMM': {
        'raydium-clmm-static', 'raydium-clmm-advanced', 'raydium-clmm-bitmap', 'raydium-clmm-custom-seed',
        'raydium-clmm-dynamic', 'raydium-clmm-limit-orders', 'raydium-clmm-rewards', 'raydium-clmm-token-fee',
    },
    'Orca': {
        'orca-whirlpools-static', 'orca-whirlpools-rewards', 'orca-whirlpools-adaptive',
        'orca-whirlpools-adaptive-dynamic', 'orca-whirlpools-adaptive-rewards', 'orca-whirlpools-adaptive-token2022',
    },
    'Velodrome variants': {'velodrome-v2-stable', 'velodrome-v2-volatile'},
    'LFJ Liquidity Book': {'lfj-lb-v21'},
}
LAUNCH_CHAINS = {'evm:1', 'evm:10', 'evm:56', 'evm:137', 'evm:8453', 'evm:42161', 'evm:43114', 'solana:mainnet-beta'}
POOL_IDENTITY_FIELDS = {'factory', 'token0', 'token1', 'runtime_sha256'}
V3_CORE_FIELDS = {'sqrt_price_x96', 'tick', 'liquidity', 'tick_spacing'}
V3_TICK_FIELDS = V3_CORE_FIELDS | {'fee_numerator', 'tick_words', 'ticks'}
OP_STACK_FIELDS = {'reserve0', 'reserve1', 'fee_numerator', 'rate0', 'rate1',
                   'factory_runtime_sha256', 'implementation_runtime_sha256'}
EVM_WITNESS_FIELDS = {
    'Uniswap V2': {'reserve0', 'reserve1'},
    'Uniswap V3': V3_TICK_FIELDS,
    'Aerodrome V2': OP_STACK_FIELDS,
    'Slipstream': V3_CORE_FIELDS | {'observation_index', 'observation_cardinality', 'observation_cardinality_next', 'unlocked',
                                   'observations', 'ticks', 'tick_words', 'swap_fee_module', 'unstaked_fee_module',
                                   'origins', 'view_swap_fee', 'view_unstaked_fee', 'raw_balance0', 'raw_balance1'},
    'Pancake V2': {'reserve0', 'reserve1'},
    'Pancake V3': V3_TICK_FIELDS | {'fee_protocol'},
    'Velodrome variants': OP_STACK_FIELDS,
    'LFJ Liquidity Book': {'active_id', 'bin_step', 'raw_reserve0', 'raw_reserve1', 'protocol_fees0', 'protocol_fees1',
                          'implementation_runtime_sha256', 'parameters', 'static_fee_parameters', 'variable_fee_parameters',
                          'bins', 'bin_boundaries', 'oracle_samples'},
}


def read_object(path, limit):
    require(not path.is_symlink() and path.is_file() and path.stat().st_size <= limit, f'PARSER_WINDOW_FILE {path.name}')
    with path.open('rb') as source:
        data = source.read(limit + 1)
    require(len(data) <= limit, f'PARSER_WINDOW_BYTES {path.name}')
    value = json.loads(data, object_pairs_hook=pairs)
    require(isinstance(value, dict), f'PARSER_WINDOW_OBJECT {path.name}')
    return value, sha(data)


def hex_digest(value):
    return isinstance(value, str) and re.fullmatch('[0-9a-f]{64}', value) is not None


def file_sha256(path):
    with path.open('rb') as source:
        return hashlib.file_digest(source, 'sha256').hexdigest()


def bounded_file_sha256(path, limit):
    require(not path.is_symlink() and path.is_file() and 0 < path.stat().st_size <= limit,
            f'PARSER_WINDOW_FILE {path.name}')
    with path.open('rb') as source:
        digest = hashlib.sha256()
        remaining = limit
        for chunk in iter(lambda: source.read(1 << 20), b''):
            remaining -= len(chunk)
            require(remaining >= 0, f'PARSER_WINDOW_BYTES {path.name}')
            digest.update(chunk)
    return digest.hexdigest()


def evm_block_hash(value):
    return isinstance(value, str) and value.startswith('0x') and hex_digest(value[2:])


def evm_window(report, capture, name, target):
    case = CASES[name]
    require(case.genesis == target['genesis_hash'] and report['mode'] == 'parser-only'
            and report['replayed_rpc_evidence'] is True
            and report.get('case', name) == name, 'PARSER_WINDOW_EVM_REPLAY')
    require(report.get('probe_controls_sha256') == probe_archive_digests(capture), 'PARSER_WINDOW_EVM_PROBE_REPLAY')
    require(report.get('probe_refresh_schedule') == (capture.get('probe_refresh_schedule') or 'startup-only'),
            'PARSER_WINDOW_EVM_PROBE_SCHEDULE')
    require(archived_factory_sources(case, report.get('rpc_source_hosts_sha256'))
            == archived_factory_sources(case, capture.get('rpc_source_hosts_sha256')), 'PARSER_WINDOW_EVM_RPC_SOURCES')
    require(report['absent']['status'] == 404 and report['absent']['body']['error'] == 'POOL_NOT_IN_ADMITTED_CATALOG'
            and report['admission']['catalog']['anchor']['Hash'] == case.creation_hash, 'PARSER_WINDOW_EVM_ADMISSION')
    scope = report['scope']
    start = scope['snapshot_ref']['block']
    require(scope['ready'] is True and start['chain_key'] == case.chain
            and start['number_or_slot'] == case.creation_height and start['hash'] == case.creation_hash,
            'PARSER_WINDOW_EVM_SCOPE')
    successors = report['successors']
    require(len(successors) >= 2 and len(successors) == len(case.quote_successors), 'PARSER_WINDOW_EVM_SUCCESSORS')
    blocks = [item['reference']['block'] for item in successors]
    require([block['hash'] for block in blocks] == list(case.quote_successors)
            and blocks[0]['parent_hash'] == case.quote_hash
            and all(block['chain_key'] == case.chain and block['number_or_slot'] == case.quote_height + index
                    for index, block in enumerate(blocks, 1))
            and all(current['parent_hash'] == previous['hash'] for previous, current in zip(blocks, blocks[1:])),
            'PARSER_WINDOW_EVM_BLOCK_BINDING')
    pools = report['verified_pools']
    roles = {case.static_pool['id']: 'existing', case.new_pool: 'discovered'}
    discovered_protocols = {case.factory['version']}
    if case.factory['version'] == 'aerodrome-slipstream':
        discovered_protocols = PROFILES['Slipstream']
    existing_protocols = {case.static_pool['protocol']}
    if case.static_pool['protocol'] == 'uniswap-v2':
        existing_protocols = PROFILES['Uniswap V2']
    require(set(roles) == set(scope['pool_ids']) and len(pools) == len(roles)
            and {pool['pool_id']: pool['role'] for pool in pools} == roles
            and all(pool['protocol'] in (discovered_protocols if pool['role'] == 'discovered'
                                         else existing_protocols) for pool in pools),
            'PARSER_WINDOW_EVM_POOLS')
    restart = report.get('restart')
    require(type(capture['restart_owner']) is bool and (restart is not None) == capture['restart_owner'],
            'PARSER_WINDOW_EVM_RESTART')
    if restart is not None:
        restored = restart['baseline']['reference']
        require(restored == restart['scope']['snapshot_ref'] and restart['scope']['ready'] is True
                and set(restart['scope']['pool_ids']) == set(roles) and restored['block']['hash'] == case.quote_hash
                and restored['online_generation'] > scope['snapshot_ref']['online_generation'],
                'PARSER_WINDOW_EVM_RESTART_SCOPE')
    return {
        'chain_key': case.chain, 'pools': pools,
        'case': name,
        'first': start, 'last': blocks[-1], 'successor_blocks': len(blocks),
        'restart_replayed': restart is not None,
        'discovered_pool_swap_facts': report.get('discovered_pool_swap_facts'),
        'authority': 'RETAINED_NUMBERED_EVM_RPC',
    }


def run_evm(path, name, target, binary, pool_witness, directory, timeout, *,
            stop_event=None, capture_digest=None, pool_witness_digest=None):
    case = CASES[name]
    path = path.resolve(strict=True)
    capture, manifest_digest = read_object(path / 'capture.json', 64 << 10)
    require(capture_digest is None or manifest_digest == capture_digest, 'PARSER_WINDOW_CAPTURE_DIGEST')
    require(capture.get('case') == name or name in SPECIALIZED_EVM_CASES and 'case' not in capture,
            'PARSER_WINDOW_EVM_CASE')
    require(capture['creation_hash'] == case.creation_hash and capture['target_hash'] == case.quote_hash
            and capture['successor_hashes'] == list(case.quote_successors)
            and len(capture['rpc_sha256']) >= len(case.sources) and all(map(hex_digest, capture['rpc_sha256'])),
            'PARSER_WINDOW_EVM_MANIFEST')
    command = [
        sys.executable, '-B', str(TOOLS / 'r02_public_factory_process.py'), '--case', name,
        '--parser-acceptance-bin', str(binary), '--parser-only', '--replay-directory', str(path),
        '--expected-capture-sha256', manifest_digest,
        '--capture-directory', str(directory / 'replay'), *EVM_CASES[name],
    ]
    outcome = run_case(command, directory / 'verify.log', timeout, stop_event=stop_event)
    outcome['capture_manifest_sha256'] = manifest_digest
    if capture_digest is not None:
        outcome['independent_capture_manifest_sha256'] = capture_digest
    if outcome['status'] == 'PASSED':
        require(read_object(path / 'capture.json', 64 << 10)[1] == manifest_digest, 'PARSER_WINDOW_INPUT_CHANGED')
        report, report_digest = read_object(directory / 'replay/report.json', 16 << 20)
        outcome.update(evm_window(report, capture, name, target), report_sha256=report_digest)
        if pool_witness is not None:
            witness_file, sources = pool_witness
            try:
                from parser_pool_witness import MAX_WITNESS_BUNDLE_BYTES, verify_parser_pool_witness

                witness, witness_digest = read_object(witness_file, MAX_WITNESS_BUNDLE_BYTES)
                require(pool_witness_digest is None or witness_digest == pool_witness_digest,
                        'PARSER_WINDOW_EVM_WITNESS_DIGEST')
                proof = verify_parser_pool_witness(name, report, witness, sources)
                require(proof['scope'] == 'EVM_PARSER_DUAL_SOURCE_STATE' and proof['chain_key'] == case.chain
                        and proof['reference'] == report['successors'][-1]['reference']
                        and proof['pools'] and len(set(proof['witness_source_ids'])) == 2,
                        'PARSER_WINDOW_EVM_WITNESS_RESULT')
                outcome['independent_pool_state'] = dict(proof, status='PASSED', evidence_sha256=witness_digest)
                if pool_witness_digest is not None:
                    outcome['independent_pool_state']['independent_evidence_sha256'] = pool_witness_digest
            except (OSError, ImportError, KeyError, ValueError, TypeError, IndexError, RuntimeError) as error:
                outcome['independent_pool_state'] = dict(status='INVALID_ARTIFACT', error=str(error))
    return outcome


def run_base_slipstream_active(path, sources_file, target, binary, directory, timeout, *, stop_event=None, capture_digest=None):
    from slipstream_history_window import ACTIVE, SCOPE, SLIPSTREAM_PROTOCOL, read_sources_file, validate_sources

    capture, manifest_digest = read_object(path / 'capture.json', 64 << 10)
    require(hex_digest(capture_digest) and capture_digest == manifest_digest, 'PARSER_WINDOW_CAPTURE_DIGEST')
    case = ACTIVE.case
    require(ACTIVE.name == BASE_SLIPSTREAM_ACTIVE_CASE and capture['case'] == ACTIVE.name and capture['scope'] == SCOPE
            and case.chain == target['chain_key'] and case.genesis == target['genesis_hash']
            and 'Slipstream' in target['planned_protocols'], 'PARSER_WINDOW_SLIPSTREAM_ACTIVE_CASE')
    require(capture['restart_owner'] is True and hex_digest(capture['witness_sha256']),
            'PARSER_WINDOW_SLIPSTREAM_ACTIVE_MANIFEST')
    sources = read_sources_file(sources_file)
    validate_sources(sources['rpc'], sources['history_rpc'], sources['proof_rpc'], sources['witness_rpc'])
    owner_source_ids = [provider_id(url) for url in (*sources['rpc'], *sources['history_rpc'], sources['proof_rpc'])]
    witness_source_ids = [provider_id(url) for url in sources['witness_rpc']]
    require(capture['source_ids'] == owner_source_ids and capture['witness_source_ids'] == witness_source_ids,
            'PARSER_WINDOW_SLIPSTREAM_ACTIVE_SOURCE_BINDING')

    replay = directory / 'replay'
    command = [sys.executable, '-B', str(TOOLS / 'slipstream_history_window.py'), '--case', ACTIVE.name,
               '--parser-acceptance-bin', str(binary), '--replay-directory', str(path),
               '--expected-capture-sha256', capture_digest, '--output', str(replay), '--sources-file', str(sources_file)]
    outcome = run_case(command, directory / 'verify.log', timeout, stop_event=stop_event)
    outcome.update(capture_manifest_sha256=manifest_digest, independent_capture_manifest_sha256=capture_digest)
    if outcome['status'] != 'PASSED':
        return outcome

    require(read_object(path / 'capture.json', 64 << 10)[1] == manifest_digest, 'PARSER_WINDOW_INPUT_CHANGED')
    report, report_digest = read_object(replay / 'report.json', 16 << 20)
    require(report['case'] == ACTIVE.name and report['scope_type'] == SCOPE and report['replayed_rpc_evidence'] is True
            and report['probe_controls_sha256'] == probe_archive_digests(capture)
            and report['witness_sha256'] == capture['witness_sha256'], 'PARSER_WINDOW_SLIPSTREAM_ACTIVE_REPLAY')
    start = report['created']['reference']['block']
    restored = report['restart']['reference']['block']
    successors = report['successors']
    blocks = [start, *(row['reference']['block'] for row in successors)]
    require(start == restored and all(block['chain_key'] == case.chain for block in blocks)
            and [block['hash'] for block in blocks] == list(ACTIVE.current_hashes)
            and report['old_creation_block']['hash'] == case.creation_hash
            and report['protocol_activity_verified'] is True
            and report['discovered_pool_swap_facts'] == len(case.expected_slipstream_swaps),
            'PARSER_WINDOW_SLIPSTREAM_ACTIVE_WINDOW')
    witness, = report['independent_pool_state']
    pool, = [row for row in successors[-1]['pools'] if row['pool_id'] == case.new_pool]
    require(witness['pool_id'] == case.new_pool and pool['protocol'] == SLIPSTREAM_PROTOCOL,
            'PARSER_WINDOW_SLIPSTREAM_ACTIVE_POOL')
    required_fields = POOL_IDENTITY_FIELDS | EVM_WITNESS_FIELDS['Slipstream']
    require(required_fields <= set(witness['fields']), 'PARSER_WINDOW_SLIPSTREAM_ACTIVE_STATE_FIELDS')
    pool_identity = dict(pool_id=case.new_pool, protocol=pool['protocol'], role='discovered')
    outcome.update(chain_key=case.chain, case=ACTIVE.name, authority='RETAINED_EVM_HISTORICAL_ADMISSION',
                   pools=[pool_identity], first=start, last=blocks[-1], successor_blocks=len(successors),
                   restart_replayed=True, discovered_pool_swap_facts=report['discovered_pool_swap_facts'],
                   report_sha256=report_digest,
                   independent_pool_state=dict(status='PASSED', reference=successors[-1]['reference'],
                                               pools=[dict(pool_identity, fields=witness['fields'])],
                                               witness_source_ids=witness_source_ids, owner_endpoint_hosts_checked=True,
                                               evidence_sha256=report['witness_sha256'],
                                               independent_evidence_sha256=capture['witness_sha256']))
    return outcome


def run_bsc_parlia(unit_path, bundle_path, trust_root, commit_id, binary, target, directory, timeout):
    # The root and canonical Unit commit arrive independently of both files.
    unit_path, bundle_path = unit_path.absolute(), bundle_path.absolute()
    unit, unit_digest = read_object(unit_path, 128 << 20)
    bundle_digest = bounded_file_sha256(bundle_path, 64 << 20)
    reference = unit['snapshot']['reference']
    block = reference['block']
    source = json.loads(unit['snapshot']['source'], object_pairs_hook=pairs)
    require(unit['kind'] in {'BLOCK_COMMIT', 'ONLINE_BASELINE_COMMIT'}
            and block['chain_key'] == target['chain_key'] == 'evm:56' and reference['owner_service'] == target['owner']
            and type(block['number_or_slot']) is int and block['number_or_slot'] > 0
            and evm_block_hash(block['hash']) and evm_block_hash(block['parent_hash'])
            and type(source['version']) is int and source['version'] == 1
            and source['kind'] == 'parlia-owner-evidence-v1' and source['trust_root'] == trust_root
            and source['evidence_sha256'] == bundle_digest and hex_digest(source['archive_id']),
            'PARSER_WINDOW_BSC_PARLIA_OWNER_BINDING')
    report_file = directory / 'parlia-audit.json'
    command = [str(binary), '--verify-parlia-owner', str(unit_path), '--parlia-evidence', str(bundle_path),
               '--parlia-anchor', trust_root, '--expected-commit-id', commit_id]
    outcome = run_case(command, report_file, timeout)
    outcome.update(evidence_scope=BSC_PARLIA_SCOPE, trust_root=trust_root, expected_commit_id=commit_id,
                   owner_unit_sha256=unit_digest, evidence_sha256=bundle_digest, live_mainnet_observed=False)
    if outcome['status'] == 'PASSED':
        require(bounded_file_sha256(unit_path, 128 << 20) == unit_digest
                and bounded_file_sha256(bundle_path, 64 << 20) == bundle_digest,
                'PARSER_WINDOW_INPUT_CHANGED')
        audit, audit_digest = read_object(report_file, 64 << 10)
        require(audit['scope'] == BSC_PARLIA_SCOPE and audit['commit_id'] == commit_id
                and audit['reference'] == reference and audit['trust_root'] == trust_root
                and audit['evidence_sha256'] == bundle_digest and audit['archive_id'] == source['archive_id']
                and type(audit['verified_windows']) is int and 1 <= audit['verified_windows'] <= 16
                and audit['finality']['finalized']['height'] >= block['number_or_slot']
                and audit['finality']['verified_votes'] > 0, 'PARSER_WINDOW_BSC_PARLIA_AUDIT')
        outcome.update(reference=reference, archive_id=audit['archive_id'], verified_windows=audit['verified_windows'],
                       report_sha256=audit_digest, authority='REVERIFIED_PARLIA_OWNER_SIGNATURES')
    return outcome


def run_bsc_owner_sample(path, trust_root, commit_id, binary, target, directory, timeout, *, capture_digest=None):
    path = path.resolve(strict=True)
    manifest_path = path / 'owner-capture.json'
    manifest, manifest_digest = read_object(manifest_path, 128 << 10)
    require(capture_digest is None or capture_digest == manifest_digest, 'PARSER_WINDOW_CAPTURE_DIGEST')
    files = manifest['files_sha256']
    reference = manifest['reference']
    require(manifest['scope'] == BSC_OWNER_SAMPLE and manifest['trust_root'] == trust_root
            and manifest['commit_id'] == commit_id and reference['block']['chain_key'] == target['chain_key'] == 'evm:56'
            and reference['owner_service'] == target['owner']
            and set(files) == {'owner-unit.json', 'owner-receipt.json', 'parlia-evidence.json'}
            and all(map(hex_digest, files.values())), 'PARSER_WINDOW_BSC_OWNER_CAPTURE')
    report_path = directory / 'parlia-owner-audit.json'
    command = [sys.executable, '-B', str(TOOLS / 'r02_bsc_parlia_gap.py'), '--replay-owner-directory', str(path),
               '--source-evidence-bin', str(binary), '--trust-anchor', trust_root, '--expected-commit-id', commit_id]
    outcome = run_case(command, report_path, timeout)
    outcome.update(evidence_scope=BSC_OWNER_SAMPLE, capture_manifest_sha256=manifest_digest, trust_root=trust_root,
                   expected_commit_id=commit_id, live_mainnet_observed=False)
    if capture_digest is not None:
        outcome['independent_capture_manifest_sha256'] = capture_digest
    if outcome['status'] == 'PASSED':
        require(read_object(manifest_path, 128 << 10)[1] == manifest_digest, 'PARSER_WINDOW_INPUT_CHANGED')
        report, report_digest = read_object(report_path, 128 << 10)
        require(report['scope'] == BSC_PARLIA_SCOPE and report['reference'] == reference
                and report['trust_root'] == trust_root and report['commit_id'] == commit_id
                and report['evidence_sha256'] == files['parlia-evidence.json'] and hex_digest(report['archive_id'])
                and type(report['verified_windows']) is int and 1 <= report['verified_windows'] <= 16
                and report['finality']['finalized']['height'] >= reference['block']['number_or_slot']
                and report['finality']['verified_votes'] > 0,
                'PARSER_WINDOW_BSC_OWNER_CAPTURE_AUDIT')
        outcome.update(owner_receipt_verified=True, reference=reference, verified_windows=report['verified_windows'],
                       owner_receipt_sha256=files['owner-receipt.json'], report_sha256=report_digest,
                       authority='REPLAYED_COMMITTED_OWNER_RECEIPT_AND_PARLIA_SIGNATURES')
    return outcome


def fault_report_summary(report, digest):
    from parser_stage1_replay import local_router_consumption

    require(report['profile'] == 'synthetic-parser-faults-kafka' and report['scope'] == PARSER_FAULT_SCOPE
            and report['passed'] is True and report['production_ready'] is False
            and report['local_controlled_sources'] is True and report['independent_physical_failure_domains_verified'] is False
            and report['unaffected_scope_source'] == 'fixture-parser-rust'
            and report['outage_restart'] in {'alive_unready', 'rejected_startup'}
            and type(report['takeover_ms']) is int and report['takeover_ms'] > 0
            and type(report['measured_at_unix_ms']) is int and report['measured_at_unix_ms'] > 0
            and hex_digest(report['tool_sha256'])
            and len(report['checks']) == len(PARSER_FAULT_CHECKS) and set(report['checks']) == PARSER_FAULT_CHECKS,
            'PARSER_WINDOW_FAULT_REPORT')
    before, revoked, recovered, takeover, final = (report[name] for name in (
        'before_failure', 'revocation', 'same_disk_recovery', 'standby_takeover', 'final_reference',
    ))
    blocks = [ref['block'] for ref in (before, revoked, recovered, takeover, final)]
    require(all(block['chain_key'] == 'evm:31337' and evm_block_hash(block['hash'])
                and evm_block_hash(block['parent_hash']) for block in blocks)
            and [block['number_or_slot'] for block in blocks] == [102, 102, 106, 106, 108]
            and all(ref['owner_service'] == 'chain-parser-go' and type(ref['journal_seq']) is int
                    and type(ref['writer_epoch']) is int and type(ref['online_generation']) is int
                    and type(ref['canonical_epoch']) is int for ref in (before, revoked, recovered, takeover, final)),
            'PARSER_WINDOW_FAULT_REFERENCES')
    record = report['persisted_revocation_record']
    following = report['post_takeover_records']
    rollback = report['rollback_records']
    require(record['kind'] == 'ONLINE_SCOPE_REVOKED' and record['reference'] == revoked
            and revoked == dict(before, journal_seq=before['journal_seq'] + 1)
            and recovered['journal_seq'] == revoked['journal_seq'] + 1
            and before['canonical_epoch'] == recovered['canonical_epoch'] == takeover['canonical_epoch']
            and recovered['writer_epoch'] > before['writer_epoch'] and takeover['writer_epoch'] > recovered['writer_epoch']
            and recovered['online_generation'] > before['online_generation']
            and takeover['online_generation'] > recovered['online_generation'] and takeover['block'] == recovered['block']
            and takeover['journal_seq'] > recovered['journal_seq']
            and [row['kind'] for row in following] == ['BLOCK_COMMIT', 'BLOCK_COMMIT']
            and [row['reference']['journal_seq'] for row in following] == [takeover['journal_seq'] + n for n in (1, 2)]
            and [row['kind'] for row in rollback] == ['ONLINE_SCOPE_REVOKED', 'REORG_BEGIN', 'REORG_COMMIT']
            and [row['reference']['journal_seq'] for row in rollback] == [takeover['journal_seq'] + n for n in (3, 4, 5)]
            and rollback[-1]['reference'] == final and final['canonical_epoch'] == takeover['canonical_epoch'] + 1
            and final['writer_epoch'] == takeover['writer_epoch'] and final['online_generation'] == takeover['online_generation'],
            'PARSER_WINDOW_FAULT_FENCES')
    router = local_router_consumption(report.get('router_consumption'), {
        'before_fault': before, 'same_disk_recovery': recovered, 'promoted': takeover, 'old_resumed': takeover,
        'new_owner_advanced': following[-1]['reference'], 'cold_router_restart': following[-1]['reference'],
        'fork_replacement': final,
    })
    return dict(evidence_scope=PARSER_FAULT_SCOPE, report_sha256=digest, tool_sha256=report['tool_sha256'],
                measured_at_unix_ms=report['measured_at_unix_ms'], takeover_ms=report['takeover_ms'], local_controlled_sources=True,
                independent_physical_failure_domains_verified=False, final_reference=final, router_consumption=router)


def retain_fault_report(path, _directory, _timeout):
    report, digest = read_object(path, 16 << 20)
    checks = report.get('checks')
    require(report.get('scope') == PARSER_FAULT_SCOPE and report.get('profile') == 'synthetic-parser-faults-kafka'
            and type(report.get('passed')) is bool and hex_digest(report.get('tool_sha256'))
            and isinstance(checks, list) and all(isinstance(check, str) for check in checks)
            and len(checks) == len(set(checks)) and set(checks) <= PARSER_FAULT_CHECKS,
            'PARSER_WINDOW_RETAINED_FAULT_REPORT')
    return dict(status='RETAINED_REPORT_UNREVERIFIED', execution='NOT_RUN', evidence_scope=PARSER_FAULT_SCOPE,
                report_sha256=digest, tool_sha256=report['tool_sha256'], reported_passed=report['passed'],
                reported_checks=checks, required_checks_not_reported=sorted(PARSER_FAULT_CHECKS.difference(checks)))


def run_fault_command(command, log_path, timeout):
    with log_path.open('xb') as log:
        child = subprocess.Popen(command, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            return_code = child.wait(timeout=timeout)
        except (subprocess.TimeoutExpired, KeyboardInterrupt) as error:
            # Let the script's finally blocks resume and stop a paused owner,
            # then kill any residual process group if cleanup itself gets stuck.
            child.send_signal(signal.SIGINT)
            try:
                child.wait(timeout=20)
            except subprocess.TimeoutExpired:
                pass
            finally:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
            if isinstance(error, KeyboardInterrupt):
                raise
            return {'status': 'TIMED_OUT'}
    return {'status': 'PASSED' if return_code == 0 else 'FAILED', 'return_code': return_code}


def run_local_faults(directory, timeout, *, fault_binaries=None, expected_binaries=None):
    script = TOOLS / 'reorg_smoke.py'
    script_digest = file_sha256(script)
    report_file = directory / 'fault-report.json'
    command = [sys.executable, '-B', str(script), '--parser-only', '--transport', 'kafka',
               '--parser-router-consumption', '--output', str(report_file)]
    if fault_binaries is not None:
        for role, binary in fault_binaries.items():
            command.extend(['--fault-binary', role, str(binary)])
    paths = set(PARSER_FAULT_BINARIES.values()) if fault_binaries is None else {
        process_binary_key(path) for path in fault_binaries.values()
    }
    started_ms = time.time_ns() // 1_000_000
    outcome = run_fault_command(command, directory / 'verify.log', timeout)
    outcome.update(evidence_scope=PARSER_FAULT_SCOPE, execution='LIVE_LOCAL_CONTROLLED', live_mainnet_observed=False)
    if outcome['status'] == 'PASSED':
        report, report_digest = read_object(report_file, 16 << 20)
        require(report['tool_sha256'] == script_digest == file_sha256(script)
                and started_ms <= report['measured_at_unix_ms'] <= time.time_ns() // 1_000_000,
                'PARSER_WINDOW_FAULT_FRESH_RUN')
        binaries = report['process_binaries_sha256']
        require(set(binaries) == paths
                and all(hex_digest(digest) and file_sha256(ROOT / path) == digest for path, digest in binaries.items()),
            'PARSER_WINDOW_FAULT_PROCESS_BINARIES')
        require(expected_binaries is None or binaries == expected_binaries, 'PARSER_WINDOW_FAULT_CANDIDATE_BINARIES')
        outcome.update(fault_report_summary(report, report_digest))
        outcome['process_binaries_sha256'] = binaries
    return outcome


def solana_window(report, capture, target, witness_mode, expected_scope, expected_handoff):
    chain = target['chain_key']
    observations = capture['published_banks']
    verification = report['verification']
    scope = PARSER_BANK_SCOPE if expected_handoff is None else PARSER_HANDOFF_SCOPE
    require(len(observations) == 2 and report['capture'] == capture
            and verification['scope'] == scope and verification['rpc_witness_mode'] == witness_mode
            and (verification['parent_account_state_verified'] is True if expected_handoff is None
                 else verification['scope_handoff_verified'] is True
                 and verification['journal_publications_verified'] is True), 'PARSER_WINDOW_SOLANA_REPLAY')
    predecessor = report['consecutive_predecessor']
    witness_digests = capture.get('rpc_witness_response_sha256')
    if not isinstance(witness_digests, dict) or set(witness_digests) != {'predecessor', 'terminal'}:
        witness_digests = {}
    proofs, blocks, pool_sets, scope_hashes = [], [], [], []
    for label, bank, result, pin, observation in zip(
        ('before', 'after'), ('predecessor', 'terminal'), (predecessor, report),
        (capture['predecessor'], capture), observations, strict=True,
    ):
        proof = result['verification']
        audit = result['owner_replay']
        evidence = audit['bank_evidence']
        selected = evidence['selected']
        block = selected['block']
        reference = observation['snapshot_ref']
        require(proof['verified'] is True and proof['evidence_only'] is True
                and proof['offline_archive_verified'] is True and proof['transaction_metadata_verified'] is True
                and proof['rpc_witness_mode'] == witness_mode
                and proof['archive_checksum'] == pin['archive_checksum'] == audit['checksum']
                and proof['bank_evidence_sha256'] == audit['bank_evidence_sha256']
                and hex_digest(proof['ordered_receipt_details_sha256'])
                and proof['ordered_receipt_details_sha256'] == selected['native_transactions']['ordered_receipt_details_sha256']
                and evidence['genesis_hash'] == target['genesis_hash']
                and block == reference['block'] and block['chain_key'] == pin['chain'] == chain
                and block['hash'] == pin['blockhash'] == proof['blockhash']
                and block['number_or_slot'] == pin['slot'] == proof['slot'] and proof['chain'] == chain
                and reference['scope_hash'] == selected['scope_hash'] == proof['scope_hash']
                and selected['adapter_set_hash'] == reference['adapter_set_hash'], 'PARSER_WINDOW_SOLANA_BANK_BINDING')
        pools = selected['pools']
        pool_ids = {pool['pool_id'] for pool in pools}
        require(len(pools) == proof['pools'] == len(pool_ids) and proof['pool_ids'] == sorted(pool_ids)
                and reference['scope_hash'] == canonical_json_digest(sorted(pool_ids))
                and (expected_scope is None and expected_handoff is None or proof['exact_scope_set'] is True),
                'PARSER_WINDOW_SOLANA_POOL_SCOPE')
        if expected_handoff is not None:
            require(proof['pool_ids'] == expected_handoff[label], 'PARSER_WINDOW_SOLANA_HANDOFF_SCOPE')
        elif expected_scope is not None:
            require(proof['pool_ids'] == expected_scope, 'PARSER_WINDOW_SOLANA_EXPECTED_SCOPE')
        pool_sets.append({(pool['pool_id'], pool['protocol']) for pool in pools})
        blocks.append(block)
        scope_hashes.append(reference['scope_hash'])
        response_digests = witness_digests.get(bank)
        responses_bound = (witness_mode == 'retained' and proof.get('retained_rpc_responses_bound') is True
                           and isinstance(response_digests, dict) and set(response_digests) == {'genesis', 'block'}
                           and all(hex_digest(value) for value in response_digests.values()))
        proofs.append(dict(archive_checksum=proof['archive_checksum'], bank_evidence_sha256=proof['bank_evidence_sha256'],
                           retained_rpc_responses_bound=responses_bound))
        if 'selected_source' in pin:
            from parser_stage1_solana_sources import archived_source_lineage

            lineage = archived_source_lineage(pin['selected_source'], observation.get('owner_source'), selected['pools'])
            if lineage is not None:
                proofs[-1]['source_lineage'] = lineage
                if 'bank_account_boundary' in proof:
                    lineage['bank_account_boundary'] = proof['bank_account_boundary']
    retained_responses_bound = all(bank['retained_rpc_responses_bound'] for bank in proofs)
    if expected_handoff is not None:
        require(pool_sets[0] != pool_sets[1] and pool_sets[0] and pool_sets[1], 'PARSER_WINDOW_SOLANA_HANDOFF_SCOPE')
        return dict(evidence_scope=scope, chain_key=chain, before=blocks[0], after=blocks[1], banks=proofs,
                    scope_handoff_verified=True, rpc_witness_mode=witness_mode, exact_scope_set=True,
                    retained_rpc_responses_bound=retained_responses_bound,
                    before_pool_ids=expected_handoff['before'], after_pool_ids=expected_handoff['after'],
                    before_scope_hash=scope_hashes[0], after_scope_hash=scope_hashes[1],
                    handoff_anchor_slot=verification['handoff_anchor_slot'],
                    handoff_anchor_blockhash=verification['handoff_anchor_blockhash'],
                    live_mainnet_observed=False)
    require(blocks[1]['parent_hash'] == blocks[0]['hash'] and pool_sets[0] == pool_sets[1] and pool_sets[0],
            'PARSER_WINDOW_SOLANA_CONTINUITY')
    return {
        'chain_key': chain, 'pools': [dict(pool_id=pool, protocol=protocol, role='published')
                                     for pool, protocol in sorted(pool_sets[0])],
        'first': blocks[0], 'last': blocks[1], 'successor_blocks': 1,
        'scope_hash': scope_hashes[0],
        'restart_replayed': False, 'banks': proofs,
        'authority': 'FROZEN_BANK_WAL_WITH_FINALIZED_RPC_RECEIPT_WITNESS',
        'rpc_witness_mode': witness_mode,
        'retained_rpc_responses_bound': retained_responses_bound,
        'parent_account_state_verified': True,
        'independent_scope_list_verified': expected_scope is not None,
    }


def stage_solana_approval(path, expected_digest, output):
    with path.open('rb') as source:
        data = source.read(MAX_SOLANA_SCOPE_BYTES + 1)
    require(0 < len(data) <= MAX_SOLANA_SCOPE_BYTES and sha(data) == expected_digest,
            'PARSER_WINDOW_SCOPE_INPUT_CHANGED')
    output.write_bytes(data)
    return data


def run_solana(path, target, binary, endpoint, expected_scope, expected_scope_digest, directory, timeout, *,
               scope_approval_pin=None, handoff_file=None, handoff_digest=None, handoff_approval_pin=None,
               capture_digest=None, retained_pair=None):
    path = path.resolve(strict=True)
    capture, manifest_digest = read_object(path / 'capture.json', 64 << 10)
    require(capture_digest is None or manifest_digest == capture_digest, 'PARSER_WINDOW_CAPTURE_DIGEST')
    require(type(capture['version']) is int and capture['version'] == 3 and capture['mode'] == 'parser-only'
            and capture['chain'] == target['chain_key'] and capture['witness_transaction_metadata'] is True
            and ('scope_handoff' in capture) == (handoff_file is not None),
            'PARSER_WINDOW_SOLANA_MANIFEST')
    mode = 'fresh' if endpoint else 'retained'
    witness_args = ['--witness-endpoint', endpoint] if endpoint else ['--offline-witness']
    expected_pool_ids = None
    if expected_scope is not None:
        from r01_public_catalog_solana_bank import parser_scope_pool_ids

        pinned_scope = directory / 'expected-scope-pools.json'
        data = stage_solana_approval(expected_scope, expected_scope_digest, pinned_scope)
        expected_pool_ids = parser_scope_pool_ids(json.loads(data))
        witness_args.extend(['--expected-scope-pools', str(pinned_scope)])
    expected_handoff = None
    if handoff_file is not None:
        from r01_public_catalog_solana_bank import read_expected_scope_handoff

        pinned_handoff = directory / 'expected-scope-handoff.json'
        stage_solana_approval(handoff_file, handoff_digest, pinned_handoff)
        expected_handoff = read_expected_scope_handoff(pinned_handoff)
        require(capture['scope_handoff'] == {label: canonical_json_digest(pools) for label, pools in expected_handoff.items()},
                'PARSER_WINDOW_SOLANA_HANDOFF_SCOPE')
        witness_args.extend(['--expected-scope-handoff', str(pinned_handoff)])
    command = [
        sys.executable, '-B', str(TOOLS / 'r01_public_catalog_solana_bank.py'), 'replay-native-capture',
        '--capture-directory', str(path), '--auditor', str(binary), '--output', str(directory / 'replay'),
        '--expected-capture-sha256', manifest_digest,
        *witness_args,
    ]
    outcome = run_case(command, directory / 'verify.log', timeout)
    outcome['capture_manifest_sha256'] = manifest_digest
    if capture_digest is not None:
        outcome['independent_capture_manifest_sha256'] = capture_digest
    if outcome['status'] == 'PASSED':
        require(read_object(path / 'capture.json', 64 << 10)[1] == manifest_digest, 'PARSER_WINDOW_INPUT_CHANGED')
        require(expected_scope is None or bounded_file_sha256(expected_scope, MAX_SOLANA_SCOPE_BYTES) == expected_scope_digest,
                'PARSER_WINDOW_SCOPE_INPUT_CHANGED')
        require(handoff_file is None or bounded_file_sha256(handoff_file, MAX_SOLANA_SCOPE_BYTES) == handoff_digest,
                'PARSER_WINDOW_SCOPE_INPUT_CHANGED')
        report, report_digest = read_object(directory / 'replay/evidence.json', MAX_PARSER_CAPTURE_EVIDENCE_BYTES)
        outcome.update(solana_window(report, capture, target, mode, expected_pool_ids, expected_handoff), report_sha256=report_digest)
        observation = report['verification']
        publication_pin = 'bank_pair_journal_sha256' if handoff_file is None else 'handoff_journal_sha256'
        outcome.update(journal_publications_verified=observation.get('journal_publications_verified') is True,
                       publication_observation=observation.get('publication_observation'),
                       journal_sha256=capture.get(publication_pin),
                       owner_journal_transport=observation.get('owner_journal_transport'),
                       owner_kafka_topic_sha256=observation.get('owner_kafka_topic_sha256'),
                       owner_transport_approval_sha256=observation.get('owner_transport_approval_sha256'),
                       owner_kafka_publications_verified=observation.get('owner_kafka_publications_verified') is True,
                       snapshot_refs=[row['snapshot_ref'] for row in capture['published_banks']])
        if 'owner_build' in capture:
            outcome['recorded_capture_owner_build'] = capture['owner_build']
        if 'deployed_owner' in capture:
            require(observation.get('deployed_owner_verified') is True, 'PARSER_WINDOW_DEPLOYED_OWNER')
            outcome['owner_kafka_topic_id'] = observation['owner_kafka_topic_id']
            outcome['deployed_owner_socket_bound'] = observation['deployed_owner_socket_bound']
        if expected_pool_ids is not None:
            outcome['expected_scope_sha256'] = expected_scope_digest
            if scope_approval_pin == expected_scope_digest:
                outcome['independent_scope_approval_sha256'] = scope_approval_pin
        if handoff_digest is not None:
            outcome['expected_handoff_sha256'] = handoff_digest
            if handoff_approval_pin == handoff_digest:
                outcome['independent_handoff_approval_sha256'] = handoff_approval_pin
        if retained_pair is not None:
            from parser_stage1_solana_retained_pair import verify_solana_retained_pair

            outcome['retained_kafka_pair'] = verify_solana_retained_pair(*retained_pair, outcome, binary, directory, timeout)
    return outcome


def run_solana_handoff(path, handoff_file, target, binary, endpoint, directory, timeout, *,
                       handoff_digest, handoff_approval_pin=None, capture_digest=None, retained_pair=None):
    return run_solana(path, target, binary, endpoint, None, None, directory, timeout,
                      handoff_file=handoff_file, handoff_digest=handoff_digest, handoff_approval_pin=handoff_approval_pin,
                      capture_digest=capture_digest, retained_pair=retained_pair)


def planned_matrix(targets, results):
    rows = []
    for target in targets.values():
        chain = target['chain_key']
        for protocol in target['planned_protocols']:
            evidence = []
            state_witnesses = []
            for result in results:
                if result['status'] != 'PASSED' or result['chain_key'] != chain:
                    continue
                matching = [pool for pool in result['pools'] if pool['protocol'] in PROFILES[protocol]]
                if matching:
                    evidence.append(dict(run=result['run'], pools=matching, restart_replayed=result['restart_replayed']))
                witness = result.get('independent_pool_state')
                if witness is not None and witness['status'] == 'PASSED':
                    witnessed = [pool for pool in witness['pools'] if pool['protocol'] in PROFILES[protocol]]
                    if witnessed:
                        state_witnesses.append(dict(run=result['run'], pools=witnessed, case=result['case'],
                                                    reference=witness['reference'], source_ids=witness['witness_source_ids'],
                                                    owner_endpoint_hosts_checked=witness.get('owner_endpoint_hosts_checked') is True,
                                                    restart_replayed=result['restart_replayed'],
                                                    evidence_sha256=witness['evidence_sha256']))
            row = dict(chain_key=chain, planned_protocol=protocol,
                       window_status='REPLAY_VERIFIED' if evidence else 'MISSING_WINDOW', evidence=evidence)
            if target['family'] == 'evm':
                row['independent_evm_state_witnesses'] = state_witnesses
            rows.append(row)
    return rows


def strict_solana_rpc_witness(window):
    mode = window.get('rpc_witness_mode')
    if mode == 'fresh':
        return True
    digest = window.get('independent_capture_manifest_sha256')
    return (mode == 'retained' and window.get('retained_rpc_responses_bound') is True
            and hex_digest(digest) and digest == window.get('capture_manifest_sha256'))


def strict_solana_approval(window, kind):
    observed = window.get(f'expected_{kind}_sha256')
    return hex_digest(observed) and observed == window.get(f'independent_{kind}_approval_sha256')


def stage1_evidence(matrix, outcomes, supplemental, *, required):
    runs = {result['run']: result for result in outcomes if result['status'] == 'PASSED'}
    passed_supplemental = [result for result in supplemental if result['status'] == 'PASSED']
    failed_runs = [result['run'] for result in outcomes if result['status'] != 'PASSED'
                   or result.get('independent_pool_state', {}).get('status', 'PASSED') != 'PASSED']
    failed_runs.extend(result['run'] for result in supplemental
                       if result['status'] not in {'PASSED', 'RETAINED_REPORT_UNREVERIFIED'})
    evm_rows = [row for row in matrix if row['chain_key'].startswith('evm:')]
    solana_rows = [row for row in matrix if row['chain_key'] == 'solana:mainnet-beta']
    missing_windows = [{key: row[key] for key in ('chain_key', 'planned_protocol')}
                       for row in matrix if row['window_status'] != 'REPLAY_VERIFIED']
    evm_states = []
    for row in evm_rows:
        protocol = row['planned_protocol']
        fields = POOL_IDENTITY_FIELDS | EVM_WITNESS_FIELDS[protocol]
        evidence_by_run = {entry['run']: entry for entry in row['evidence']}
        candidates = []
        for witness in row['independent_evm_state_witnesses']:
            run = runs[witness['run']]
            published = evidence_by_run.get(witness['run'], {}).get('pools', [])
            identities = {(pool['pool_id'], pool['protocol']) for pool in published}
            case_bound = (witness['case'] == run['case'] and witness['reference']['block'] == run['last']
                          and len(witness['source_ids']) == len(set(witness['source_ids'])) == 2
                          and all(re.fullmatch(r'rpc-[0-9a-f]{24}', source) for source in witness['source_ids'])
                          and hex_digest(witness['evidence_sha256']))
            for pool in witness['pools']:
                candidates.append(dict(run=witness['run'], case=witness['case'], pool_id=pool['pool_id'],
                                       same_case_pool_and_block=case_bound and (pool['pool_id'], pool['protocol']) in identities,
                                       owner_endpoint_hosts_checked=witness['owner_endpoint_hosts_checked'],
                                       missing_fields=sorted(fields.difference(pool['fields'])),
                                       restart_replayed=witness['restart_replayed']))
        evm_states.append(dict(chain_key=row['chain_key'], planned_protocol=protocol, required_fields=sorted(fields),
                               qualifying_runs=sorted({pool['run'] for pool in candidates if pool['same_case_pool_and_block']
                                                        and not pool['missing_fields'] and pool['restart_replayed'] is True
                                                        and pool['owner_endpoint_hosts_checked'] is True}),
                               witnessed_pools=candidates))
    solana_pairs = []
    solana_runs_by_scope = {}
    for row in solana_rows:
        qualified = [runs[item['run']] for item in row['evidence']
                     if runs[item['run']].get('parent_account_state_verified') is True
                     and runs[item['run']].get('independent_scope_list_verified') is True
                     and hex_digest(runs[item['run']].get('scope_hash'))
                     and strict_solana_approval(runs[item['run']], 'scope')
                     and strict_solana_rpc_witness(runs[item['run']])]
        for window in qualified:
            solana_runs_by_scope.setdefault(window['scope_hash'], set()).add(window['run'])
        solana_pairs.append(dict(planned_protocol=row['planned_protocol'], qualifying_runs=[
            dict(run=window['run'], rpc_witness_mode=window['rpc_witness_mode'],
                 expected_scope_sha256=window['expected_scope_sha256'], scope_hash=window['scope_hash'])
            for window in qualified]))
    bsc_captures = [row['run'] for row in passed_supplemental
                    if row.get('evidence_scope') == BSC_OWNER_SAMPLE and row.get('owner_receipt_verified') is True]
    handoff_candidates = [dict(run=row['run'], rpc_witness_mode=row['rpc_witness_mode'],
                               after_scope_hash=row['after_scope_hash'],
                               matching_pair_runs=sorted(solana_runs_by_scope.get(row['after_scope_hash'], set())))
                          for row in passed_supplemental
                          if row.get('evidence_scope') == PARSER_HANDOFF_SCOPE and row.get('scope_handoff_verified') is True
                          and row.get('exact_scope_set') is True and hex_digest(row.get('after_scope_hash'))
                          and strict_solana_approval(row, 'handoff') and strict_solana_rpc_witness(row)]
    handoffs = [row for row in handoff_candidates if row['matching_pair_runs']]
    faults = [dict(run=row['run'], takeover_ms=row['takeover_ms']) for row in passed_supplemental
              if row.get('evidence_scope') == PARSER_FAULT_SCOPE and row.get('execution') == 'LIVE_LOCAL_CONTROLLED']
    fixed_slipstream_runs = [run for row in evm_states if row['chain_key'] == 'evm:8453' and row['planned_protocol'] == 'Slipstream'
                             for run in row['qualifying_runs'] if runs[run]['case'] == BASE_SLIPSTREAM_FIXED_CASE]
    checks = {
        'launch_matrix': {row['chain_key'] for row in matrix} == LAUNCH_CHAINS
        and len(matrix) == 16 and len(evm_rows) == 13 and len(solana_rows) == 3,
        'all_windows_replayed': not missing_windows,
        'same_case_evm_state_and_restart': bool(evm_states) and all(row['qualifying_runs'] for row in evm_states),
        'fixed_slipstream_regression': bool(fixed_slipstream_runs),
        'bsc_committed_owner_signature_sample': bool(bsc_captures),
        'solana_same_scope_pairs': bool(solana_pairs) and all(row['qualifying_runs'] for row in solana_pairs),
        'solana_scope_handoff': bool(handoffs),
        'live_local_parser_faults': bool(faults),
        'requested_runs_succeeded': not failed_runs,
    }
    return dict(scope='STAGE1_REPLAY_AND_CONTROLLED_FAILURE_EVIDENCE', required=required,
                machine_checks_met=all(checks.values()), missing_checks=[name for name, met in checks.items() if not met],
                checks=checks, failed_runs=failed_runs, missing_windows=missing_windows, evm_states=evm_states,
                fixed_slipstream_regression=dict(case=BASE_SLIPSTREAM_FIXED_CASE, qualifying_runs=fixed_slipstream_runs,
                                                status='PASSED' if fixed_slipstream_runs else 'MISSING_OR_UNVERIFIED'),
                bsc_owner_capture_runs=bsc_captures,
                solana_pairs=solana_pairs, solana_handoff_runs=handoffs, solana_handoff_candidates=handoff_candidates,
                live_local_fault_runs=faults,
                mainnet_steady_state_slo='NOT_EVALUATED',
                operational_takeover_slo='NOT_EVALUATED',
                mainnet_operational_slo='NOT_EVALUATED', independent_physical_failure_domains='NOT_EVALUATED',
                same_release_build_provenance='NOT_EVALUATED')


def run_task(numbered_task, output, timeout, prefix, *, stop_event=None):
    number, (name, verifier, inputs) = numbered_task
    run = f'{prefix}{number:02d}-{name}'
    directory = output / run
    directory.mkdir(mode=0o700)
    options = {'stop_event': stop_event} if stop_event is not None else {}
    try:
        outcome = verifier(*inputs, directory, timeout, **options)
    except (OSError, ImportError, KeyError, ValueError, TypeError, IndexError, RuntimeError) as error:
        outcome = dict(status='INVALID_ARTIFACT', error=str(error))
    return dict(outcome, run=run)


def run_tasks(tasks, output, timeout, *, prefix='', first=1):
    return [run_task(task, output, timeout, prefix) for task in enumerate(tasks, first)]


def run_evm_tasks(tasks, output, timeout, jobs):
    if jobs == 1 or len(tasks) < 2:
        return run_tasks(tasks, output, timeout)
    stop_event = Event()
    run = partial(run_task, output=output, timeout=timeout, prefix='', stop_event=stop_event)
    with ThreadPoolExecutor(max_workers=jobs) as executor:
        try:
            return list(executor.map(run, enumerate(tasks, 1)))
        finally:
            stop_event.set()


def solana_scope_inputs(captures, overrides, default_scope, *, resolve_capture=None):
    if resolve_capture is None:
        def resolve_capture(path):
            return Path(path).resolve()
    inputs = {resolve_capture(path): default_scope for path in captures}
    seen = set()
    for capture, scope in overrides:
        path = resolve_capture(capture)
        require(path in inputs, '--solana-capture-scope requires a matching --solana-capture')
        require(path not in seen, '--solana-capture-scope accepts one file per capture')
        seen.add(path)
        inputs[path] = Path(scope).resolve()
    for scope in set(inputs.values()) - {None}:
        require(not any(scope.is_relative_to(path) for path in inputs),
                'approved Solana pool lists must be supplied outside the capture directories')
    return inputs


def solana_approval_inputs(files, capture_paths, supplied_pins):
    require(not any(path.is_relative_to(capture) for path in files for capture in capture_paths),
            'approved Solana pool lists must be supplied outside the capture directories')
    approvals = {Path(path).resolve(): digest for path, digest in supplied_pins}
    require(len(approvals) == len(supplied_pins) and approvals.keys() <= files
            and all(hex_digest(digest) for digest in approvals.values()),
            '--solana-scope-sha256 requires a requested approval, a unique file and a lowercase SHA-256')
    digests = {path: bounded_file_sha256(path, MAX_SOLANA_SCOPE_BYTES) for path in files}
    require(all(digests[path] == digest for path, digest in approvals.items()),
            'approved Solana scope file SHA-256 did not match')
    return digests, approvals


def recorded_solana_owner_binding(outcome, manifest, manifest_digest):
    recorded = outcome.get('recorded_capture_owner_build')
    if recorded is None:
        return 'NOT_RECORDED'
    if 'independent_capture_manifest_sha256' not in outcome:
        return 'CAPTURE_NOT_INDEPENDENTLY_PINNED'
    if recorded['manifest_sha256'] != manifest_digest:
        return 'DIFFERENT_CANDIDATE'
    if (recorded['source_commit'] != manifest['source']['commit']
            or recorded['rust_parser_sha256'] != manifest['artifacts']['rust-parser']['sha256']
            or recorded['rust_source_evidence_sha256'] != manifest['artifacts']['rust-source-evidence']['sha256']):
        return 'CANDIDATE_METADATA_MISMATCH'
    return 'PINNED_CAPTURE_METADATA_MATCHES'


def stage1_seal(summary, candidate, artifact_digests, manifest_sha256, *,
                targets, output, snapshot_plan=None, snapshot_router=None, solana_source_plan=None,
                solana_auditor=None, evm_body_source_plan=None, evm_source_auditor=None, field_source_plan=None,
                solana_rwx_plan=None,
                timeout=30):
    from parser_stage1_evm_body_sources import verify_stage1_evm_body_sources
    from parser_stage1_field import verify_stage1_field
    from parser_stage1_field_sources import verify_field_sources
    from parser_stage1_replay import verify_stage1_replay
    from parser_stage1_snapshots import verify_stage1_snapshots
    from parser_stage1_solana_sources import verify_stage1_solana_sources
    from parser_stage1_solana_rwx import DESIGN_SCOPE as SOLANA_RWX_DESIGN_SCOPE, verify_stage1_solana_rwx

    candidate_result = summary.get('candidate_build', {})
    replay = verify_stage1_replay(summary['stage1_evidence'], summary['windows'], summary['supplemental_evidence'],
                                  candidate, manifest_sha256, artifact_digests)
    field_source_approval, field_source_pin = field_source_plan if field_source_plan is not None else (None, None)
    try:
        field_sources = verify_field_sources(
            field_source_approval, field_source_pin, candidate=candidate, manifest_sha256=manifest_sha256,
            targets_sha256=summary['targets_sha256'], targets=targets, replay=replay, windows=summary['windows'],
            evm_auditor=evm_source_auditor, solana_auditor=solana_auditor, output=output / 'field-source-evidence',
            timeout=timeout,
        )
    except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
        reason = str(error)
        field_sources = dict(verdict='INVALID_ARTIFACT',
                             error=reason if reason.startswith('STAGE1_FIELD_SOURCE_') else
                             'STAGE1_FIELD_SOURCE_EVIDENCE_REJECTED')
    field = verify_stage1_field(summary.get('field_steady_state_slo'), summary.get('field_operational_takeover'),
                                expected_manifest_sha256=manifest_sha256,
                                expected_targets_sha256=summary['targets_sha256'], source_report=field_sources)
    snapshot_approval, snapshot_pin = snapshot_plan if snapshot_plan is not None else (None, None)
    try:
        snapshots = verify_stage1_snapshots(
            Path(snapshot_approval) if snapshot_approval is not None else None, snapshot_pin,
            manifest=candidate, manifest_sha256=manifest_sha256, targets=targets, targets_sha256=summary['targets_sha256'],
            router=snapshot_router, output=output / 'router-checkpoints', evidence=summary['stage1_evidence'],
            replay=replay, field=field, field_sources=field_sources, windows=summary['windows'], profiles=PROFILES,
            timeout=timeout,
        )
    except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
        reason = str(error)
        snapshots = dict(verdict='INVALID_ARTIFACT',
                         error=reason if reason.startswith('STAGE1_CHECKPOINT_') else 'STAGE1_CHECKPOINT_REJECTED')
    source_approval, source_pin = solana_source_plan if solana_source_plan is not None else (None, None)
    try:
        scoped_solana = field_sources.get('chains', {}).get('solana:mainnet-beta', {}).get('native_transition')
        if source_approval is None and scoped_solana is not None:
            source_transition = scoped_solana
        else:
            source_transition = verify_stage1_solana_sources(
                source_approval, source_pin, candidate=candidate, manifest_sha256=manifest_sha256,
                targets_sha256=summary['targets_sha256'], auditor=solana_auditor, output=output / 'solana-source-transition',
                replay=replay, windows=summary['windows'], timeout=timeout,
            )
    except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
        reason = str(error)
        source_transition = dict(verdict='INVALID_ARTIFACT',
                                 error=reason if reason.startswith('STAGE1_SOLANA_SOURCE_') else
                                 'STAGE1_SOLANA_SOURCE_REJECTED')
    rwx_approval, rwx_pin = solana_rwx_plan if solana_rwx_plan is not None else (None, None)
    try:
        solana_rwx = verify_stage1_solana_rwx(
            rwx_approval, rwx_pin, manifest_sha256=manifest_sha256, targets_sha256=summary['targets_sha256'],
            field=field, operational=summary.get('field_operational_takeover'), source_transition=source_transition,
        )
    except (OSError, ValueError, KeyError, IndexError, AttributeError, TypeError, RecursionError) as error:
        reason = str(error)
        solana_rwx = dict(verdict='INVALID_ARTIFACT', error=reason if reason.startswith('STAGE1_SOLANA_RWX_')
                          else 'STAGE1_SOLANA_RWX_EVIDENCE_REJECTED')
    evm_approval, evm_pin = evm_body_source_plan if evm_body_source_plan is not None else (None, None)
    try:
        evm_body_transition = verify_stage1_evm_body_sources(
            evm_approval, evm_pin, candidate=candidate, manifest_sha256=manifest_sha256,
            targets_sha256=summary['targets_sha256'], targets=targets, auditor=evm_source_auditor,
            output=output / 'evm-body-source-transition', timeout=timeout,
        )
    except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
        reason = str(error)
        evm_body_transition = dict(verdict='INVALID_ARTIFACT',
                                   error=reason if reason.startswith(('STAGE1_EVM_BODY_SOURCE_',
                                                                      'FIELD_EVM_BODY_SOURCE_', 'FIELD_RELEASE_')) else
                                   'STAGE1_EVM_BODY_SOURCE_REJECTED')
    checks = {
        'candidate_executables': candidate_result.get('status', 'NOT_EVALUATED'),
        'candidate_replay': replay['verdict'],
        'field_observations': field['verdict'],
        'router_snapshots': snapshots['verdict'],
        'solana_source_transition': source_transition['verdict'],
        'solana_bank_exchange_rwx': solana_rwx['verdict'],
        'evm_body_source_transition': evm_body_transition['verdict'],
        'field_source_failure_domains': field_sources['verdict'],
    }
    unresolved = list(field['unproven_design_scopes'])
    if solana_rwx['verdict'] != 'PASS':
        unresolved.append(SOLANA_RWX_DESIGN_SCOPE)
    if snapshots['verdict'] != 'PASS':
        unresolved.append('verified_router_consumable_snapshot_payloads_for_launch_matrix')
    if source_transition['verdict'] != 'PASS':
        unresolved.append('solana_source_transition_and_backup_publication')
    elif source_transition.get('raw_kafka_payloads_verified') is not True:
        unresolved.append('solana_source_transition_raw_kafka_payloads')
    if 'INVALID_ARTIFACT' in checks.values():
        prerequisites = 'INVALID_ARTIFACT'
    elif 'FAIL' in checks.values():
        prerequisites = 'FAIL'
    elif (checks['candidate_executables'] == 'PASSED'
          and checks['candidate_replay'] == checks['field_observations'] == checks['router_snapshots']
          == checks['solana_source_transition'] == 'PASS'):
        prerequisites = 'PASS'
    else:
        prerequisites = 'INCONCLUSIVE'
    verdict = 'INCONCLUSIVE' if unresolved and prerequisites == 'PASS' else prerequisites
    return dict(version=1, scope='PARSER_STAGE1_SEAL', verdict=verdict, prerequisites_verdict=prerequisites, checks=checks,
                manifest_sha256=manifest_sha256, targets_sha256=summary['targets_sha256'],
                replay=replay, field=field, router_snapshots=snapshots, solana_source_transition=source_transition,
                evm_body_source_transition=evm_body_transition, field_source_failure_domains=field_sources,
                solana_bank_exchange_rwx=solana_rwx,
                unverified_design_scopes=unresolved)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, required=True, help='new directory for the summary and verifier outputs')
    parser.add_argument('--candidate-build-manifest', type=Path, help='controlled build manifest for the artifacts used in this run')
    parser.add_argument('--candidate-build-manifest-sha256', help='SHA-256 of the candidate manifest from an independent input')
    parser.add_argument('--capture-sha256', action='append', nargs=2, default=[], metavar=('DIRECTORY', 'SHA256'),
                        help='independent SHA-256 of the capture.json or BSC owner-capture.json')
    parser.add_argument('--evm-capture', action='append', nargs=2, default=[], metavar=('CASE', 'DIRECTORY'))
    parser.add_argument('--base-slipstream-active-capture', nargs=2, metavar=('DIRECTORY', 'SOURCES_JSON'),
                        help='reverify the active Base Slipstream historical admission window against a pinned capture')
    parser.add_argument('--solana-capture', action='append', type=Path, default=[])
    parser.add_argument('--solana-retained-pair', action='append', nargs=3, default=[],
                        metavar=('CAPTURE', 'APPROVAL', 'SHA256'),
                        help='verify two retained Kafka units against an independently pinned Solana capture or handoff')
    parser.add_argument('--solana-capture-scope', action='append', nargs=2, default=[], metavar=('DIRECTORY', 'EXPECTED_POOLS'),
                        help='use an independently approved JSON pool list for the matching Solana capture')
    parser.add_argument('--solana-scope-handoff', action='append', nargs=2, default=[], metavar=('CAPTURE', 'EXPECTED_SCOPES'),
                        help='reverify a Solana scope handoff against independently pinned before and after pool lists')
    parser.add_argument('--solana-scope-sha256', action='append', nargs=2, default=[], metavar=('FILE', 'SHA256'),
                        help='SHA-256 of an approved Solana pool list or handoff file from an independent input')
    parser.add_argument('--parser-acceptance-bin', '--parser-bin', dest='parser_bin', type=Path,
                        help='chain-parser-acceptance binary used by the EVM verifier')
    parser.add_argument('--evm-pool-witness', action='append', nargs=4, default=[], metavar=('CASE', 'FILE', 'URL_A', 'URL_B'),
                        help='reverify retained state from two independently pinned sources on a fresh EVM Parser replay')
    parser.add_argument('--evm-pool-witness-sha256', action='append', nargs=2, default=[], metavar=('CASE', 'SHA256'),
                        help='independently approved SHA-256 of the retained pool witness for that case')
    parser.add_argument('--bsc-parlia-owner', action='append', nargs=4, default=[], metavar=('UNIT', 'BUNDLE', 'TRUST_ROOT', 'COMMIT_ID'),
                        help='reverify BSC owner finality against an independently pinned root and owner commit')
    parser.add_argument('--bsc-parlia-capture', action='append', nargs=3, default=[], metavar=('DIRECTORY', 'TRUST_ROOT', 'COMMIT_ID'),
                        help='reverify a retained BSC committed owner sample, including its durable owner receipt')
    parser.add_argument('--source-evidence-bin', type=Path, help='Go source-evidence binary for BSC and EVM source verification')
    parser.add_argument('--run-parser-faults', action='store_true',
                        help='run the controlled local PG/Kafka Parser and Router fault workflow now')
    parser.add_argument('--retained-parser-fault-report', action='append', type=Path, default=[],
                        help='inventory a previously captured local fault report without rerunning it')
    parser.add_argument('--field-slo-plan', nargs=3, metavar=('APPROVAL', 'SHA256', 'INPUTS'),
                        help='reverify the approved eight-chain field sampling window against the candidate build manifest')
    parser.add_argument('--field-operational-plan', nargs=3, metavar=('APPROVAL', 'SHA256', 'INPUTS'),
                        help='reverify approved process, EC2 node and EBS takeover cases for this candidate')
    parser.add_argument('--solana-auditor', type=Path, help='Solana native WAL archive auditor')
    parser.add_argument('--solana-expected-scope-pools', type=Path,
                        help='default independently approved JSON pool list for Solana captures without a per-capture list')
    parser.add_argument('--witness-endpoint', help='explicitly requery a Solana witness instead of replaying the retained responses')
    parser.add_argument('--case-timeout', type=int, default=1200)
    parser.add_argument('--evm-jobs', type=int, choices=(1, 2), default=1,
                        help='maximum concurrent offline EVM replays, default 1')
    parser.add_argument('--require-all-windows', action='store_true', help='exit nonzero if any planned combination lacks replay evidence')
    parser.add_argument('--require-stage1-evidence', action='store_true',
                        help='exit nonzero if any required replay or controlled fault evidence is missing or fails')
    parser.add_argument('--require-stage1-seal', action='store_true',
                        help='require the full Parser stage exit and report missing or failed verification scopes')
    parser.add_argument('--stage1-snapshot-plan', nargs=2, metavar=('APPROVAL', 'SHA256'),
                        help='verify an approved portable Parser checkpoint set in this stage candidate')
    parser.add_argument('--stage1-solana-source-plan', nargs=2, metavar=('APPROVAL', 'SHA256'),
                        help='verify approved same-candidate Solana source transition against the durable journal')
    parser.add_argument('--stage1-evm-body-source-plan', nargs=2, metavar=('APPROVAL', 'SHA256'),
                        help='verify approved EVM block body sources across three transactional commits')
    parser.add_argument('--stage1-field-source-plan', nargs=2, metavar=('APPROVAL', 'SHA256'),
                        help='reverify approved source topology and native recovery for each supplied launch chain')
    parser.add_argument('--stage1-solana-rwx-plan', nargs=2, metavar=('APPROVAL', 'SHA256'),
                        help='replay independently approved site volume lock and Kubernetes/CSI evidence')
    args = parser.parse_args()
    if (args.candidate_build_manifest is None) != (args.candidate_build_manifest_sha256 is None):
        parser.error('candidate build manifest and digest must be supplied together')
    if args.require_stage1_seal and args.candidate_build_manifest is None:
        parser.error('--require-stage1-seal requires the candidate build manifest and its digest')
    if args.stage1_snapshot_plan is not None and not args.require_stage1_seal:
        parser.error('--stage1-snapshot-plan requires --require-stage1-seal')
    if args.stage1_solana_source_plan is not None and not args.require_stage1_seal:
        parser.error('--stage1-solana-source-plan requires --require-stage1-seal')
    if args.stage1_evm_body_source_plan is not None and not args.require_stage1_seal:
        parser.error('--stage1-evm-body-source-plan requires --require-stage1-seal')
    if args.stage1_field_source_plan is not None and not args.require_stage1_seal:
        parser.error('--stage1-field-source-plan requires --require-stage1-seal')
    if args.stage1_solana_rwx_plan is not None and not args.require_stage1_seal:
        parser.error('--stage1-solana-rwx-plan requires --require-stage1-seal')
    if args.field_slo_plan is not None and args.candidate_build_manifest is None:
        parser.error('--field-slo-plan requires the candidate build manifest and its digest')
    if args.field_operational_plan is not None and args.candidate_build_manifest is None:
        parser.error('--field-operational-plan requires the candidate build manifest and its digest')
    candidate = None
    artifact_paths = {}
    fault_binaries = None
    snapshot_router = None
    if args.candidate_build_manifest is not None:
        try:
            candidate = read_build_manifest(args.candidate_build_manifest, args.candidate_build_manifest_sha256)
            bundle = args.candidate_build_manifest.absolute().parent
            for attribute, role in (('parser_bin', 'go-parser-acceptance'),
                                    ('source_evidence_bin', 'go-source-evidence'),
                                    ('solana_auditor', 'rust-source-evidence')):
                if getattr(args, attribute) is None:
                    setattr(args, attribute, bundle / candidate['artifacts'][role]['path'])
            if args.run_parser_faults:
                fault_binaries = {role: bundle / candidate['artifacts'][role]['path'] for role in PARSER_FAULT_BINARIES}
            if args.stage1_snapshot_plan is not None:
                snapshot_router = (bundle / candidate['artifacts']['dex-router']['path']).resolve()
        except (OSError, ValueError) as error:
            parser.error(str(error))
    if not 1 <= args.case_timeout <= 3600:
        parser.error('--case-timeout must be within 1 to 3600 seconds')
    evm_requested = bool(args.evm_capture or args.base_slipstream_active_capture)
    if evm_requested and (args.parser_bin is None or not args.parser_bin.is_file()):
        parser.error('EVM captures require --parser-acceptance-bin')
    if any(name not in EVM_CASES for name, _ in args.evm_capture):
        parser.error('supported EVM cases are ' + ', '.join(EVM_CASES))
    evm_witnesses = {name: (Path(path).absolute(), [first, second])
                     for name, path, first, second in args.evm_pool_witness}
    if len(evm_witnesses) != len(args.evm_pool_witness) or not set(evm_witnesses) <= {name for name, _ in args.evm_capture}:
        parser.error('--evm-pool-witness requires a matching --evm-capture and accepts one file per case')
    evm_witness_pins = dict(args.evm_pool_witness_sha256)
    if (len(evm_witness_pins) != len(args.evm_pool_witness_sha256) or not evm_witness_pins.keys() <= evm_witnesses.keys()
            or not all(hex_digest(pin) for pin in evm_witness_pins.values())):
        parser.error('--evm-pool-witness-sha256 requires one matching witness and a lowercase SHA-256 per case')
    bsc_requested = args.bsc_parlia_owner or args.bsc_parlia_capture
    needs_go_source_evidence = bool(bsc_requested) or args.stage1_evm_body_source_plan is not None
    if needs_go_source_evidence and (args.source_evidence_bin is None or not args.source_evidence_bin.is_file()):
        parser.error('BSC Parlia and EVM block body evidence require --source-evidence-bin')
    if any(not evm_block_hash(anchor) or anchor == '0x' + '0' * 64 or not hex_digest(commit)
           for *_, anchor, commit in args.bsc_parlia_owner + args.bsc_parlia_capture):
        parser.error('BSC Parlia evidence requires a nonzero 0x-prefixed trust root and a 64-character lowercase commit ID')
    solana_requested = args.solana_capture or args.solana_scope_handoff
    needs_solana_auditor = bool(solana_requested) or args.stage1_solana_source_plan is not None
    if needs_solana_auditor and (args.solana_auditor is None or not args.solana_auditor.is_file()):
        parser.error('Solana captures and scope handoffs require --solana-auditor')
    if args.witness_endpoint and not solana_requested:
        parser.error('--witness-endpoint requires a Solana capture or scope handoff')
    if args.solana_expected_scope_pools and (not args.solana_capture or not args.solana_expected_scope_pools.is_file()):
        parser.error('--solana-expected-scope-pools requires --solana-capture and a JSON file')
    resolved_captures = {}

    def resolve_capture(path):
        path = Path(path).absolute()
        if path not in resolved_captures:
            resolved_captures[path] = path.resolve()
        return resolved_captures[path]

    evm_captures = [(case, resolve_capture(path)) for case, path in args.evm_capture]
    active_slipstream = None
    if args.base_slipstream_active_capture is not None:
        path, sources = args.base_slipstream_active_capture
        active_slipstream = resolve_capture(path), Path(sources).resolve()
    solana_captures = [resolve_capture(path) for path in args.solana_capture]
    handoffs = [(resolve_capture(path), Path(scopes).resolve()) for path, scopes in args.solana_scope_handoff]
    bsc_captures = [(resolve_capture(path), anchor, commit) for path, anchor, commit in args.bsc_parlia_capture]
    capture_paths = ({path for _, path in evm_captures} | set(solana_captures) | {path for path, _ in handoffs}
                     | {path for path, _, _ in bsc_captures})
    if active_slipstream is not None:
        capture_paths.add(active_slipstream[0])
    capture_pins = {resolve_capture(path): digest for path, digest in args.capture_sha256}
    if (len(capture_pins) != len(args.capture_sha256) or not capture_pins.keys() <= capture_paths
            or not all(hex_digest(digest) for digest in capture_pins.values())):
        parser.error('--capture-sha256 requires a requested capture, a unique directory and a lowercase SHA-256')
    if active_slipstream is not None and active_slipstream[0] not in capture_pins:
        parser.error('--base-slipstream-active-capture requires an independently supplied --capture-sha256')
    retained_pairs = {resolve_capture(capture): (Path(plan).absolute(), digest)
                      for capture, plan, digest in args.solana_retained_pair}
    solana_paths = set(solana_captures) | {path for path, _ in handoffs}
    if (len(retained_pairs) != len(args.solana_retained_pair)
            or not retained_pairs.keys() <= (solana_paths & capture_pins.keys())
            or not all(hex_digest(digest) for _, digest in retained_pairs.values())):
        parser.error('--solana-retained-pair requires one approval and SHA-256 per independently pinned Solana capture or handoff')
    evm_binary = args.parser_bin.resolve() if evm_requested else None
    bsc_binary = (args.source_evidence_bin.resolve() if needs_go_source_evidence
                  or (args.stage1_field_source_plan is not None and args.source_evidence_bin is not None) else None)
    solana_binary = (args.solana_auditor.resolve() if needs_solana_auditor
                     or (args.stage1_field_source_plan is not None and args.solana_auditor is not None) else None)
    expected_fault_binaries = None
    if candidate is not None:
        artifact_paths = {role: path for role, path in (
            ('go-parser-acceptance', evm_binary), ('go-source-evidence', bsc_binary),
            ('rust-source-evidence', solana_binary), ('dex-router', snapshot_router),
        ) if path is not None}
        if fault_binaries is not None:
            fault_binaries = {role: path.resolve() for role, path in fault_binaries.items()}
            artifact_paths.update(fault_binaries)
        if (not artifact_paths and args.field_slo_plan is None and args.field_operational_plan is None
                and not args.require_stage1_seal):
            parser.error('candidate build verification requires at least one executable replay or fault check')
        try:
            artifact_digests = {role: verify_build_artifact(candidate, role, path) for role, path in artifact_paths.items()}
            if fault_binaries is not None:
                expected_fault_binaries = {process_binary_key(path): artifact_digests[role]
                                           for role, path in fault_binaries.items()}
        except (OSError, ValueError) as error:
            parser.error(str(error))
    default_scope = args.solana_expected_scope_pools
    if default_scope is not None:
        default_scope = default_scope.resolve()
    try:
        solana_scopes = solana_scope_inputs(args.solana_capture, args.solana_capture_scope, default_scope,
                                           resolve_capture=resolve_capture)
        scope_files = (set(solana_scopes.values()) - {None}) | {scope for _, scope in handoffs}
        scope_digests, scope_approvals = solana_approval_inputs(scope_files, capture_paths, args.solana_scope_sha256)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    config, config_digest = read_object(TARGETS, 128 << 10)
    targets = config['targets']
    by_chain = {target['chain_key']: target for target in targets.values()}
    require(len(targets) == len(by_chain)
            and all(all(protocol in PROFILES for protocol in target['planned_protocols'])
                    and len(set(target['planned_protocols'])) == len(target['planned_protocols'])
                    for target in targets.values()), 'PARSER_WINDOW_PLANNED_PROTOCOLS')
    tooling = {
        name: file_sha256(path) for name, path in (
            ('evm_parser_sha256', evm_binary),
            ('bsc_source_evidence_sha256', bsc_binary),
            ('solana_auditor_sha256', solana_binary),
        ) if path is not None
    }
    if default_scope in scope_digests:
        tooling['solana_expected_scope_sha256'] = scope_digests[default_scope]
    output = args.output.absolute()
    output.mkdir(mode=0o700)
    evm_tasks = [
        (name, partial(run_evm, capture_digest=capture_pins.get(path), pool_witness_digest=evm_witness_pins.get(name)),
         (path, name, by_chain[CASES[name].chain], evm_binary, evm_witnesses.get(name)))
        for name, path in evm_captures
    ]
    if active_slipstream is not None:
        path, sources = active_slipstream
        evm_tasks.append((BASE_SLIPSTREAM_ACTIVE_CASE, partial(run_base_slipstream_active, capture_digest=capture_pins[path]),
                          (path, sources, by_chain['evm:8453'], evm_binary)))
    outcomes = run_evm_tasks(evm_tasks, output, args.case_timeout, args.evm_jobs)
    solana_tasks = [
        ('solana', partial(run_solana, capture_digest=capture_pins.get(path), scope_approval_pin=scope_approvals.get(scope),
                           retained_pair=retained_pairs.get(path)),
         (path, targets['solana'], solana_binary, args.witness_endpoint, scope, scope_digests.get(scope)))
        for path, scope in solana_scopes.items()
    ]
    outcomes.extend(run_tasks(solana_tasks, output, args.case_timeout, first=len(evm_tasks) + 1))
    supplemental_tasks = [
        ('bsc-parlia', run_bsc_parlia, (Path(unit), Path(bundle), anchor, commit, bsc_binary, targets['bsc']))
        for unit, bundle, anchor, commit in args.bsc_parlia_owner
    ] + [
        ('bsc-parlia-owner-capture', partial(run_bsc_owner_sample, capture_digest=capture_pins.get(path)),
         (path, anchor, commit, bsc_binary, targets['bsc']))
        for path, anchor, commit in bsc_captures
    ] + [
        ('retained-parser-faults', retain_fault_report, (path,)) for path in args.retained_parser_fault_report
    ] + [
        ('solana-scope-handoff', partial(run_solana_handoff, capture_digest=capture_pins.get(path),
                                        handoff_digest=scope_digests[scopes], handoff_approval_pin=scope_approvals.get(scopes),
                                        retained_pair=retained_pairs.get(path)),
         (path, scopes, targets['solana'], solana_binary, args.witness_endpoint))
        for path, scopes in handoffs
    ]
    if args.run_parser_faults:
        verifier = partial(run_local_faults, fault_binaries=fault_binaries, expected_binaries=expected_fault_binaries)
        supplemental_tasks.append(('live-local-parser-faults', verifier, ()))
    supplemental = run_tasks(supplemental_tasks, output, args.case_timeout, prefix='supplemental-')
    matrix = planned_matrix(targets, outcomes)
    missing = sum(row['window_status'] != 'REPLAY_VERIFIED' for row in matrix)
    evidence_gate = stage1_evidence(matrix, outcomes, supplemental, required=args.require_stage1_evidence)
    summary = dict(
        scope='LAUNCH_PARSER_WINDOW_REPLAY_EVIDENCE', targets_sha256=config_digest, tools=tooling,
        target_chains=len(targets), target_combinations=len(matrix), replay_verified_combinations=len(matrix) - missing,
        parser_stage_accepted=False,
        separate_acceptance_required=[
            'live mainnet Parser publication and cross-provider continuity outside the verified windows',
            'independent physical fault domains and measured mainnet Parser recovery and readiness SLOs',
            'same-release build provenance and protocol variants outside the verified deployed profiles',
        ],
        windows=outcomes, matrix=matrix, supplemental_evidence=supplemental, stage1_evidence=evidence_gate,
    )
    field_slo_failed = False
    if args.field_slo_plan is not None:
        from parser_field_slo import verify_campaign

        approval, approval_digest, inputs = args.field_slo_plan
        try:
            slo = verify_campaign(Path(approval), approval_digest, Path(inputs), args.candidate_build_manifest,
                                  expected_manifest_sha256=args.candidate_build_manifest_sha256)
            require(slo['targets_sha256'] == config_digest, 'FIELD_SLO_APPROVED_RELEASE_AND_TARGETS')
        except (OSError, ValueError, TypeError, KeyError, RecursionError) as error:
            reason = str(error)
            slo = dict(verdict='INVALID_ARTIFACT', error=reason if reason.startswith('FIELD_SLO_')
                       else 'Parser steady-state SLO evidence rejected.')
        evidence_gate['mainnet_steady_state_slo'] = slo['verdict']
        summary['field_steady_state_slo'] = slo
        field_slo_failed = slo['verdict'] != 'PASS'
    field_operational_failed = False
    if args.field_operational_plan is not None:
        from parser_field_operational import verify_operational_campaign

        approval, approval_digest, inputs = args.field_operational_plan
        try:
            operational = verify_operational_campaign(
                Path(approval), approval_digest, Path(inputs), args.candidate_build_manifest,
                expected_manifest_sha256=args.candidate_build_manifest_sha256, expected_targets_sha256=config_digest,
                journal_auditor=args.source_evidence_bin, journal_timeout=args.case_timeout,
            )
        except (OSError, ValueError, TypeError, KeyError, RecursionError) as error:
            reason = str(error)
            operational = dict(verdict='INVALID_ARTIFACT', error=reason if reason.startswith('FIELD_OPERATIONAL_')
                               else 'Parser operational takeover evidence rejected.')
        evidence_gate['operational_takeover_slo'] = operational['verdict']
        summary['field_operational_takeover'] = operational
        field_operational_failed = operational['verdict'] != 'PASS'
    candidate_failed = False
    if candidate is not None:
        result = dict(scope='CANDIDATE_EXECUTABLE_DIGESTS', status='PASSED' if artifact_paths else 'MANIFEST_VERIFIED',
                      manifest_sha256=args.candidate_build_manifest_sha256, source=candidate['source'],
                      artifacts=artifact_digests)
        try:
            final_manifest = read_build_manifest(args.candidate_build_manifest, args.candidate_build_manifest_sha256)
            for role, path in artifact_paths.items():
                verify_build_artifact(final_manifest, role, path)
            for outcome in outcomes + supplemental:
                if outcome['status'] == 'PASSED' and outcome.get('chain_key') == 'solana:mainnet-beta':
                    binding = recorded_solana_owner_binding(outcome, candidate, args.candidate_build_manifest_sha256)
                    outcome['recorded_capture_owner_binding'] = binding
                    require(binding != 'CANDIDATE_METADATA_MISMATCH', 'PARSER_WINDOW_CAPTURE_OWNER_CANDIDATE_MISMATCH')
        except (KeyError, OSError, ValueError) as error:
            result.update(status='INVALID_ARTIFACT', error=str(error))
            candidate_failed = True
        summary['candidate_build'] = result
    seal_failed = False
    if args.require_stage1_seal:
        from parser_field_sampler import atomic_json

        seal = stage1_seal(summary, candidate, artifact_digests if not candidate_failed and candidate else {},
                           args.candidate_build_manifest_sha256, targets=by_chain, output=output,
                           snapshot_plan=args.stage1_snapshot_plan if not candidate_failed else None,
                           snapshot_router=snapshot_router,
                           solana_source_plan=args.stage1_solana_source_plan if not candidate_failed else None,
                           solana_auditor=solana_binary,
                           evm_body_source_plan=args.stage1_evm_body_source_plan if not candidate_failed else None,
                           field_source_plan=args.stage1_field_source_plan if not candidate_failed else None,
                           solana_rwx_plan=args.stage1_solana_rwx_plan if not candidate_failed else None,
                           evm_source_auditor=bsc_binary, timeout=args.case_timeout)
        summary['stage1_seal'] = seal
        summary['parser_stage_accepted'] = seal['verdict'] == 'PASS'
        summary['separate_acceptance_required'] = list(seal['unverified_design_scopes'])
        seal_failed = not summary['parser_stage_accepted']
        atomic_json(output / 'summary.json', summary)
    else:
        (output / 'summary.json').write_text(json.dumps(summary, indent=2) + '\n')
    print(f'Reverified {len(matrix) - missing}/{len(matrix)} launch Parser combinations. Report {output / "summary.json"}')
    if args.require_stage1_evidence and not evidence_gate['machine_checks_met']:
        print('Missing required replay or controlled fault evidence: ' + ', '.join(evidence_gate['missing_checks']))
    if args.require_stage1_seal:
        print('Parser stage seal: ' + summary['stage1_seal']['verdict'])
    return int(seal_failed or candidate_failed or field_slo_failed or field_operational_failed or bool(evidence_gate['failed_runs'])
               or args.require_all_windows and missing > 0
               or args.require_stage1_evidence and not evidence_gate['machine_checks_met'])


def interrupt_replay(_signal, _frame):
    raise KeyboardInterrupt


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, interrupt_replay)
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
