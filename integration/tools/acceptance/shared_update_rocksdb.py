#!/usr/bin/env python3
"""Audit fixed-Bank RocksDB counters during the eight-chain update replay."""
import argparse
import json
from pathlib import Path
import re
import time

from grid_parity import read, require
from shared_update_latency import SOLANA, audit
from shared_update_pebble import collect_metrics, sample_offsets


COUNTERS = ('wal_written_bytes_total', 'flush_written_bytes_total', 'compaction_read_bytes_total',
            'compaction_written_bytes_total')
FIELDS = {*COUNTERS, 'flushes_in_progress', 'compactions_in_progress', 'sst_bytes',
          'compaction_debt_bytes', 'metrics_available'}
UNAVAILABLE = f'xone_rocksdb_metrics_available{{chain="{SOLANA}"}} 0'
MAX_ATTEMPTS = 3
RETRY_NS = 20_000_000


def parse_metrics(lines):
    values = {}
    for line in lines:
        match = re.fullmatch(r'xone_rocksdb_([a-z_]+)\{chain="([^"]+)"\} ([0-9]+)', line)
        require(match is not None, 'ROCKSDB_METRIC_FORMAT')
        name, chain, value = match.groups()
        require(chain == SOLANA and name in FIELDS and name not in values, 'ROCKSDB_METRIC_FIELD')
        values[name] = int(value)
    require(values.get('metrics_available') == 1, 'ROCKSDB_UNAVAILABLE')
    require(values.keys() == FIELDS and values['wal_written_bytes_total'] > 0, 'ROCKSDB_METRIC_SCOPE')
    return values


def collect(bank, phase):
    process = bank.process
    unavailable = []
    while True:
        require(bank.process is process and process.poll() is None, 'ROCKSDB_PARSER_EXIT')
        sample = dict(collect_metrics(bank.url, phase, 'rocksdb'), parser_pid=process.pid)
        require(bank.process is process and process.poll() is None, 'ROCKSDB_PARSER_EXIT')
        # The parser's nonblocking store lock emits this single line when busy.
        # An incomplete snapshot or any transport error is not retryable.
        if sample['lines'] != [UNAVAILABLE]:
            parse_metrics(sample['lines'])
            return dict(sample, unavailable_samples=unavailable)
        unavailable.append(sample)
        if len(unavailable) == MAX_ATTEMPTS:
            raise ValueError('ROCKSDB_UNAVAILABLE:' + json.dumps(unavailable, sort_keys=True))
        time.sleep(RETRY_NS / 1_000_000_000)


def check_samples(report, timing):
    pid = report['solana_pid']
    samples = report['rocksdb']
    offsets = sample_offsets(samples, timing, 'rocksdb')
    require(type(pid) is int and pid > 0 and pid != report['owner_pid'], 'ROCKSDB_PARSER')
    for record in [*samples, *(wave['observations'][SOLANA] for wave in report['waves'])]:
        require(type(record.get('parser_pid')) is int and record['parser_pid'] == pid, 'ROCKSDB_PID')
    snapshots = {}
    previous = None
    for i, sample in enumerate(samples):
        failed = sample.get('unavailable_samples', [])
        require(isinstance(failed, list) and len(failed) < MAX_ATTEMPTS, 'ROCKSDB_RETRY_COUNT')
        following = sample
        for attempt in reversed(failed):
            require(isinstance(attempt, dict) and attempt.get('lines') == [UNAVAILABLE]
                    and 'unavailable_samples' not in attempt, 'ROCKSDB_RETRY_SAMPLE')
            require(type(attempt.get('parser_pid')) is int and attempt['parser_pid'] == pid, 'ROCKSDB_PID')
            # Check each failed scrape against the very same phase window.
            bounds = sample_offsets([*samples[:i], attempt, *samples[i+1:]], timing, 'rocksdb')
            offsets = min(offsets[0], bounds[0]), max(offsets[1], bounds[1])
            require(offsets[1] - offsets[0] <= 2_000_000, 'ROCKSDB_CLOCK_DRIFT')
            require(attempt['finished_ns'] + RETRY_NS <= following['start_ns'], 'ROCKSDB_RETRY_ORDER')
            following = attempt
        values = parse_metrics(sample['lines'])
        # The Bank stays fixed while EVM blocks advance. No writes are required between scrapes.
        if previous is not None:
            require(all(values[k] >= previous[k] for k in COUNTERS), 'ROCKSDB_COUNTER_REWIND')
        snapshots[sample['phase']] = previous = values
    return snapshots, offsets


def verify(directory):
    timing = audit(directory)
    report, sha = read(directory / 'report.json')
    require(sha == timing['report_sha256'] and timing['passed'], 'ROCKSDB_REPORT')
    snapshots, offsets = check_samples(report, timing)
    return dict(scope='LOCAL_FIXED_BANK_ROCKSDB', production_ready=False, report_sha256=sha,
                chain=SOLANA, parser_pid=report['solana_pid'], solana_case=report['solana_case'],
                counters_verified=True, offset_range_ns=offsets, samples=snapshots,
                unavailable_samples={s['phase']: s.get('unavailable_samples', []) for s in report['rocksdb']})


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('directory', type=Path)
    cli.add_argument('--output', type=Path, required=True)
    args = cli.parse_args()
    result = verify(args.directory)
    with args.output.open('x') as stream:
        json.dump(result, stream, sort_keys=True)
    print(args.output, 'counters_verified', result['counters_verified'])


if __name__ == '__main__':
    main()
