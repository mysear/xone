#!/usr/bin/env python3
"""Observe a live Agave exporter before and after a Solana shared-volume lock probe."""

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
from urllib.parse import urlsplit

from parser_build_manifest import unique_object
from parser_field_evidence import digest, fields, matches, require, uint
from parser_runtime_receipt import executable_stamp, listener_address, process_identity
from parser_storage_receipt import directory_components, observe_mount, open_state_directory, process_container_id


SITE_APPROVAL = 'SOLANA_BANK_EXPORTER_RUNTIME_APPROVAL'
LOCAL_APPROVAL = 'LOCAL_SOLANA_BANK_EXPORTER_RUNTIME_APPROVAL'
SITE_SCOPE = 'INDEPENDENT_SOLANA_BANK_EXPORTER_RUNTIME'
LOCAL_SCOPE = 'LOCAL_SOLANA_BANK_EXPORTER_RUNTIME'
SAMPLE_SCOPE = 'LINUX_SOLANA_BANK_EXPORTER_SAMPLE'
BOOT = r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}'
CONTAINER = r'[a-z][a-z0-9-]*://[0-9a-f]{64}'
IMAGE = r'[^\s]{0,512}sha256:[0-9a-f]{64}'
PROJECTION = {'chain_key', 'source_id', 'manifest_directory', 'shared_reclamation'}
CONFIG_HASHES = ('native_config_sha256', 'geyser_config_sha256')
APPROVAL_FIELDS = {
    'version', 'scope', 'manifest_sha256', 'source_role', 'boot_id', 'window_unix_ns', 'listener',
    'endpoint_sha256', 'native_config_path', 'geyser_config_path', 'plugin_path', 'native_config',
    'agave_sha256', 'yellowstone_sha256', 'pod', *CONFIG_HASHES,
}
MAX_CONFIG = 4 << 20
MAX_PROC = 8 << 20
MAX_BINARY = 1 << 30
MAX_LINUX_ID = (1 << 32) - 2


def bounded_read(stream, maximum):
    data = stream.read(maximum + 1)
    require(0 < len(data) <= maximum, 'EXPORTER_INPUT_SIZE')
    return data


def pinned_json(path, sha, maximum=MAX_CONFIG):
    require(digest(sha), 'EXPORTER_INPUT_SHA256_REQUIRED')
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC), 'rb') as stream:
        require(stat.S_ISREG(os.fstat(stream.fileno()).st_mode), 'EXPORTER_INPUT_FILE_REQUIRED')
        data = bounded_read(stream, maximum)
    require(hashlib.sha256(data).hexdigest() == sha, 'EXPORTER_INPUT_SHA256_MISMATCH')
    return json.loads(data, object_pairs_hook=unique_object)


def interval(value):
    require(isinstance(value, list) and len(value) == 2 and all(uint(x, 1) for x in value)
            and value[0] < value[1], 'EXPORTER_OBSERVATION_INTERVAL')
    return value


def absolute_path(value):
    require(isinstance(value, str) and 1 < len(value) <= 4096
            and all(ord(char) >= 32 and ord(char) != 127 for char in value), 'EXPORTER_APPROVED_PATH')
    directory_components(value)
    return Path(value)


def approval(path, pin):
    plan = pinned_json(path, pin, 64 << 10)
    require(fields(plan, APPROVAL_FIELDS) and uint(plan['version'], 1, 1)
            and plan['scope'] in (SITE_APPROVAL, LOCAL_APPROVAL)
            and plan['source_role'] in ('primary', 'backup') and matches(BOOT, plan['boot_id'])
            and all(digest(plan[k]) for k in ('manifest_sha256', 'endpoint_sha256', 'agave_sha256',
                                            'yellowstone_sha256', *CONFIG_HASHES))
            and plan['agave_sha256'] != plan['yellowstone_sha256'], 'EXPORTER_APPROVAL')
    interval(plan['window_unix_ns'])
    site = plan['scope'] == SITE_APPROVAL
    config = plan['native_config']
    require(fields(config, PROJECTION)
            and (config['chain_key'] == 'solana:mainnet-beta' if site else config['chain_key'] == 'solana:localnet')
            and matches(r'[A-Za-z0-9][A-Za-z0-9._-]{0,127}', config['source_id'])
            and type(config['shared_reclamation']) is bool and (not site or config['shared_reclamation']),
            'EXPORTER_APPROVED_NATIVE_CONFIG')
    for value in (config['manifest_directory'], plan['native_config_path'], plan['geyser_config_path'], plan['plugin_path']):
        absolute_path(value)
    require(fields(plan['listener'], {'address', 'port'}) and uint(plan['listener']['port'], 1, 65535)
            and str(listener_address(plan['listener']['address'])) == plan['listener']['address'], 'EXPORTER_APPROVED_LISTENER')
    if not site:
        require(plan['pod'] is None, 'EXPORTER_LOCAL_POD')
    else:
        pod = plan['pod']
        require(fields(pod, {'snapshot_sha256', 'container', 'container_id', 'pod_uid', 'image_id'})
                and digest(pod['snapshot_sha256']) and matches(r'[a-z0-9][a-z0-9-]{0,62}', pod['container'])
                and matches(BOOT, pod['pod_uid']) and matches(CONTAINER, pod['container_id'])
                and matches(IMAGE, pod['image_id']), 'EXPORTER_APPROVED_POD')
    return plan


def pod_binding(plan, pod_path):
    expected = plan['pod']
    if expected is None:
        require(pod_path is None, 'EXPORTER_LOCAL_POD')
        return None
    require(pod_path is not None, 'EXPORTER_POD_SNAPSHOT_REQUIRED')
    pod = pinned_json(pod_path, expected['snapshot_sha256'])
    require(pod['apiVersion'] == 'v1' and pod['kind'] == 'Pod'
            and pod['metadata']['uid'] == expected['pod_uid'] and pod['status']['phase'] == 'Running',
            'EXPORTER_POD_IDENTITY')
    rows = [row for row in pod['status']['containerStatuses'] if row['name'] == expected['container']]
    require(len(rows) == 1 and isinstance(rows[0]['state'].get('running'), dict)
            and rows[0]['containerID'] == expected['container_id'] and rows[0]['imageID'] == expected['image_id'],
            'EXPORTER_POD_CONTAINER')
    return {key: expected[key] for key in ('pod_uid', 'container_id', 'image_id')}


def endpoint_file(path, plan):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW | os.O_CLOEXEC), 'rb') as stream:
        mode = os.fstat(stream.fileno()).st_mode
        require(stat.S_ISREG(mode) and mode & 0o077 == 0, 'EXPORTER_PRIVATE_ENDPOINT_FILE_REQUIRED')
        raw = bounded_read(stream, 8192).removesuffix(b'\n').removesuffix(b'\r')
    require(raw and all(32 < value < 127 for value in raw) and hashlib.sha256(raw).hexdigest() == plan['endpoint_sha256'],
            'EXPORTER_ENDPOINT_SHA256')
    endpoint = urlsplit(raw.decode('ascii'))
    require(endpoint.scheme in ('http', 'https') and endpoint.hostname and endpoint.port == plan['listener']['port'],
            'EXPORTER_ENDPOINT_PORT')
    try:
        remote = ipaddress.ip_address(endpoint.hostname)
    except ValueError:  # A DNS-to-bind mapping is part of operator approval.
        return
    bound = listener_address(plan['listener']['address'])
    require(remote.version == bound.version and (bound.is_unspecified or remote == bound),
            'EXPORTER_ENDPOINT_BIND_ADDRESS')


def proc_read(process, name):
    with (process / name).open('rb') as stream:
        return bounded_read(stream, MAX_PROC)


def process_credentials(process):
    columns = {}
    for line in proc_read(process, 'status').splitlines():
        name, separator, value = line.partition(b':')
        if name in (b'Uid', b'Gid', b'Groups'):
            require(separator and name not in columns, 'EXPORTER_PROCESS_CREDENTIALS')
            items = value.split()
            require(all(item.isdigit() and len(item) <= 10 for item in items), 'EXPORTER_PROCESS_CREDENTIALS')
            columns[name] = [int(item) for item in items]
    require(set(columns) == {b'Uid', b'Gid', b'Groups'} and len(columns[b'Uid']) == len(columns[b'Gid']) == 4,
            'EXPORTER_PROCESS_CREDENTIALS')
    uid, gid, groups = (columns[name] for name in (b'Uid', b'Gid', b'Groups'))
    require(all(uint(value, 0, MAX_LINUX_ID) for values in (uid, gid, groups) for value in values),
            'EXPORTER_PROCESS_CREDENTIALS')
    return dict(effective_uid=uid[1], filesystem_uid=uid[3], effective_gid=gid[1], filesystem_gid=gid[3], groups=groups)


def valid_credentials(data):
    ids = ('effective_uid', 'filesystem_uid', 'effective_gid', 'filesystem_gid')
    return (fields(data, {'groups', *ids}) and isinstance(data['groups'], list)
            and all(uint(data[key], 0, MAX_LINUX_ID) for key in ids)
            and all(uint(group, 0, MAX_LINUX_ID) for group in data['groups']))


def credentials_match_actor(data, actor):
    uid, gid = actor['uid'], actor['manifest_gid']
    return (valid_credentials(data) and uint(uid, 0, MAX_LINUX_ID) and uint(gid, 0, MAX_LINUX_ID)
            and data['effective_uid'] == data['filesystem_uid'] == uid
            and (gid == data['filesystem_gid'] or gid in data['groups']))


def selected_configs(process):
    paths = [part.removeprefix(b'XONE_BANK_SOURCE_CONFIG=') for part in proc_read(process, 'environ').split(b'\0')
             if part.startswith(b'XONE_BANK_SOURCE_CONFIG=')]
    require(len(paths) == 1, 'EXPORTER_NATIVE_CONFIG_SELECTOR')
    argv = proc_read(process, 'cmdline').rstrip(b'\0').split(b'\0')
    geyser = [part.removeprefix(b'--geyser-plugin-config=') for part in argv if part.startswith(b'--geyser-plugin-config=')]
    geyser += [argv[index + 1] for index, part in enumerate(argv[:-1]) if part == b'--geyser-plugin-config']
    require(len(geyser) == 1, 'EXPORTER_GEYSER_CONFIG_SELECTOR')
    return paths[0].decode(), geyser[0].decode()


def open_process_file(process, path):
    target = absolute_path(path)
    with open_state_directory(process, directory_components(str(target.parent))) as (_, directory):
        return os.open(target.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK, dir_fd=directory)


def config_file(process, path):
    with os.fdopen(open_process_file(process, path), 'rb') as stream:
        stamp = executable_stamp(os.fstat(stream.fileno()))
        data = bounded_read(stream, MAX_CONFIG)
        require(stamp == executable_stamp(os.fstat(stream.fileno())), 'EXPORTER_CONFIG_CHANGED')
    return json.loads(data, object_pairs_hook=unique_object), [*stamp, hashlib.sha256(data).hexdigest()]


def configs(process, plan):
    native_path, geyser_path = selected_configs(process)
    require((native_path, geyser_path) == (plan['native_config_path'], plan['geyser_config_path']),
            'EXPORTER_APPROVED_CONFIG_PATH')
    native, native_stamp = config_file(process, native_path)
    geyser, geyser_stamp = config_file(process, geyser_path)
    require((native_stamp[-1], geyser_stamp[-1]) == tuple(plan[key] for key in CONFIG_HASHES),
            'EXPORTER_CONFIG_SHA256')
    native_projection = {key: native.get(key, False) if key == 'shared_reclamation' else native[key] for key in PROJECTION}
    require(native_projection == plan['native_config'] and type(native_projection['shared_reclamation']) is bool
            and geyser['libpath'] == plan['plugin_path'], 'EXPORTER_CONFIG_BINDING')
    listener = plan['listener']
    address = listener_address(listener['address'])
    bind = (str(address) if address.version == 4 else f'[{address}]') + f":{listener['port']}"
    grpc = geyser['grpc']
    entries = grpc.get('listen') if grpc.get('listen') is not None else []
    require(isinstance(entries, list), 'EXPORTER_GEYSER_LISTEN')
    legacy = grpc.get('address')
    addresses = [row['address'] for row in entries]
    addresses.extend(legacy if isinstance(legacy, list) else [legacy])
    require(addresses.count(bind) == 1, 'EXPORTER_GEYSER_LISTEN')
    return [native_stamp, geyser_stamp]


def mapped_plugin(process, path):
    executable = False
    identities = set()
    for line in proc_read(process, 'maps').splitlines():
        columns = line.decode(errors='surrogateescape').split(None, 5)
        if len(columns) != 6:
            continue
        permission, device, inode, name = columns[1], columns[3], columns[4], columns[5]
        require(name != f'{path} (deleted)', 'EXPORTER_MAPPED_PLUGIN_DELETED')
        if name == path:
            major, minor = (int(part, 16) for part in device.split(':'))
            identities.add((os.makedev(major, minor), int(inode)))
            executable |= 'x' in permission
    require(executable and len(identities) == 1, 'EXPORTER_MAPPED_PLUGIN_NOT_UNIQUE')
    return next(iter(identities))


def binary(fd, expected_inode=None):
    stamp = executable_stamp(os.fstat(fd))
    size = stamp[2]
    require(0 < size <= MAX_BINARY and (expected_inode is None or stamp[:2] == expected_inode), 'EXPORTER_BINARY_INODE')
    value = hashlib.sha256()
    offset = 0
    while offset < size:
        chunk = os.pread(fd, min(1 << 20, size - offset), offset)
        require(chunk, 'EXPORTER_BINARY_SHORT_READ')
        value.update(chunk)
        offset += len(chunk)
    require(executable_stamp(os.fstat(fd)) == stamp, 'EXPORTER_BINARY_CHANGED')
    return dict(stamp=list(stamp), sha256=value.hexdigest())


def emitter_mount(proc, process, manifest_dir):
    with open_state_directory(process, directory_components(manifest_dir)) as (root, directory):
        mount, stamp = observe_mount(proc, process, root, directory, manifest_dir)
        info = os.fstat(directory)
        mount['manifest_inode'] = [info.st_dev, info.st_ino]
    # The kernel mount row can contain internal storage options. Keep only its identity.
    return mount, hashlib.sha256(repr(stamp).encode()).hexdigest()


def observe(plan, pin, pid, pod_path):
    require(platform.system() == 'Linux' and uint(pid, 1, (1 << 31) - 1), 'EXPORTER_LINUX_PID_REQUIRED')
    proc = Path('/proc')
    process = proc / str(pid)
    pod = pod_binding(plan, pod_path)
    address = listener_address(plan['listener']['address'])
    port = plan['listener']['port']
    manifest_dir = plan['native_config']['manifest_directory']
    started = time.time_ns()
    identity = process_identity(proc, process, address, port)
    credentials = process_credentials(process)
    require(identity['boot_id'] == plan['boot_id'], 'EXPORTER_APPROVED_BOOT')
    container = process_container_id(process)
    require(pod is None or container == pod['container_id'].split('://', 1)[1], 'EXPORTER_PROCESS_CONTAINER')
    config_stamps = configs(process, plan)
    mapped = mapped_plugin(process, plan['plugin_path'])
    mount, mount_stamp = emitter_mount(proc, process, manifest_dir)
    exe_path = os.readlink(process / 'exe')
    require(not exe_path.endswith(' (deleted)'), 'EXPORTER_EXECUTABLE_DELETED')
    with (process / 'exe').open('rb') as exe, os.fdopen(open_process_file(process, plan['plugin_path']), 'rb') as plugin:
        agave = binary(exe.fileno())
        yellowstone = binary(plugin.fileno(), mapped)
    require(agave['sha256'] == plan['agave_sha256'] and yellowstone['sha256'] == plan['yellowstone_sha256'],
            'EXPORTER_BINARY_SHA256')
    require((mount, mount_stamp) == emitter_mount(proc, process, manifest_dir), 'EXPORTER_MOUNT_CHANGED')
    for path, observed in ((plan['plugin_path'], yellowstone), (exe_path, agave)):
        with os.fdopen(open_process_file(process, path), 'rb') as stream:
            require(tuple(observed['stamp']) == executable_stamp(os.fstat(stream.fileno())), 'EXPORTER_BINARY_PATH_CHANGED')
    require(identity == process_identity(proc, process, address, port)
            and credentials == process_credentials(process)
            and container == process_container_id(process)
            and mapped == mapped_plugin(process, plan['plugin_path'])
            and exe_path == os.readlink(process / 'exe')
            and tuple(agave['stamp']) == executable_stamp((process / 'exe').stat())
            and config_stamps == configs(process, plan), 'EXPORTER_PROCESS_CHANGED')
    ended = time.time_ns()
    window = plan['window_unix_ns']
    require(window[0] <= started < ended <= window[1], 'EXPORTER_OUTSIDE_APPROVED_WINDOW')
    return dict(version=1, scope=SAMPLE_SCOPE, approval_sha256=pin, observation_unix_ns=[started, ended],
                runtime=dict(pid=pid, identity=identity, credentials=credentials, mount=mount,
                             mount_stamp_sha256=mount_stamp, container=container, pod=pod, agave=agave,
                             yellowstone=yellowstone, config_stamps=config_stamps))


def runtime_sample(row, pin):
    require(fields(row, {'version', 'scope', 'approval_sha256', 'observation_unix_ns', 'runtime'})
            and uint(row['version'], 1, 1) and row['scope'] == SAMPLE_SCOPE and row['approval_sha256'] == pin,
            'EXPORTER_SAMPLE_BINDING')
    runtime = row['runtime']
    require(fields(runtime, {'pid', 'identity', 'credentials', 'mount', 'mount_stamp_sha256', 'container', 'pod',
                             'agave', 'yellowstone', 'config_stamps'})
            and uint(runtime['pid'], 1, (1 << 31) - 1) and digest(runtime['mount_stamp_sha256']),
            'EXPORTER_SAMPLE_RUNTIME')
    identity = runtime['identity']
    integers = ('pid_namespace', 'namespace_pid', 'start_ticks', 'socket_inode', 'network_namespace')
    require(fields(identity, {'boot_id', *integers}) and matches(BOOT, identity['boot_id'])
            and all(uint(identity[key], 1) for key in integers), 'EXPORTER_SAMPLE_IDENTITY')
    require(valid_credentials(runtime['credentials']), 'EXPORTER_SAMPLE_CREDENTIALS')
    for key in ('agave', 'yellowstone'):
        entry = runtime[key]
        require(fields(entry, {'sha256', 'stamp'}) and digest(entry['sha256'])
                and isinstance(entry['stamp'], list) and len(entry['stamp']) == 5
                and all(uint(value) for value in entry['stamp']), 'EXPORTER_SAMPLE_BINARY_STAMP')
    stamps = runtime['config_stamps']
    require(isinstance(stamps, list) and len(stamps) == 2
            and all(isinstance(stamp, list) and len(stamp) == 6 and digest(stamp[5])
                    and all(uint(value) for value in stamp[:5]) for stamp in stamps), 'EXPORTER_SAMPLE_CONFIG_STAMP')
    return runtime


def seal(plan, pin, before, after, report, report_sha):
    runtime = runtime_sample(before, pin)
    require(runtime == runtime_sample(after, pin), 'EXPORTER_RUNTIME_CHANGED_BETWEEN_SAMPLES')
    start, checked_before = interval(before['observation_unix_ns'])
    checked_after, end = interval(after['observation_unix_ns'])
    site = plan['scope'] == SITE_APPROVAL
    require(digest(report_sha) and uint(report['version'], 1, 1) and report['verdict'] == 'PASS'
            and report['scope'] == ('site' if site else 'component'),
            'EXPORTER_LOCK_REPORT_SCOPE')
    clock = report['observation']
    lock_start, lock_end = interval([clock['started_unix_ns'], clock['ended_unix_ns']])
    low, high = plan['window_unix_ns']
    require(low <= start < checked_before <= lock_start < lock_end <= checked_after < end <= high,
            'EXPORTER_RUNTIME_DOES_NOT_BRACKET_LOCK_PROBE')
    identity = runtime['identity']
    pod = runtime['pod']
    row = report['volumes'][plan['source_role']]
    exporter = row['actor_observations']['exporter']
    require(credentials_match_actor(runtime['credentials'], exporter), 'EXPORTER_LOCK_REPORT_CREDENTIALS')
    require(identity['boot_id'] == exporter['boot_id'] == plan['boot_id']
            and row['actors']['exporter']['manifest_dir'] == plan['native_config']['manifest_directory']
            and runtime['mount']['mount_path'] == exporter['mount']['point']
            and runtime['mount']['filesystem'] == exporter['mount']['fstype']
            and runtime['mount']['manifest_inode'] == exporter['manifest_inode']
            and runtime['mount']['state_path'] == plan['native_config']['manifest_directory']
            and runtime['mount']['container_id'] == runtime['container']
            and runtime['agave']['sha256'] == plan['agave_sha256']
            and runtime['yellowstone']['sha256'] == plan['yellowstone_sha256']
            and tuple(stamp[-1] for stamp in runtime['config_stamps']) == tuple(plan[key] for key in CONFIG_HASHES),
            'EXPORTER_LOCK_REPORT_ACTOR')
    if site:
        keys = {'pod_uid', 'image_id', 'container_id'}
        require(fields(pod, keys) and all(pod[key] == plan['pod'][key] for key in keys)
                and runtime['container'] == plan['pod']['container_id'].split('://', 1)[1], 'EXPORTER_SAMPLE_POD')
    else:
        require(pod is None, 'EXPORTER_LOCAL_POD')
    receipt = dict(version=2 if site else 1, scope=SITE_SCOPE if site else LOCAL_SCOPE,
                   manifest_sha256=plan['manifest_sha256'], observation_unix_ns=[start, end],
                   **{key: identity[key] for key in ('boot_id', 'pid_namespace', 'namespace_pid', 'start_ticks')},
                   **{key: plan[key] for key in ('agave_sha256', 'yellowstone_sha256', 'endpoint_sha256', 'native_config')})
    if site:
        receipt.update(pod, lock_report_sha256=report_sha, source_role=plan['source_role'],
                       process_credentials=runtime['credentials'], manifest_inode=runtime['mount']['manifest_inode'])
        receipt.update((key, plan[key]) for key in CONFIG_HASHES)
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--approval', type=Path, required=True)
    parser.add_argument('--approval-sha256', required=True)
    commands = parser.add_subparsers(dest='command', required=True)
    sample = commands.add_parser('sample', help='observe the actual Linux exporter PID')
    sample.add_argument('--pid', type=int, required=True)
    sample.add_argument('--endpoint-file', type=Path, required=True)
    sample.add_argument('--pod-status', type=Path)
    finish = commands.add_parser('seal', help='bind two pinned observations to the pinned lock probe')
    for name in ('before', 'after', 'lock-report'):
        finish.add_argument(f'--{name}', type=Path, required=True)
        finish.add_argument(f'--{name}-sha256', required=True)
    for command in (sample, finish):
        command.add_argument('--output', type=Path, required=True, help='new private JSON output file')
    args = parser.parse_args()
    try:
        plan = approval(args.approval, args.approval_sha256)
        if args.command == 'sample':
            endpoint_file(args.endpoint_file, plan)
            result = observe(plan, args.approval_sha256, args.pid, args.pod_status)
        else:
            before = pinned_json(args.before, args.before_sha256, 64 << 10)
            after = pinned_json(args.after, args.after_sha256, 64 << 10)
            report = pinned_json(args.lock_report, args.lock_report_sha256, 4 << 20)
            result = seal(plan, args.approval_sha256, before, after, report, args.lock_report_sha256)
        with os.fdopen(os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'w') as stream:
            json.dump(result, stream, indent=2, sort_keys=True)
            stream.write('\n')
    except ValueError as error:
        # Shared helpers and parsers may include input values in their exceptions.
        code = str(error)
        print(code if re.fullmatch(r'EXPORTER_[A-Z0-9_]+', code) else 'EXPORTER_INPUT_OR_RUNTIME_REJECTED',
              file=sys.stderr)
        return 1
    except (AttributeError, KeyError, IndexError, StopIteration, OSError, OverflowError, TypeError, RecursionError):
        print('EXPORTER_INPUT_OR_RUNTIME_REJECTED', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
