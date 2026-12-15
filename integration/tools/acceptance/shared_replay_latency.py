#!/usr/bin/env python3
"""Check FAST latency of the primary Router in an eight-chain replica replay."""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path

from grid_parity import parse_json, read, require
from quote_window_coverage import QUOTE_DIRECTIONS
from shared_evm_replay import CHAINS, check_load, common_window

SOLANA = 'solana:mainnet-beta'
SCOPE = {*CHAINS, SOLANA}


def identity(reference, view, kind, request, quote):
    require(view and request and (quote is None or quote), 'EMPTY_TRACE_IDENTITY')
    return json.dumps(reference, sort_keys=True), view, kind, request, quote


def expected_traces(phase, unavailable=None):
    require(phase.keys() == SCOPE, 'CHAIN_SCOPE')
    for chain, state in phase.items():
        if chain == unavailable:
            rejected = state['rejected']
            require(state['ready'] is False and len(rejected) == 4 and
                    all(r['reply']['status'] == 503 for r in rejected), 'EXPECTED_OUTAGE')
            continue
        ref, view, rows = state['reference'], state['view'], state['rows']
        require(state['ready'] is True and ref['block']['chain_key'] == chain and len(rows) == 4 and
                {(r['kind'], r['zero_for_one']) for r in rows} == set(QUOTE_DIRECTIONS), 'GRID_COVERAGE')
        for row in rows:
            if chain == SOLANA:
                yield identity(ref, view, row['kind'], row['estimate_request_hash'], None)
            require(row['quote_id'], 'MISSING_BOUND_ID')
            yield identity(ref, view, row['kind'], row['request_hash'], row['quote_id'])


def phases(report):
    replica = report['replica']
    fault = report['fault_chain']
    require(report['passed'] is True and fault in CHAINS, 'FAILED_REPLAY')
    for name in ('initial', 'offline', 'single_source', 'recovered'):
        outage = fault if name in ('offline', 'single_source') else None
        yield name, report[name], outage
    require(type(replica['load_waves']) is int, 'LOAD_COUNT')
    check_load(replica, report['recovered'], SCOPE)
    waves = [replica['healthy_during'], *replica['healthy_extra']]
    delivery = replica['delivery']
    start = replica['hold_started_ns']
    require(delivery['held_ns'].keys() == SCOPE and max(delivery['held_ns'].values()) <= start <
            start + replica['hold_ns'] <= delivery['release_ns'], 'INVALID_HOLD')
    for number, wave in enumerate(waves, 1):
        label = 'replica.healthy_during' + (f'.{number}' if number > 1 else '')
        require(report['joint']['windows'][label] == common_window(wave), 'LOAD_WINDOW')
        yield label, wave, None
    yield 'replica.healthy_after', replica['healthy_after'], None


def summary(rows):
    times = sorted(row['duration_ns']['total'] for row in rows)
    p50, p95, p99 = (times[(len(times) * p - 1) // 100] for p in (50, 95, 99))
    quotes = [row['quote_id'] for row in rows if not row['estimate']]
    return dict(count=len(rows), p50_ns=p50, p95_ns=p95, p99_ns=p99,
                repeated_requests=len(rows) - len({row['requestHash'] for row in rows}),
                repeated_quote_ids=len(quotes) - len(set(quotes)),
                passed=p95 <= 200_000_000 and p99 <= 500_000_000)


def audit(directory):
    report, report_hash = read(directory / 'report.json')
    log = (directory / 'dex-router.log').read_bytes()
    digest = hashlib.sha256(log).hexdigest()
    require(digest == report['replica']['primary_log_sha256'], 'PRIMARY_LOG_DIGEST')
    successes, refusals, ids = [], [], set()
    for line in log.splitlines():
        event = parse_json(line)
        if event['event'] != 'quote_trace':
            continue
        row = event['fields']
        total = row['duration_ns']['total']
        require(type(total) is int and total > 0 and row['verification'] == 'FAST', 'TRACE_DURATION')
        require(row['request_id'] and row['request_id'] not in ids, 'DUPLICATE_REQUEST_ID')
        ids.add(row['request_id'])
        if row['http_status'] == 503 and row['error_code'] == 'CHAIN_NOT_READY':
            refusals.append(len(successes))
            continue
        require(row['http_status'] == 200 and row['outcome'] == 'success' and
                row['estimate'] is (row.get('quote_id') is None), 'UNEXPECTED_TRACE')
        successes.append(row)

    # The driver waits for all responses before advancing to the next phase.
    # Completions can reorder inside a phase, including repeated cached quotes.
    cursor, held, windows = 0, [], {}
    for name, phase, fault in phases(report):
        expected = Counter(expected_traces(phase, fault))
        batch = successes[cursor:cursor + expected.total()]
        actual = Counter(identity(r['snapshot_ref'], r['quote_view_id'], r['kind'],
                                  r['requestHash'], r.get('quote_id')) for r in batch)
        require(actual == expected, 'TRACE_MISMATCH:' + name)
        if name == 'initial':
            outage_start = len(batch)
        if name == 'recovered':
            # Readiness probes also issue 503s while the two endpoints are down.
            require(len(refusals) >= 8 and all(outage_start <= n <= cursor for n in refusals),
                    'UNEXPECTED_REFUSAL')
        if name.startswith('replica.healthy_during'):
            held.extend(batch)
            windows[name] = summary(batch)
        cursor += len(batch)
    require(cursor == len(successes), 'EXTRA_TRACE')
    overall, during = summary(successes), summary(held)
    return dict(report_sha256=report_hash, primary_log_sha256=digest, outage_503=len(refusals),
                overall=overall, during=during, waves=windows,
                passed=overall['passed'] and during['passed'])


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    result = audit(parser.parse_args().directory)
    print(json.dumps(result, sort_keys=True))
    raise SystemExit(0 if result['passed'] else 1)
