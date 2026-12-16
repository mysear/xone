"""Match both Router logs to a local eight-chain Solana owner pause and recovery."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re

from grid_parity import digest, parse_json, read, require
from quote_window_coverage import QUOTE_DIRECTIONS
from r01_public_catalog_solana_process import observe_window_scope
from shared_evm_replay import CHAINS, common_window
from shared_replay_latency import SCOPE, SOLANA, identity
from shared_update_latency import LOGS
import shared_update_quality as quality


ROUTERS = ('primary', 'original')
STAGES = ('initial', 'pending', 'paused', 'resumed')
LOCAL = 'Local eight-chain Solana owner pause with two live Routers'


def _bounds(pause):
    def pair(key):
        times = pause[key]
        require(times.keys() == set(ROUTERS) and all(type(t) is int for t in times.values()), 'PAUSE_TIMES')
        return min(times.values()), max(times.values())

    stopped, resumed = pause['stopped_ns'], pause['resumed_ns']
    pending, unready, ready = (pair(k) for k in ('pending_ready_ns', 'unready_ns', 'ready_ns'))
    require(type(stopped) is type(resumed) is int and
            0 < stopped < pending[0] <= pending[1] < unready[0] <= unready[1] < resumed < ready[0],
            'PAUSE_ORDER')
    return dict(initial=(0, stopped), pending=(stopped, pending[0]),
                paused=(unready[1], resumed), resumed=(ready[1], 1 << 64))


def _traces(directory, name, descriptor, seen):
    require(descriptor['path'] == LOGS[name], 'PAUSE_LOG_PATH')
    raw = (directory / LOGS[name]).read_bytes()
    require(digest(raw) == descriptor['sha256'], 'PAUSE_LOG_DIGEST')
    for line in raw.splitlines():
        event = parse_json(line)
        if event['event'] != 'quote_trace':
            continue
        row = event['fields']
        duration = row['duration_ns']['total']
        require(row['verification'] == 'FAST' and type(duration) is int and duration > 0
                and row['request_id'] and row['request_id'] not in seen, 'PAUSE_TRACE')
        seen.add(row['request_id'])
        # Before view admission a rejected request has no snapshot or quote id.
        if row['http_status'] == 503:
            require(row['error_code'] == 'CHAIN_NOT_READY' and row['outcome'] == 'state'
                    and not {'quote_id', 'snapshot_ref', 'quote_view_id', 'graph_version', 'requestHash'} & row.keys()
                    and re.fullmatch('[0-9a-f]{32}', row['request_id']), 'PAUSE_503')
            yield row['request_id']
            continue
        require(row['http_status'] == 200 and row['outcome'] == 'success'
                and row['estimate'] is (row.get('quote_id') is None), 'PAUSE_SUCCESS')
        for stage in ('search', 'math', 'allocation'):
            elapsed = row['duration_ns'][stage]
            require(type(elapsed) is int and 0 < elapsed <= duration, 'PAUSE_CACHED')
        ref = row['snapshot_ref']
        graph = row['graph_version'] if ref['block']['chain_key'] == SOLANA else None
        if ref['block']['chain_key'] == SOLANA:
            require(type(graph) is int and 0 < graph < 1 << 64, 'PAUSE_TRACE_GRAPH')
        yield identity(ref, row['quote_view_id'], row['kind'], row['requestHash'], row.get('quote_id')), graph


def _interval(row, previous, upper):
    start, end = row['started_ns'], row['finished_ns']
    require(type(start) is type(end) is type(row['elapsed_ns']) is int
            and previous <= start < end <= upper and end - start == row['elapsed_ns'], 'PAUSE_INTERVAL')
    return end


def _grid(rows, exact_out_first):
    require(len(rows) == 4 and all(type(r['zero_for_one']) is bool for r in rows)
            and {(r['kind'], r['zero_for_one']) for r in rows} == set(QUOTE_DIRECTIONS), 'PAUSE_GRID')
    if exact_out_first:
        require([r['kind'] for r in rows] == ['EXACT_OUT'] * 2 + ['EXACT_IN'] * 2, 'PAUSE_GRID_ORDER')


def _rejections(state, pool, lower, upper, exact_out_first):
    require(state['ready'] is False and 'rows' not in state, 'PAUSE_READY')
    _grid(state['rejected'], exact_out_first)
    order = sorted(QUOTE_DIRECTIONS, key=lambda pair: (pair[0] == 'EXACT_OUT') != exact_out_first)
    require([(r['kind'], r['zero_for_one']) for r in state['rejected']] == order, 'PAUSE_REJECTION_ORDER')
    for row in state['rejected']:
        req = quality.quote_grid_request(pool, row['zero_for_one'], row['kind'] == 'EXACT_OUT')
        require(row['sell_token'] == req['sellToken'] and row['buy_token'] == req['buyToken']
                and row['request_sha256'] == quality.digest(req)
                and row['reply'] == dict(status=503, body=dict(error='CHAIN_NOT_READY')), 'PAUSE_REJECTION')
        lower = _interval(row, lower, upper)
    return lower


def _cases(report):
    active = report['active']
    cases = {}
    for key in quality.MOVING:
        snapshots, views = active['snapshots'][key], active['views'][key]
        snapshot, = snapshots
        require(views == [quality.digest(snapshot['reference'])], 'PAUSE_ACTIVE_VIEW')
        requests = quality.active._requests(key, snapshot, exact_out_first=report.get('exact_out_first', False))
        cases[key] = snapshots, views, requests, [quality.active._fills(key, snapshot, requests)]
    return cases


def _owner_history(directory, owner, force_revoke):
    first, last = owner['initial'], owner['resumed']
    ref = first['reference']
    require(first['source'] == 'RPC_CONTEXT_SLOT_ACCOUNTS' and not first['history_gaps']
            and ref['owner_service'] == 'chain-parser-rust'
            and all(type(ref[k]) is int and ref[k] == 1 for k in (
                'journal_seq', 'online_generation', 'writer_epoch', 'canonical_epoch',
                'owner_assignment_version', 'schema_version')), 'PAUSE_OWNER_INITIAL')
    revoked = len(owner['journal']) == 3
    require(type(force_revoke) is bool and (revoked or not force_revoke), 'PAUSE_EXPECTED_REVOCATION')
    entries = [('ONLINE_BASELINE_COMMIT', ref)]
    if revoked:
        entries.extend([('ONLINE_SCOPE_REVOKED', dict(ref, journal_seq=2)),
                        ('ONLINE_BASELINE_COMMIT', dict(ref, journal_seq=3, online_generation=2))])
    require(quality.digest(last) == quality.digest(dict(first, reference=entries[-1][1])), 'PAUSE_OWNER_RESUMED')
    pools = first['pools']
    expected = [dict(kind=kind, reference=r, pools=pools, payload_hash=quality.digest(pools),
                     record_id=f"{SOLANA}/{r['online_generation']}/{r['journal_seq']}") for kind, r in entries]
    require(quality.digest(owner['journal']) == quality.digest(expected), 'PAUSE_JOURNAL')

    raw = (directory / 'chain-parser-rust.log').read_bytes()
    require(digest(raw) == owner['log_sha256'], 'PAUSE_OWNER_LOG_DIGEST')
    events = []
    for line in raw.splitlines():
        event = parse_json(line)
        name = event['event']
        if name == 'block_pipeline_trace':
            if event['fields'].get('outcome') != 'error':
                continue
        elif name not in ('baseline_committed', 'scope_revoked', 'chain_sync_failed'):
            continue
        fields = event['fields']
        require(event['service'] == 'chain-parser-rust' and fields['chain_key'] == SOLANA, 'PAUSE_OWNER_LOG_CHAIN')
        if name == 'baseline_committed':
            require(fields['source'] == first['source'], 'PAUSE_OWNER_LOG_SOURCE')
            events.append((name, fields['journal_seq'], fields['online_generation']))
        elif name == 'block_pipeline_trace':
            # make_configs sets 15 s for both the HTTP client and the outer
            # baseline deadline. Either timeout may surface first after SIGCONT.
            elapsed = fields.get('duration_us')
            require(fields.get('stage') == 'baseline' and fields.get('error_code') == 'PIPELINE_FAILED'
                    and fields.get('reorg') is False and type(elapsed) is int and 15_000_000 <= elapsed < 1 << 64,
                    'PAUSE_OWNER_LOG_TIMEOUT')
            events.append((name,))
        elif name == 'chain_sync_failed':
            require(fields['error_code'] in ('BASELINE_DEADLINE', 'RPC_NETWORK'), 'PAUSE_OWNER_LOG_HISTORY')
            events.append((name,))
        else:
            events.append((name,))
    expected_events = [('baseline_committed', 1, 1)]
    if revoked:
        expected_events.extend([('block_pipeline_trace',), ('scope_revoked',), ('chain_sync_failed',),
                                ('baseline_committed', 3, 2)])
    require(events == expected_events, 'PAUSE_OWNER_LOG_HISTORY')
    return revoked


def _owner_evidence(directory, report, bank):
    owner = report['solana_owner']
    revoked = _owner_history(directory, owner, report.get('pause_during_rpc', False))
    case, block, manifest = bank
    pool, = owner['initial']['pools']
    require(owner['initial']['reference']['block'] == block and pool['chain_key'] == SOLANA
            and pool['pool_id'] == manifest['pool'] and pool['protocol'] == quality.SPECS[case][1]
            and pool['token0'] == manifest['mint_a'] and pool['token1'] == manifest['mint_b']
            and owner['initial']['reference']['adapter_set_hash'] == quality.digest([pool['adapter_version']]),
            'PAUSE_CAPTURED_POOL')
    with quality.archived_live_bank_inputs() as inputs:
        fixture = quality.FixedBankRPC(case, clmm_window='nearest-three', **inputs)
        scopes = {stage: observe_window_scope(fixture, owner[stage]) for stage in ('initial', 'resumed')}
    return revoked, {stage: (owner[stage]['reference'], scope) for stage, scope in scopes.items()}


def audit_capture(directory, report):
    require(report['passed'] is True and report['production_ready'] is False and report['scope'] == LOCAL
            and report['distinct_requests'] is True and type(report.get('exact_out_first', False)) is bool,
            'PAUSE_SCOPE')
    logs = report['logs']
    pids = [report['owner_pid'], report['solana_pid'], *(logs[r]['pid'] for r in ROUTERS)]
    require(logs.keys() == set(ROUTERS) and all(type(p) is int and p > 0 for p in pids)
            and len(set(pids)) == 4 and len({logs[r]['state_directory'] for r in ROUTERS}) == 2, 'PAUSE_PROCESS')
    bounds = _bounds(report['owner_pause'])
    cases, bank = _cases(report), quality._bank(report['solana_case'])
    revoked, owner = _owner_evidence(directory, report, bank)
    seen, requests, quotes = set(), set(), set()
    traces = {r: _traces(directory, r, logs[r], seen) for r in ROUTERS}
    references, retained, graphs = {}, {}, {}
    exact_out_first = report.get('exact_out_first', False)
    prior_end = 0
    order = [(stage, name) for stage in STAGES for name in ROUTERS]
    for number, ((stage, name), wave) in enumerate(zip(order, report['waves'], strict=True)):
        states = wave['observations']
        require((wave['stage'], wave['router'], wave['step']) == (stage, name, 0)
                and states.keys() == (set(CHAINS) if stage == 'pending' else SCOPE), 'PAUSE_WAVE')
        lower, upper = bounds[stage]
        lower = max(lower, prior_end)
        expected = Counter()
        rejected = []
        for key, state in states.items():
            if key == SOLANA and stage == 'paused':
                prior_end = max(prior_end, _rejections(state, bank[2], lower, upper, exact_out_first))
                rejected = [row['request_id'] for row in state['rejected']]
                expected.update(rejected)
                continue
            rows, ref, view = state['rows'], state['reference'], state['view']
            _grid(rows, exact_out_first)
            require(state['ready'] is True and ref['block']['chain_key'] == key and view == quality.digest(ref)
                    and (key == SOLANA or references.setdefault(key, ref) == ref), 'PAUSE_REFERENCE')
            if key in cases:
                require(ref == cases[key][0][0]['reference'], 'PAUSE_ACTIVE_REFERENCE')
                quality._active_rows(rows, *cases[key], wave=number)
            graph = None
            if key == SOLANA:
                require((ref, state['scope']) == owner[stage], 'PAUSE_OWNER_REFERENCE')
                require(state['parser_pid'] == report['solana_pid'] and state['router_pid'] == logs[name]['pid'],
                        'PAUSE_BANK_PID')
                graph = state['graph_version']
                require(type(graph) is int and 0 < graph < 1 << 64
                        and graph == graphs.setdefault(name, graph) + int(stage == 'resumed')
                        and all(type(r['graph_version']) is int and r['graph_version'] == graph for r in rows),
                        'PAUSE_GRAPH')
            last = lower
            for row in rows:
                kind = row['kind']
                if key not in cases:
                    cell = key, kind, row['zero_for_one']
                    amount = (quality._solana(bank, state, row, wave=number) if key == SOLANA
                              else quality._fixed_evm(key, state, number, row))
                    require(retained.setdefault(cell, amount) == amount, 'PAUSE_AMOUNT_DRIFT')
                last = _interval(row, last, upper)
                if key == SOLANA:
                    expected[identity(ref, view, kind, row['estimate_request_hash'], None), graph] += 1
                    last = _interval(row['bound'], last, upper)
                request, quote = row['request_hash'], row['quote_id']
                require(quote and quote not in quotes and request not in requests, 'PAUSE_REPEATED_QUOTE')
                quotes.add(quote)
                requests.add(request)
                expected[identity(ref, view, kind, request, quote), graph] += 1
            prior_end = max(prior_end, last)
        live = {k: s for k, s in states.items() if s['ready']}
        require(wave['window'] == common_window(live), 'PAUSE_WINDOW')
        actual = [next(traces[name], False) for _ in range(expected.total())]
        require(Counter(actual) == expected and [item for item in actual if isinstance(item, str)] == rejected,
                'PAUSE_TRACE_MISMATCH:' + stage)
    require(all(next(stream, False) is False for stream in traces.values()), 'PAUSE_EXTRA_TRACE')
    return dict(passed=True, production_ready=False, scope_revoked=revoked, addressed_quotes=len(quotes),
                successful_requests=len(seen) - 8, rejected_requests=8)


if __name__ == '__main__':
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('directory', type=Path)
    directory = cli.parse_args().directory
    report, pin = read(directory / 'report.json')
    print(json.dumps(dict(audit_capture(directory, report), report_sha256=pin), sort_keys=True))
