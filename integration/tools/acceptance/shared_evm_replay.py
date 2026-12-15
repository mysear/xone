#!/usr/bin/env python3
"""Replay seven pinned V3 archives and optionally one Solana archive through one Router."""
import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import ExitStack, contextmanager
from copy import deepcopy
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import subprocess
import tempfile
import threading
import time

from configuration import ROOT, config_for, save_config
from grid_parity import bind, compare, fixed_input_digest, read, require
from quote_window_coverage import QUOTE_DIRECTIONS
from r01_fixed_evm_replay import DEPLOYMENTS
from r01_public_catalog import read_blob
from r01_public_catalog_evm_normal import StageFixedRPC, validate_cache, validate_probe
from r01_public_catalog_evm_process import captured_calls, free_port, read_http

CHAINS = ('evm:1', 'evm:56', 'evm:10', 'evm:137', 'evm:8453', 'evm:42161', 'evm:43114')
OUTAGE = 'CONTROLLED_SOURCE_OUTAGE'
FIXED_AGE_MS = 315360000000
JOINT_TIMEOUT_MS = 1500
JOINT_TTL_MS = 5000


class Source(StageFixedRPC):
    def __init__(self, directory, capture, probe):
        row = capture['catalog_row']
        super().__init__(ROOT / row['directory'], captured_calls(capture), capture['public_batches'],
                         directory, probe.get('storage_reads', []))
        self.offline = threading.Event()

    def dispatch(self, method, params):
        if self.offline.is_set():
            raise ValueError(OUTAGE)
        return super().dispatch(method, params)


def inputs(reports, dual_chain=None):
    grid, grid_hash = read(reports.parent / 'fixed_evm_capability_grid.json')
    oracle_path = reports.parent / 'matrix.json.evidence/v3.json'
    if not oracle_path.exists():
        oracle_path = reports.parent / 'final-matrix.json.evidence/v3.json'
    oracle, oracle_hash = read(oracle_path)
    require(not oracle['errors'] and oracle['grid_sha256'] == grid_hash, 'VM_GRID_BINDING')
    cases = {}
    for entry in DEPLOYMENTS:
        if not entry.name.endswith('-v3'):
            continue
        report, digest = read(reports / entry.name / 'report.json')
        fixed_input_digest(entry.name, report)
        snapshot = report['parser_baseline']['body']
        pool, = snapshot['pools']
        key = pool['chain_key']
        require(key not in cases and snapshot['reference']['block']['number_or_slot'] == entry.height,
                'DUPLICATE_CHAIN_OR_WRONG_HEIGHT')
        capture = json.loads(read_blob(ROOT, report['capture']))
        probe = json.loads(read_blob(ROOT, capture['getter_execution']))
        validate_probe(probe)
        validate_cache(capture, probe)
        row = capture['catalog_row']
        source = Source((ROOT / report['capture']['path']).parent, capture, probe)
        require(row['id'] == entry.name and key == 'evm:' + str(row['chain_id'])
                and row['pool'] == pool['pool_id'] and source.genesis['hash'] == row['genesis_hash']
                and source.header['hash'] == snapshot['reference']['block']['hash']
                and source.height == entry.height, 'SOURCE_IDENTITY:' + key)
        cases[key] = dict(source=source, pool=capture['pool_config'], baseline=snapshot, rows=[],
                          sample=(entry.name, digest, pool, snapshot['reference'],
                                  report['quote_request'], entry.amount))
        if key == dual_chain:
            cases[key]['secondary'] = Source((ROOT / report['capture']['path']).parent, capture, probe)
        recorded = [dict(request=report['quote_request'], reply=report['quote']),
                    report['process_reverse_exact_in'], *report['process_exact_out']]
        for proof in oracle['rows']:
            if proof['archive_id'] == entry.name:
                index = proof['index']
                require(type(index) is int and 0 <= index < len(grid['rows']), 'VM_INDEX')
                request = grid['rows'][index]['request']
                original, = [r for r in recorded if r['request'] == request]
                recorded.remove(original)
                check_amounts(request, original['reply'], cases[key]['sample'], proof)
                cases[key]['rows'].append((request, proof))
        require(not recorded and len(cases[key]['rows']) == 4, 'VM_COVERAGE:' + key)
    require(set(cases) == set(CHAINS), 'SEVEN_CHAIN_SCOPE')
    return cases, dict(grid=grid_hash, oracle=oracle_hash, oracle_path=str(oracle_path.relative_to(reports.parent)))


@contextmanager
def service(binary, name, chains, root, out, token, parser=None, *, instance=None, solana=None):
    directory = root / name
    cfg = config_for(name, directory, token, free_port())
    cfg['service']['mode'] = 'rpc'
    cfg['chains'] = deepcopy(chains)
    cfg['history']['enabled'] = False
    cfg['control'].update(backend='disabled', dsn_file='', instance_id=instance or 'shared-' + name)
    url = 'http://' + cfg['api']['listen']
    cfg['journal'].update(transport='http-development', source_urls=[parser or url],
                          poll_interval_ms=250, request_timeout_ms=10000, max_payload_bytes=16 << 20)
    if parser:
        if solana:
            require(parser != solana.url, 'SHARED_PARSER_ENDPOINT')
            cfg['chains'].append(deepcopy(solana.chain))
            urls = [parser, solana.url]
            cfg['journal'].update(source_urls=urls, source_auth_tokens=dict.fromkeys(urls, token),
                                  request_timeout_ms=15000, max_payload_bytes=32 << 20)
            cfg['startup']['max_baseline_age_ms'] = FIXED_AGE_MS
        for chain in cfg['chains']:
            chain.update(rpc_urls=[], pools=[])
        cfg['routing'].update(max_hops=1, max_splits=1, max_state_age_ms=cfg['startup']['max_baseline_age_ms'],
                              quote_ttl_ms=JOINT_TTL_MS if solana else 60000, route_activation_cost='0')
        cfg['api'].update(quote_timeout_ms=JOINT_TIMEOUT_MS if solana else 10000,
                          quote_concurrency=len(cfg['chains']))
    path = save_config(directory / 'config', cfg)
    with (out / (name + '.log')).open('xb') as log:
        proc = subprocess.Popen([binary, '--config', path], cwd=ROOT / name, stdout=log, stderr=subprocess.STDOUT)
        try:
            yield url, proc
            require(proc.poll() is None, name + ' exited')
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(8)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


def check_amounts(request, reply, sample, proof):
    pool = sample[2]
    result = {}
    family = bind(dict(request=request, response=reply['body'], http_status=reply['status']),
                  {(pool['chain_key'], pool['pool_id']): sample}, result)
    compare(result, family, [('v3', proof)])
    return result


def quote_reply(router, token, request):
    path = {'EXACT_IN': '/v1/quote', 'EXACT_OUT': '/v1/quote-exact-out'}[request['kind']]
    return read_http(router + path, token, request)


def timed_quote(router, token, request):
    started = time.monotonic_ns()
    reply = quote_reply(router, token, request)
    finished = time.monotonic_ns()
    return reply, dict(started_ns=started, finished_ns=finished, elapsed_ns=finished - started)


def check_rejection(case, parser, router, token, *, wait_for_outage=False, before_quotes=None):
    key = case['baseline']['reference']['block']['chain_key']
    path = '/internal/chains/' + key
    deadline = time.monotonic() + 60
    while True:
        baseline = read_http(parser + path + '/baseline', token)
        state = read_http(router + path + '/status', token)
        if baseline['status'] == state['status'] == 503:
            require(baseline['body']['error'] == state['body']['error'] == 'CHAIN_NOT_READY',
                    'UNEXPECTED_REJECTION')
            break
        require(wait_for_outage and time.monotonic() < deadline,
                f'EXPECTED_REJECTION:{key} parser={baseline["status"]} router={state["status"]}')
        time.sleep(.25)
    return rejected_quotes(case, router, token, before_quotes=before_quotes)


def rejected_quotes(case, router, token, *, before_quotes=None):
    key = case['baseline']['reference']['block']['chain_key']
    rejected = []
    if before_quotes:
        before_quotes()
    for request, _ in case['rows']:
        reply, timing = timed_quote(router, token, request)
        require(reply['status'] == 503 and reply['body']['error'] == 'CHAIN_NOT_READY',
                f'STALE_QUOTE_ACCEPTED:{key}:{request["kind"]}:{request["sellToken"]}')
        rejected.append(dict(kind=request['kind'], sell_token=request['sellToken'], reply=reply, **timing))
    require(len({(r['kind'], r['sell_token']) for r in rejected}) == 4, 'REJECTION_COVERAGE')
    return dict(ready=False, rejected=rejected)


def grid_check(case, baseline, status, router, token, *, before_quotes=None):
    ref = baseline['reference']
    key = ref['block']['chain_key']
    require(baseline == case['baseline'], 'ARCHIVED_BASELINE_MISMATCH:' + key)
    rows = []
    if before_quotes:
        before_quotes()
    for request, proof in case['rows']:
        reply, timing = timed_quote(router, token, request)
        require(reply['status'] == 200, f'QUOTE:{key}:{reply}')
        quote = reply['body']
        require(quote['quoteViewId'] == status['quote_view_id'] and quote['graphVersion'] == status['graph_version']
                and quote['executionBindingHash'] and quote['planHash'] and quote['quoteId']
                and quote['verification']['level'] == 'INDICATIVE', 'QUOTE_IDENTITY:' + key)
        result = check_amounts(request, reply, case['sample'], proof)
        rows.append(dict(result, quote_id=quote['quoteId'], plan_hash=quote['planHash'], **timing))
    require({(r['kind'], r['zero_for_one']) for r in rows} == set(QUOTE_DIRECTIONS), 'QUOTE_DIRECTIONS')
    return rows


def common_window(observations):
    # Only count simultaneous HTTP requests, excluding gaps between cells and VM work.
    groups = [obs['rows'] if obs['ready'] else obs['rejected'] for obs in observations.values()]
    for start in sorted({row['started_ns'] for rows in groups for row in rows}):
        finish = min(max((r['finished_ns'] for r in rows if r['started_ns'] <= start), default=0)
                     for rows in groups)
        if finish > start:
            return dict(started_ns=start, finished_ns=finish, elapsed_ns=finish - start)
    raise ValueError('NO_COMMON_QUOTE_WINDOW')


def recovery_case(case):
    # The development journal revokes once, then commits a new baseline at
    # the same fixed block. Everything else, including canonical epoch, is pinned.
    baseline = deepcopy(case['baseline'])
    ref = baseline['reference']
    ref['journal_seq'] += 2
    ref['online_generation'] += 1
    ref['writer_epoch'] += 1
    sample = case['sample']
    return dict(case, baseline=baseline, sample=(*sample[:3], ref, *sample[4:]))


def phase_evidence(phase, sources, offsets):
    evidence = []
    for rpc, offset in zip(sources, offsets, strict=True):
        rows = rpc.trace[offset:]
        errors = [r['error']['message'] for r in rows if r['error']]
        require(all(m == OUTAGE for m in errors), 'UNEXPECTED_RPC_ERROR:' + phase)
        pinned = sum(r['method'] == 'eth_getBlockByNumber' and r['params'] == [hex(rpc.height), False]
                     and not r['error'] for r in rows)
        evidence.append(dict(requests=len(rows), injected_errors=len(errors), pinned_headers=pinned,
                             identity_ok=sum(r['method'] == 'eth_chainId' and not r['error'] for r in rows),
                             identity_failed=sum(r['method'] == 'eth_chainId' and bool(r['error']) for r in rows)))
    primary, secondary = evidence
    if phase == 'offline':
        require(all(e['identity_failed'] for e in evidence), 'BOTH_OUTAGES_REQUIRED')
    elif phase == 'single_source':
        # A failed eth_chainId quarantines the secondary before confirmEVMBlock.
        require(primary['identity_ok'] and primary['pinned_headers'] and secondary['identity_failed']
                and secondary['requests'] == secondary['injected_errors'],
                'SINGLE_SOURCE_NOT_ISOLATED')
    elif phase == 'recovered':
        # confirmEVMBlock checks both the candidate and the prior anchor.
        require(all(e['identity_ok'] and e['pinned_headers'] >= 2 for e in evidence), 'MISSING_DUAL_CONFIRMATION')
    else:
        require(all(e['identity_ok'] for e in evidence), 'MISSING_DUAL_IDENTITY')
    return dict(primary=primary, secondary=secondary)


@contextmanager
def held_baselines(parser, token):
    # This replacement starts after recovery, while all seven blocks are fixed.
    # Hold actual owner responses until the healthy peer has served quotes.
    paths = {'/internal/chains/' + key + '/baseline': key for key in CHAINS}
    pending, release = threading.Event(), threading.Event()
    refs = {}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path not in paths or self.headers.get('Authorization') != 'Bearer ' + token:
                self.send_error(403)
                return
            reply = read_http(parser + self.path, token)
            if reply['status'] != 200:
                self.send_error(502)
                return
            refs.setdefault(paths[self.path], reply['body']['reference'])
            pending.set()
            if not release.wait(15):
                self.send_error(504)
                return
            data = json.dumps(reply['body']).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}', pending, release, refs
        finally:
            release.set()
            server.shutdown()
            thread.join()


def replica_match(primary, replica, phase):
    require(set(primary) == set(replica) == set(CHAINS), 'INCOMPLETE_REPLICA_SCOPE')
    for key, row in primary.items():
        other = replica[key]
        require(row['ready'] == other['ready'] and
                (not row['ready'] or row['reference'] == other['reference']),
                f'REPLICA_MISMATCH:{phase}:{key}')


def replay(cases, args):
    token = secrets.token_urlsafe(32)
    fault = args.fault_chain
    source = cases[fault]['source']
    sources = [source]
    if args.recover_in_place:
        sources.append(cases[fault]['secondary'])
    with ExitStack() as stack:
        chains = []
        for key, case in cases.items():
            rpc = case['source']
            urls = []
            for endpoint in sources if key == fault else [rpc]:
                server = endpoint.serve()
                stack.callback(server.server_close)
                stack.callback(server.shutdown)
                urls.append(f'http://127.0.0.1:{server.server_port}')
            if key == fault:
                require(len(set(urls)) == len(sources), 'FAULT_ENDPOINT_COUNT')
                fault_urls = urls
            chains.append(dict(key=key, owner_service='chain-parser-go', assignment_version=1,
                               genesis_hash=rpc.genesis['hash'], rpc_urls=urls,
                               pools=[case['pool']], confirmation_tag='finalized', auto_reorg_window=128))
        def start(out):
            processes = stack.enter_context(ExitStack())
            root = Path(processes.enter_context(tempfile.TemporaryDirectory(prefix='xone-shared-evm-')))
            parser, owner = processes.enter_context(service(args.go_parser, 'chain-parser-go', chains, root, out, token))
            solana = None
            if args.solana_parser:
                from shared_solana_case import solana_case
                solana = processes.enter_context(solana_case(args.solana_parser, args.solana_case, root, out, token))
            router, consumer = processes.enter_context(service(
                args.router, 'dex-router', chains, root, out, token, parser, solana=solana))
            return processes, parser, owner, router, consumer, root, solana

        processes, parser, owner, router, consumer, root, solana = start(args.out)

        def start_peer(lifetime, label, source_url):
            out = args.out / label
            out.mkdir()
            directory = Path(lifetime.enter_context(tempfile.TemporaryDirectory(prefix='xone-replica-')))
            require(not any(directory.iterdir()), 'REPLICA_STATE_NOT_EMPTY')
            endpoint, proc = lifetime.enter_context(service(
                args.router, 'dex-router', chains, directory, out, token, source_url, instance=label))
            require(endpoint != router and proc.pid != consumer.pid, 'SHARED_REPLICA')
            identity = dict(owner_pid=owner.pid, router_pid=proc.pid, state_directory=directory.name,
                            started_empty=True, instance=label, log=label + '/dex-router.log')
            return (endpoint, proc), identity

        def observe(key, phase, peer=None, *, immediate=False, before_quotes=None):
            endpoint, proc = peer or (router, consumer)
            if solana and key == solana.chain['key']:
                if phase in ('initial', 'cold_restart'):
                    solana.ready(endpoint)
                row = solana.observe(endpoint, before_quotes=before_quotes)
                require(row['ready'] and row['parser_pid'] == solana.pid and len(row['rows']) == 4,
                        'SOLANA_OBSERVATION:' + phase)
                return row
            path = '/internal/chains/' + key
            deadline = time.monotonic() + 60
            while True:
                require(owner.poll() is None and proc.poll() is None, 'PROCESS_EXIT:' + key)
                if phase in ('offline', 'single_source') and key == fault:
                    return check_rejection(cases[key], parser, endpoint, token, before_quotes=before_quotes)
                baseline = read_http(parser + path + '/baseline', token)
                state = read_http(endpoint + path + '/status', token)
                if baseline['status'] == state['status'] == 200 and state['body']['ready']:
                    if state['body']['snapshot_ref'] == baseline['body']['reference']:
                        break
                if immediate or time.monotonic() >= deadline:
                    raise RuntimeError(f'{phase}:{key} baseline={baseline["status"]} router={str(state)[:450]}')
                time.sleep(.25)
            status = state['body']
            require(status['scope_pool_count'] == 1 and status['chain_key'] == key, 'ROUTER_SCOPE')
            case = recovery_case(cases[key]) if phase == 'recovered' and key == fault else cases[key]
            return dict(ready=True, reference=status['snapshot_ref'], view=status['quote_view_id'],
                        rows=grid_check(case, baseline['body'], status, endpoint, token, before_quotes=before_quotes))

        result = dict(owner_pid=owner.pid, router_pid=consumer.pid, fault_chain=fault)
        scope = CHAINS
        if solana:
            scope += (solana.chain['key'],)
            require(len(set(scope)) == 8, 'JOINT_SCOPE')
            result['joint'] = dict(solana_case=args.solana_case, solana_pid=solana.pid,
                                   quote_timeout_ms=JOINT_TIMEOUT_MS, quote_ttl_ms=JOINT_TTL_MS,
                                   fixed_archive_max_age_ms=FIXED_AGE_MS, windows={})
        with ThreadPoolExecutor(max_workers=len(scope)) as pool:
            def observe_all(stage, peer=None, *, immediate=False):
                if solana:
                    gate = threading.Barrier(len(scope), timeout=90)
                    jobs = {k: pool.submit(observe, k, stage, before_quotes=gate.wait) for k in scope}
                    try:
                        for job in as_completed(jobs.values()):
                            job.result()
                    finally:
                        gate.abort()
                    observations = {key: job.result() for key, job in jobs.items()}
                    result['joint']['windows'][stage] = common_window(observations)
                    return observations
                return dict(zip(CHAINS, pool.map(lambda key: observe(key, stage, peer, immediate=immediate), CHAINS)))

            if args.rebuild_replica:
                lifetime = processes.enter_context(ExitStack())
                peer, original = start_peer(lifetime, 'replica-original', parser)
                rebuild = result['replica'] = dict(scope='local HTTP development journal', original=original)

            phases = ['initial', 'offline', 'single_source']
            if args.recover_in_place:
                phases.append('recovered')
                result['recovery'] = dict(scope='two local endpoints, same fixed-height archive',
                                          independent_providers=False, rpc_urls=fault_urls, phases={})
            for phase in [*phases, 'cold_restart']:
                offsets = [0 if phase == 'initial' else len(rpc.trace) for rpc in sources]
                if phase == 'offline':
                    with (args.out / 'chain-parser-go.log').open() as log:
                        log.seek(0, 2)
                        for rpc in sources:
                            rpc.offline.set()
                        check_rejection(cases[fault], parser, router, token, wait_for_outage=True)
                        if args.rebuild_replica:
                            check_rejection(cases[fault], parser, peer[0], token, wait_for_outage=True)
                        if args.recover_in_place:
                            result['outage_error'] = wait_rejection(
                                log, fault, expected='RPC_IDENTITY_NO_HEALTHY_PROVIDER',
                                check_unavailable=lambda: observe(fault, 'offline'))
                if phase == 'single_source':
                    with (args.out / 'chain-parser-go.log').open() as log:
                        log.seek(0, 2)
                        source.offline.clear()
                        result['reanchor_error'] = wait_rejection(
                            log, fault,
                            check_unavailable=lambda: observe(fault, 'single_source'))
                if phase == 'recovered':
                    sources[1].offline.clear()
                if phase == 'cold_restart':
                    processes.close()
                    cold = args.out / phase
                    cold.mkdir()
                    processes, parser, owner, router, consumer, root, solana = start(cold)
                    if solana:
                        require(solana.pid != result['joint']['solana_pid'] and solana.chain['key'] == scope[-1],
                                'INVALID_SOLANA_RESTART')
                        result['joint']['cold_solana_pid'] = solana.pid
                    result.update(cold_owner_pid=owner.pid, cold_router_pid=consumer.pid)
                result[phase] = observe_all(phase)
                if phase in ('offline', 'single_source'):
                    observe(fault, phase)
                if args.rebuild_replica and phase in ('initial', 'offline'):
                    rebuild[phase] = observe_all(phase, peer)
                    replica_match(result[phase], rebuild[phase], phase)
                    if phase == 'offline':
                        lifetime.close()
                        require(peer[1].poll() is not None, 'REPLICA_NOT_STOPPED')
                        original['exit_code'] = peer[1].returncode
                if args.rebuild_replica and phase == 'recovered':
                    with held_baselines(parser, token) as (relay, pending, release, refs), ExitStack() as replacement:
                        rebuilt, identity = start_peer(replacement, 'replica-rebuilt', relay)
                        require(identity['router_pid'] != original['router_pid'] and
                                identity['state_directory'] != original['state_directory'], 'REUSED_REPLICA')
                        rebuild['replacement'] = identity
                        require(pending.wait(15), 'NO_REPLICA_BASELINE_REQUEST')
                        start_ns = time.monotonic_ns()
                        try:
                            rebuild['cold_rejection'] = rejected_quotes(cases[fault], rebuilt[0], token)
                            rebuild['healthy_during'] = observe_all(phase, immediate=True)
                            require(rebuilt[1].poll() is None, 'REPLICA_EXIT_DURING_REBUILD')
                            rebuild['held_baselines'] = sorted(refs)
                            rebuild['hold_ns'] = time.monotonic_ns() - start_ns
                        finally:
                            release.set()
                        rebuild['rebuilt'] = observe_all(phase, rebuilt)
                        rebuild['healthy_after'] = observe_all(phase, immediate=True)
                        replica_match(rebuild['healthy_after'], rebuild['rebuilt'], phase)
                        require(refs == {k: v['reference'] for k, v in rebuild['rebuilt'].items()},
                                'REPLICA_SOURCE_MISMATCH')
                        rebuild['owner_references'] = refs.copy()
                if args.recover_in_place:
                    require(owner.poll() is None and consumer.poll() is None, 'PROCESS_EXIT:' + phase)
                    evidence = phase_evidence(phase, sources, offsets)
                    identity = dict(owner_pid=owner.pid, router_pid=consumer.pid, state_directory=root.name)
                    if solana:
                        identity.update(solana_pid=solana.pid, source_urls=[parser, solana.url])
                    records = result['recovery']['phases']
                    if phase in ('offline', 'single_source', 'recovered'):
                        require(identity == records['initial']['processes'], 'RESTART_DURING_RECOVERY')
                    if phase == 'cold_restart':
                        require(root.name != records['initial']['processes']['state_directory'], 'REUSED_COLD_STATE')
                    records[phase] = dict(processes=identity, endpoints=evidence)
                print(phase, 'passed', flush=True)
        result['rpc'] = {}
        for key, case in cases.items():
            trace = case['source'].trace
            errors = [r['error']['message'] for r in trace if r['error']]
            require(bool(errors) == (key == fault) and all(m == OUTAGE for m in errors), 'RPC_ERRORS:' + key)
            require(any(r['method'] == 'eth_call' and not r['error'] for r in trace), 'MISSING_GETTERS:' + key)
            result['rpc'][key] = dict(requests=len(trace), injected_errors=len(errors))
        return result


def wait_rejection(log, key, *, expected='FORK_INDEPENDENT_PROVIDER_REQUIRED', check_unavailable=None):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        pos = log.tell()
        line = log.readline()
        if not line.endswith('\n'):
            log.seek(pos)
            if check_unavailable:
                check_unavailable()
            time.sleep(.25)
            continue
        event = json.loads(line)
        fields = event.get('fields', {})
        if event.get('event') != 'chain_sync_failed':
            continue
        if fields.get('chain_key') == key and fields.get('error_code') == expected:
            return fields['error_code']
    raise RuntimeError(f'MISSING_REJECTION:{key}:{expected}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('go-parser', 'router', 'reports', 'out'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--fault-chain', choices=CHAINS, default='evm:8453')
    parser.add_argument('--solana-parser', type=Path,
                        help='run a Rust Solana owner alongside Go in the single Router recovery window')
    parser.add_argument('--solana-case', choices=('cpmm', 'clmm', 'orca'))
    parser.add_argument('--recover-in-place', action='store_true',
                        help='restore two local endpoints of the same fixed archive before cold restart')
    parser.add_argument('--rebuild-replica', action='store_true',
                        help='rebuild a second Router from the recovered owner while the first serves quotes')
    args = parser.parse_args()
    if bool(args.solana_parser) != bool(args.solana_case):
        parser.error('--solana-parser and --solana-case must be specified together')
    if args.solana_parser and (not args.recover_in_place or args.rebuild_replica):
        parser.error('joint replay requires --recover-in-place and a single Router without --rebuild-replica')
    if args.rebuild_replica and not args.recover_in_place:
        parser.error('--rebuild-replica requires --recover-in-place')
    args.go_parser = args.go_parser.resolve(strict=True)
    args.router = args.router.resolve(strict=True)
    paths = [args.go_parser, args.router]
    if args.solana_parser:
        args.solana_parser = args.solana_parser.resolve(strict=True)
        paths.append(args.solana_parser)
        require(len({p.name for p in paths}) == len(paths), 'DUPLICATE_BINARY_NAME')
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    cases, pins = inputs(args.reports, args.fault_chain if args.recover_in_place else None)
    binaries = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in paths}
    report = replay(cases, args)
    require(all(hashlib.sha256(p.read_bytes()).hexdigest() == binaries[p.name] for p in paths),
            'BINARY_CHANGED')
    report.update(passed=True, production_ready=False, binaries=binaries, inputs=pins,
                  scope='offline fixed V3 blocks with retained getter and VM evidence, HTTP development journal',
                  tool_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest())
    if args.solana_parser:
        report['scope'] += ', one fixed Solana archive and local native quote comparison'
        solana_tool = Path(__file__).with_name('shared_solana_case.py')
        report['solana_tool_sha256'] = hashlib.sha256(solana_tool.read_bytes()).hexdigest()
    (args.out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    main()
