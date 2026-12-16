#!/usr/bin/env python3
"""Verify local peer-chain FAST quotes while two Kafka owners fail over in turn."""
import argparse
from fractions import Fraction
import json
from pathlib import Path

from grid_parity import digest, parse_json, read, require
from kafka_takeover_load import checked_amounts, fixture, promoted, request_for
from shared_replay_latency import summary


ROUTERS = ('router1', 'router2')
EVM, SOLANA = 'evm:31337', 'solana:localnet'
KINDS = ('EXACT_IN', 'EXACT_OUT')

# Canonical [pools, token pair] before the capture stamps its Bank clock.
FIXTURES = {
    EVM: '3c4854dc820dee6bdb447368fb4cd6b9b2093c20c6e5055042e46c9b4d7fd775',
    SOLANA: 'a2a70242fd432e2309a1f5a21e22ed6762c43e1173c64e8109c100fe66bec20f',
}


def _minimum(fill, target, limit):
    low, high = 0, limit
    require(fill(high) >= target, 'TAKEOVER_NO_FILL')
    while low + 1 < high:
        mid = (low + high) // 2
        if fill(mid) >= target:
            high = mid
        else:
            low = mid
    return high


def _v2(pools, pair, sell, target, limit):
    source, destination = pair
    edges, reserves = {}, {}
    for i, pool in enumerate(pools):
        swap = pool['v2']['swap']
        require(pool['chain_key'] == EVM and pool['protocol'] == 'uniswap-v2-complete'
                and pool['token_behavior'] == 'standard' and swap['unlocked'] is True
                and (pool['fee_numerator'], pool['fee_denominator']) == (3, 1000)
                and all(swap['raw_balance' + k] == pool['reserve' + k] for k in '01'), 'TAKEOVER_V2_POOL')
        for a, b in (('0', '1'), ('1', '0')):
            edge = (i, a == '0')
            edges.setdefault(pool['token' + a], []).append((pool['token' + b], edge))
            reserves[edge] = int(pool['reserve' + a]), int(pool['reserve' + b])

    def walk(token, seen, path):
        if token == destination:
            yield path
            return
        for following, edge in edges[token]:
            if following not in seen:
                yield from walk(following, seen | {following}, path + (edge,))

    paths = set(walk(source, {source}, ()))
    best = ((0, True), (4, False), (5, True))
    require(len(pools) == 6 and paths == {((3, True),), ((0, True), (1, True)), best}, 'TAKEOVER_V2_PATHS')

    def bound(path):
        rate = Fraction(1)
        for edge in path:
            x, y = reserves[edge]
            rate *= Fraction(y * 997, x * 1000)
        return rate

    def fill(amount):
        for edge in best:
            x, y = reserves[edge]
            amount = amount * 997 * y // (x * 1000 + amount * 997)
        return amount

    # All paths use shared pools in the same direction. Their original
    # fee-adjusted reserve ratios upper-bound every later marginal fill.
    rate, other = bound(best), max(bound(p) for p in paths - {best})
    require(rate > other and int(rate * sell) == fill(sell), 'TAKEOVER_V2_EXACT_IN')
    minimum = _minimum(fill, target, limit)
    previous = minimum - 1
    # Any competing split spends at least one atom off the best path. For
    # best-only splits also enforce integer rounding at the shared first hop.
    mixed = (previous - 1) * rate + other
    single = int(previous * bound(best[:1])) * bound(best[1:])
    require(previous > 0 and max(mixed, single) < target, 'TAKEOVER_V2_EXACT_OUT')
    return fill, minimum


def _raydium(pools, pair, target, limit):
    pool, = pools
    state = pool['raydium_cpmm']
    require(pool['chain_key'] == SOLANA and pool['protocol'] == 'raydium-cpmm-creator'
            and pair == (pool['token0'], pool['token1']) and pool['token_behavior'] == 'standard'
            and (pool['fee_numerator'], pool['fee_denominator']) == (2500, 1_000_000)
            and state['creator_fee_enabled'] is True and state['creator_fee_on'] == 0
            and state['creator_fee_rate'] == 500, 'TAKEOVER_RAYDIUM_POOL')
    x, y = (state['raw_vault' + k] - sum(state[f + k] for f in ('protocol_fees', 'fund_fees', 'creator_fees'))
            for k in '01')
    require((str(x), str(y)) == (pool['reserve0'], pool['reserve1']), 'TAKEOVER_RAYDIUM_VAULTS')

    def fill(amount):
        # Both fees apply on input, rounded up together.
        fee = (amount * (pool['fee_numerator'] + state['creator_fee_rate']) + 999_999) // 1_000_000
        return (amount - fee) * y // (x + amount - fee)

    return fill, _minimum(fill, target, limit)


def _quality(peer, amounts):
    pools, pair = fixture(peer)
    raw = json.dumps([pools, pair], sort_keys=True, separators=(',', ':')).encode()
    require(peer in FIXTURES and digest(raw) == FIXTURES[peer], 'TAKEOVER_QUALITY_FIXTURE')
    sell, target, limit = 10003, 9000, 20000
    if peer == EVM:
        fill, minimum = _v2(pools, pair, sell, target, limit)
    else:
        fill, minimum = _raydium(pools, pair, target, limit)
    require(amounts['EXACT_IN'] == (str(sell), str(fill(sell)))
            and amounts['EXACT_OUT'] == (str(minimum), str(target)), 'TAKEOVER_QUALITY_AMOUNT')
    return dict(fixture_sha256=FIXTURES[peer], sell=sell, output=fill(sell), target=target,
                minimum_input=minimum, output_at_minimum=fill(minimum), output_one_less=fill(minimum - 1))


def _positive(value):
    return type(value) is int and 0 < value < 1 << 64


def _pair(report, phase):
    samples = [s for s in report['samples'] if s['phase'] == phase]
    pair = {s['alias']: s for s in samples}
    require(len(samples) == 2 and pair.keys() == set(ROUTERS)
            and len({s['pid'] for s in samples}) == 2, 'TAKEOVER_SAMPLE_PAIR')
    for sample in samples:
        require(_positive(sample['pid']), 'TAKEOVER_ROUTER_PID')
        for key in (EVM, SOLANA):
            quote, status = sample['quotes'][key], sample['status'][key]
            require(status['ready'] is True and status['snapshot_ref'] == quote['snapshotRef']
                    and status['scope_pool_count'] == report['fixture_pool_counts'][key] == len(fixture(key)[0])
                    and status['snapshot_ref']['block']['chain_key'] == key
                    and status['quote_view_id'] == quote['quoteViewId']
                    and _positive(status['graph_version']) and status['graph_version'] == quote['graphVersion'],
                    'TAKEOVER_SAMPLE_VIEW')
            for field in ('snapshotRef', 'quoteViewId', 'consumedIn', 'grossBuyAmount', 'refund'):
                require(quote[field] == samples[0]['quotes'][key][field], 'TAKEOVER_SAMPLE_DIVERGED')
    return pair


def _traces(directory, alias, expected):
    raw = (directory / f'kafka-{alias}.log').read_bytes()
    require(digest(raw) == expected, 'TAKEOVER_LOG_DIGEST')
    traces = {}
    for line in raw.splitlines():
        event = parse_json(line)
        if event['event'] != 'quote_trace':
            continue
        row = event['fields']
        key = row['request_id']
        require(isinstance(key, str) and key and key not in traces, 'TAKEOVER_DUPLICATE_TRACE')
        traces[key] = row
    return traces


def _match(row, traces, seen):
    result = row['result']
    for field, value in (('id', row['request_id']), ('hash', result['requestHash']), ('quote', result['quoteId'])):
        require(isinstance(value, str) and value and (field, value) not in seen, 'TAKEOVER_REUSED_ID')
        seen.add((field, value))
    trace = traces[row['alias']].get(row['request_id'])
    require(trace is not None and trace['outcome'] == 'success' and trace['http_status'] == 200
            and trace['verification'] == 'FAST' and trace['estimate'] is False
            and trace['kind'] == result['kind'] and trace['requestHash'] == result['requestHash']
            and trace['quote_id'] == result['quoteId'] and trace['snapshot_ref'] == result['snapshotRef']
            and trace['quote_view_id'] == result['quoteViewId'] and trace['graph_version'] == result['graphVersion'],
            'TAKEOVER_TRACE_MISMATCH')
    timing = trace['duration_ns']
    require(type(trace.get('budget_exhausted')) is bool
            and _positive(timing['total']) and timing['total'] <= row['finished_ns'] - row['started_ns']
            and all(_positive(timing.get(k)) and timing[k] <= timing['total']
                    for k in ('search', 'allocation', 'math')), 'TAKEOVER_TRACE_WORK')
    return trace


def _window(window, first, last, traces, seen):
    target, peer = window['target'], window['peer']
    old = first['router1']['status'][target]['snapshot_ref']
    new = window['promoted']
    promoted(old, new)
    for alias in ROUTERS:
        require(first[alias]['pid'] == last[alias]['pid']
                and first[alias]['status'][peer] == last[alias]['status'][peer]
                and new == last[alias]['status'][target]['snapshot_ref'], 'TAKEOVER_ENDPOINTS')

    trigger, sent = window['trigger_ns'], window['triggered_ns']
    require(_positive(trigger) and _positive(sent) and trigger <= sent, 'TAKEOVER_SIGNAL')
    arrived, amounts, observed = set(), {}, {alias: [] for alias in ROUTERS}
    old_count = previous = 0
    for index, batch in enumerate([window['initial'], *window['batches']]):
        start, end = batch['started_ns'], batch['finished_ns']
        require(_positive(start) and _positive(end) and previous <= start < end
                and (end <= trigger if index == 0 else sent <= start), 'TAKEOVER_BATCH_ORDER')
        for state in (batch['before'], batch['after']):
            require(state.keys() == set(ROUTERS), 'TAKEOVER_TARGET_PAIR')
            for alias, ref in state.items():
                if ref is None:
                    continue
                require(ref == new or (ref == old and alias not in arrived), 'TAKEOVER_TARGET_ORDER')
                if ref == new:
                    arrived.add(alias)
        ready_pair = all(batch['after'][a] == new for a in ROUTERS)
        require(ready_pair == (index == len(window['batches'])), 'TAKEOVER_FINAL_PAIR')
        both = all(batch['before'][a] == batch['after'][a] == old for a in ROUTERS)
        require(batch['old_on_both'] is both and (index or both), 'TAKEOVER_BATCH_STATE')
        old_count += int(index > 0 and both)
        rows = batch['rows']
        require(len(rows) == 4, 'TAKEOVER_BATCH_SIZE')
        cursor = start
        for number, row in enumerate(rows):
            pos, direction = divmod(number, 2)
            alias, kind = ROUTERS[pos], KINDS[direction]
            require(row['alias'] == alias and _positive(row['pid']) and row['pid'] == first[alias]['pid']
                    and _positive(row['started_ns']) and _positive(row['finished_ns'])
                    and cursor <= row['started_ns'] < row['finished_ns'] <= end, 'TAKEOVER_REQUEST_ORDER')
            cursor = row['finished_ns']
            request = request_for(peer, 'C' if peer == EVM else 'B', kind, 2 * index + pos)
            require(row['request'] == request, 'TAKEOVER_REQUEST')
            value = checked_amounts(request, row['result'], first[alias]['status'][peer])
            require(value == amounts.setdefault(kind, value), 'TAKEOVER_DRIFT')
            if kind == 'EXACT_IN':
                baseline = first[alias]['quotes'][peer]
                require(value == (baseline['consumedIn'], baseline['grossBuyAmount']), 'TAKEOVER_BASELINE')
            trace = _match(row, traces, seen)
            if index:
                observed[alias].append(trace)
        previous = end
    require(old_count >= 2, 'TAKEOVER_COVERAGE')
    def stats(rows):
        return dict(summary(rows), budget_exhausted=sum(r['budget_exhausted'] for r in rows))

    groups = {alias: {kind: stats([r for r in rows if r['kind'] == kind]) for kind in KINDS}
              for alias, rows in observed.items()}
    return dict(peer=peer, quality=_quality(peer, amounts), batches=len(window['batches']), old_on_both=old_count, per_router=groups,
                elapsed_ns=previous - sent, passed=all(group['passed'] for g in groups.values() for group in g.values()))


def audit_capture(directory, report):
    require(report['passed'] is True and report['production_ready'] is False
            and report['profile'] == 'real-local-pg-kafka-multi-replica', 'TAKEOVER_PROFILE')
    traces = {a: _traces(directory, a, report['router_log_sha256'][a]) for a in ROUTERS}
    evm, solana = report['takeover_load']
    require((evm['target'], evm['peer']) == (EVM, SOLANA) and (solana['target'], solana['peer']) == (SOLANA, EVM)
            and evm['batches'] and evm['batches'][-1]['finished_ns'] <= solana['initial']['started_ns'],
            'TAKEOVER_WINDOWS')
    first, middle = _pair(report, 'initial'), _pair(report, 'evm-takeover')
    rebuilt, final = _pair(report, 'router1-recovered'), _pair(report, 'solana-takeover')
    require((evm['signal'], solana['signal']) == ('SIGSTOP', 'SIGKILL')
            and _positive(evm['owner_pid']) and _positive(solana['owner_pid'])
            and len({evm['owner_pid'], solana['owner_pid'], first['router1']['pid'],
                     first['router2']['pid'], rebuilt['router1']['pid']}) == 5, 'TAKEOVER_PROCESSES')
    require(middle['router1']['pid'] != rebuilt['router1']['pid']
            and middle['router2']['pid'] == rebuilt['router2']['pid']
            and all(middle['router2']['status'][k] == rebuilt['router2']['status'][k] for k in (EVM, SOLANA)),
            'TAKEOVER_REBUILD')
    seen = set()
    windows = {EVM: _window(evm, first, middle, traces, seen),
               SOLANA: _window(solana, rebuilt, final, traces, seen)}
    return dict(windows=windows, passed=all(w['passed'] for w in windows.values()), production_ready=False,
                scope='LOCAL_KAFKA_UNAFFECTED_CHAIN_FAST')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    parser.add_argument('--output', type=Path)
    args = parser.parse_args()
    report, sha = read(args.directory / 'kafka-three-service-smoke.json')
    result = dict(report_sha256=sha, **audit_capture(args.directory, report))
    raw = json.dumps(result, sort_keys=True)
    if args.output:
        with args.output.open('x') as stream:
            stream.write(raw + '\n')
    print(raw)
    raise SystemExit(0 if result['passed'] else 1)


if __name__ == '__main__':
    main()
