#!/usr/bin/env python3
"""Sample local parser/Router processes and report observed resources by update phase."""
import argparse
import json
from pathlib import Path
import re
import signal
import subprocess
import sys
import time

from grid_parity import digest, parse_json, read, require
from shared_update_latency import LOGS


PARSERS = {'owner': 'chain-parser-go', 'solana': 'chain-parser-rust'}
NAMES = {**PARSERS, **dict.fromkeys(LOGS, 'dex-router')}


def descendants(root, listing):
    rows = [line.split(None, 4) for line in listing.splitlines()]
    ids = {str(root)}
    while True:
        children = {row[1] for row in rows if len(row) == 5 and row[0] in ids}
        if children <= ids:
            break
        ids.update(children)
    found = []
    for parent, pid, cpu, rss, path in rows:
        if parent not in ids:
            continue
        name = Path(path).name
        # Linux comm can truncate the Rust parser's name at 15 bytes.
        # A shared prefix alone cannot identify the executable.
        if sys.platform == 'linux' and path == PARSERS['solana'][:15]:
            try:
                name = Path(f'/proc/{pid}/exe').readlink().name
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
            if name != PARSERS['solana']:
                continue
        if name in NAMES.values():
            found.append([pid, name, cpu, int(rss)])
    return found


def record(target, command, interval_ms=250):
    require(command, 'RESOURCE_COMMAND')
    with target.open('x') as out, subprocess.Popen(command) as child:
        try:
            while child.poll() is None:
                stamp = time.monotonic_ns()
                listing = subprocess.check_output(['ps', '-axo', 'ppid=,pid=,time=,rss=,comm='],
                                                  text=True, errors='replace')
                print(json.dumps([stamp, descendants(child.pid, listing)]), file=out, flush=True)
                time.sleep(interval_ms / 1000)
        finally:
            if child.poll() is None:
                child.terminate()
        return child.returncode


def cpu_ms(value):
    # Darwin ps uses minutes:seconds.hundredths. Linux uses [days-]hh:mm:ss.
    match = re.fullmatch(r'(?:(?:([0-9]+)-)?([0-9]+):)?([0-9]+):([0-5][0-9])(?:\.([0-9]{2}))?', value)
    require(match, 'RESOURCE_CPU')
    days, hours, minutes, seconds, fraction = (int(part or 0) for part in match.groups())
    require((match[2] is None or minutes < 60) and (match[1] is None or hours < 24), 'RESOURCE_CPU')
    return (((days * 24 + hours) * 60 + minutes) * 60 + seconds) * 1000 + fraction * 10


def samples(raw, pids):
    roles = {str(pid): role for role, pid in pids.items()}
    last, counters = 0, {}
    for line in raw.splitlines():
        stamp, rows = parse_json(line)
        require(type(stamp) is int and stamp > last and isinstance(rows, list), 'RESOURCE_CLOCK')
        current = {}
        for pid, name, cpu, rss in rows:
            role = roles.get(pid)
            require(role and NAMES[role] == name and role not in current, 'RESOURCE_PROCESS')
            require(type(rss) is int and rss >= 0 and isinstance(cpu, str), 'RESOURCE_FIELDS')
            value = cpu_ms(cpu)
            require(value >= counters.get(role, 0), 'RESOURCE_CPU_REWIND')
            counters[role] = value
            current[role] = (value, rss)
        yield stamp, current
        last = stamp
    require(counters.keys() == pids.keys(), 'RESOURCE_MISSING_PROCESS')


def distribution(values):
    ordered = sorted(values)
    return dict(count=len(ordered), **{
        key: ordered[(len(ordered) * percentile - 1) // 100] if ordered else None
        for key, percentile in [('p50', 50), ('p95', 95), ('p99', 99), ('max', 100)]})


def stats(series, roles):
    # Neither impute a missing process as zero nor charge work across a
    # sampling gap or a phase boundary. Expose how much time the deltas cover.
    rss, deltas, covered = [], [], 0
    previous = None
    for stamp, processes in series:
        if not roles <= processes.keys():
            previous = None
            continue
        rss.append(sum(processes[r][1] for r in roles))
        total = sum(processes[r][0] for r in roles)
        if previous:
            deltas.append(total - previous[1])
            covered += stamp - previous[0]
        previous = stamp, total
    return dict(rss_kib=distribution(rss), incomplete_samples=len(series) - len(rss),
                cpu_delta_ms=sum(deltas) if deltas else None, cpu_intervals=len(deltas), covered_ns=covered)


def phases(report):
    initial, restored = report['waves'][0], report['waves'][-1]
    require(initial['router'] == 'primary' and restored['router'] == 'rebuilt', 'RESOURCE_WAVES')
    start = min(row['started_ns'] for state in initial['observations'].values() for row in state['rows'])
    end = max(row.get('bound', row)['finished_ns'] for state in restored['observations'].values()
              for row in state['rows'])
    a, b = report['advances_ns']
    c, d = report['consumed_ns']
    if 'crash' in report:
        crash = report['crash']
        require(isinstance(crash, dict) and crash.keys() == {'pid', 'signal_ns', 'exit_code'}
                and type(crash['pid']) is int
                and crash['pid'] == report['logs']['original']['pid']
                and type(crash['exit_code']) is int and crash['exit_code'] == -signal.SIGKILL,
                'RESOURCE_CRASH_PROCESS')
        # Do not attribute CPU deltas across the kill or assume that the
        # original process disappeared at the instant the signal was sent.
        bounds = [start, a, crash['signal_ns'], report['stopped_ns'], c]
        names = ['initial', 'update_1_before_signal', 'update_1_stopping', 'update_1_after_exit']
    else:
        bounds = [start, report['stopped_ns'], a, c]
        names = ['initial', 'before_update', 'update_1']
    bounds.extend([b, d, report['rebuilt_ns'], end])
    names.extend(['between_updates', 'update_2', 'after_update', 'rebuild'])
    for name, left, right in zip(names, bounds[:-1], bounds[1:], strict=True):
        require(type(left) is type(right) is int and 0 < left < right, 'RESOURCE_PHASE_ORDER')
        yield name, left, right


def audit(directory, sample_path):
    report, report_hash = read(directory / 'report.json')
    require(report['passed'] is True and report['logs'].keys() == LOGS.keys(), 'RESOURCE_REPORT')
    pids = {key: report[key + '_pid'] for key in PARSERS}
    pids.update({key: report['logs'][key]['pid'] for key in LOGS})
    require(all(type(p) is int and p > 0 for p in pids.values()) and len(set(pids.values())) == len(pids),
            'RESOURCE_PIDS')
    raw = sample_path.read_bytes()
    series = list(samples(raw, pids))
    if 'crash' in report:
        require(type(report['stopped_ns']) is int and all(
            t < report['stopped_ns'] or 'original' not in row for t, row in series),
            'RESOURCE_ORIGINAL_AFTER_EXIT')
    by_process = {}
    for role, name in NAMES.items():
        path = LOGS.get(role, name + '.log')
        log = (directory / path).read_bytes()
        sha = digest(log)
        if role in LOGS:
            expected = report['logs'][role]
            require(expected['path'] == path and expected['sha256'] == sha, 'RESOURCE_LOG_DIGEST')
        seen = [i for i, (_, processes) in enumerate(series) if role in processes]
        by_process[role] = dict(pid=pids[role], name=name, log_bytes=len(log), log_sha256=sha,
                                first_seen_ns=series[seen[0]][0], last_seen_ns=series[seen[-1]][0],
                                log_bound_by_report=role in LOGS,
                                **stats(series[seen[0]:seen[-1] + 1], {role}))
    by_phase = {}
    for name, start, end in phases(report):
        roles = {*PARSERS, 'primary'}
        if name in ('initial', 'update_1_before_signal', 'update_1_stopping'):
            roles.add('original')
        elif name == 'rebuild':
            roles.add('rebuilt')
        part = [(t, row) for t, row in series if start <= t < end]
        stamps = [start, *(t for t, _ in part), end]
        by_phase[name] = dict(start_ns=start, end_ns=end, samples=len(part),
                              max_gap_ns=max(b - a for a, b in zip(stamps, stamps[1:])),
                              per_process={r: stats(part, {r}) for r in sorted(roles)},
                              combined=stats(part, roles))
    require(any(v['combined']['rss_kib']['count'] for v in by_phase.values()), 'RESOURCE_NO_OVERLAP')
    return dict(scope='local ps samples only', production_ready=False, report_sha256=report_hash,
                samples_sha256=digest(raw), samples=len(series), processes=by_process, phases=by_phase)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    if sys.argv[1:2] and sys.argv[1].split('=', 1)[0] in ('--record', '--interval-ms'):
        parser.add_argument('--record', type=Path, required=True)
        parser.add_argument('--interval-ms', type=int, default=250,
                            help='pause between process samples in milliseconds (10–1000, default 250)')
        parser.add_argument('command', nargs='+')
        args = parser.parse_args()
        if not 10 <= args.interval_ms <= 1000:
            parser.error('--interval-ms must be between 10 and 1000')
        return record(args.record, args.command, args.interval_ms)
    parser.add_argument('directory', type=Path)
    parser.add_argument('--samples', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    result = audit(args.directory, args.samples)
    with args.output.open('x') as stream:
        json.dump(result, stream, sort_keys=True)
    print(args.output, result['samples'])


if __name__ == '__main__':
    raise SystemExit(main())
