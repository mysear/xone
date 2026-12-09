#!/usr/bin/env python3
"""Retain and verify Linux cgroup v2 limits and pressure for one approved workload."""

import argparse
from contextlib import ExitStack
from fractions import Fraction
import json
import os
from pathlib import Path
import platform
import sys
import time

from parser_build_manifest import read_build_manifest
from parser_field_evidence import fields, matches, require, uint
from parser_field_sampler import pinned_json
from parser_runtime_receipt import (
    ROLES, capture_runtime, executable_stamp, listener_address, process_identity, validate_receipt,
)
from parser_storage_receipt import CONTAINER_LEAF


SCOPE = 'LINUX_CGROUP_V2_CAPACITY'
# Linux's initial cgroup namespace inode, from include/linux/proc_ns.h.
INITIAL_CGROUP_NS = 0xEFFFFFFB
NS_PER_MS = 1_000_000
MAX_CAPTURE_BYTES = 32 << 20
MAX_KERNEL_FILE_BYTES = 16 << 10
MAX_MOUNTINFO_BYTES = 4 << 20
MAX_DEPTH = 64
MAX_LEAF_PROCESSES = 1024
MAX_SAMPLES = 1000
MAX_CAPTURE_MS = 3_600_000
POLICY_FIELDS = {'min_samples', 'max_sample_gap_ms', 'max_cpu_usage_bps', 'max_cpu_throttle_bps',
                 'max_memory_usage_bps', 'clock_uncertainty_ms'}
FILES = ('cpu.stat', 'cpu.max', 'cpuset.cpus.effective', 'memory.current', 'memory.max', 'memory.high', 'memory.events')
OOM_FIELDS = ('oom', 'oom_kill', 'oom_group_kill')
PRESSURE_FIELDS = ('high', 'max')
SAMPLE_CLOCK_FIELDS = {'started_ns', 'finished_ns', 'started_unix_ns', 'finished_unix_ns'}


def valid_capacity_policy(policy):
    require(fields(policy, POLICY_FIELDS) and uint(policy['min_samples'], 2, MAX_SAMPLES)
            and uint(policy['max_sample_gap_ms'], 1, MAX_CAPTURE_MS)
            and uint(policy['clock_uncertainty_ms'], 0, 60_000)
            and all(uint(policy[key], 0, 10000) for key in ('max_cpu_usage_bps', 'max_cpu_throttle_bps',
                                                          'max_memory_usage_bps')), 'FIELD_CGROUP_POLICY')
    return policy


def read_kernel(path, limit=MAX_KERNEL_FILE_BYTES):
    with path.open('rb') as stream:
        data = stream.read(limit + 1)
    require(len(data) <= limit, 'FIELD_CGROUP_KERNEL_LIMIT')
    return data.decode('ascii')


def read_control(directory, name, *, optional=False):
    try:
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=directory)
    except FileNotFoundError:
        if optional:
            return None
        raise
    with os.fdopen(fd, 'rb') as stream:
        raw = stream.read(MAX_KERNEL_FILE_BYTES + 1)
    require(len(raw) <= MAX_KERNEL_FILE_BYTES, 'FIELD_CGROUP_KERNEL_LIMIT')
    return raw.decode('ascii')


def path_parts(path, *, allow_root=False):
    require(isinstance(path, str) and path.startswith('/') and len(path) <= 4096, 'FIELD_CGROUP_PATH')
    parts = [] if path == '/' else path[1:].split('/')
    require((parts or allow_root) and len(parts) <= MAX_DEPTH
            and all(matches(r'[^\s/\\\x00]+', part) and part not in ('.', '..') for part in parts), 'FIELD_CGROUP_PATH')
    return parts


def member_path(process):
    rows = read_kernel(process / 'cgroup').splitlines()
    require(len(rows) == 1 and rows[0].startswith('0::'), 'FIELD_CGROUP_UNIFIED_MEMBERSHIP')
    path = rows[0][3:]
    path_parts(path)
    return path


def mount_identity(proc):
    require((proc / 'self/ns/cgroup').stat().st_ino == INITIAL_CGROUP_NS
            and os.readlink(proc / 'self') == str(os.getpid()), 'FIELD_CGROUP_INITIAL_NAMESPACE')
    matches_mount = []
    for line in read_kernel(proc / 'self/mountinfo', MAX_MOUNTINFO_BYTES).splitlines():
        pre, _, after = line.partition(' - ')
        parts, fs = pre.split(), after.split()
        if fs and fs[0] == 'cgroup2' and len(parts) >= 6 and parts[3] == '/':
            path_parts(parts[4], allow_root=True)
            require(matches(r'[0-9]+:[0-9]+', parts[2]), 'FIELD_CGROUP_MOUNT')
            matches_mount.append((parts[4], int(parts[0]), [int(part) for part in parts[2].split(':')]))
    require(len(matches_mount) == 1, 'FIELD_CGROUP_MOUNT')
    return matches_mount[0]


def open_hierarchy(stack, proc, mount, path):
    mount_path, mount_id, device = mount
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    fd = os.open('/', flags)
    stack.callback(os.close, fd)
    for part in path_parts(mount_path, allow_root=True):
        fd = os.open(part, flags, dir_fd=fd)
        stack.callback(os.close, fd)
    levels = [fd]
    for part in path_parts(path):
        fd = os.open(part, flags, dir_fd=fd)
        stack.callback(os.close, fd)
        levels.append(fd)
    inodes = []
    for fd in levels:
        state = os.fstat(fd)
        fdinfo = read_kernel(proc / 'self/fdinfo' / str(fd))
        require([os.major(state.st_dev), os.minor(state.st_dev)] == device
                and f'mnt_id:\t{mount_id}' in fdinfo.splitlines(), 'FIELD_CGROUP_MOUNT')
        inodes.append(state.st_ino)
    require(len(set(inodes)) == len(inodes), 'FIELD_CGROUP_HIERARCHY')
    return levels, inodes


def check_leaf(directory):
    require(read_control(directory, 'cgroup.type').strip() == 'domain', 'FIELD_CGROUP_DEDICATED_LEAF')
    with os.scandir(directory) as children:
        require(all(index < 1024 and not child.is_dir(follow_symlinks=False) for index, child in enumerate(children)),
                'FIELD_CGROUP_DEDICATED_LEAF')


def dedicated_leaf(directory, pid):
    check_leaf(directory)
    processes = read_control(directory, 'cgroup.procs')
    require(processes.splitlines() == [str(pid)], 'FIELD_CGROUP_DEDICATED_LEAF')
    return processes


def check_container_path(path, container_id):
    leaf = CONTAINER_LEAF.fullmatch(path_parts(path)[-1])
    require(matches(r'[0-9a-f]{64}', container_id) and container_id != '0' * 64 and leaf is not None
            and (leaf[1] or leaf[2]) == container_id, 'FIELD_CGROUP_CONTAINER_IDENTITY')


def container_pids(raw, pid):
    rows = raw.splitlines() if isinstance(raw, str) else []
    require(1 <= len(rows) <= MAX_LEAF_PROCESSES and str(pid) in rows and len(set(rows)) == len(rows)
            and all(matches(r'[1-9][0-9]{0,9}', value) and int(value) < 1 << 31 for value in rows),
            'FIELD_CGROUP_CONTAINER_MEMBERSHIP')
    return sorted(map(int, rows))


def check_member_namespaces(processes, namespaces, pid_namespace):
    require(isinstance(namespaces, list) and len(namespaces) == len(processes)
            and all(isinstance(row, list) and len(row) == 2 and uint(row[0], pid, pid)
                    and uint(row[1], pid_namespace, pid_namespace)
                    for pid, row in zip(processes, namespaces, strict=True)), 'FIELD_CGROUP_CONTAINER_PID_NAMESPACE')


def container_leaf(directory, proc, pid, pid_namespace):
    check_leaf(directory)
    for _ in range(8):
        raw = read_control(directory, 'cgroup.procs')
        processes = container_pids(raw, pid)
        try:
            namespaces = [[number, (proc / str(number) / 'ns/pid').stat().st_ino] for number in processes]
        except FileNotFoundError:
            # A probe may have exited between observing cgroup.procs and /proc.
            continue
        if container_pids(read_control(directory, 'cgroup.procs'), pid) == processes:
            check_member_namespaces(processes, namespaces, pid_namespace)
            return raw, namespaces
    raise ValueError('FIELD_CGROUP_CONTAINER_MEMBERSHIP_UNSTABLE')


def runtime_key(receipt):
    return tuple(receipt[key] for key in ('source_commit', 'manifest_sha256', 'role', 'machine', 'executable',
                                          'process', 'listener'))


def capture_cgroup_capacity(candidate, manifest_sha256, role, pid, address, port, *, sample_count, interval_ms,
                            kubernetes_container_id=None):
    require(platform.system() == 'Linux' and uint(sample_count, 2, MAX_SAMPLES)
            and uint(interval_ms, 1, 60_000) and (sample_count - 1) * interval_ms <= MAX_CAPTURE_MS,
            'FIELD_CGROUP_CAPTURE_SETTINGS')
    proc = Path('/proc')
    process = proc / str(pid)
    address = listener_address(address)
    in_container = kubernetes_container_id is not None
    runtime_options = {'kubernetes_container': True} if in_container and role == 'dex-router' else {}
    runtime_start = capture_runtime(candidate, manifest_sha256, role, pid, str(address), port, **runtime_options)
    stamp = executable_stamp((process / 'exe').stat())
    path, mount = member_path(process), mount_identity(proc)
    if in_container:
        check_container_path(path, kubernetes_container_id)
        require(runtime_start['process']['namespace_pid'] == 1
                and (role != 'dex-router' or runtime_start['container_id'] == kubernetes_container_id),
                'FIELD_CGROUP_CONTAINER_IDENTITY')
    pid_namespace = runtime_start['process']['pid_namespace']

    def check_process():
        require(dict(pid=pid, **process_identity(proc, process, address, port)) == runtime_start['process']
                and executable_stamp((process / 'exe').stat()) == stamp and member_path(process) == path
                and mount_identity(proc) == mount, 'FIELD_CGROUP_PROCESS_CHANGED')

    samples = []
    size = 0
    capture_start = time.monotonic_ns()
    next_sample = capture_start
    with ExitStack() as stack:
        _, inodes = open_hierarchy(stack, proc, mount, path)
        for _ in range(sample_count):
            time.sleep(max(0, next_sample - time.monotonic_ns()) / 1_000_000_000)
            started_ns = time.monotonic_ns()
            started_wall = time.time_ns()
            check_process()
            with ExitStack() as observation:
                levels, before = open_hierarchy(observation, proc, mount, path)
                require(before == inodes, 'FIELD_CGROUP_HIERARCHY_CHANGED')
                if in_container:
                    processes, before_namespaces = container_leaf(levels[-1], proc, pid, pid_namespace)
                else:
                    processes = dedicated_leaf(levels[-1], pid)
                rows = [{name: read_control(fd, name, optional=name != 'cpu.stat') for name in FILES} for fd in levels]
                if in_container:
                    processes_after, after_namespaces = container_leaf(levels[-1], proc, pid, pid_namespace)
                else:
                    require(dedicated_leaf(levels[-1], pid) == processes, 'FIELD_CGROUP_DEDICATED_LEAF')
            with ExitStack() as observation:
                _, after = open_hierarchy(observation, proc, mount, path)
                require(after == inodes, 'FIELD_CGROUP_HIERARCHY_CHANGED')
            check_process()
            finished_wall = time.time_ns()
            finished_ns = time.monotonic_ns()
            sample = dict(started_ns=started_ns - capture_start, finished_ns=finished_ns - capture_start,
                          started_unix_ns=started_wall, finished_unix_ns=finished_wall, levels=rows, leaf_procs=processes)
            if in_container:
                sample.update(leaf_procs_after=processes_after, leaf_pid_namespaces=[before_namespaces, after_namespaces])
            size += len(json.dumps(sample)) + 2
            require(size <= MAX_CAPTURE_BYTES - 32768 and finished_ns - capture_start <= MAX_CAPTURE_MS * NS_PER_MS,
                    'FIELD_CGROUP_CAPTURE_LIMIT')
            samples.append(sample)
            next_sample = max(started_ns + interval_ms * NS_PER_MS, finished_ns + NS_PER_MS)
        runtime_end = capture_runtime(candidate, manifest_sha256, role, pid, str(address), port, **runtime_options)
        check_process()
        require(runtime_key(runtime_start) == runtime_key(runtime_end)
                and runtime_start.get('container_id') == runtime_end.get('container_id'), 'FIELD_CGROUP_PROCESS_CHANGED')
    cgroup = dict(path=path, mount_id=mount[1], device=mount[2], namespace_inode=INITIAL_CGROUP_NS, inodes=inodes)
    if in_container:
        cgroup['container_id'] = kubernetes_container_id
    return dict(version=2 if in_container else 1, scope=SCOPE, runtime_start=runtime_start, runtime_end=runtime_end,
                cgroup=cgroup, samples=samples)


def integer(value, minimum=0):
    require(matches(r'[0-9]{1,20}', value) and uint(int(value), minimum), 'FIELD_CGROUP_COUNTER_VALUE')
    return int(value)


def flat_counters(raw, required):
    values = {}
    for row in raw.splitlines():
        parts = row.split()
        require(len(parts) == 2 and matches(r'[a-z_][a-z0-9_]*(?:\.[a-z_][a-z0-9_]*)*', parts[0]) and parts[0] not in values,
                'FIELD_CGROUP_COUNTER_FIELDS')
        values[parts[0]] = integer(parts[1])
    require(required <= values.keys(), 'FIELD_CGROUP_COUNTER_FIELDS')
    return values


def cpuset_ranges(raw):
    result = []
    for part in raw.strip().split(','):
        require(matches(r'[0-9]{1,10}(?:-[0-9]{1,10})?', part), 'FIELD_CGROUP_CPUSET')
        ends = [int(value) for value in part.split('-')]
        require(ends[0] <= ends[-1] and (not result or ends[0] > result[-1][1]), 'FIELD_CGROUP_CPUSET')
        result.append((ends[0], ends[-1]))
    return tuple(result)


def memory_limit(value):
    value = value.strip()
    return None if value == 'max' else integer(value)


def read_level(raw):
    require(fields(raw, set(FILES)) and all(value is None or isinstance(value, str)
            and value.isascii() and len(value) <= MAX_KERNEL_FILE_BYTES for value in raw.values())
            and raw['cpu.stat'] is not None, 'FIELD_CGROUP_LEVEL')
    quota = None
    if raw['cpu.max'] is not None:
        parts = raw['cpu.max'].split()
        require(len(parts) == 2, 'FIELD_CGROUP_CPU_MAX')
        period = integer(parts[1], 1)
        if parts[0] != 'max':
            quota = Fraction(integer(parts[0], 1), period)
    cpu_required = {'usage_usec', 'user_usec', 'system_usec'}
    if quota is not None:
        cpu_required |= {'nr_periods', 'nr_throttled', 'throttled_usec'}
    cpu = flat_counters(raw['cpu.stat'], cpu_required)
    cpus = None if raw['cpuset.cpus.effective'] is None else cpuset_ranges(raw['cpuset.cpus.effective'])
    memory_files = ('memory.current', 'memory.max', 'memory.high', 'memory.events')
    if all(raw[name] is None for name in memory_files):
        return (quota, cpus, None, None), cpu, None, None
    require(all(raw[name] is not None for name in memory_files), 'FIELD_CGROUP_MEMORY_CONTROLLER')
    hard = memory_limit(raw['memory.max'])
    high = memory_limit(raw['memory.high'])
    return (quota, cpus, hard, high), cpu, integer(raw['memory.current'].strip()), flat_counters(
        raw['memory.events'], {'oom', 'oom_kill', *PRESSURE_FIELDS})


def observe_sample(raw, pid, count, *, pid_namespace=None):
    expected_fields = SAMPLE_CLOCK_FIELDS | {'levels', 'leaf_procs'}
    if pid_namespace is not None:
        expected_fields |= {'leaf_procs_after', 'leaf_pid_namespaces'}
    require(fields(raw, expected_fields)
            and all(uint(raw[key], 1 if key.endswith('unix_ns') else 0) for key in SAMPLE_CLOCK_FIELDS)
            and raw['started_ns'] < raw['finished_ns'] and isinstance(raw['leaf_procs'], str)
            and isinstance(raw['levels'], list) and len(raw['levels']) == count, 'FIELD_CGROUP_SAMPLE')
    if pid_namespace is None:
        require(raw['leaf_procs'].splitlines() == [str(pid)], 'FIELD_CGROUP_SAMPLE')
    else:
        namespaces = raw['leaf_pid_namespaces']
        require(isinstance(namespaces, list) and len(namespaces) == 2, 'FIELD_CGROUP_CONTAINER_PID_NAMESPACE')
        for field, member_namespaces in zip(('leaf_procs', 'leaf_procs_after'), namespaces, strict=True):
            check_member_namespaces(container_pids(raw[field], pid), member_namespaces, pid_namespace)
    return [read_level(level) for level in raw['levels']]


def counter_deltas(before, after):
    require(before.keys() == after.keys() and all(before[key] <= after[key] for key in before),
            'FIELD_CGROUP_COUNTER_REGRESSION')
    return {key: after[key] - before[key] for key in before}


def ceiling(numerator, denominator):
    value = Fraction(numerator) / denominator
    return (value.numerator + value.denominator - 1) // value.denominator


def capacity_observation(samples, rows, policy):
    limits = [entry[0] for entry in rows[0]]
    quotas = [quota for quota, _, _, _ in limits if quota is not None]
    hard = [limit for _, _, limit, _ in limits if limit is not None]
    high = [limit for _, _, _, limit in limits if limit is not None]
    cpuset = next((cpus for _, cpus, _, _ in reversed(limits) if cpus is not None), None)
    if not quotas or not hard or cpuset is None or rows[0][-1][2] is None:
        return dict(verdict='INCONCLUSIVE', reason='FIELD_CGROUP_EFFECTIVE_LIMITS_UNAVAILABLE')

    cpu_caps = []
    inherited_cpus = None
    for quota, ranges, _, _ in limits:
        if ranges is not None:
            inherited_cpus = sum(end - start + 1 for start, end in ranges)
        cpu_caps.append(min(quota, inherited_cpus) if quota is not None and inherited_cpus else quota)
    cores = min(*quotas, Fraction(inherited_cpus))
    cpu_caps[-1] = cores
    memory = min(hard + high)
    peaks = dict(cpu_usage_bps=0, cpu_throttle_bps=0, memory_usage_bps=0, throttled_usec=0)
    pressure = dict.fromkeys(OOM_FIELDS + PRESSURE_FIELDS, 0)
    for row in rows:
        for index, ((_, _, level_max, level_high), _, current, _) in enumerate(row):
            if index == len(row) - 1:
                bound = memory
            else:
                bound = min((value for value in (level_max, level_high) if value is not None), default=None)
            if current is not None and bound is not None:
                peaks['memory_usage_bps'] = max(peaks['memory_usage_bps'], ceiling(current * 10000, bound) if bound else 10001)
    for index, (earlier, later) in enumerate(zip(rows, rows[1:])):
        elapsed = samples[index + 1]['started_ns'] - samples[index]['finished_ns']
        if elapsed <= 0:
            return dict(verdict='INCONCLUSIVE', reason='FIELD_CGROUP_SAMPLE_INTERVAL')
        for level_index, ((_, old_cpu, _, _), (_, cpu, _, _)) in enumerate(zip(earlier, later)):
            change = counter_deltas(old_cpu, cpu)
            cap = cpu_caps[level_index]
            if cap is not None:
                peaks['cpu_usage_bps'] = max(peaks['cpu_usage_bps'], ceiling(change['usage_usec'] * 10_000_000, elapsed * cap))
                periods, throttled = change.get('nr_periods', 0), change.get('nr_throttled', 0)
                require(throttled <= periods, 'FIELD_CGROUP_THROTTLE_COUNTER')
                if periods:
                    peaks['cpu_throttle_bps'] = max(peaks['cpu_throttle_bps'], ceiling(throttled * 10000, periods))
                peaks['throttled_usec'] = max(peaks['throttled_usec'], change.get('throttled_usec', 0))
    for index, ((limit, _, _, before), (_, _, _, after)) in enumerate(zip(rows[0], rows[-1])):
        if after is not None and (index == len(limits) - 1 or any(value is not None for value in limit[2:])):
            change = counter_deltas(before, after)
            for key in pressure:
                # Hierarchical events can repeat at parent and child levels.
                pressure[key] = max(pressure[key], change.get(key, 0))
    rejected = [name for name in ('cpu_usage_bps', 'cpu_throttle_bps', 'memory_usage_bps')
                if peaks[name] > policy['max_' + name]]
    if any(pressure[key] for key in OOM_FIELDS):
        rejected.append('oom')
    if any(pressure[key] for key in PRESSURE_FIELDS):
        rejected.append('memory_pressure')
    return dict(verdict='FAIL' if rejected else 'PASS', violated_limits=rejected, observed_peaks=peaks,
                oom_event_deltas={key: pressure[key] for key in OOM_FIELDS},
                memory_pressure_event_deltas={key: pressure[key] for key in PRESSURE_FIELDS},
                effective_cpu_cores=dict(numerator=cores.numerator, denominator=cores.denominator),
                effective_memory_max_bytes=min(hard), effective_memory_pressure_bytes=memory)


def verify_cgroup_capacity(path, sha256, candidate, manifest_sha256, expected_receipts, window_ns, policy,
                           *, expected_container_id=None):
    valid_capacity_policy(policy)
    require(isinstance(window_ns, (list, tuple)) and len(window_ns) == 2 and uint(window_ns[0], 1)
            and uint(window_ns[1], window_ns[0] + 1) and isinstance(expected_receipts, (list, tuple))
            and len(expected_receipts) == 2, 'FIELD_CGROUP_EXPECTED_WINDOW')
    capture = pinned_json(Path(path), sha256, MAX_CAPTURE_BYTES)
    require(fields(capture, {'version', 'scope', 'runtime_start', 'runtime_end', 'cgroup', 'samples'})
            and uint(capture['version'], 1, 2) and capture['scope'] == SCOPE, 'FIELD_CGROUP_CAPTURE')
    start, end, approved_before, approved_after = [validate_receipt(receipt, candidate, manifest_sha256)
        for receipt in (capture['runtime_start'], capture['runtime_end'], *expected_receipts)]
    require(all(runtime_key(start) == runtime_key(receipt) for receipt in (end, approved_before, approved_after)),
            'FIELD_CGROUP_RUNTIME_BINDING')
    cgroup = capture['cgroup']
    in_container = capture['version'] == 2
    cgroup_fields = {'path', 'mount_id', 'device', 'namespace_inode', 'inodes'}
    if in_container:
        cgroup_fields.add('container_id')
    require(fields(cgroup, cgroup_fields)
            and cgroup['namespace_inode'] == INITIAL_CGROUP_NS and uint(cgroup['mount_id'], 1)
            and isinstance(cgroup['device'], list) and len(cgroup['device']) == 2
            and all(uint(item) for item in cgroup['device']) and isinstance(cgroup['inodes'], list)
            and all(uint(item, 1) for item in cgroup['inodes']) and len(set(cgroup['inodes'])) == len(cgroup['inodes'])
            and len(cgroup['inodes']) == len(path_parts(cgroup['path'])) + 1, 'FIELD_CGROUP_HIERARCHY')
    pid_namespace = None
    if in_container:
        require(cgroup['container_id'] == expected_container_id and start['process']['namespace_pid'] == 1,
                'FIELD_CGROUP_CONTAINER_IDENTITY')
        check_container_path(cgroup['path'], expected_container_id)
        if start['role'] == 'dex-router':
            require(all(receipt.get('container_id') == expected_container_id
                        for receipt in (start, end, approved_before, approved_after)), 'FIELD_CGROUP_CONTAINER_IDENTITY')
        pid_namespace = start['process']['pid_namespace']
    samples = capture['samples']
    require(isinstance(samples, list) and 2 <= len(samples) <= MAX_SAMPLES, 'FIELD_CGROUP_SAMPLE_COUNT')
    rows = [observe_sample(sample, start['process']['pid'], len(cgroup['inodes']), pid_namespace=pid_namespace)
            for sample in samples]
    config = [entry[0] for entry in rows[0]]
    require(all([entry[0] for entry in row] == config for row in rows), 'FIELD_CGROUP_LIMITS_CHANGED')
    for earlier, later in zip(rows, rows[1:]):
        for (_, cpu_before, _, mem_before), (_, cpu_after, _, mem_after) in zip(earlier, later):
            counter_deltas(cpu_before, cpu_after)
            require((mem_before is None) == (mem_after is None), 'FIELD_CGROUP_MEMORY_CONTROLLER')
            if mem_before is not None:
                counter_deltas(mem_before, mem_after)

    clock = policy['clock_uncertainty_ms'] * NS_PER_MS
    origins = [sample[wall] - sample[mono] for sample in samples
               for wall, mono in (('started_unix_ns', 'started_ns'), ('finished_unix_ns', 'finished_ns'))]
    require(all(left['finished_ns'] <= right['started_ns'] for left, right in zip(samples, samples[1:]))
            and samples[-1]['finished_ns'] - samples[0]['started_ns'] <= MAX_CAPTURE_MS * NS_PER_MS,
            'FIELD_CGROUP_SAMPLE_INTERVAL')
    use_start = next((i for i in reversed(range(len(samples))) if samples[i]['finished_unix_ns'] + clock <= window_ns[0]), None)
    use_end = next((i for i, sample in enumerate(samples) if sample['started_unix_ns'] - clock >= window_ns[1]), None)
    sufficient = (max(origins) - min(origins) <= 2 * clock + NS_PER_MS
                  and all(row['started_unix_ns'] <= row['finished_unix_ns'] for row in samples)
                  and all(left['finished_unix_ns'] <= right['started_unix_ns'] for left, right in zip(samples, samples[1:]))
                  and start['observation_unix_ns'][1] <= samples[0]['started_unix_ns']
                  and end['observation_unix_ns'][0] >= samples[-1]['finished_unix_ns']
                  and approved_before['observation_unix_ns'][1] + clock <= window_ns[0]
                  and approved_after['observation_unix_ns'][0] - clock >= window_ns[1]
                  and use_start is not None and use_end is not None and use_end - use_start + 1 >= policy['min_samples'])
    report = dict(version=capture['version'], scope=SCOPE, role=start['role'], manifest_sha256=manifest_sha256,
                  capture_sha256=sha256, window_unix_ns=list(window_ns), sample_count=0)
    if in_container:
        report['container_id'] = expected_container_id
    if not sufficient:
        return dict(report, verdict='INCONCLUSIVE', reason='FIELD_CGROUP_WINDOW_UNPROVEN')
    selected = samples[use_start:use_end + 1]
    max_gap = max(max(right['finished_ns'] - left['started_ns'],
                      right['finished_unix_ns'] - left['started_unix_ns'] + 2 * clock)
                  for left, right in zip(selected, selected[1:]))
    report.update(sample_count=len(selected), max_observed_sample_gap_ns=max_gap)
    if max_gap > policy['max_sample_gap_ms'] * NS_PER_MS:
        return dict(report, verdict='INCONCLUSIVE', reason='FIELD_CGROUP_SAMPLE_SPACING')
    result = capacity_observation(selected, rows[use_start:use_end + 1], policy)
    if result['verdict'] != 'INCONCLUSIVE':
        report['observed_interval_unix_ns'] = [selected[0]['started_unix_ns'] - clock,
                                               selected[-1]['finished_unix_ns'] + clock]
    return dict(report, **result)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    command = cli.add_subparsers(dest='command', required=True).add_parser('capture')
    command.add_argument('--manifest', required=True, type=Path)
    command.add_argument('--manifest-sha256', required=True)
    command.add_argument('--role', required=True, choices=ROLES)
    command.add_argument('--pid', required=True, type=int)
    command.add_argument('--address', required=True)
    command.add_argument('--port', required=True, type=int)
    command.add_argument('--sample-count', required=True, type=int)
    command.add_argument('--interval-ms', required=True, type=int)
    command.add_argument('--kubernetes-container-id', help='approved workload CRI container ID without runtime prefix')
    args = cli.parse_args()
    try:
        candidate = read_build_manifest(args.manifest, args.manifest_sha256)
        result = capture_cgroup_capacity(candidate, args.manifest_sha256, args.role, args.pid, args.address, args.port,
                                         sample_count=args.sample_count, interval_ms=args.interval_ms,
                                         kubernetes_container_id=args.kubernetes_container_id)
    except (OSError, ValueError, IndexError, StopIteration) as error:
        print(str(error) if str(error).startswith('FIELD_CGROUP_') else 'Linux cgroup capacity capture rejected.', file=sys.stderr)
        return 2
    print(json.dumps(result, separators=(',', ':')))
    return 0


if __name__ == '__main__':
    sys.exit(main())
