#!/usr/bin/env python3
"""Reverify retained launch Parser windows and map their observed coverage."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import sys

from configuration import ROOT
from current_v2_evidence import pairs, require, sha
from launch_quote_windows import run_case
from r01_public_catalog_solana_bank import MAX_PARSER_CAPTURE_EVIDENCE_BYTES
from r02_public_factory_process import CASES, V3_FACTORY_PARSER_DECODERS


TOOLS = Path(__file__).resolve().parent
TARGETS = ROOT / 'integration/config/chain-targets.json'
EVM_CASES = {
    **dict.fromkeys(V3_FACTORY_PARSER_DECODERS, ()),
    'avalanche-lfj-follow': ('--lfj-v21-state-proof',),
    'slipstream-swaps-follow': ('--slipstream-state-proof',),
}
SPECIALIZED_EVM_CASES = {'avalanche-lfj-follow', 'slipstream-swaps-follow'}
PARSER_BANK_SCOPE = 'PARSER_ONLY_CONSECUTIVE_FROZEN_BANKS_WITH_FINALIZED_RPC_RECEIPT_WITNESSES'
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


def evm_window(report, capture, name, target):
    case = CASES[name]
    require(case.genesis == target['genesis_hash'] and report['mode'] == 'parser-only'
            and report['replayed_rpc_evidence'] is True
            and report.get('case', name) == name, 'PARSER_WINDOW_EVM_REPLAY')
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
        'first': start, 'last': blocks[-1], 'successor_blocks': len(blocks),
        'restart_replayed': restart is not None,
        'discovered_pool_swap_facts': report.get('discovered_pool_swap_facts'),
        'authority': 'RETAINED_NUMBERED_EVM_RPC',
    }


def run_evm(path, name, target, binary, directory, timeout):
    case = CASES[name]
    path = path.resolve(strict=True)
    capture, manifest_digest = read_object(path / 'capture.json', 64 << 10)
    require(capture.get('case') == name or name in SPECIALIZED_EVM_CASES and 'case' not in capture,
            'PARSER_WINDOW_EVM_CASE')
    require(capture['creation_hash'] == case.creation_hash and capture['target_hash'] == case.quote_hash
            and capture['successor_hashes'] == list(case.quote_successors)
            and len(capture['rpc_sha256']) >= len(case.sources) and all(map(hex_digest, capture['rpc_sha256'])),
            'PARSER_WINDOW_EVM_MANIFEST')
    command = [
        sys.executable, '-B', str(TOOLS / 'r02_public_factory_process.py'), '--case', name,
        '--parser-bin', str(binary), '--parser-only', '--replay-directory', str(path),
        '--capture-directory', str(directory / 'replay'), *EVM_CASES[name],
    ]
    outcome = run_case(command, directory / 'verify.log', timeout)
    outcome['capture_manifest_sha256'] = manifest_digest
    if outcome['status'] == 'PASSED':
        require(read_object(path / 'capture.json', 64 << 10)[1] == manifest_digest, 'PARSER_WINDOW_INPUT_CHANGED')
        report, report_digest = read_object(directory / 'replay/report.json', 16 << 20)
        outcome.update(evm_window(report, capture, name, target), report_sha256=report_digest)
    return outcome


def solana_window(report, capture, target, witness_mode, expected_scope):
    chain = target['chain_key']
    observations = capture['published_banks']
    require(len(observations) == 2 and report['capture'] == capture
            and report['verification']['scope'] == PARSER_BANK_SCOPE
            and report['verification']['parent_account_state_verified'] is True
            and report['verification']['rpc_witness_mode'] == witness_mode, 'PARSER_WINDOW_SOLANA_REPLAY')
    predecessor = report['consecutive_predecessor']
    proofs, blocks, pool_sets = [], [], []
    for result, pin, observation in zip((predecessor, report), (capture['predecessor'], capture), observations):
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
                and (expected_scope is None or proof['exact_scope_set'] is True),
                'PARSER_WINDOW_SOLANA_POOL_SCOPE')
        pool_sets.append({(pool['pool_id'], pool['protocol']) for pool in pools})
        blocks.append(block)
        proofs.append(dict(archive_checksum=proof['archive_checksum'], bank_evidence_sha256=proof['bank_evidence_sha256']))
    require(blocks[1]['parent_hash'] == blocks[0]['hash'] and pool_sets[0] == pool_sets[1] and pool_sets[0],
            'PARSER_WINDOW_SOLANA_CONTINUITY')
    return {
        'chain_key': chain, 'pools': [dict(pool_id=pool, protocol=protocol, role='published')
                                     for pool, protocol in sorted(pool_sets[0])],
        'first': blocks[0], 'last': blocks[1], 'successor_blocks': 1,
        'restart_replayed': False, 'banks': proofs,
        'authority': 'FROZEN_BANK_WAL_WITH_FINALIZED_RPC_RECEIPT_WITNESS',
        'rpc_witness_mode': witness_mode,
        'parent_account_state_verified': True,
        'independent_scope_list_verified': expected_scope is not None,
    }


def run_solana(path, target, binary, endpoint, expected_scope, expected_scope_digest, directory, timeout):
    path = path.resolve(strict=True)
    capture, manifest_digest = read_object(path / 'capture.json', 64 << 10)
    require(type(capture['version']) is int and capture['version'] == 3 and capture['mode'] == 'parser-only'
            and capture['chain'] == target['chain_key'] and capture['witness_transaction_metadata'] is True,
            'PARSER_WINDOW_SOLANA_MANIFEST')
    mode = 'fresh' if endpoint else 'retained'
    witness_args = ['--witness-endpoint', endpoint] if endpoint else ['--offline-witness']
    if expected_scope is not None:
        require(file_sha256(expected_scope) == expected_scope_digest, 'PARSER_WINDOW_SCOPE_INPUT_CHANGED')
        witness_args.extend(['--expected-scope-pools', str(expected_scope)])
    command = [
        sys.executable, '-B', str(TOOLS / 'r01_public_catalog_solana_bank.py'), 'replay-native-capture',
        '--capture-directory', str(path), '--auditor', str(binary), '--output', str(directory / 'replay'),
        *witness_args,
    ]
    outcome = run_case(command, directory / 'verify.log', timeout)
    outcome['capture_manifest_sha256'] = manifest_digest
    if outcome['status'] == 'PASSED':
        require(read_object(path / 'capture.json', 64 << 10)[1] == manifest_digest, 'PARSER_WINDOW_INPUT_CHANGED')
        require(expected_scope is None or file_sha256(expected_scope) == expected_scope_digest,
                'PARSER_WINDOW_SCOPE_INPUT_CHANGED')
        report, report_digest = read_object(directory / 'replay/evidence.json', MAX_PARSER_CAPTURE_EVIDENCE_BYTES)
        outcome.update(solana_window(report, capture, target, mode, expected_scope), report_sha256=report_digest)
    return outcome


def planned_matrix(targets, results):
    rows = []
    for target in targets.values():
        chain = target['chain_key']
        for protocol in target['planned_protocols']:
            evidence = []
            for result in results:
                if result['status'] != 'PASSED' or result['chain_key'] != chain:
                    continue
                matching = [pool for pool in result['pools'] if pool['protocol'] in PROFILES[protocol]]
                if matching:
                    evidence.append(dict(run=result['run'], pools=matching, restart_replayed=result['restart_replayed']))
            rows.append(dict(chain_key=chain, planned_protocol=protocol,
                             window_status='REPLAY_VERIFIED' if evidence else 'MISSING_WINDOW',
                             evidence=evidence))
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, required=True, help='new directory for the summary and verifier outputs')
    parser.add_argument('--evm-capture', action='append', nargs=2, default=[], metavar=('CASE', 'DIRECTORY'))
    parser.add_argument('--solana-capture', action='append', type=Path, default=[])
    parser.add_argument('--parser-bin', type=Path, help='chain-parser-go binary used by the EVM verifier')
    parser.add_argument('--solana-auditor', type=Path, help='Solana native WAL archive auditor')
    parser.add_argument('--solana-expected-scope-pools', type=Path,
                        help='independently approved JSON list of Solana pool IDs for the supplied windows')
    parser.add_argument('--witness-endpoint', help='explicitly requery a Solana witness instead of replaying the retained responses')
    parser.add_argument('--case-timeout', type=int, default=1200)
    parser.add_argument('--require-all-windows', action='store_true', help='exit nonzero if any planned combination lacks replay evidence')
    args = parser.parse_args()
    if not 1 <= args.case_timeout <= 3600:
        parser.error('--case-timeout must be within 1 to 3600 seconds')
    if args.evm_capture and (args.parser_bin is None or not args.parser_bin.is_file()):
        parser.error('--evm-capture requires --parser-bin')
    if any(name not in EVM_CASES for name, _ in args.evm_capture):
        parser.error('supported EVM cases are ' + ', '.join(EVM_CASES))
    if args.solana_capture and (args.solana_auditor is None or not args.solana_auditor.is_file()):
        parser.error('--solana-capture requires --solana-auditor')
    if args.witness_endpoint and not args.solana_capture:
        parser.error('--witness-endpoint requires --solana-capture')
    if args.solana_expected_scope_pools and (not args.solana_capture or not args.solana_expected_scope_pools.is_file()):
        parser.error('--solana-expected-scope-pools requires --solana-capture and a JSON file')
    config, config_digest = read_object(TARGETS, 128 << 10)
    targets = config['targets']
    by_chain = {target['chain_key']: target for target in targets.values()}
    require(len(targets) == len(by_chain)
            and all(all(protocol in PROFILES for protocol in target['planned_protocols'])
                    and len(set(target['planned_protocols'])) == len(target['planned_protocols'])
                    for target in targets.values()), 'PARSER_WINDOW_PLANNED_PROTOCOLS')
    tooling = {
        name: file_sha256(path.resolve()) for name, path in (
            ('evm_parser_sha256', args.parser_bin if args.evm_capture else None),
            ('solana_auditor_sha256', args.solana_auditor if args.solana_capture else None),
            ('solana_expected_scope_sha256', args.solana_expected_scope_pools),
        ) if path is not None
    }
    expected_scope = args.solana_expected_scope_pools
    if expected_scope is not None:
        expected_scope = expected_scope.resolve()
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    tasks = [
        (name, run_evm, (Path(path), name, by_chain[CASES[name].chain], args.parser_bin.resolve()))
        for name, path in args.evm_capture
    ] + [
        ('solana', run_solana, (path, targets['solana'], args.solana_auditor.resolve(), args.witness_endpoint,
                                expected_scope, tooling.get('solana_expected_scope_sha256')))
        for path in args.solana_capture
    ]
    outcomes = []
    for number, (name, verifier, inputs) in enumerate(tasks, 1):
        run = f'{number:02d}-{name}'
        directory = output / run
        directory.mkdir(mode=0o700)
        try:
            outcome = verifier(*inputs, directory, args.case_timeout)
        except (OSError, KeyError, ValueError, TypeError, IndexError) as error:
            outcome = dict(status='INVALID_ARTIFACT', error=str(error))
        outcomes.append(dict(outcome, run=run))
    matrix = planned_matrix(targets, outcomes)
    missing = sum(row['window_status'] != 'REPLAY_VERIFIED' for row in matrix)
    summary = dict(
        scope='LAUNCH_PARSER_WINDOW_REPLAY_EVIDENCE', targets_sha256=config_digest, tools=tooling,
        target_chains=len(targets), target_combinations=len(matrix), replay_verified_combinations=len(matrix) - missing,
        parser_stage_accepted=False,
        separate_acceptance_required=[
            'live mainnet finality, publication and source independence',
            'independent negative, failure recovery and scope-transition cases',
            'coverage of protocol variants and independent protocol-specific fact comparisons',
        ],
        windows=outcomes, matrix=matrix,
    )
    (output / 'summary.json').write_text(json.dumps(summary, indent=2) + '\n')
    print(f'Reverified {len(matrix) - missing}/{len(matrix)} launch Parser combinations. Report {output / "summary.json"}')
    return int(any(item['status'] != 'PASSED' for item in outcomes) or args.require_all_windows and missing > 0)


if __name__ == '__main__':
    sys.exit(main())
