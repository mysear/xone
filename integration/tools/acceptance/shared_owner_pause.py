"""Suspend only the test-owned Solana parser while both Routers keep serving EVM."""
from contextlib import contextmanager
import os
import signal
import time

from grid_parity import require
from joint_quote_window import digest
from r01_public_catalog_evm_process import read_http


SCOPE = 'Local eight-chain Solana owner pause with two live Routers'
REPLICAS = ('primary', 'original')


@contextmanager
def stopped_owner(bank, evidence):
    process = bank.process
    require(process.pid == bank.pid and process.poll() is None, 'PAUSE_OWNER_EXITED')
    try:
        process.send_signal(signal.SIGSTOP)
        deadline = time.monotonic() + 5
        while True:
            # Only wait for this fixture's child. A signal request alone is
            # insufficient evidence that the parser actually stopped.
            pid, status = os.waitpid(process.pid, os.WUNTRACED | os.WNOHANG)
            if pid:
                require(pid == process.pid and os.WIFSTOPPED(status)
                        and os.WSTOPSIG(status) == signal.SIGSTOP, 'PAUSE_OWNER_NOT_STOPPED')
                break
            require(time.monotonic() < deadline, 'PAUSE_OWNER_STOP_TIMEOUT')
            time.sleep(.01)
        evidence['stopped_ns'] = time.monotonic_ns()
        yield
    finally:
        evidence['resumed_ns'] = time.monotonic_ns()
        if process.poll() is None:
            process.send_signal(signal.SIGCONT)


def observe_status(bank, routers, token, *, pending):
    path = '/internal/chains/' + bank.chain['key'] + '/status'
    deadline = time.monotonic() + 45
    observed = {}
    while len(observed) < len(REPLICAS):
        for name in REPLICAS:
            if name in observed:
                continue
            url, process = routers[name]
            require(bank.process.poll() is None and process.poll() is None, 'PAUSE_PROCESS_EXIT')
            response = read_http(url + path, token)
            body = response.get('body')
            if (response['status'] == 503 and isinstance(body, dict)
                    and body.get('error') == 'CHAIN_NOT_READY'):
                require(not pending, 'PAUSE_NO_PENDING_WINDOW')
                observed[name] = time.monotonic_ns()
            else:
                require(response['status'] == 200 and isinstance(body, dict)
                        and body.get('chain_key') == bank.chain['key'] and body.get('ready') is True,
                        'PAUSE_UNEXPECTED_STATUS')
                if pending:
                    observed[name] = time.monotonic_ns()
        if len(observed) < len(REPLICAS):
            require(time.monotonic() < deadline, 'PAUSE_OWNER_TIMEOUT')
            time.sleep(.1)
    return observed


def validate_publications(initial, resumed, journal, *, require_republication):
    ref = initial['reference']
    require(ref['journal_seq'] == ref['online_generation'] == 1
            and ref['writer_epoch'] == ref['canonical_epoch'] == 1
            and len(initial['pools']) == 1, 'PAUSE_INITIAL_PUBLICATION')
    require(isinstance(journal, list) and len(journal) in ((3,) if require_republication else (1, 3)),
            'PAUSE_JOURNAL_LENGTH')
    publications = [('ONLINE_BASELINE_COMMIT', ref)]
    if len(journal) == 3:
        publications.extend([('ONLINE_SCOPE_REVOKED', dict(ref, journal_seq=2)),
                             ('ONLINE_BASELINE_COMMIT', dict(ref, journal_seq=3, online_generation=2))])
    require(digest(resumed) == digest(dict(initial, reference=publications[-1][1])), 'PAUSE_BASELINE_DRIFT')
    for row, (kind, reference) in zip(journal, publications, strict=True):
        record_id = '/'.join(str(reference[k]) for k in ('online_generation', 'journal_seq'))
        expected = dict(reference=reference, kind=kind, pools=initial['pools'], payload_hash=digest(initial['pools']),
                        record_id=ref['block']['chain_key'] + '/' + record_id)
        require(digest(row) == digest(expected), 'PAUSE_JOURNAL_MISMATCH')


@contextmanager
def stop_for_probe(bank, evidence, during_rpc):
    if not during_rpc:
        with stopped_owner(bank, evidence):
            yield
        return
    fixture = bank.fixture
    fixture.arm_refresh.set()
    try:
        require(fixture.refresh_started.wait(15), 'PAUSE_RPC_NOT_OBSERVED')
        with stopped_owner(bank, evidence):
            fixture.release_refresh.set()
            yield
    finally:
        fixture.release_refresh.set()


def exercise(bank, routers, token, batch, *, during_rpc=False):
    evidence = {}
    with stop_for_probe(bank, evidence, during_rpc):
        for name in REPLICAS:
            batch(name, 'pending', 0)
        evidence['pending_ready_ns'] = observe_status(bank, routers, token, pending=True)
        evidence['unready_ns'] = observe_status(bank, routers, token, pending=False)
        for name in REPLICAS:
            batch(name, 'paused', 0)
    owner = bank.owner_recovery(require_republication=during_rpc)
    evidence['ready_ns'] = {}
    for name in REPLICAS:
        router, proc = routers[name]
        bank.ready(router, router_pid=proc.pid, after_pause=True)
        evidence['ready_ns'][name] = time.monotonic_ns()
    for name in REPLICAS:
        batch(name, 'resumed', 0)
    require(bank.process.poll() is None and all(p.poll() is None for _, p in routers.values()),
            'PAUSE_PROCESS_EXIT')
    return evidence, owner


def check_stationary_sources(active):
    from shared_update_active import _fills, verify_rows, wave_requests

    # This scenario deliberately holds Base and BSC at the starting block.
    # Keep the same independent fill checks as the three-block replay.
    require(not active.missed.is_set() and active.index == 0, 'PAUSE_ACTIVE_SOURCE')
    for key, snapshots in active.snapshots.items():
        require(len(snapshots) == 1 and not active.units[key] and len(active.observations[key]) == 8,
                'PAUSE_ACTIVE_COVERAGE')
        requests = active.requests[key]
        fills = [_fills(key, snapshots[0], requests)]
        for rows, views, wave in active.observations[key]:
            verify_rows(rows, snapshots, views, wave_requests(requests, wave), fills)
    return dict(snapshots=active.snapshots, views=active.views)
