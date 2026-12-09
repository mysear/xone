#!/usr/bin/env python3
"""Capture or verify a candidate executable observed on a Linux TCP listener."""

import argparse
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import platform
import re
import stat
import sys
import time

from parser_build_manifest import is_hex, read_build_manifest, require, stream_identity, unique_object


ROLES = ('go-parser', 'rust-parser', 'dex-router')
SCOPE = 'LINUX_CANDIDATE_LISTENER_OBSERVATION'
MAX_RECEIPT_BYTES = 4096
PROCESS_IDENTITY_FIELDS = ('boot_id', 'start_ticks', 'network_namespace', 'pid_namespace', 'namespace_pid')


def listener_address(value):
    address = ipaddress.ip_address(value)
    require(not address.is_multicast and getattr(address, 'scope_id', None) is None
            and getattr(address, 'ipv4_mapped', None) is None,
            'listener address must be an IPv4 or IPv6 bind address')
    return address


def linux_address(value, family):
    word_size = 4
    raw = bytes.fromhex(value)
    require(len(raw) == (4 if family == 4 else 16), 'invalid kernel listener address')
    return ipaddress.ip_address(b''.join(
        int.from_bytes(raw[i:i + word_size], sys.byteorder).to_bytes(word_size, 'big')
        for i in range(0, len(raw), word_size)))


def listeners(table, family, port):
    with table.open(encoding='ascii') as stream:
        next(stream)
        for line in stream:
            fields = line.split()
            require(len(fields) >= 10, 'invalid kernel TCP entry')
            if fields[3] != '0A':  # TCP_LISTEN
                continue
            local, local_port = fields[1].split(':')
            if int(local_port, 16) == port:
                yield linux_address(local, family), int(fields[9])


def listening_socket(process, address, port):
    table = process / 'net' / ('tcp' if address.version == 4 else 'tcp6')
    candidates = [inode for ip, inode in listeners(table, address.version, port) if ip == address]
    require(len(candidates) == 1, 'listener is missing or ambiguous in the process network namespace')
    inode = candidates[0]
    require(inode > 0, 'invalid listener inode')
    require(next(socket_descriptors(process, inode), None) is not None,
            'process does not hold the selected listener')
    return inode


def socket_descriptors(process, inode):
    socket = f'socket:[{inode}]'
    for descriptor in (process / 'fd').iterdir():
        try:
            if os.readlink(descriptor) == socket:
                yield descriptor.name
        except FileNotFoundError:
            continue  # An unrelated descriptor closed during enumeration.


def process_namespace_identity(proc, process):
    # /proc/PID/stat field 2 is parenthesized and can itself contain spaces and parentheses.
    start_ticks = int((process / 'stat').read_bytes().rsplit(b')', 1)[1].split()[19])
    with (process / 'status').open('rb') as stream:
        namespace_pid = next(int(line.split()[-1]) for line in stream if line.startswith(b'NSpid:'))
    boot_id = (proc / 'sys/kernel/random/boot_id').read_text(encoding='ascii').strip()
    return dict(boot_id=boot_id, start_ticks=start_ticks, network_namespace=(process / 'ns/net').stat().st_ino,
                pid_namespace=(process / 'ns/pid').stat().st_ino, namespace_pid=namespace_pid)


def process_identity(proc, process, address, port):
    return dict(process_namespace_identity(proc, process), socket_inode=listening_socket(process, address, port))


def connection_ip(address):
    return getattr(address, 'ipv4_mapped', None) or address


def connection_endpoint(endpoint):
    require(isinstance(endpoint, (tuple, list)) and len(endpoint) in (2, 4)
            and isinstance(endpoint[0], str) and type(endpoint[1]) is int and 1 <= endpoint[1] <= 65535,
            'invalid connected TCP endpoint')
    address = ipaddress.ip_address(endpoint[0])
    require(getattr(address, 'scope_id', None) is None and (len(endpoint) == 2 or
            address.version == 6 and type(endpoint[2]) is int and 0 <= endpoint[2] <= 0xfffff
            and type(endpoint[3]) is int and endpoint[3] == 0), 'invalid connected TCP endpoint scope')
    address = connection_ip(address)
    require(not address.is_unspecified and not address.is_multicast, 'connected TCP endpoint requires a unicast address')
    return address, endpoint[1]


def established_socket_inodes(table, family, local, remote):
    with table.open(encoding='ascii') as stream:
        next(stream)
        for line in stream:
            fields = line.split()
            require(len(fields) >= 10, 'invalid kernel TCP entry')
            if fields[3] != '01':  # TCP_ESTABLISHED
                continue
            local_address, local_port = fields[1].split(':')
            remote_address, remote_port = fields[2].split(':')
            if ((int(local_port, 16), int(remote_port, 16)) == (local[1], remote[1])
                    and connection_ip(linux_address(local_address, family)) == local[0]
                    and connection_ip(linux_address(remote_address, family)) == remote[0]):
                yield int(fields[9])


def accepted_socket(process, local, remote):
    network = process / 'net'
    candidates = []
    if local[0].version == 4:
        candidates.extend(established_socket_inodes(network / 'tcp', 4, local, remote))
    try:
        # An IPv4 connection can be accepted on a dual-stack IPv6 listener.
        candidates.extend(established_socket_inodes(network / 'tcp6', 6, local, remote))
    except FileNotFoundError:
        if local[0].version != 4:
            raise
    require(len(candidates) == 1 and candidates[0] > 0, 'accepted TCP socket is missing or ambiguous')
    inode = candidates[0]
    descriptors = list(socket_descriptors(process, inode))
    require(len(descriptors) == 1, 'process does not hold a unique accepted TCP descriptor')
    return inode, descriptors[0]


def capture_accepted_socket(pid, *, server_endpoint, client_endpoint):
    """Bind a connected client's exact TCP endpoints to a server process and its accepted descriptor."""
    require(platform.system() == 'Linux', 'accepted socket capture requires Linux /proc')
    require(type(pid) is int and pid > 0, 'invalid process ID')
    local, remote = connection_endpoint(server_endpoint), connection_endpoint(client_endpoint)
    require(local[0].version == remote[0].version and local != remote, 'invalid connected TCP endpoints')
    proc = Path('/proc')
    process = proc / str(pid)
    identity = process_namespace_identity(proc, process)
    inode, descriptor = accepted_socket(process, local, remote)
    require((inode, descriptor) == accepted_socket(process, local, remote)
            and identity == process_namespace_identity(proc, process),
            'process or accepted TCP socket changed during capture')
    return dict(process=dict(pid=pid, **identity), socket_inode=inode,
                local=dict(address=str(local[0]), port=local[1]), remote=dict(address=str(remote[0]), port=remote[1]))


def validate_accepted_socket(observation, process, server_ip, server_port):
    """Bind the accepted socket projection to an existing runtime process and observed server endpoint."""
    require(isinstance(observation, dict) and observation.keys() == {'process', 'socket_inode', 'local', 'remote'},
            'invalid accepted TCP socket observation')
    identity = observation['process']
    fields = {'pid', *PROCESS_IDENTITY_FIELDS}
    require(isinstance(identity, dict) and identity.keys() == fields
            and isinstance(identity['boot_id'], str)
            and re.fullmatch(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}', identity['boot_id'])
            and all(type(identity[key]) is int and identity[key] > 0 for key in fields - {'boot_id'})
            and isinstance(process, dict) and all(identity[key] == process.get(key) for key in fields),
            'accepted TCP socket process mismatch')
    inode = observation['socket_inode']
    require(type(inode) is int and inode > 0 and inode != process.get('socket_inode'),
            'invalid accepted TCP inode')
    ends = []
    for role in ('local', 'remote'):
        endpoint = observation[role]
        require(isinstance(endpoint, dict) and endpoint.keys() == {'address', 'port'},
                'invalid accepted TCP endpoint')
        address, port = connection_endpoint((endpoint['address'], endpoint['port']))
        require(endpoint['address'] == str(address), 'noncanonical accepted TCP address')
        ends.append((address, port))
    local, remote = ends
    require(local[0].version == remote[0].version and local != remote
            and local == connection_endpoint((server_ip, server_port)),
            'accepted TCP socket endpoint mismatch')
    return observation


def executable_stamp(info):
    require(stat.S_ISREG(info.st_mode), 'process executable is not a regular file')
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def validate_receipt(receipt, candidate, manifest_sha256):
    version = receipt.get('version') if isinstance(receipt, dict) else None
    fields = {'version', 'scope', 'manifest_sha256', 'source_commit', 'role', 'executable',
              'machine', 'process', 'listener', 'observation_unix_ns'}
    if version == 2:
        fields.add('container_id')
    require(type(version) is int and version in (1, 2) and receipt.keys() == fields and receipt['scope'] == SCOPE,
            'invalid runtime receipt')
    build = candidate['build']
    require(build['platform']['system'] == 'linux' and build['rust_profile'] == 'release'
            and receipt['machine'] == build['platform']['machine'], 'candidate must be a matching Linux release build')
    require(receipt['manifest_sha256'] == manifest_sha256 and receipt['source_commit'] == candidate['source']['commit'],
            'runtime receipt candidate mismatch')
    role = receipt['role']
    require(role in ROLES, 'invalid runtime receipt role')
    if version == 2:
        require(role == 'dex-router' and isinstance(receipt['container_id'], str)
                and re.fullmatch(r'[0-9a-f]{64}', receipt['container_id']), 'invalid runtime container identity')
    expected = candidate['artifacts'][role]
    executable = receipt['executable']
    require(isinstance(executable, dict) and type(executable.get('size_bytes')) is int
            and executable == {key: expected[key] for key in ('sha256', 'size_bytes')},
            'running executable does not match candidate artifact')
    observation = receipt['observation_unix_ns']
    require(isinstance(observation, list) and len(observation) == 2
            and all(type(instant) is int and instant > 0 for instant in observation)
            and observation[0] <= observation[1], 'invalid runtime receipt observation interval')
    process = receipt['process']
    require(isinstance(process, dict)
            and set(process) == {'pid', 'boot_id', 'start_ticks', 'network_namespace', 'pid_namespace', 'namespace_pid',
                                 'socket_inode'}
            and isinstance(process['boot_id'], str)
            and re.fullmatch(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}', process['boot_id'])
            and all(type(process[key]) is int and process[key] > 0 for key in process if key != 'boot_id'),
            'invalid runtime receipt process')
    listener = receipt['listener']
    require(isinstance(listener, dict) and set(listener) == {'address', 'port'}
            and isinstance(listener['address'], str) and str(listener_address(listener['address'])) == listener['address']
            and type(listener['port']) is int and 1 <= listener['port'] <= 65535, 'invalid runtime receipt listener')
    return receipt


def capture_runtime(candidate, manifest_sha256, role, pid, address, port, *, kubernetes_container=False):
    require(platform.system() == 'Linux', 'runtime capture requires Linux /proc')
    require(pid > 0 and 1 <= port <= 65535, 'invalid process ID or listener port')
    address = listener_address(address)
    proc = Path('/proc')
    process = proc / str(pid)
    started = time.time_ns()
    before = process_identity(proc, process, address, port)
    if kubernetes_container:
        from parser_storage_receipt import process_container_id

        require(role == 'dex-router', 'container receipts require a Router executable')
        container_id = process_container_id(process)
        require(container_id is not None, 'runtime container identity not found')
    exe = process / 'exe'
    with exe.open('rb') as stream:
        stamp = executable_stamp(os.fstat(stream.fileno()))
        executable = stream_identity(stream)
        require(before == process_identity(proc, process, address, port)
                and stamp == executable_stamp(exe.stat()),
                'process, listening socket or executable changed during capture')
        if kubernetes_container:
            require(container_id == process_container_id(process), 'runtime container changed during capture')
    receipt = dict(version=1, scope=SCOPE, manifest_sha256=manifest_sha256, source_commit=candidate['source']['commit'],
                   role=role, machine=platform.machine(), executable=executable, process=dict(pid=pid, **before),
                   listener=dict(address=str(address), port=port),
                   observation_unix_ns=[started, time.time_ns()])
    if kubernetes_container:
        receipt.update(version=2, container_id=container_id)
    return validate_receipt(receipt, candidate, manifest_sha256)


def read_runtime_receipt(path, sha256, candidate, manifest_sha256):
    require(is_hex(sha256), 'expected runtime receipt SHA-256 is required')
    with path.open('rb') as stream:
        raw = stream.read(MAX_RECEIPT_BYTES + 1)
    require(len(raw) <= MAX_RECEIPT_BYTES and hashlib.sha256(raw).hexdigest() == sha256,
            'runtime receipt SHA-256 did not match')
    return validate_receipt(json.loads(raw, object_pairs_hook=unique_object), candidate, manifest_sha256)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--manifest', type=Path, required=True)
    cli.add_argument('--manifest-sha256', required=True)
    commands = cli.add_subparsers(dest='command', required=True)
    capture = commands.add_parser('capture', help='write a point-in-time observation to stdout')
    capture.add_argument('--role', choices=ROLES, required=True)
    capture.add_argument('--pid', type=int, required=True)
    capture.add_argument('--address', required=True)
    capture.add_argument('--port', type=int, required=True)
    capture.add_argument('--kubernetes-container', action='store_true',
                         help='bind a Router listener to its Linux cgroup container identity')
    verify = commands.add_parser('verify', help='check a separately pinned observation offline')
    verify.add_argument('--receipt', type=Path, required=True)
    verify.add_argument('--receipt-sha256', required=True)
    args = cli.parse_args()
    try:
        candidate = read_build_manifest(args.manifest, args.manifest_sha256)
        if args.command == 'capture':
            receipt = capture_runtime(candidate, args.manifest_sha256, args.role, args.pid, args.address, args.port,
                                      kubernetes_container=args.kubernetes_container)
        else:
            receipt = read_runtime_receipt(args.receipt, args.receipt_sha256, candidate, args.manifest_sha256)
    except (OSError, ValueError, IndexError, StopIteration) as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
