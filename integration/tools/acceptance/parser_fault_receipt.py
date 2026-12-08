#!/usr/bin/env python3
"""Observe a Linux Parser task group's state and bind it to a candidate listener."""

import argparse
import json
from pathlib import Path
import platform
import re
import sys
import time

from parser_build_manifest import is_hex, read_build_manifest, require
from parser_field_sampler import pinned_json
from parser_runtime_receipt import capture_runtime, executable_stamp, listener_address, process_identity


SCOPE = 'LINUX_PARSER_PROCESS_STATE'
ROLES = ('go-parser', 'rust-parser')
ARMED_FIELDS = {'version', 'event_id', 'nonce'}
MAX_ARMED_BYTES = 4096
TASK_STATES = {'RUNNING': {b'R', b'S', b'D'}, 'STOPPED': {b'T'}}


def validate_armed_event(event):
    require(isinstance(event, dict) and set(event) == ARMED_FIELDS
            and type(event['version']) is int and event['version'] == 1
            and isinstance(event['event_id'], str)
            and re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]{0,127}', event['event_id']) is not None
            and is_hex(event['nonce'], 32), 'PARSER_FAULT_ARMED_EVENT')


def task_ids(directory):
    names = {entry.name for entry in directory.iterdir()}
    require(names and all(name.isascii() and name.isdecimal() for name in names), 'PARSER_FAULT_THREAD_GROUP_CHANGED')
    return names


def thread_census(process, pid, leader_start, states):
    with (process / 'status').open('rb') as stream:
        group = next((line.split()[1] for line in stream if line.startswith(b'Tgid:')), None)
    require(group == str(pid).encode('ascii'), 'PARSER_FAULT_THREAD_GROUP_CHANGED')
    directory = process / 'task'
    names = task_ids(directory)
    births = {}
    for tid in names:
        raw = (directory / tid / 'stat').read_bytes()
        # Field 2 is parenthesized and may itself contain closing parentheses.
        header, separator, tail = raw.rpartition(b')')
        fields = tail.split()
        require(separator and header.startswith(tid.encode('ascii') + b' (') and len(fields) > 19
                and fields[19].isdigit(), 'PARSER_FAULT_THREAD_STAT')
        require(fields[0] in states, 'PARSER_FAULT_THREAD_STATE_MISMATCH')
        births[tid] = int(fields[19])
    require(births.get(str(pid)) == leader_start and names == task_ids(directory), 'PARSER_FAULT_THREAD_GROUP_CHANGED')
    return births


def capture_process_state(candidate, manifest_sha256, event, role, pid, address, port, state):
    """Read two complete thread censuses bracketing the existing runtime receipt."""
    validate_armed_event(event)
    require(platform.system() == 'Linux', 'PARSER_FAULT_LINUX_REQUIRED')
    require(role in ROLES and isinstance(state, str) and state in TASK_STATES and type(pid) is int and pid > 0
            and type(port) is int and 1 <= port <= 65535, 'PARSER_FAULT_CAPTURE_ARGUMENTS')
    address = listener_address(address)
    proc = Path('/proc')
    process = proc / str(pid)
    exe = process / 'exe'
    started = time.time_ns()
    try:
        identity = process_identity(proc, process, address, port)
        executable = executable_stamp(exe.stat())
        before = thread_census(process, pid, identity['start_ticks'], TASK_STATES[state])
        runtime = capture_runtime(candidate, manifest_sha256, role, pid, str(address), port)
        after = thread_census(process, pid, identity['start_ticks'], TASK_STATES[state])
        require(runtime['process'] == dict(pid=pid, **identity)
                and identity == process_identity(proc, process, address, port)
                and executable == executable_stamp(exe.stat()), 'PARSER_FAULT_PROCESS_CHANGED')
    except (OSError, IndexError, StopIteration) as error:
        raise ValueError('PARSER_FAULT_PROCESS_UNAVAILABLE') from error
    require(state != 'STOPPED' or before == after, 'PARSER_FAULT_THREAD_GROUP_CHANGED')
    finished = time.time_ns()
    runtime_start, runtime_end = runtime['observation_unix_ns']
    require(0 < started <= runtime_start <= runtime_end <= finished, 'PARSER_FAULT_CLOCK')
    return dict(version=1, scope=SCOPE, event_id=event['event_id'], nonce=event['nonce'], state=state,
                thread_count=min(len(before), len(after)), observation_unix_ns=[started, finished], runtime=runtime)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--manifest', type=Path, required=True)
    cli.add_argument('--manifest-sha256', required=True)
    cli.add_argument('--armed', type=Path, required=True)
    cli.add_argument('--armed-sha256', required=True)
    cli.add_argument('--role', choices=ROLES, required=True)
    cli.add_argument('--pid', type=int, required=True)
    cli.add_argument('--address', required=True)
    cli.add_argument('--port', type=int, required=True)
    cli.add_argument('--state', choices=tuple(TASK_STATES), required=True)
    args = cli.parse_args()
    try:
        candidate = read_build_manifest(args.manifest, args.manifest_sha256)
        event = pinned_json(args.armed, args.armed_sha256, MAX_ARMED_BYTES)
        receipt = capture_process_state(candidate, args.manifest_sha256, event, args.role, args.pid,
                                        args.address, args.port, args.state)
    except OSError:
        print('PARSER_FAULT_INPUT_UNAVAILABLE', file=sys.stderr)
        return 1
    except ValueError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
