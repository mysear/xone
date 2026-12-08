#!/usr/bin/env python3
"""Observe a writable mount at a candidate Parser's declared state path on Linux."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import platform
import re
import sys
import time

from parser_build_manifest import read_build_manifest, require
from parser_runtime_receipt import capture_runtime, listener_address, process_identity


SCOPE = 'LINUX_PARSER_STATE_MOUNT'
ROLES = ('go-parser', 'rust-parser')
MOUNT_ESCAPES = {'040': ' ', '011': '\t', '012': '\n', '134': '\\'}
CONTAINER_LEAF = re.compile(r'(?:docker|cri-containerd|containerd|crio)-([0-9a-f]{64})\.scope|([0-9a-f]{64})')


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


def capture_storage(candidate, manifest_sha256, role, pid, address, port, state_path):
    require(platform.system() == 'Linux', 'PARSER_STORAGE_LINUX_REQUIRED')
    require(role in ROLES and type(pid) is int and pid > 0 and type(port) is int and 1 <= port <= 65535,
            'PARSER_STORAGE_CAPTURE_ARGUMENTS')
    components = directory_components(state_path)
    address = listener_address(address)
    proc = Path('/proc')
    process = proc / str(pid)
    started = time.time_ns()
    identity = process_identity(proc, process, address, port)
    with open_state_directory(process, components) as (root, directory):
        before = observe_mount(proc, process, root, directory, state_path)
        runtime = capture_runtime(candidate, manifest_sha256, role, pid, str(address), port)
        with open_state_directory(process, components) as (new_root, new_directory):
            after = observe_mount(proc, process, new_root, new_directory, state_path)
        require(before == after and runtime['process'] == dict(pid=pid, **identity)
                and identity == process_identity(proc, process, address, port), 'PARSER_STORAGE_PROCESS_OR_MOUNT_CHANGED')
    finished = time.time_ns()
    runtime_start, runtime_end = runtime['observation_unix_ns']
    require(0 < started <= runtime_start <= runtime_end <= finished, 'PARSER_STORAGE_CLOCK')
    return dict(version=1, scope=SCOPE, runtime=runtime, **before[0], observation_unix_ns=[started, finished])


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--manifest', type=Path, required=True)
    cli.add_argument('--manifest-sha256', required=True)
    cli.add_argument('--role', choices=ROLES, required=True)
    cli.add_argument('--pid', type=int, required=True)
    cli.add_argument('--address', required=True)
    cli.add_argument('--port', type=int, required=True)
    cli.add_argument('--state-path', required=True)
    args = cli.parse_args()
    try:
        candidate = read_build_manifest(args.manifest, args.manifest_sha256)
        receipt = capture_storage(candidate, args.manifest_sha256, args.role, args.pid, args.address, args.port,
                                  args.state_path)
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
