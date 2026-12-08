#!/usr/bin/env python3
"""Collect passive Linux pidfd, sysfs and kernel-log observations."""

import argparse
import base64
import json
import os
from pathlib import Path
import platform
import select
import stat
import sys
from tempfile import NamedTemporaryFile
import time

from parser_build_manifest import read_build_manifest
from parser_fault_receipt import MAX_ARMED_BYTES, ROLES, validate_armed_event
from parser_field_evidence import matches, require, uint
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_field_terminal_fault import (
    DISK_SCOPE, EXIT_SCOPE, KMSG_SCOPE, MAX_RECORD_BYTES, MAX_RECORDS, native_kernel_record, validate_device,
)
from parser_runtime_receipt import capture_runtime
from parser_storage_receipt import observe_ebs_nvme_volume, sysfs_value


MAX_SCAN = 65_536


def boot_id():
    boot = Path('/proc/sys/kernel/random/boot_id').read_text(encoding='ascii').strip()
    require(matches(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}', boot), 'PARSER_TERMINAL_BOOT_ID')
    return boot


def event_receipt(event, scope):
    return dict(version=1, scope=scope, event_id=event['event_id'], nonce=event['nonce'])


def observe_exit(event, candidate, manifest_sha256, role, pid, address, port, wait_ms):
    require(platform.system() == 'Linux' and hasattr(os, 'pidfd_open'), 'PARSER_TERMINAL_PIDFD_REQUIRED')
    require(role in ROLES and uint(pid, 1) and uint(wait_ms, 1, 300_000), 'PARSER_TERMINAL_PIDFD_INPUT')
    fd = os.pidfd_open(pid, 0)
    try:
        poller = select.poll()
        poller.register(fd, select.POLLIN)
        with Path(f'/proc/self/fdinfo/{fd}').open('rb') as stream:
            fdinfo = stream.read(4097)
        require(len(fdinfo) <= 4096 and [row.split() for row in fdinfo.splitlines() if row.startswith(b'Pid:')]
                == [[b'Pid:', str(pid).encode('ascii')]], 'PARSER_TERMINAL_PIDFD_IDENTITY')
        runtime = capture_runtime(candidate, manifest_sha256, role, pid, address, port)
        alive = time.time_ns()
        require(not poller.poll(0), 'PARSER_TERMINAL_PROCESS_ALREADY_EXITED')
        observed = poller.poll(wait_ms)
        exited = time.time_ns()
        require(len(observed) == 1 and observed[0][0] == fd
                and observed[0][1] in (select.POLLIN, select.POLLIN | select.POLLHUP), 'PARSER_TERMINAL_EXIT_NOT_OBSERVED')
        boot = boot_id()
        require(boot == runtime['process']['boot_id'] and runtime['observation_unix_ns'][1] <= alive < exited,
                'PARSER_TERMINAL_EXIT_CLOCK')
        return dict(event_receipt(event, EXIT_SCOPE), runtime=runtime, boot_id=boot, alive_checked_unix_ns=alive,
                    exit_observed_unix_ns=exited, poll_mask=observed[0][1])
    finally:
        os.close(fd)


def read_unsigned(path):
    value = sysfs_value(path)
    require(value.isdigit() and len(value) <= 20, 'PARSER_TERMINAL_SYSFS_VALUE')
    return int(value)


def read_device(sysfs, major, minor):
    volume, identity = observe_ebs_nvme_volume(sysfs, major, minor)
    path = identity[0]
    namespace = path.parent if (path / 'partition').is_file() else path
    device = dict(name=path.name, disk_name=namespace.name, device_major=major, device_minor=minor,
                  diskseq=read_unsigned(namespace / 'diskseq'), ebs_nvme_volume_id=volume,
                  start_sector=0 if namespace == path else read_unsigned(path / 'start'),
                  sectors=read_unsigned(path / 'size'))
    validate_device(device)
    return device, identity


def observe_disk(event, mount, mount_pin):
    require(platform.system() == 'Linux' and mount.get('version') == 3
            and mount.get('scope') == 'LINUX_PARSER_STATE_MOUNT', 'PARSER_TERMINAL_MOUNT_REQUIRED')
    major, minor = mount['device_major'], mount['device_minor']
    require(uint(major, 1, (1 << 32) - 1) and uint(minor, 0, (1 << 32) - 1), 'PARSER_TERMINAL_MOUNT_REQUIRED')
    begin, mono_begin = time.time_ns(), time.monotonic_ns()
    boot = boot_id()
    first, identity = read_device(Path('/sys'), major, minor)
    latest, latest_identity = read_device(Path('/sys'), major, minor)
    require(first == latest and identity == latest_identity and boot_id() == boot == mount['runtime']['process']['boot_id']
            and first['ebs_nvme_volume_id'] == mount['ebs_nvme_volume_id'], 'PARSER_TERMINAL_BLOCK_DEVICE_CHANGED')
    mono_end, end = time.monotonic_ns(), time.time_ns()
    return dict(event_receipt(event, DISK_SCOPE), boot_id=boot, mount_sha256=mount_pin, device=first,
                observation_unix_ns=[begin, end], monotonic_ns=[mono_begin, mono_end])


def collect_native_kernel_records(fd, device, minimum_ns):
    records = []
    for _ in range(MAX_SCAN):
        try:
            raw = os.read(fd, MAX_RECORD_BYTES)
        except BlockingIOError:
            return records
        require(raw, 'PARSER_TERMINAL_KERNEL_LOG_READ')
        decoded = native_kernel_record(raw, device)
        if decoded is not None and decoded['monotonic_ns'] > minimum_ns:
            require(len(records) < MAX_RECORDS, 'PARSER_TERMINAL_KERNEL_LOG_LIMIT')
            records.append(base64.b64encode(raw).decode('ascii'))
    raise ValueError('PARSER_TERMINAL_KERNEL_LOG_LIMIT')


def observe_kernel(event, previous):
    require(platform.system() == 'Linux' and previous.get('version') == 1 and previous.get('scope') == DISK_SCOPE
            and all(previous.get(key) == event[key] for key in ('event_id', 'nonce')), 'PARSER_TERMINAL_DISK_BASELINE')
    device, prior = previous['device'], previous['monotonic_ns']
    validate_device(device)
    require(isinstance(prior, list) and len(prior) == 2 and uint(prior[0], 1) and uint(prior[1], prior[0]),
            'PARSER_TERMINAL_DISK_BASELINE')
    begin, mono_begin = time.time_ns(), time.monotonic_ns()
    boot = boot_id()
    require(boot == previous['boot_id'], 'PARSER_TERMINAL_BLOCK_BOOT')
    fd = os.open('/dev/kmsg', os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC | os.O_NOFOLLOW)
    try:
        info = os.fstat(fd)
        require(stat.S_ISCHR(info.st_mode) and (os.major(info.st_rdev), os.minor(info.st_rdev)) == (1, 11),
                'PARSER_TERMINAL_KERNEL_LOG_DEVICE')
        records = collect_native_kernel_records(fd, device, prior[1])
    finally:
        os.close(fd)
    require(records and boot_id() == boot, 'PARSER_TERMINAL_KERNEL_ERROR_NOT_OBSERVED')
    mono_end, end = time.monotonic_ns(), time.time_ns()
    return dict(event_receipt(event, KMSG_SCOPE), boot_id=boot, mount_sha256=previous['mount_sha256'],
                records_base64=records, observation_unix_ns=[begin, end], monotonic_ns=[mono_begin, mono_end])


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--armed', type=Path, required=True)
    cli.add_argument('--armed-sha256', required=True)
    cli.add_argument('--out', type=Path, required=True)
    commands = cli.add_subparsers(dest='mode', required=True)
    exit_probe = commands.add_parser('observe-exit')
    exit_probe.add_argument('--manifest', type=Path, required=True)
    exit_probe.add_argument('--manifest-sha256', required=True)
    exit_probe.add_argument('--role', choices=ROLES, required=True)
    exit_probe.add_argument('--pid', type=int, required=True)
    exit_probe.add_argument('--address', required=True)
    exit_probe.add_argument('--port', type=int, required=True)
    exit_probe.add_argument('--wait-ms', type=int, default=60_000)
    disk = commands.add_parser('observe-disk')
    disk.add_argument('--mount', type=Path, required=True)
    disk.add_argument('--mount-sha256', required=True)
    kernel = commands.add_parser('observe-kernel')
    kernel.add_argument('--before', type=Path, required=True)
    kernel.add_argument('--before-sha256', required=True)
    args = cli.parse_args()
    try:
        armed = pinned_json(args.armed, args.armed_sha256, MAX_ARMED_BYTES)
        validate_armed_event(armed)
        if args.mode == 'observe-exit':
            candidate = read_build_manifest(args.manifest, args.manifest_sha256)
            report = observe_exit(armed, candidate, args.manifest_sha256, args.role, args.pid, args.address, args.port,
                                  args.wait_ms)
        elif args.mode == 'observe-disk':
            mount = pinned_json(args.mount, args.mount_sha256, MAX_POLICY_BYTES)
            report = observe_disk(armed, mount, args.mount_sha256)
        else:
            previous = pinned_json(args.before, args.before_sha256, MAX_POLICY_BYTES)
            report = observe_kernel(armed, previous)
        with NamedTemporaryFile(dir=args.out.parent) as stream:
            stream.write((json.dumps(report, separators=(',', ':')) + '\n').encode('utf-8'))
            stream.flush()
            os.fsync(stream.fileno())
            os.link(stream.name, args.out)
    except (OSError, ValueError, TypeError, KeyError, IndexError, StopIteration, RecursionError) as error:
        reason = str(error)
        print(reason if matches(r'PARSER_TERMINAL_[A-Z_]+', reason) else 'PARSER_TERMINAL_OBSERVATION_UNAVAILABLE',
              file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
