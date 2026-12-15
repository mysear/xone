#!/usr/bin/env python3
"""Audit fixed-Bank RocksDB counters during the eight-chain update replay."""
import argparse
import json
from pathlib import Path
import re

from grid_parity import read, require
from shared_update_latency import SOLANA, audit
from shared_update_pebble import collect_metrics, sample_offsets


COUNTERS = ('wal_written_bytes_total', 'flush_written_bytes_total', 'compaction_read_bytes_total',
            'compaction_written_bytes_total')
FIELDS = {*COUNTERS, 'flushes_in_progress', 'compactions_in_progress', 'sst_bytes',
          'compaction_debt_bytes', 'metrics_available'}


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
    require(bank.process.poll() is None, 'ROCKSDB_PARSER_EXIT')
    sample = collect_metrics(bank.url, phase, 'rocksdb')
    require(bank.process.poll() is None, 'ROCKSDB_PARSER_EXIT')
    parse_metrics(sample['lines'])
    return dict(sample, parser_pid=bank.process.pid)


def check_samples(report, timing):
    pid = report['solana_pid']
    samples = report['rocksdb']
    offsets = sample_offsets(samples, timing, 'rocksdb')
    require(type(pid) is int and pid > 0 and pid != report['owner_pid'], 'ROCKSDB_PARSER')
    for record in [*samples, *(wave['observations'][SOLANA] for wave in report['waves'])]:
        require(type(record.get('parser_pid')) is int and record['parser_pid'] == pid, 'ROCKSDB_PID')
    snapshots = {}
    previous = None
    for sample in samples:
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
                counters_verified=True, offset_range_ns=offsets, samples=snapshots)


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
