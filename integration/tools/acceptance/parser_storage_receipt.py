#!/usr/bin/env python3
"""Observe a writable mount at a candidate Parser's declared state path on Linux."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import platform
import re
import stat
import sys
import time

from parser_build_manifest import read_build_manifest, require
from parser_runtime_receipt import capture_runtime, listener_address, process_identity


SCOPE = 'LINUX_PARSER_STATE_MOUNT'
ROLES = ('go-parser', 'rust-parser')
MOUNT_ESCAPES = {'040': ' ', '011': '\t', '012': '\n', '134': '\\'}
CONTAINER_LEAF = re.compile(r'(?:docker|cri-containerd|containerd|crio)-([0-9a-f]{64})\.scope|([0-9a-f]{64})')
CHAIN_KEY = re.compile(r'(?:evm:[1-9][0-9]*|solana:[A-Za-z0-9_-]+)')
NVME_NAMESPACE = re.compile(r'(nvme[0-9]+)n[1-9][0-9]*')
NVME_PARTITION = re.compile(r'(nvme[0-9]+n[1-9][0-9]*)p([1-9][0-9]*)')
EBS_VOLUME_SERIAL = re.compile(rb'vol-?([0-9a-f]{8}|[0-9a-f]{17})')
WHOLE_FILE_LOCK = re.compile(rb'lock:\s+[0-9]+:\s+(FLOCK|POSIX)\s+ADVISORY\s+WRITE\s+([0-9]+)'
                             rb'\s+([0-9a-f]+):([0-9a-f]+):([0-9]+)\s+0\s+EOF')
MAX_FD_SCAN = 65_536
MAX_LOCK_FD_SCAN = 64
MAX_FDINFO_BYTES = 16 << 10
MAX_PROCESS_STATUS_BYTES = 64 << 10
MAX_SYSFS_VALUE_BYTES = 128


def directory_components(path):
    require(isinstance(path, str) and path.startswith('/') and '\0' not in path, 'PARSER_STORAGE_STATE_PATH')
    components = path[1:].split('/') if path != '/' else []
    require(all(component not in ('', '.', '..') for component in components), 'PARSER_STORAGE_STATE_PATH')
    return components


@contextmanager
def open_state_directory(process, components):
    flags = os.O_PATH | os.O_DIRECTORY | os.O_CLOEXEC
    # This trusted procfs link is the target's root, including its mount namespace.
    root = os.open(process / 'root', flags)
    directory = root
    try:
        for component in components:
            try:
                child = os.open(component, flags | os.O_NOFOLLOW, dir_fd=directory)
            except OSError as error:
                raise ValueError('PARSER_STORAGE_STATE_DIRECTORY') from error
            if directory != root:
                os.close(directory)
            directory = child
        yield root, directory
    finally:
        if directory != root:
            os.close(directory)
        os.close(root)


def descriptor_mount_id(proc, descriptor):
    with (proc / 'self/fdinfo' / str(descriptor)).open(encoding='ascii') as stream:
        values = [line.split()[-1] for line in stream if line.startswith('mnt_id:')]
    require(len(values) == 1 and values[0].isdecimal() and int(values[0]) > 0, 'PARSER_STORAGE_MOUNT_ID')
    return int(values[0])


@contextmanager
def open_chain_lock(directory, chain_key):
    if chain_key is None:
        yield None
        return
    flags = os.O_PATH | os.O_CLOEXEC | os.O_NOFOLLOW
    try:
        chain_directory = os.open(chain_key.replace(':', '-'), flags | os.O_DIRECTORY, dir_fd=directory)
    except OSError as error:
        raise ValueError('PARSER_STORAGE_LOCK_PATH') from error
    try:
        try:
            lock = os.open('LOCK', flags, dir_fd=chain_directory)
        except OSError as error:
            raise ValueError('PARSER_STORAGE_LOCK_PATH') from error
        try:
            info = os.fstat(lock)
            require(stat.S_ISREG(info.st_mode) and info.st_ino > 0 and info.st_nlink == 1,
                    'PARSER_STORAGE_LOCK_PATH')
            yield chain_directory, lock
        finally:
            os.close(lock)
    finally:
        os.close(chain_directory)


def fdinfo_lock_kind(raw, pid, mount_id, device, inode):
    flags, mounts, inodes, locks = [], [], [], []
    for line in raw.splitlines():
        if line.startswith(b'flags:'):
            flags.append(line.partition(b':')[2].strip())
        elif line.startswith(b'mnt_id:'):
            mounts.append(line.partition(b':')[2].strip())
        elif line.startswith(b'ino:'):
            inodes.append(line.partition(b':')[2].strip())
        elif line.startswith(b'lock:'):
            locks.append(line)
    if (len(flags) != 1 or re.fullmatch(rb'[0-7]+', flags[0]) is None
            or (int(flags[0], 8) & os.O_ACCMODE) not in (os.O_WRONLY, os.O_RDWR)
            or mounts != [str(mount_id).encode('ascii')] or inodes != [str(inode).encode('ascii')]):
        return set()
    found = set()
    for line in locks:
        match = WHOLE_FILE_LOCK.fullmatch(line)
        if match is None:
            continue
        kind, owner, major, minor, locked_inode = match.groups()
        if int(owner) == pid and (int(major, 16), int(minor, 16), int(locked_inode)) == (*device, inode):
            found.add(kind.decode('ascii'))
    return found


def owned_lock_kind(process, pid, device_id, inode, mount_id):
    with (process / 'status').open('rb') as stream:
        status = stream.read(MAX_PROCESS_STATUS_BYTES + 1)
    # The kernel translates both fdinfo lock owner PID and Tgid to the PID
    # namespace in which /proc was mounted. The process's innermost PID can differ.
    groups = [line.partition(b':')[2].strip() for line in status.splitlines() if line.startswith(b'Tgid:')]
    require(len(status) <= MAX_PROCESS_STATUS_BYTES and groups == [str(pid).encode('ascii')],
            'PARSER_STORAGE_LOCK_OWNER_PID')
    device = os.major(device_id), os.minor(device_id)
    found, scanned = set(), 0

    def matches(info):
        return info.st_dev == device_id and info.st_ino == inode and stat.S_ISREG(info.st_mode) and info.st_nlink == 1

    with os.scandir(process / 'fd') as descriptors:
        for index, descriptor in enumerate(descriptors):
            require(index < MAX_FD_SCAN, 'PARSER_STORAGE_LOCK_FD_LIMIT')
            if not descriptor.name.isascii() or not descriptor.name.isdecimal():
                continue
            try:
                if not matches(os.stat(descriptor.path)):
                    continue
                scanned += 1
                require(scanned <= MAX_LOCK_FD_SCAN, 'PARSER_STORAGE_LOCK_FD_LIMIT')
                with (process / 'fdinfo' / descriptor.name).open('rb') as stream:
                    raw = stream.read(MAX_FDINFO_BYTES + 1)
                require(len(raw) <= MAX_FDINFO_BYTES, 'PARSER_STORAGE_LOCK_FD_LIMIT')
                kinds = fdinfo_lock_kind(raw, pid, mount_id, device, inode)
                if kinds and matches(os.stat(descriptor.path)):
                    found.update(kinds)
            except FileNotFoundError:
                continue  # A descriptor closed or changed while being inspected.
    require(found, 'PARSER_STORAGE_LOCK_NOT_OWNED')
    require(len(found) == 1, 'PARSER_STORAGE_LOCK_AMBIGUOUS')
    return next(iter(found))


def observe_chain_lock(proc, process, pid, target, mount):
    chain_directory, lock = target
    chain_info, info = os.fstat(chain_directory), os.fstat(lock)
    device = os.makedev(mount['device_major'], mount['device_minor'])
    mount_id = mount['mount_id']
    require(info.st_nlink == 1 and chain_info.st_dev == info.st_dev == device
            and descriptor_mount_id(proc, chain_directory) == descriptor_mount_id(proc, lock) == mount_id,
            'PARSER_STORAGE_LOCK_MOUNT')
    kind = owned_lock_kind(process, pid, info.st_dev, info.st_ino, mount_id)
    return chain_info.st_ino, info.st_ino, kind


def mount_record(stream, mount_id, state_path, device):
    lines = [line for line in stream if line.split(' ', 1)[0] == str(mount_id)]
    require(len(lines) == 1, 'PARSER_STORAGE_MOUNT_RECORD')
    line, = lines
    columns = line.rstrip('\n').split(' ')
    require(len(columns) >= 10 and '-' in columns[6:], 'PARSER_STORAGE_MOUNT_RECORD')
    separator = columns.index('-', 6)
    require(len(columns) == separator + 4, 'PARSER_STORAGE_MOUNT_RECORD')
    filesystem, _, super_options = columns[separator + 1:]
    require(filesystem and columns[2] == f'{device[0]}:{device[1]}', 'PARSER_STORAGE_MOUNT_DEVICE')
    mount_path = re.sub(r'\\(040|011|012|134)', lambda match: MOUNT_ESCAPES[match[1]], columns[4])
    require(mount_path.startswith('/')
            and (state_path == mount_path or state_path.startswith(mount_path.rstrip('/') + '/')),
            'PARSER_STORAGE_MOUNT_PATH')
    for value in (columns[5], super_options):
        options = value.split(',')
        require('rw' in options and 'ro' not in options, 'PARSER_STORAGE_MOUNT_READ_ONLY')
    return mount_path, filesystem, line


def process_container_id(process):
    candidates = set()
    with (process / 'cgroup').open(encoding='utf-8', errors='surrogateescape') as stream:
        for line in stream:
            membership = line.rstrip('\n').split(':', 2)
            require(len(membership) == 3 and membership[2].startswith('/'), 'PARSER_STORAGE_CGROUP')
            match = CONTAINER_LEAF.fullmatch(membership[2].rsplit('/', 1)[-1])
            if match is not None:
                candidates.add(match[1] or match[2])
    require(len(candidates) <= 1, 'PARSER_STORAGE_CGROUP_AMBIGUOUS')
    return next(iter(candidates), None)


def observe_mount(proc, process, root, directory, state_path):
    root_info, state_info = os.fstat(root), os.fstat(directory)
    namespace = (process / 'ns/mnt').stat()
    mount_id = descriptor_mount_id(proc, directory)
    device = (os.major(state_info.st_dev), os.minor(state_info.st_dev))
    with (process / 'mountinfo').open(encoding='utf-8', errors='surrogateescape') as stream:
        mount_path, filesystem, kernel_record = mount_record(stream, mount_id, state_path, device)
    public = dict(state_path=state_path, mount_path=mount_path, mount_id=mount_id, mount_namespace=namespace.st_ino,
                  device_major=device[0], device_minor=device[1], filesystem=filesystem,
                  container_id=process_container_id(process))
    comparison = (namespace.st_dev, root_info.st_dev, root_info.st_ino, state_info.st_dev, state_info.st_ino, kernel_record)
    return public, comparison


def sysfs_value(path):
    with path.open('rb') as stream:
        value = stream.read(MAX_SYSFS_VALUE_BYTES + 1)
    require(0 < len(value) <= MAX_SYSFS_VALUE_BYTES, 'PARSER_STORAGE_EBS_NVME_DEVICE')
    return value.strip()


def observe_ebs_nvme_volume(sysfs, major, minor):
    """Return the EBS volume ID and kernel identity for a directly mounted device."""
    try:
        sysfs = sysfs.resolve(strict=True)
        number = f'{major}:{minor}'
        device = (sysfs / 'dev/block' / number).resolve(strict=True)
        devices = sysfs / 'devices'
        require(devices in device.parents and devices / 'virtual' not in device.parents
                and sysfs_value(device / 'dev') == number.encode('ascii'), 'PARSER_STORAGE_EBS_NVME_DEVICE')
        partition = NVME_PARTITION.fullmatch(device.name)
        namespace = device
        if partition is not None:
            namespace = device.parent
            require(namespace.name == partition[1] and sysfs_value(device / 'partition') == partition[2].encode('ascii'),
                    'PARSER_STORAGE_EBS_NVME_DEVICE')
        nvme = NVME_NAMESPACE.fullmatch(namespace.name)
        controller = namespace.parent
        require(nvme is not None and controller.name == nvme[1], 'PARSER_STORAGE_EBS_NVME_DEVICE')
        require(sysfs_value(controller / 'model') == b'Amazon Elastic Block Store', 'PARSER_STORAGE_EBS_NVME_MODEL')
        serial = EBS_VOLUME_SERIAL.fullmatch(sysfs_value(controller / 'serial'))
        require(serial is not None, 'PARSER_STORAGE_EBS_NVME_VOLUME_ID')
        device_info, controller_info = device.stat(), controller.stat()
    except (OSError, RuntimeError) as error:
        raise ValueError('PARSER_STORAGE_EBS_NVME_DEVICE') from error
    return 'vol-' + serial[1].decode('ascii'), (device, device_info.st_dev, device_info.st_ino,
                                               controller_info.st_dev, controller_info.st_ino)


def capture_storage(candidate, manifest_sha256, role, pid, address, port, state_path, *, chain_key=None, ebs_nvme=False):
    require(not ebs_nvme or chain_key is not None, 'PARSER_STORAGE_EBS_NVME_CHAIN_REQUIRED')
    require(platform.system() == 'Linux', 'PARSER_STORAGE_LINUX_REQUIRED')
    require(role in ROLES and type(pid) is int and pid > 0 and type(port) is int and 1 <= port <= 65535,
            'PARSER_STORAGE_CAPTURE_ARGUMENTS')
    require(chain_key is None or (isinstance(chain_key, str) and len(chain_key) <= 255 and CHAIN_KEY.fullmatch(chain_key)),
            'PARSER_STORAGE_CHAIN_KEY')
    components = directory_components(state_path)
    address = listener_address(address)
    proc = Path('/proc')
    sysfs = Path('/sys')
    process = proc / str(pid)
    started = time.time_ns()
    identity = process_identity(proc, process, address, port)
    with open_state_directory(process, components) as (root, directory), open_chain_lock(directory, chain_key) as target:
        before = observe_mount(proc, process, root, directory, state_path)
        ebs_before = (observe_ebs_nvme_volume(sysfs, before[0]['device_major'], before[0]['device_minor'])
                      if ebs_nvme else None)
        lock_before = observe_chain_lock(proc, process, pid, target, before[0]) if target is not None else None
        runtime = capture_runtime(candidate, manifest_sha256, role, pid, str(address), port)
        with (open_state_directory(process, components) as (new_root, new_directory),
              open_chain_lock(new_directory, chain_key) as new_target):
            after = observe_mount(proc, process, new_root, new_directory, state_path)
            lock_after = observe_chain_lock(proc, process, pid, new_target, after[0]) if new_target is not None else None
            ebs_after = (observe_ebs_nvme_volume(sysfs, after[0]['device_major'], after[0]['device_minor'])
                         if ebs_nvme else None)
        require(lock_before == lock_after, 'PARSER_STORAGE_LOCK_CHANGED')
        require(ebs_before == ebs_after, 'PARSER_STORAGE_EBS_NVME_CHANGED')
        require(before == after and runtime['process'] == dict(pid=pid, **identity)
                and identity == process_identity(proc, process, address, port), 'PARSER_STORAGE_PROCESS_OR_MOUNT_CHANGED')
    finished = time.time_ns()
    runtime_start, runtime_end = runtime['observation_unix_ns']
    require(0 < started <= runtime_start <= runtime_end <= finished, 'PARSER_STORAGE_CLOCK')
    receipt = dict(version=1, scope=SCOPE, runtime=runtime, **before[0], observation_unix_ns=[started, finished])
    if lock_before is not None:
        _, inode, kind = lock_before
        receipt.update(version=2, chain_key=chain_key, kv_lock_inode=inode, kv_lock_kind=kind)
    if ebs_before is not None:
        receipt.update(version=3, ebs_nvme_volume_id=ebs_before[0])
    return receipt


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--manifest', type=Path, required=True)
    cli.add_argument('--manifest-sha256', required=True)
    cli.add_argument('--role', choices=ROLES, required=True)
    cli.add_argument('--pid', type=int, required=True)
    cli.add_argument('--address', required=True)
    cli.add_argument('--port', type=int, required=True)
    cli.add_argument('--state-path', required=True)
    cli.add_argument('--chain-key', help='also verify the running owner holds this chain KV lock')
    cli.add_argument('--ebs-nvme', action='store_true', help='also bind the chain KV lock device to its EC2 EBS NVMe volume')
    args = cli.parse_args()
    try:
        candidate = read_build_manifest(args.manifest, args.manifest_sha256)
        receipt = capture_storage(candidate, args.manifest_sha256, args.role, args.pid, args.address, args.port,
                                  args.state_path, chain_key=args.chain_key, ebs_nvme=args.ebs_nvme)
    except (OSError, IndexError, StopIteration):
        print('PARSER_STORAGE_OBSERVATION_UNAVAILABLE', file=sys.stderr)
        return 1
    except ValueError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
