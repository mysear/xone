#!/usr/bin/env python3
"""Replay seven pinned V3 archives in one Go owner and one Router, with a chain outage."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from copy import deepcopy
import hashlib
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
    oracle, oracle_hash = read(reports.parent / 'matrix.json.evidence/v3.json')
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
    return cases, dict(grid=grid_hash, oracle=oracle_hash)


@contextmanager
def service(binary, name, chains, root, out, token, parser=None):
    directory = root / name
    cfg = config_for(name, directory, token, free_port())
    cfg['service']['mode'] = 'rpc'
    cfg['chains'] = deepcopy(chains)
    cfg['history']['enabled'] = False
    cfg['control'].update(backend='disabled', dsn_file='', instance_id='shared-' + name)
    url = 'http://' + cfg['api']['listen']
    cfg['journal'].update(transport='http-development', source_urls=[parser or url],
                          poll_interval_ms=250, request_timeout_ms=10000, max_payload_bytes=16 << 20)
    if parser:
        for chain in cfg['chains']:
            chain.update(rpc_urls=[], pools=[])
        cfg['routing'].update(max_hops=1, max_splits=1, max_state_age_ms=cfg['startup']['max_baseline_age_ms'],
                              quote_ttl_ms=60000, route_activation_cost='0')
        cfg['api'].update(quote_timeout_ms=10000, quote_concurrency=len(chains))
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


def check_rejection(case, parser, router, token, *, wait_for_outage=False):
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
    rejected = []
    for request, _ in case['rows']:
        reply = quote_reply(router, token, request)
        require(reply['status'] == 503 and reply['body']['error'] == 'CHAIN_NOT_READY',
                f'STALE_QUOTE_ACCEPTED:{key}:{request["kind"]}:{request["sellToken"]}')
        rejected.append(dict(kind=request['kind'], sell_token=request['sellToken'], reply=reply))
    require(len({(r['kind'], r['sell_token']) for r in rejected}) == 4, 'REJECTION_COVERAGE')
    return dict(ready=False, rejected=rejected)


def grid_check(case, baseline, status, router, token):
    ref = baseline['reference']
    key = ref['block']['chain_key']
    require(baseline == case['baseline'], 'ARCHIVED_BASELINE_MISMATCH:' + key)
    rows = []
    for request, proof in case['rows']:
        reply = quote_reply(router, token, request)
        require(reply['status'] == 200, f'QUOTE:{key}:{reply}')
        quote = reply['body']
        require(quote['quoteViewId'] == status['quote_view_id'] and quote['graphVersion'] == status['graph_version']
                and quote['executionBindingHash'] and quote['planHash'] and quote['quoteId']
                and quote['verification']['level'] == 'INDICATIVE', 'QUOTE_IDENTITY:' + key)
        result = check_amounts(request, reply, case['sample'], proof)
        rows.append(dict(result, quote_id=quote['quoteId'], plan_hash=quote['planHash']))
    require({(r['kind'], r['zero_for_one']) for r in rows} == set(QUOTE_DIRECTIONS), 'QUOTE_DIRECTIONS')
    return rows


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
            router, consumer = processes.enter_context(service(args.router, 'dex-router', chains, root, out, token, parser))
            return processes, parser, owner, router, consumer, root

        processes, parser, owner, router, consumer, root = start(args.out)

        def observe(key, phase):
            path = '/internal/chains/' + key
            deadline = time.monotonic() + 60
            while True:
                require(owner.poll() is None and consumer.poll() is None, 'PROCESS_EXIT:' + key)
                if phase in ('offline', 'single_source') and key == fault:
                    return check_rejection(cases[key], parser, router, token)
                baseline = read_http(parser + path + '/baseline', token)
                state = read_http(router + path + '/status', token)
                if baseline['status'] == state['status'] == 200 and state['body']['ready']:
                    if state['body']['snapshot_ref'] == baseline['body']['reference']:
                        break
                if time.monotonic() >= deadline:
                    raise RuntimeError(f'{phase}:{key} baseline={baseline["status"]} router={str(state)[:450]}')
                time.sleep(.25)
            status = state['body']
            require(status['scope_pool_count'] == 1 and status['chain_key'] == key, 'ROUTER_SCOPE')
            case = recovery_case(cases[key]) if phase == 'recovered' and key == fault else cases[key]
            return dict(ready=True, reference=status['snapshot_ref'], view=status['quote_view_id'],
                        rows=grid_check(case, baseline['body'], status, router, token))

        result = dict(owner_pid=owner.pid, router_pid=consumer.pid, fault_chain=fault)
        with ThreadPoolExecutor(max_workers=len(cases)) as pool:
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
                    processes, parser, owner, router, consumer, root = start(cold)
                    result.update(cold_owner_pid=owner.pid, cold_router_pid=consumer.pid)
                result[phase] = dict(zip(CHAINS, pool.map(lambda key: observe(key, phase), CHAINS)))
                if phase in ('offline', 'single_source'):
                    observe(fault, phase)
                if args.recover_in_place:
                    require(owner.poll() is None and consumer.poll() is None, 'PROCESS_EXIT:' + phase)
                    evidence = phase_evidence(phase, sources, offsets)
                    identity = dict(owner_pid=owner.pid, router_pid=consumer.pid, state_directory=root.name)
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
    parser.add_argument('--recover-in-place', action='store_true',
                        help='restore two local endpoints of the same fixed archive before cold restart')
    args = parser.parse_args()
    args.go_parser = args.go_parser.resolve(strict=True)
    args.router = args.router.resolve(strict=True)
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    cases, pins = inputs(args.reports, args.fault_chain if args.recover_in_place else None)
    binaries = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in (args.go_parser, args.router)}
    report = replay(cases, args)
    require(all(hashlib.sha256(p.read_bytes()).hexdigest() == binaries[p.name] for p in (args.go_parser, args.router)),
            'BINARY_CHANGED')
    report.update(passed=True, production_ready=False, binaries=binaries, inputs=pins,
                  scope='offline fixed V3 blocks with retained getter and VM evidence, HTTP development journal',
                  tool_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest())
    (args.out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    main()
