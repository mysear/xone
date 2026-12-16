#!/usr/bin/env python3
"""Check eight-chain FAST quotes during owner updates or a Solana owner pause."""
import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import ExitStack
import hashlib
import json
from pathlib import Path
import secrets
import signal
import tempfile
import threading
import time

from grid_parity import require
from r01_public_catalog_evm_process import read_http
from shared_evm_replay import CHAINS, common_window, grid_check, inputs, replica_match, service
from shared_solana_case import bound_window, solana_case
from shared_quote_burst import QuoteBurst


MOVING = ('evm:8453', 'evm:56')
ROUTER_REQUESTS_PER_MINUTE = 10000


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def synced(pool, scope, observe, action):
    gate = threading.Barrier(len(scope), action=action, timeout=90)
    jobs = {key: pool.submit(observe, key, gate.wait) for key in scope}
    try:
        for job in as_completed(jobs.values()):
            job.result()
    finally:
        gate.abort()
    return {key: job.result() for key, job in jobs.items()}


def crash_original(proc):
    # Give the released clients a chance to dispatch. Only measured request
    # intervals can establish overlap, not the delay or the barrier itself.
    time.sleep(.003)
    require(proc.poll() is None, 'UPDATE_ORIGINAL_EXITED_BEFORE_CRASH')
    sent = time.monotonic_ns()
    proc.kill()
    code = proc.wait(timeout=8)
    stopped = time.monotonic_ns()
    require(code == -signal.SIGKILL, 'UPDATE_CRASH_EXIT')
    return dict(pid=proc.pid, signal_ns=sent, exit_code=code), stopped


def update(step, batch, active, wait, report, pool, *, original=None):
    if original is not None:
        require(step == 1 and original.pid == report['logs']['original']['pid']
                and original.poll() is None, 'UPDATE_CRASH_TARGET')
    batch('primary', 'updating', step)

    def consume():
        wait()
        return time.monotonic_ns()

    def release():
        nonlocal pending, crash
        report['advances_ns'].append(time.monotonic_ns())
        active.advance()
        pending = pool.submit(consume)
        if original is not None:
            crash = pool.submit(crash_original, original)

    pending = crash = None
    # Advance exactly once, when all eight clients reach the second wave.
    try:
        released = batch('primary', 'updating', step, release)
    finally:
        # Join before the service context can clean up the same child, even
        # if a request failed after release.
        if crash is not None:
            report['crash'], report['stopped_ns'] = crash.result()
    if original is not None:
        sent = report['crash']['signal_ns']
        require(any(call['started_ns'] < sent < call['finished_ns']
                    for obs in released.values() for row in obs['rows']
                    for call in (row, row.get('bound')) if call is not None), 'UPDATE_NO_CRASH_OVERLAP')
    while not pending.done():
        batch('primary', 'updating', step)
    report['consumed_ns'].append(pending.result())
    if original is not None:
        require(report['advances_ns'][0] < sent < report['stopped_ns'] < report['consumed_ns'][0],
                'UPDATE_CRASH_ORDER')
    return batch('primary', 'stable', step)


def verify_step(observations, blocks, stage, step):
    for key in MOVING:
        rows = observations[key]['rows']
        heights = [blocks[key].index(row['reference']['block']) for row in rows]
        allowed = (step - 1, step) if stage == 'updating' else (step,)
        require(len(rows) == 4 and all(n in allowed for n in heights) and heights == sorted(heights),
                'UPDATE_ORDER:' + key)


def rebuild_load(batch, wait_ready, report, pool):
    """Keep the primary serving all chains until the replacement has caught up."""
    def ready():
        wait_ready()
        return time.monotonic_ns()

    first = len(report['waves'])
    pending = pool.submit(ready)
    try:
        while not pending.done():
            batch('primary', 'rebuilding', 2)
    finally:
        # Do not tear down either Router while the readiness probe is in flight.
        end = pending.result()
    report['rebuild_ready_ns'] = end
    require(any(max(w['window']['started_ns'], report['rebuilt_ns']) < min(w['window']['finished_ns'], end)
                for w in report['waves'][first:]), 'UPDATE_NO_REBUILD_OVERLAP')


def run(args, cases):
    from shared_update_active import Active
    token = secrets.token_urlsafe(32)
    report = dict(waves=[], logs={}, advances_ns=[], consumed_ns=[], solana_case=args.solana_case, debug=args.debug,
                  router_requests_per_minute=ROUTER_REQUESTS_PER_MINUTE)
    if args.exact_out_first:
        report['exact_out_first'] = True
    if args.distinct_requests:
        report['distinct_requests'] = True
    if args.sync_bound_start:
        report['sync_bound_start'] = True
    if args.sync_worker_start:
        report['sync_worker_start'] = True

    def sample(phase):
        if args.pebble:
            from shared_update_pebble import collect
            report.setdefault('pebble', []).append(collect(parser, phase))
        if args.rocksdb:
            from shared_update_rocksdb import collect as collect_rocksdb
            report.setdefault('rocksdb', []).append(collect_rocksdb(bank, phase))

    def sample_router(name):
        if args.quote_metrics:
            from shared_update_quote_metrics import collect
            report.setdefault('quote_metrics', {})[name] = collect(name, *routers[name])

    with ExitStack() as stack:
        active = Active(stack, args)
        chains = list(active.chains)
        require({c['key'] for c in chains} == set(MOVING), 'UPDATE_SOURCES')
        # Both sources replay locally. Each attempt must fit in the shared 10 s journal timeout.
        for chain in chains:
            chain['rpc_retry']['attempt_timeout_ms'] = 9000
        fixed = {k: v for k, v in cases.items() if k not in MOVING}
        if args.exact_out_first:
            fixed = {key: dict(case, rows=sorted(case['rows'], key=lambda pair: pair[0]['kind'] != 'EXACT_OUT'))
                     for key, case in fixed.items()}
        for key, case in fixed.items():
            rpc = case['source']
            server = rpc.serve()
            stack.callback(server.server_close)
            stack.callback(server.shutdown)
            chains.append(dict(key=key, owner_service='chain-parser-go', assignment_version=1,
                               genesis_hash=rpc.genesis['hash'], rpc_urls=[f'http://127.0.0.1:{server.server_port}'],
                               pools=[case['pool']], confirmation_tag='finalized', auto_reorg_window=128))
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='xone-update-')))
        parser, owner = stack.enter_context(service(args.go_parser, 'chain-parser-go', chains, root, args.out, token,
                                                    debug=args.debug))
        bank = stack.enter_context(solana_case(args.solana_parser, args.solana_case, root, args.out, token,
                                               pause_during_rpc=args.pause_during_rpc))
        report.update(owner_pid=owner.pid, solana_pid=bank.pid)
        scope = (*CHAINS, bank.chain['key'])
        require(len(set(scope)) == 8 and len(fixed) == 5, 'UPDATE_SCOPE')
        clients = stack.enter_context(ThreadPoolExecutor(max_workers=len(scope)))
        waiter = stack.enter_context(ThreadPoolExecutor(max_workers=2 if args.crash_during_update else 1))
        routers = {}
        targets = [{k: c[k] for k in ('key', 'genesis_hash', 'owner_service', 'assignment_version',
                                        'confirmation_tag', 'auto_reorg_window')} for c in chains]

        def start(lifetime, name, *, load=False):
            out = args.out if name == 'primary' else args.out / name
            if out != args.out:
                out.mkdir()
            state = Path(lifetime.enter_context(tempfile.TemporaryDirectory(prefix='xone-update-router-')))
            require(not any(state.iterdir()) and all(state.name != row['state_directory']
                    for row in report['logs'].values()), 'UPDATE_REUSED_STATE')
            router, proc = lifetime.enter_context(service(args.router, 'dex-router', targets, state, out, token,
                                                         parser, instance=name, solana=bank, debug=args.debug,
                                                         expect_crash=args.crash_during_update and name == 'original',
                                                         requests_per_minute=ROUTER_REQUESTS_PER_MINUTE))
            require(proc.pid not in {p.pid for _, p in routers.values()}, 'UPDATE_REUSED_PID')
            routers[name] = (router, proc)
            report['logs'][name] = dict(path=str((out / 'dex-router.log').relative_to(args.out)),
                                        pid=proc.pid, state_directory=state.name)
            if load:
                # Only this thread manages the process lifetime and SolanaCase
                # caches. The waiter reads status and baselines over HTTP.
                def wait_ready():
                    for key in scope:
                        baseline(key, router, proc, True)

                rebuild_load(batch, wait_ready, report, waiter)
            bank.ready(router, router_pid=proc.pid)

        def baseline(key, router, proc, startup):
            path = '/internal/chains/' + key
            source = bank.url if key == bank.chain['key'] else parser
            deadline = time.monotonic() + 80
            while True:
                require(owner.poll() is None and proc.poll() is None, 'UPDATE_SERVICE_EXIT:' + key)
                base = read_http(source + path + '/baseline', token)
                state = read_http(router + path + '/status', token)
                if base['status'] == state['status'] == 200:
                    status = state['body']
                    if status['ready'] and status['snapshot_ref'] == base['body']['reference']:
                        require(status['scope_pool_count'] == 1 and status['chain_key'] == key, 'UPDATE_SCOPE:' + key)
                        return base['body'], status
                require(startup and time.monotonic() < deadline, 'UPDATE_NOT_READY:' + key)
                time.sleep(.2)

        cancelled = threading.Event()
        stack.callback(cancelled.set)

        def wait():
            router, proc = routers['primary']

            def alive():
                require(not cancelled.is_set(), 'UPDATE_CANCELLED')
                require(all(p.poll() is None for p in (owner, proc, bank.process)), 'UPDATE_PROCESS_EXIT')

            active.wait(parser, router, token, alive=alive)

        def batch(name, stage, step, action=None):
            router, proc = routers[name]
            number = len(report['waves'])
            wave = number if args.distinct_requests else None
            startup = (stage in ('initial', 'restored') and name != 'primary') or number == 0
            burst = QuoteBurst(router, scope, action) if args.sync_worker_start else None

            def observe(key, before):
                if key == bank.chain['key']:
                    if stage == 'paused':
                        before()
                        return bank.rejected(router, capture_request_id=True, exact_out_first=args.exact_out_first)
                    return bank.observe(router, router_pid=proc.pid, before_quotes=before,
                                        exact_out_first=args.exact_out_first, wave=wave,
                                        sync_bound_start=args.sync_bound_start, burst=burst)
                if key in MOVING:
                    if startup:
                        baseline(key, router, proc, True)
                    return active.observe(key, router, token, before, wave=wave, burst=burst)
                snapshot, status = baseline(key, router, proc, startup)
                return dict(ready=True, reference=status['snapshot_ref'], view=status['quote_view_id'],
                            rows=grid_check(fixed[key], snapshot, status, router, token,
                                            before_quotes=before, wave=number, burst=burst))

            observations = synced(clients, CHAINS if stage == 'pending' else scope, observe,
                                  burst.release if burst else action)
            verify_step(observations, active.blocks, stage, step)
            # The fast 503s need only be inside the confirmed outage. The
            # seven healthy chains must still have overlapping HTTP calls.
            window_rows = ({key: observations[key] for key in CHAINS} if stage == 'paused' else observations)
            report['waves'].append(dict(router=name, stage=stage, step=step, observations=observations,
                                        window=bound_window(window_rows) if args.sync_bound_start
                                        else common_window(window_rows)))
            print(number, name, stage, step, flush=True)
            return observations

        start(stack, 'primary')
        with ExitStack() as original:
            start(original, 'original')
            wait()
            replica_match(batch('primary', 'initial', 0), batch('original', 'initial', 0), 'initial', scope)
            sample('initial')
            sample_router('original')
            if args.owner_pause:
                from shared_owner_pause import exercise
                if args.pause_during_rpc:
                    report['pause_during_rpc'] = True
                report['owner_pause'], report['solana_owner'] = exercise(
                    bank, routers, token, batch, during_rpc=args.pause_during_rpc)
            elif args.crash_during_update:
                update(1, batch, active, wait, report, waiter, original=routers['original'][1])
                sample('stable_1')
        require(routers['original'][1].poll() is not None, 'UPDATE_ORIGINAL_STILL_RUNNING')
        if not args.owner_pause:
            if not args.crash_during_update:
                report['stopped_ns'] = time.monotonic_ns()
            for step in ((2,) if args.crash_during_update else (1, 2)):
                update(step, batch, active, wait, report, waiter)
                sample(f'stable_{step}')
            report['rebuilt_ns'] = time.monotonic_ns()
            start(stack, 'rebuilt', load=args.rebuild_load)
            replica_match(batch('primary', 'restored', 2), batch('rebuilt', 'restored', 2), 'restored', scope)
            sample('restored')
            sample_router('primary')
            sample_router('rebuilt')
    if args.owner_pause:
        from shared_owner_pause import check_stationary_sources
        report['active'] = check_stationary_sources(active)
        report['solana_owner']['log_sha256'] = digest(args.out / 'chain-parser-rust.log')
    else:
        report['active'] = active.finish()
    for case in fixed.values():
        trace = case['source'].trace
        require(any(r['method'] == 'eth_call' for r in trace) and all(not r['error'] for r in trace),
                'UPDATE_STATIC_RPC')
    for entry in report['logs'].values():
        entry['sha256'] = digest(args.out / entry['path'])
    return report


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    for name in ('reports', 'go-parser', 'router', 'solana-parser', 'out', 'bsc-archive',
                 'base-directory', 'word-archive'):
        cli.add_argument('--' + name, type=Path, required=True)
    cli.add_argument('--solana-case', choices=('cpmm', 'clmm', 'orca'), required=True)
    cli.add_argument('--exact-out-first', action='store_true',
                     help='issue both ExactOut directions before ExactIn on all eight chains')
    cli.add_argument('--sync-bound-start', action='store_true',
                     help='align EVM requests with the first bound Solana quote after its estimate')
    cli.add_argument('--sync-worker-start', action='store_true',
                     help='preconnect loopback HTTP clients and dispatch first bound quotes together')
    cli.add_argument('--distinct-requests', action='store_true',
                     help='vary requests by wave and require independent computation in every Router trace')
    cli.add_argument('--debug', action='store_true', help='enable Go and Router source diagnostics')
    cli.add_argument('--pebble', action='store_true', help='sample Go parser storage metrics after each stable phase')
    cli.add_argument('--rocksdb', action='store_true', help='sample Rust parser storage metrics after each stable phase')
    cli.add_argument('--quote-metrics', action='store_true', help='sample each Router after its last quote wave')
    cli.add_argument('--rebuild-load', action='store_true',
                     help='continue eight-chain primary quotes until the replacement has all eight baselines')
    cli.add_argument('--crash-during-update', action='store_true',
                     help='kill the local original Router during the first advance (POSIX)')
    cli.add_argument('--owner-pause', action='store_true',
                     help='instead pause and resume the local Solana parser with both Routers live (POSIX)')
    cli.add_argument('--pause-during-rpc', action='store_true',
                     help='stop during getMultipleAccounts and require a revocation followed by republication')
    for name in ('bsc-sha256', 'word-sha256'):
        cli.add_argument('--' + name, required=True)
    args = cli.parse_args()
    if args.sync_worker_start and not args.sync_bound_start:
        cli.error('--sync-worker-start requires --sync-bound-start')
    if args.crash_during_update:
        if not hasattr(signal, 'SIGKILL') or args.owner_pause or not args.rebuild_load or not args.distinct_requests:
            cli.error('--crash-during-update requires POSIX, --rebuild-load, --distinct-requests and no --owner-pause')
    if args.pause_during_rpc and not args.owner_pause:
        cli.error('--pause-during-rpc requires --owner-pause')
    if args.owner_pause:
        if args.sync_bound_start:
            cli.error('--sync-bound-start requires a healthy Solana owner throughout the capture')
        if args.rebuild_load or args.pebble or args.rocksdb or args.quote_metrics:
            cli.error('--owner-pause cannot use update/rebuild metrics or --rebuild-load')
        args.distinct_requests = True
    args.go_parser = args.go_parser.resolve(strict=True)
    args.router = args.router.resolve(strict=True)
    args.solana_parser = args.solana_parser.resolve(strict=True)
    paths = [args.go_parser, args.router, args.solana_parser]
    binaries = {p.name: digest(p) for p in paths}
    require(len(binaries) == 3, 'DUPLICATE_BINARY_NAME')
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    cases, pins = inputs(args.reports)
    report = run(args, cases)
    require(all(digest(p) == binaries[p.name] for p in paths), 'UPDATE_BINARY_CHANGED')
    report.update(passed=True, production_ready=False, inputs=pins, binaries=binaries,
                  scope='Local eight-chain archive replay with Base and BSC updates via HTTP development journal',
                  tool_sha256=digest(Path(__file__)))
    if args.owner_pause:
        from shared_owner_pause import SCOPE
        from shared_owner_pause_audit import audit_capture
        report['scope'] = SCOPE
        audit_capture(args.out, report)
    elif args.distinct_requests:
        # Check identities and actual computation after the timed window, before
        # publishing the capture. SLO thresholds remain a separate offline gate.
        from shared_update_latency import audit_capture
        audit_capture(args.out, report, require_distinct_requests=True)
    with (args.out / 'report.json').open('x') as stream:
        json.dump(report, stream, sort_keys=True)


if __name__ == '__main__':
    main()
