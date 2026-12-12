#!/usr/bin/env python3
"""Run the launch-chain quote windows and preserve each case's evidence."""
import argparse
from functools import partial
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
from urllib.parse import urlsplit

from configuration import ROOT
from current_v2_evidence import canonical, sha
from public_evm_window import valid_quoter_sources
from public_rpc_smoke import V3_PROBE_PROTOCOLS, rpc, rpc_reply
from quote_window_coverage import (
    MAX_REPORT_BYTES, matches_profile, missing_directions, observed_quote_coverage,
    same_snapshot_cells, summarize, verify_route_settlements,
)
from r01_public_catalog_solana_bank import (
    canonical_json_digest, compare_live_archived_quotes, consecutive_live_banks, quote_route_commitment,
)
from r02_public_factory_process import CASES


EVM_CASES = (
    'ethereum', 'ethereum-v3-follow',
    'base-follow', 'base-aerodrome-stable-uniswap', 'slipstream-swaps-follow',
    'bsc-v3-follow', 'arbitrum-sushi-v2-follow',
    'optimism-velodrome-uniswap-follow', 'optimism-velodrome-stable-uniswap',
    'polygon-follow', 'avalanche-lfj-follow',
)
TOOLS = Path(__file__).resolve().parent


def stop_case(child):
    try:
        os.killpg(child.pid, signal.SIGTERM)
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            child.poll()
            os.killpg(child.pid, 0)
            time.sleep(0.1)
        os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    finally:
        child.wait()


def run_case(command, log_path, timeout, *, stop_event=None):
    if stop_event is not None and stop_event.is_set():
        raise InterruptedError('Acceptance replay cancelled')
    with log_path.open('xb') as log:
        child = subprocess.Popen(command, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT,
                                 start_new_session=True)
        try:
            if stop_event is None:
                return_code = child.wait(timeout=timeout)
            else:
                deadline = time.monotonic() + timeout
                while (return_code := child.poll()) is None:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise subprocess.TimeoutExpired(command, timeout)
                    if stop_event.wait(min(remaining, 0.25)):
                        raise InterruptedError('Acceptance replay cancelled')
        except (subprocess.TimeoutExpired, KeyboardInterrupt, InterruptedError) as error:
            stop_case(child)
            if not isinstance(error, subprocess.TimeoutExpired):
                raise
            return {'status': 'TIMED_OUT'}
    return {'status': 'PASSED' if return_code == 0 else 'FAILED', 'return_code': return_code}


def capture_bsc_lm_migration(endpoint, directory):
    pool = '0x36696169c63e42cd08ce11f5deebbcebae652050'
    keys = [f'0x{0x10008:064x}']
    rows = []
    for height in (29238255, 29238256):
        header = rpc(endpoint, 'eth_getBlockByNumber', [hex(height), False])
        method = 'eth_getProof'
        selector = dict(blockHash=header['hash'], requireCanonical=True)

        def exchange(url, request, method):
            reply = rpc_reply(url, request, method)
            if (isinstance(reply, dict) and reply.get('jsonrpc') == '2.0' and reply.get('id') == 1
                    and 'result' not in reply and isinstance(reply.get('error'), dict)
                    and reply['error'].get('code') == -32602):
                request = dict(request, params=[pool, keys, hex(height)])
                return rpc_reply(url, request, method)
            return reply

        proof = rpc(endpoint, method, [pool, keys, selector], exchange=exchange)
        rows.append(dict(header=header, proof=proof))
    payload = json.dumps(rows, separators=(',', ':')).encode()
    if len(payload) > 4 << 20:
        raise ValueError('BSC LM migration input exceeds size limit')
    source = directory / 'bsc-lm-migration-input.json'
    with source.open('xb') as artifact:
        artifact.write(payload)
    return source


def verify_bsc_lm_migration(verifier, source, directory, timeout):
    report = directory / 'bsc-lm-migration-proof.json'
    try:
        outcome = run_case([str(verifier.resolve()), '--verify-bsc-lm-migration', str(source.resolve())],
                           report, timeout)
    except OSError as error:
        return {'status': 'START_FAILED', 'error': str(error)}
    outcome['report'] = report.name
    if outcome['status'] != 'PASSED':
        return outcome
    try:
        with report.open('rb') as artifact:
            payload = artifact.read(4097)
        if len(payload) > 4096:
            raise ValueError('BSC LM proof report exceeds size limit')
        evidence = json.loads(payload)
        if (evidence['scope'] != 'PINNED_BSC_LM_MIGRATION_STATE_ROOTS'
                or [row['height'] for row in evidence['rows']] != [29238255, 29238256]):
            raise ValueError('BSC LM proof report does not cover both migration heights')
        outcome.update(report_sha256=hashlib.sha256(payload).hexdigest(),
                       input_sha256=evidence['input_sha256'], verified_rows=evidence['rows'])
    except (OSError, ValueError, KeyError, TypeError) as error:
        outcome.update(status='INVALID_REPORT', report_error=str(error))
    return outcome


def verify_solana_native_cases(report, wallet_free):
    funded = report['router_offline_quotes']
    native = report['native_route']
    estimates, recipes, cases = funded['estimates'], funded['offline_route_replays'], native['cases']
    if (funded['block'] != wallet_free['block'] or funded['scope_hash'] != wallet_free['scope_hash']
            or not len(estimates) == len(wallet_free['estimates']) == len(recipes) == len(cases)
            or native['scope'] != 'OWNER_ARCHIVED_ACCOUNT_SBF_ATOMIC_ROUTE_COMPARISON'
            or native['evidence_only'] is not True
            or any(native[key] != funded[key] or funded[key] != wallet_free[key]
                   for key in ('archive_checksum', 'bank_evidence_sha256', 'request_sha256', 'search_policy_hash'))):
        raise ValueError('Solana native execution is not bound to the selected archive and request batch')
    for estimate, replay, case in zip(estimates, recipes, cases):
        kind = estimate['kind']
        input_field = 'consumedIn' if kind == 'EXACT_IN' else 'requiredSellAmount'
        if (case['kind'] != kind
                or case['estimate_sha256'] != replay['estimate_sha256']
                or case['estimate_sha256'] != canonical_json_digest(estimate)
                or case['recipe_sha256'] != canonical_json_digest(replay['recipe'])
                or case['execution']['input'] != estimate[input_field]
                or case['execution']['recipient_token_delta'] != estimate['grossBuyAmount']):
            raise ValueError('Solana native execution amounts or route evidence do not match the funded estimate')


def window_coverage(report, chain, *, require_route_settlements=False):
    if chain.startswith('solana:'):
        capture = report.get('capture', {})
        rows = []
        if capture.get('version') == 2 and capture.get('live_router') is True:
            predecessor = report['consecutive_predecessor']
            live_banks = report['live_router_quotes']
            parent, child = [bank['snapshot_ref'] for bank in live_banks]
            child_selected = report['owner_replay']['bank_evidence']['selected']
            if (not consecutive_live_banks(parent, child)
                    or child_selected['parent_bank']['slot'] != parent['block']['number_or_slot']):
                raise ValueError('live Solana Banks cross a parent or journal discontinuity')
            for ref, pinned, evidence in ((parent, capture['predecessor'], predecessor),
                                          (child, capture, report)):
                owner = evidence['owner_replay']
                selected = owner['bank_evidence']['selected']
                block = selected['block']
                if (block != ref['block'] or block['chain_key'] != pinned['chain']
                        or block['number_or_slot'] != pinned['slot'] or block['hash'] != pinned['blockhash']
                        or selected['scope_hash'] != ref['scope_hash']
                        or selected['adapter_set_hash'] != ref['adapter_set_hash']
                        or owner['checksum'] != pinned['archive_checksum']
                        or evidence['router_offline_quotes']['request_sha256'] != capture['request_sha256']):
                    raise ValueError('consecutive Solana Bank evidence differs from its capture pin')
            rows = window_coverage(dict(predecessor, live_router_quotes=live_banks), chain,
                                   require_route_settlements=require_route_settlements)
            for row in rows:
                row['native_report_location'] = 'consecutive_predecessor/' + row['native_report_location']
        block = report['owner_replay']['bank_evidence']['selected']['block']
        if block['chain_key'] != chain:
            raise ValueError('archived Bank chain does not match the window')
        banks = [(index, bank) for index, bank in enumerate(report['live_router_quotes'])
                 if bank['snapshot_ref']['block'] == block]
        if len(banks) != 1:
            raise ValueError('expected one live quote bank matching the archived Bank')
        index, bank = banks[0]
        reference = bank['snapshot_ref']
        quotes = bank['quotes']
        if not quotes or any(quote['snapshotRef'] != reference for quote in quotes):
            raise ValueError('live quotes do not match the selected Bank snapshot')
        wallet_free = report['archived_wallet_free_quotes']
        comparison = compare_live_archived_quotes(bank, wallet_free)
        if comparison != report['live_archived_comparison']:
            raise ValueError('archived comparison does not bind the selected live quotes')
        if require_route_settlements:
            for live, archived in zip(quotes, wallet_free['estimates'], strict=True):
                live_paths = [route['path'] if live['kind'] == 'EXACT_IN' else route
                              for route in live['routes']]
                if any(len(path['edges']) > 1 for path in live_paths):
                    verify_route_settlements(dict(archived, snapshotRef=reference))
                    if (quote_route_commitment(live) != quote_route_commitment(archived)
                            or live.get('routeSettlements') != archived.get('routeSettlements')):
                        raise ValueError('Solana multihop settlements differ from the archived Bank replay')
        verify_solana_native_cases(report, wallet_free)
        funded_estimates = report['router_offline_quotes']['estimates']
        native_matches = [
            live['kind'] == funded['kind']
            and quote_route_commitment(live) == quote_route_commitment(funded)
            for live, funded in zip(quotes, funded_estimates, strict=True)
        ]
        selected_rows = observed_quote_coverage({'quotes': quotes}, include_matrix=True,
                                                require_route_settlements=require_route_settlements)
        if not selected_rows:
            raise ValueError('missing coverage for the selected Bank snapshot')
        for row in selected_rows:
            quote_index = int(row['report_location'].split('/')[1])
            row['native_route_matches_live'] = native_matches[quote_index]
            row['native_report_location'] = f'native_route/cases/{quote_index}'
            row['report_location'] = f"live_router_quotes/{index}/{row['report_location']}"
        return rows + selected_rows
    elif 'snapshot_ref' in report and 'pool_id' in report and 'quotes' in report:
        if 'consecutive_windows' in report:
            windows = report['consecutive_windows']
            references = [window['snapshot_ref'] for window in windows]
            blocks = [reference['block'] for reference in references]
            heights = [block['number_or_slot'] for block in blocks]
            if (not 2 <= len(heights) <= 4 or heights != list(range(heights[0], heights[0] + len(heights)))
                    or windows[-1]['snapshot_ref'] != report['snapshot_ref']
                    or windows[-1]['quotes'] != report['quotes']
                    or any(child['parent_hash'] != parent['hash'] for parent, child in zip(blocks, blocks[1:]))):
                raise ValueError('pinned quotes do not cover consecutive verified blocks')
            scope_fields = ('online_generation', 'canonical_epoch', 'scope_hash', 'adapter_set_hash',
                            'owner_service', 'owner_assignment_version', 'writer_epoch', 'schema_version')
            if any(
                any(parent[field] != child[field] for field in scope_fields)
                or child['journal_seq'] != parent['journal_seq'] + 1
                or child['block']['timestamp_ms'] < parent['block']['timestamp_ms']
                for parent, child in zip(references, references[1:])
            ):
                raise ValueError('pinned quotes cross an owner generation or journal discontinuity')
            rows = []
            for index, window in enumerate(windows):
                checks = window['quote_checks']
                if len(checks) != 4 or len(window['quotes']) != len(checks) or any(
                    (quote['kind'], quote['grossBuyAmount'],
                     quote.get('requiredSellAmount', quote.get('consumedIn')),
                     sha(canonical(quote).encode()))
                    != (check['kind'], check['gross_buy_amount'], check['sell_amount'], check['quote_sha256'])
                    for quote, check in zip(window['quotes'], checks)
                ):
                    raise ValueError(f'pinned quote results differ from replay at block {heights[index]}')
                batch = window_coverage(dict(window, pool_id=report['pool_id']), chain,
                                        require_route_settlements=require_route_settlements)
                if missing_directions(batch):
                    raise ValueError(f'pinned quotes are incomplete at block {heights[index]}')
                for row in batch:
                    row['report_location'] = f"consecutive_windows/{index}/{row['report_location']}"
                rows.extend(batch)
            return rows
        reference = report['snapshot_ref']
        if not report['quotes'] or any(quote['snapshotRef'] != reference for quote in report['quotes']):
            raise ValueError('pinned quotes do not match the verified snapshot')
        rows = observed_quote_coverage({'quotes': report['quotes']}, include_matrix=True,
                                       require_route_settlements=require_route_settlements)
        if not rows or any(row['chain'] != chain or row['pool_id'] != report['pool_id'] for row in rows):
            raise ValueError('pinned quotes do not match the verified pool')
        return rows
    rows = observed_quote_coverage(report, include_matrix=True, require_route_settlements=require_route_settlements)
    if not rows or any(row['chain'] != chain for row in rows):
        raise ValueError('missing quote coverage or quote chain does not match the window')
    return rows


def verify_archived_evm_router(report):
    replay = report['replayed_router']
    blocks = replay['verified_blocks']
    if (replay['blocks'] != len(blocks) or replay['quotes'] != sum(len(row['amounts']) for row in blocks)
            or replay['journal_commits'] != report['snapshot_ref']['journal_seq'] - 1):
        raise ValueError('archived Router replay counters do not bind the terminal journal')
    by_sequence = {row['snapshot_ref']['journal_seq']: row for row in blocks}
    if len(by_sequence) != len(blocks):
        raise ValueError('duplicate archived Router replay sequence')
    for window in report['consecutive_windows']:
        reference = window['snapshot_ref']
        replayed = by_sequence[reference['journal_seq']]
        expected = [
            {field: check[field] for field in ('kind', 'gross_buy_amount', 'sell_amount')}
            for check in window['quote_checks']
        ]
        if replayed['snapshot_ref'] != reference or replayed['amounts'] != expected:
            raise ValueError('archived Router replay does not match the covered quote amounts')


def execute_window(name, command, directory, report_name, timeout, *, chain, required_profile=None,
                   required_pool=None, consecutive_blocks=False, slipstream_bound=False,
                   archived_evm=False, require_route_settlements=False):
    evidence = directory / name
    log = directory / (name + '.log')
    try:
        outcome = run_case(command, log, timeout)
    except OSError as error:
        return {'case': name, 'chain': chain, 'log': log.name, 'status': 'START_FAILED',
                'error': str(error)}, []
    report_path = evidence / report_name
    outcome.update(case=name, chain=chain, log=log.name)
    if outcome['status'] != 'PASSED':
        return outcome, []
    try:
        with report_path.open('rb') as artifact:
            data = artifact.read(MAX_REPORT_BYTES + 1)
        if len(data) > MAX_REPORT_BYTES:
            raise ValueError('report size limit')
        report_data = json.loads(data)
        if slipstream_bound:
            bound_path = evidence / 'bound-report.json'
            quoter_path = evidence / 'slipstream-quoter-observations.json'
            with bound_path.open('rb') as artifact:
                bound_bytes = artifact.read(MAX_REPORT_BYTES + 1)
            if len(bound_bytes) > MAX_REPORT_BYTES:
                raise ValueError('bound report size limit')
            bound = json.loads(bound_bytes)
            with quoter_path.open('rb') as artifact:
                quoter_bytes = artifact.read(MAX_REPORT_BYTES + 1)
            if len(quoter_bytes) > MAX_REPORT_BYTES:
                raise ValueError('QuoterV2 evidence size limit')
            for field, path, payload in (
                ('normal_process_report', report_path, data),
                ('slipstream_quoter_observations', quoter_path, quoter_bytes),
            ):
                reference = bound[field]
                if (reference['path'] != str(path.relative_to(ROOT))
                        or reference['sha256'] != hashlib.sha256(payload).hexdigest()):
                    raise ValueError(f'invalid static Slipstream {field} binding')
            if bound['id'] != 'base-aerodrome-slipstream' or bound['remaining']:
                raise ValueError('static Slipstream replay is not qualified')
            outcome.update(bound_report=str(bound_path.relative_to(directory)),
                           bound_report_sha256=hashlib.sha256(bound_bytes).hexdigest(),
                           quoter_report=str(quoter_path.relative_to(directory)),
                           quoter_report_sha256=hashlib.sha256(quoter_bytes).hexdigest(),
                           quoter_hash_pinned=bound['slipstream_quoter_hash_pinned'])
        if consecutive_blocks and not report_data.get('consecutive_windows'):
            raise ValueError('missing consecutive pinned quote evidence')
        if archived_evm:
            verify_archived_evm_router(report_data)
        if consecutive_blocks and required_profile in V3_PROBE_PROTOCOLS and any(
            window.get('quoter_source_count') != 2 or window.get('quoter_hash_pinned') is not True
            for window in report_data['consecutive_windows']
        ):
            raise ValueError('pinned V3 windows require two block-hash-bound quoter sources')
        if required_pool is not None and report_data.get('pool_id') != required_pool:
            raise ValueError(f'pinned quote report does not match configured pool {required_pool}')
        rows = window_coverage(report_data, chain, require_route_settlements=require_route_settlements)
        if required_profile is not None and required_pool is not None and any(
            (row['protocol'], row['pool_id']) != (required_profile, required_pool) for row in rows
        ):
            raise ValueError('pinned quote routes do not match the configured deployment')
        if required_profile is not None and missing_directions(
            row for row in rows if row['protocol'] == required_profile
        ):
            raise ValueError(f'incomplete bidirectional quotes for {required_profile}')
    except (OSError, ValueError, KeyError, TypeError) as error:
        outcome.update(status='INVALID_REPORT', report_error=str(error))
        return outcome, []
    report = str(report_path.relative_to(directory))
    outcome.update(report=report, report_sha256=hashlib.sha256(data).hexdigest(),
                   coverage_rows=len(rows))
    for row in rows:
        row.update(case=name, report=report)
    return outcome, rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('output', 'evm-parser', 'router', 'router-replay'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--solana-auditor', type=Path,
                        help='optional offline cross-check or auditor for older Solana captures')
    for name in ('solana-parser', 'solana-source', 'router-config', 'solana-requests'):
        parser.add_argument('--' + name, type=Path)
    parser.add_argument('--solana-witness', required=True)
    parser.add_argument('--additional-solana-window', nargs=3, type=Path, action='append', default=[],
                        metavar=('SOURCE', 'ROUTER_CONFIG', 'REQUESTS'),
                        help='capture another Solana scope and merge its verified quote coverage')
    parser.add_argument('--archived-solana-window', nargs=2, type=Path, action='append', default=[],
                        metavar=('CAPTURE_DIRECTORY', 'ROUTER_CONFIG'),
                        help='reverify a sealed live Solana window and merge its quote coverage')
    parser.add_argument('--archived-evm-window', nargs=3, action='append', default=[],
                        metavar=('CHAIN', 'PROTOCOL', 'CAPTURE_DIRECTORY'),
                        help='reverify a retained fixed-pool EVM window in place of its live pinned capture')
    parser.add_argument('--case-timeout', type=int, default=1200)
    parser.add_argument('--solana-capture-timeout', type=int, default=300)
    parser.add_argument('--slipstream-static-case', type=Path,
                        help='fixed Base Slipstream deployment capture directory')
    parser.add_argument('--slipstream-static-getters', type=Path,
                        help='MPT-bound getter evidence for the fixed deployment')
    slipstream_quoter = parser.add_mutually_exclusive_group()
    slipstream_quoter.add_argument('--slipstream-quoter-rpc-url', action='append', default=[],
                                   help='two Base RPC endpoints for fixed-block QuoterV2 evidence')
    slipstream_quoter.add_argument('--slipstream-quoter-report', type=Path,
                                   help='retained bound report for offline QuoterV2 reference replay')
    parser.add_argument('--require-bidirectional-coverage', action='store_true',
                        help='fail if any planned chain and protocol lacks an exact-in or exact-out direction')
    parser.add_argument('--require-same-snapshot-coverage', action='store_true',
                        help='require both modes and directions on one direct pool and snapshot per family')
    parser.add_argument('--require-configured-deployment-coverage', action='store_true',
                        help='require both directions and modes at one snapshot for each configured public probe pool')
    parser.add_argument('--evm-window-replay', type=Path,
                        default=ROOT / 'chain-parser-go/bin/replay-beacon-window',
                        help='offline EVM window verifier used for configured deployment coverage')
    lm_options = parser.add_mutually_exclusive_group()
    lm_options.add_argument('--bsc-lm-migration-proofs', type=Path,
                            help='verify retained BSC LM state proofs at both migration heights')
    lm_options.add_argument('--capture-bsc-lm-migration-proofs', action='store_true',
                            help='collect the BSC LM state proofs from XONE_BSC_LM_ARCHIVE_PROOF_RPC')
    parser.add_argument('--require-bidirectional-multihop-coverage', action='store_true',
                        help='require both directions and modes on multi-hop quotes for every planned combination')
    parser.add_argument('--require-bidirectional-cross-protocol-coverage', action='store_true',
                        help='require both directions and modes across protocol families on multi-family launch chains')
    parser.add_argument('--require-solana-native-route-coverage', action='store_true',
                        help='require matching live quotes and original-program replay in both modes and directions on one pool and Bank per protocol')
    parser.add_argument('--require-route-settlements', action='store_true',
                        help='require per-hop settlement amounts and units for multihop quotes')
    args = parser.parse_args()
    lm_endpoint = None
    if args.capture_bsc_lm_migration_proofs:
        lm_endpoint = os.environ.get('XONE_BSC_LM_ARCHIVE_PROOF_RPC', '').strip()
        try:
            endpoint = urlsplit(lm_endpoint)
            valid_endpoint = endpoint.scheme == 'https' and endpoint.hostname and not endpoint.fragment
        except ValueError:
            valid_endpoint = False
        if not valid_endpoint:
            parser.error('BSC LM proof capture requires an HTTPS XONE_BSC_LM_ARCHIVE_PROOF_RPC endpoint')
    run_window = partial(execute_window, require_route_settlements=args.require_route_settlements)
    primary_solana = (args.solana_source, args.router_config, args.solana_requests)
    if any(primary_solana) and not all(primary_solana):
        parser.error('--solana-source, --router-config and --solana-requests must be supplied together')
    solana_windows = list(args.additional_solana_window)
    if all(primary_solana):
        solana_windows.insert(0, primary_solana)
    if not solana_windows and not args.archived_solana_window:
        parser.error('at least one live or archived Solana window is required')
    if solana_windows and args.solana_parser is None:
        parser.error('live Solana windows require --solana-parser')
    if solana_windows and not 1 <= args.solana_capture_timeout < args.case_timeout:
        parser.error('the case timeout must exceed the Solana capture timeout')
    directory = args.output.resolve()
    static_slipstream = bool(args.slipstream_static_case or args.slipstream_static_getters
                             or args.slipstream_quoter_rpc_url or args.slipstream_quoter_report)
    if static_slipstream:
        if (args.slipstream_static_case is None or args.slipstream_static_getters is None
                or (args.slipstream_quoter_report is None
                    and not valid_quoter_sources(args.slipstream_quoter_rpc_url))):
            parser.error('static Slipstream requires the capture, getter evidence and either a retained report or two distinct HTTPS RPC hosts')
        if not directory.is_relative_to((ROOT / 'integration/artifacts/local').resolve()):
            parser.error('static Slipstream requires output under integration/artifacts/local')
    targets = json.loads((ROOT / 'integration/config/chain-targets.json').read_text())['targets']
    pinned_archives = {}
    for name, protocol, source in args.archived_evm_window:
        target = targets.get(name, {})
        probes = [target.get('public_pool_probe', {}), *target.get('additional_public_pool_probes', {}).values()]
        probe = next((probe for probe in probes if probe.get('protocol') == protocol), None)
        if target.get('family') != 'evm' or probe is None or (name, protocol) in pinned_archives:
            parser.error(f'expected a unique configured EVM probe for {name}/{protocol}')
        pinned_archives[name, protocol] = (Path(source).resolve(), probe)
    directory.mkdir(mode=0o700)
    outcomes, observations = [], []
    lm_migration = None
    if args.bsc_lm_migration_proofs is not None:
        lm_migration = verify_bsc_lm_migration(
            args.evm_window_replay, args.bsc_lm_migration_proofs, directory, args.case_timeout)
    elif lm_endpoint is not None:
        try:
            source = capture_bsc_lm_migration(lm_endpoint, directory)
        except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired):
            # RPC failures can contain the private endpoint or upstream credentials.
            lm_migration = {'status': 'CAPTURE_FAILED'}
        else:
            lm_migration = verify_bsc_lm_migration(args.evm_window_replay, source, directory, args.case_timeout)
            lm_migration['input'] = source.name
    for case in EVM_CASES:
        command = [sys.executable, str(TOOLS / 'r02_public_factory_process.py'),
                   '--case', case, '--parser-bin', str(args.evm_parser.resolve()),
                   '--router-bin', str(args.router.resolve()), '--restart-owner',
                   '--capture-directory', str(directory / case)]
        outcome, rows = run_window(case, command, directory, 'report.json', args.case_timeout,
                                       chain=CASES[case].chain)
        outcomes.append(outcome)
        observations.extend(rows)
    for (name, protocol), (source, probe) in pinned_archives.items():
        case = f'archived-pinned-{name}-{protocol}'
        evidence = directory / case
        evidence.mkdir(mode=0o700)
        command = [sys.executable, str(TOOLS / 'public_evm_window.py'),
                   '--chain', name, '--pool-protocol', protocol, '--quote-blocks', '2',
                   '--replay-binary', str(args.evm_window_replay.resolve()),
                   '--quote-binary', str(args.router.resolve()),
                   '--replay-directory', str(source),
                   '--replay-quote-report', str(evidence / 'verified-quotes.json')]
        if protocol in V3_PROBE_PROTOCOLS:
            command.append('--require-dual-quoter')
        outcome, rows = run_window(
            case, command, directory, 'verified-quotes.json', args.case_timeout,
            chain=targets[name]['chain_key'], required_profile=protocol, required_pool=probe['pool'],
            consecutive_blocks=True, archived_evm=True,
        )
        outcomes.append(outcome)
        observations.extend(rows)
    if (args.require_configured_deployment_coverage or args.require_bidirectional_coverage
            or args.require_same_snapshot_coverage):
        for name, target in targets.items():
            if target['family'] != 'evm' or 'public_pool_probe' not in target:
                continue
            probes = (target['public_pool_probe'], *target.get('additional_public_pool_probes', {}).values())
            for probe in sorted(probes, key=lambda probe: probe['protocol']):
                protocol = probe['protocol']
                if (name, protocol) in pinned_archives:
                    continue
                if not args.require_configured_deployment_coverage:
                    family = next((f for f in target['planned_protocols'] if matches_profile(f, protocol)), None)
                    if family is None:
                        continue
                    chain = target['chain_key']
                    if args.require_same_snapshot_coverage:
                        if all(cell['observed'] for cell in same_snapshot_cells(chain, family, observations)):
                            continue
                    elif not missing_directions(row for row in observations if row['chain'] == chain
                                                and matches_profile(family, row['protocol'])):
                        continue
                case = f'pinned-{name}-{protocol}'
                command = [sys.executable, str(TOOLS / 'public_evm_window.py'),
                           '--chain', name, '--pool-protocol', protocol,
                           '--go-binary', str(args.evm_parser.resolve()),
                           '--replay-binary', str(args.evm_window_replay.resolve()),
                           '--quote-binary', str(args.router.resolve()),
                           '--quote-blocks', '2',
                           '--capture-directory', str(directory / case)]
                if protocol in V3_PROBE_PROTOCOLS:
                    command.append('--require-dual-quoter')
                outcome, rows = run_window(
                    case, command, directory, 'verified-quotes.json', args.case_timeout,
                    chain=target['chain_key'], required_profile=protocol, required_pool=probe['pool'],
                    consecutive_blocks=True,
                )
                outcomes.append(outcome)
                observations.extend(rows)
    if static_slipstream:
        case = 'r01-public-base-slipstream-static'
        command = [sys.executable, str(TOOLS / 'r01_public_catalog_evm_normal.py'),
                   '--case-directory', str(args.slipstream_static_case.resolve()),
                   '--probe', str(args.slipstream_static_getters.resolve()),
                   '--parser-bin', str(args.evm_parser.resolve()),
                   '--router-bin', str(args.router.resolve()),
                   '--out', str(directory / case), '--check-slipstream-exact-out']
        if args.slipstream_quoter_report is not None:
            command.extend(('--slipstream-quoter-report', str(args.slipstream_quoter_report.resolve())))
        else:
            for url in args.slipstream_quoter_rpc_url:
                command.extend(('--slipstream-quoter-rpc-url', url))
        outcome, rows = run_window(case, command, directory, 'report.json', args.case_timeout,
                                       chain='evm:8453', required_profile='aerodrome-slipstream', slipstream_bound=True)
        outcomes.append(outcome)
        observations.extend(rows)
    for index, (source, router_config, requests) in enumerate(solana_windows):
        case = 'solana' if index == 0 else f'solana-{index + 1}'
        command = [sys.executable, str(TOOLS / 'r01_public_catalog_solana_bank.py'), 'capture-native-archive',
                   '--parser', str(args.solana_parser.resolve()),
                   '--source', str(source.resolve()), '--witness-endpoint', args.solana_witness,
                   '--router-replay', str(args.router_replay.resolve()), '--router-config', str(router_config.resolve()),
                   '--quote-requests', str(requests.resolve()), '--live-router', str(args.router.resolve()),
                   '--witness-transaction-metadata',
                   '--output', str(directory / case), '--timeout', str(args.solana_capture_timeout)]
        if args.solana_auditor is not None:
            command.extend(('--auditor', str(args.solana_auditor.resolve())))
        outcome, rows = run_window(case, command, directory, 'evidence.json', args.case_timeout,
                                       chain='solana:mainnet-beta')
        outcomes.append(outcome)
        observations.extend(rows)
    for index, (capture, router_config) in enumerate(args.archived_solana_window, start=1):
        case = f'solana-archive-{index}'
        command = [sys.executable, str(TOOLS / 'r01_public_catalog_solana_bank.py'), 'replay-native-capture',
                   '--capture-directory', str(capture.resolve()),
                   '--witness-endpoint', args.solana_witness, '--router-replay', str(args.router_replay.resolve()),
                   '--router-config', str(router_config.resolve()), '--output', str(directory / case)]
        if args.solana_auditor is not None:
            command.extend(('--auditor', str(args.solana_auditor.resolve())))
        outcome, rows = run_window(case, command, directory, 'evidence.json', args.case_timeout,
                                       chain='solana:mainnet-beta')
        outcomes.append(outcome)
        observations.extend(rows)
    result = summarize(targets, observations)
    result['windows'] = outcomes
    if lm_migration is not None:
        result['bsc_lm_migration_proofs'] = lm_migration
    evidence_index = directory / 'quote-coverage.jsonl'
    with evidence_index.open('x', encoding='utf-8') as index:
        for row in observations:
            index.write(json.dumps(row, separators=(',', ':')) + '\n')
    result['coverage_evidence_index'] = evidence_index.name
    result['route_settlements_required'] = args.require_route_settlements
    result['bidirectional_coverage_required'] = args.require_bidirectional_coverage
    result['same_snapshot_coverage_required'] = args.require_same_snapshot_coverage
    result['configured_deployment_coverage_required'] = args.require_configured_deployment_coverage
    result['bidirectional_multihop_coverage_required'] = args.require_bidirectional_multihop_coverage
    result['bidirectional_cross_protocol_coverage_required'] = args.require_bidirectional_cross_protocol_coverage
    result['solana_native_route_coverage_required'] = args.require_solana_native_route_coverage
    (directory / 'summary.json').write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    windows_passed = all(row['status'] == 'PASSED' for row in outcomes)
    coverage_passed = not args.require_bidirectional_coverage or result['bidirectional_coverage_complete']
    matrix_passed = not args.require_same_snapshot_coverage or result['same_snapshot_matrix']['complete']
    deployments_passed = (not args.require_configured_deployment_coverage
                          or result['configured_deployment_coverage_complete'])
    multihop_passed = (not args.require_bidirectional_multihop_coverage
                       or result['bidirectional_multihop_coverage_complete'])
    cross_protocol_passed = (not args.require_bidirectional_cross_protocol_coverage
                             or result['bidirectional_cross_protocol_coverage_complete'])
    solana_native_passed = (not args.require_solana_native_route_coverage
                            or result['solana_native_route_coverage_complete'])
    lm_passed = lm_migration is None or lm_migration['status'] == 'PASSED'
    return 0 if all((windows_passed, lm_passed, coverage_passed, matrix_passed, deployments_passed, multihop_passed,
                     cross_protocol_passed, solana_native_passed)) else 1


if __name__ == '__main__':
    raise SystemExit(main())
