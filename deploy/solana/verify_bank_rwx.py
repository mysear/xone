#!/usr/bin/env python3
"""Collect live, reciprocal Solana exchange-volume flock evidence."""

import argparse
from contextlib import ExitStack
import errno
import fcntl
import hashlib
import itertools
import json
import os
from pathlib import Path
import re
import secrets
import select
import signal
import stat
import subprocess
import sys
import time


ROLES = ('parser-a', 'parser-b', 'exporter')
SOURCES = ('primary', 'backup')
MAX_LINE = 16 * 1024
SHA = re.compile(r'[0-9a-f]{64}')
NAME = re.compile(r'[a-zA-Z0-9][a-zA-Z0-9._:-]{0,127}')
BOOT = re.compile(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}')
PROBE = re.compile(r'\.xone-rwx-probe-[0-9a-f]{32}')
DIR = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
LOCK = {'shared': fcntl.LOCK_SH, 'exclusive': fcntl.LOCK_EX}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def fields(value, keys):
    return isinstance(value, dict) and value.keys() == set(keys.split())


def matches(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def digest(data):
    return hashlib.sha256(data).hexdigest()


def unique_object(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs), 'duplicate JSON field')
    return result


def parse(raw):
    return json.loads(raw, object_pairs_hook=unique_object)


def absolute_directory(value):
    require(isinstance(value, str) and len(value) <= 1024 and '\0' not in value,
            'invalid directory path')
    path = Path(value)
    require(path.is_absolute() and path.anchor == '/' and len(path.parts) > 1 and '..' not in path.parts,
            'directory must be an absolute path without traversal')
    return path


def siblings(manifests, probes):
    left, right = absolute_directory(manifests), absolute_directory(probes)
    require(left != right and left.parent == right.parent, 'probe and manifest directories must be siblings')
    return left, right


def valid_id(value):
    return type(value) is int and 0 <= value < (1 << 32) - 1


def read_plan(path, expected_sha):
    with path.open('rb') as stream:
        raw = stream.read(64 * 1024 + 1)
    require(0 < len(raw) <= 64 * 1024 and matches(SHA, expected_sha) and digest(raw) == expected_sha,
            'plan digest or size mismatch')
    plan = parse(raw)
    require(fields(plan, 'version scope volumes') and type(plan['version']) is int and plan['version'] == 1
            and plan['scope'] in ('site', 'component') and fields(plan['volumes'], 'primary backup'),
            'invalid acceptance plan')
    node_ids, boot_ids, volume_ids = {}, {}, set()
    for volume in plan['volumes'].values():
        require(fields(volume, 'volume_id gid actors') and matches(NAME, volume['volume_id'])
                and volume['volume_id'] not in volume_ids and valid_id(volume['gid'])
                and fields(volume['actors'], 'parser-a parser-b exporter'), 'invalid or repeated volume')
        volume_ids.add(volume['volume_id'])
        for actor in volume['actors'].values():
            require(fields(actor, 'node zone boot_id uid command manifest_dir probe_dir')
                    and matches(NAME, actor['node']) and matches(NAME, actor['zone'])
                    and matches(BOOT, actor['boot_id']) and valid_id(actor['uid']), 'invalid actor identity')
            argv = actor['command']
            require(isinstance(argv, list) and 1 <= len(argv) <= 40
                    and all(isinstance(x, str) and x and '\0' not in x and len(x) <= 1024 for x in argv),
                    'invalid actor command')
            siblings(actor['manifest_dir'], actor['probe_dir'])
            if plan['scope'] == 'site':
                node, zone, boot = actor['node'], actor['zone'], actor['boot_id']
                require(node_ids.setdefault(node, (boot, zone)) == (boot, zone)
                        and boot_ids.setdefault(boot, node) == node, 'inconsistent site node or kernel identity')
        if plan['scope'] == 'site':
            first, second = (volume['actors'][role] for role in ROLES[:2])
            require(first['node'] != second['node'] and first['boot_id'] != second['boot_id']
                    and first['zone'] != second['zone'], 'site Parser replicas must use distinct nodes and zones')
    for role in ROLES[:2]:
        actors = [plan['volumes'][source]['actors'][role] for source in SOURCES]
        require(all(actors[0][key] == actors[1][key] for key in ('node', 'zone', 'boot_id', 'uid')),
                'Parser identity differs between volumes')
        paths = [path for actor in actors for path in siblings(actor['manifest_dir'], actor['probe_dir'])]
        require(len(set(paths)) == len(paths), 'Parser directories overlap between volumes')
    return plan


def open_directory(path):
    """Open each path component without following symlinks."""
    fd = os.open('/', DIR)
    try:
        for part in path.parts[1:]:
            child = os.open(part, DIR, dir_fd=fd)
            os.close(fd)
            fd = child
        return os.dup(fd)
    finally:
        os.close(fd)


def mount(fd):
    lines = Path(f'/proc/self/fdinfo/{fd}').read_text().splitlines()
    mount_id, = [line.split()[1] for line in lines if line.startswith('mnt_id:')]
    with Path('/proc/self/mountinfo').open(encoding='utf-8', errors='surrogateescape') as stream:
        row, = [line.split() for line in stream if line.split(None, 1)[0] == mount_id]
    separator = row.index('-')
    require('rw' in row[5].split(',') and 'rw' in row[separator + 3].split(','), 'exchange mount is read-only')
    return dict(id=mount_id, device=row[2], root=row[3], point=row[4], options=row[5],
                fstype=row[separator + 1], source=row[separator + 2], super_options=row[separator + 3])


def inode(info):
    return info.st_dev, info.st_ino


def require_named_fd(fd, directory, name):
    info = os.fstat(fd)
    require(inode(info) == inode(os.stat(name, dir_fd=directory, follow_symlinks=False)), 'probe inode replaced')
    return info


def take(fd, mode):
    try:
        fcntl.flock(fd, LOCK[mode] | fcntl.LOCK_NB)
        return 'acquired'
    except OSError as error:
        if error.errno not in (errno.EACCES, errno.EAGAIN):
            raise
        return 'conflict'


class Peer:
    """Hold open local descriptors for the life of one transport session."""

    def __init__(self, stack):
        self.stack = stack
        self.parent = self.directory = self.file = self.held = None
        self.detached = None
        self.created = False

    def observe_roots(self, files):
        parent = open_directory(self.probes.parent)
        files.callback(os.close, parent)
        manifest_fd = os.open(self.manifests.name, DIR, dir_fd=parent)
        files.callback(os.close, manifest_fd)
        probe_fd = os.open(self.probes.name, DIR, dir_fd=parent)
        files.callback(os.close, probe_fd)
        info = mount(probe_fd)
        manifest_info, probe_info = os.fstat(manifest_fd), os.fstat(probe_fd)
        require(mount(manifest_fd)['id'] == info['id'] and inode(manifest_info) != inode(probe_info),
                'probe root must be a separate directory on the same mount as manifests')
        for st in (manifest_info, probe_info):
            require(st.st_gid == self.gid and st.st_mode & 0o2070 == 0o2070,
                    'exchange directory requires setgid and group rwx')
        groups = sorted(set(os.getgroups()) | {os.getegid()})
        require(self.gid in groups, 'actor lacks the exchange group')
        result = dict(hostname=os.uname().nodename, boot_id=Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
                      uid=os.geteuid(), groups=groups, mount=info,
                      manifest_inode=inode(manifest_info), probe_root_inode=inode(probe_info),
                      manifest_gid=manifest_info.st_gid, manifest_mode=stat.S_IMODE(manifest_info.st_mode),
                      probe_root_mode=stat.S_IMODE(probe_info.st_mode))
        return result, probe_fd

    def configure(self, manifest_dir, probe_dir, name, gid):
        require(self.parent is None and matches(PROBE, name) and valid_id(gid), 'invalid or repeated configuration')
        self.manifests, self.probes = siblings(manifest_dir, probe_dir)
        self.name, self.gid = name, gid
        with ExitStack() as files:
            self.binding, probe_fd = self.observe_roots(files)
            self.parent = os.dup(probe_fd)
            self.stack.callback(os.close, self.parent)
        return self.binding

    def attest(self):
        require(self.parent is not None, 'peer not configured')
        with ExitStack() as files:
            result, _ = self.observe_roots(files)
        require(result == self.binding, 'exchange directory identity changed since preflight')
        return result

    def attach(self, create=False):
        require(self.parent is not None and self.directory is None, 'invalid or repeated attach')
        self.attest()
        if create:
            os.mkdir(self.name, 0o2770, dir_fd=self.parent)
            self.created = True
        self.directory = os.open(self.name, DIR, dir_fd=self.parent)
        self.stack.callback(os.close, self.directory)
        if create:
            os.fchmod(self.directory, 0o2770)
        self.check_directory()
        flags = os.O_RDWR | os.O_NOFOLLOW
        if create:
            flags |= os.O_CREAT | os.O_EXCL
        self.file = os.open('lock', flags, 0o660, dir_fd=self.directory)
        self.stack.callback(self.close_file)
        if create:
            os.fchmod(self.file, 0o660)
        return self.inspect()

    def check_directory(self):
        st = require_named_fd(self.directory, self.parent, self.name)
        require(st.st_gid == self.gid and stat.S_IMODE(st.st_mode) == 0o2770, 'invalid probe directory permissions')

    def inspect(self, fd=None):
        self.check_directory()
        require(self.file is not None, 'probe file not attached')
        fd = self.file if fd is None else fd
        st = require_named_fd(fd, self.directory, 'lock')
        require(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_gid == self.gid
                and stat.S_IMODE(st.st_mode) == 0o660, 'invalid probe file or permissions')
        data = os.pread(fd, 65, 0)
        require(not data or re.fullmatch(rb'[0-9a-f]{64}', data), 'invalid probe bytes')
        return dict(inode=inode(st), sha256=digest(data), held=self.held)

    def hold(self, mode, nonce):
        require(self.held is None and matches(SHA, nonce), 'invalid or nested hold')
        self.inspect()
        result = take(self.file, mode)
        if result == 'acquired':
            self.held = [mode, nonce]
        return dict(self.inspect(), result=result)

    def probe(self, mode):
        fd = os.open('lock', os.O_RDWR | os.O_NOFOLLOW, dir_fd=self.directory)
        try:
            self.inspect(fd)
            result = take(fd, mode)
            return dict(self.inspect(fd), result=result)
        finally:
            os.close(fd)

    def update(self, value):
        require(self.held and self.held[0] == 'exclusive' and matches(SHA, value), 'write requires an exclusive probe lock')
        self.inspect()
        raw = value.encode('ascii')
        require(os.pwrite(self.file, raw, 0) == len(raw), 'short probe write')
        os.ftruncate(self.file, len(raw))
        os.fsync(self.file)
        return self.inspect()

    def release(self, nonce):
        require(self.held and self.held[1] == nonce, 'release does not match holder')
        self.inspect()
        fcntl.flock(self.file, fcntl.LOCK_UN)
        self.held = None
        return self.inspect()

    def close_file(self):
        if self.file is not None:
            fd, self.file = self.file, None
            self.held = None
            os.close(fd)

    def detach(self):
        require(self.held is None, 'cannot detach a held probe')
        result = self.inspect()
        self.detached = os.fstat(self.file)
        self.close_file()
        return result

    def cleanup(self):
        require(self.created and self.directory is not None, 'cleanup requires the created directory handle')
        st = require_named_fd(self.directory, self.parent, self.name)
        require(stat.S_ISDIR(st.st_mode) and st.st_uid == os.geteuid(), 'cleanup directory owner or type mismatch')
        if self.file is not None:
            # An interrupted exercise can still have the creator holding a lock.
            self.detached = os.fstat(self.file)
            self.close_file()
        if self.detached is not None:
            self.check_directory()
            st = os.stat('lock', dir_fd=self.directory, follow_symlinks=False)
            require(inode(st) == inode(self.detached) and st.st_ctime_ns == self.detached.st_ctime_ns,
                    'cleanup probe file replaced or changed')
            require(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_uid == os.geteuid()
                    and st.st_gid == self.gid and stat.S_IMODE(st.st_mode) == 0o660,
                    'cleanup file owner, type, permissions or link count mismatch')
            os.unlink('lock', dir_fd=self.directory)
        os.rmdir(self.name, dir_fd=self.parent)
        self.created = False
        return dict(removed=True)


def peer_loop():
    require(sys.platform == 'linux', 'peer must run on Linux')
    os.umask(0o077)
    with ExitStack() as stack:
        peer = Peer(stack)
        operations = {key: getattr(peer, key) for key in (
            'configure', 'attest', 'attach', 'inspect', 'hold', 'probe', 'update', 'release', 'detach', 'cleanup')}
        while True:
            # No held flock can survive an idle lost launcher indefinitely.
            signal.alarm(45 if peer.held else 0)
            raw = sys.stdin.buffer.readline(MAX_LINE + 1)
            if not raw:
                return
            signal.alarm(45)
            try:
                require(len(raw) <= MAX_LINE and raw.endswith(b'\n'), 'invalid request frame')
                request = parse(raw)
                require(fields(request, 'operation args') and request['operation'] in operations
                        and isinstance(request['args'], dict), 'invalid peer operation')
                response = dict(ok=True, result=operations[request['operation']](**request['args']))
            except (AttributeError, IndexError, KeyError, OSError, TypeError, ValueError) as error:
                response = dict(ok=False, error=str(error)[:512])
            print(json.dumps(response), flush=True)


class Connection:
    def __init__(self, actor, command, timeout, events):
        self.actor, self.timeout, self.events = actor, timeout, events
        self.process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=subprocess.DEVNULL, bufsize=0, start_new_session=True)
        os.set_blocking(self.process.stdin.fileno(), False)

    def ask(self, operation, **args):
        raw = json.dumps(dict(operation=operation, args=args)).encode('ascii') + b'\n'
        started = time.monotonic_ns()
        deadline = time.monotonic() + self.timeout
        event = dict(actor=self.actor, operation=operation, args=args, started_ns=started)
        try:
            _, writable, _ = select.select([], [self.process.stdin], [], self.timeout)
            require(writable, 'peer request timed out')
            require(len(raw) <= 4096 and os.write(self.process.stdin.fileno(), raw) == len(raw), 'short peer request')
            output = bytearray()
            while not output.endswith(b'\n'):
                readable, _, _ = select.select([self.process.stdout], [], [], max(0, deadline - time.monotonic()))
                require(readable, 'peer response timed out')
                chunk = os.read(self.process.stdout.fileno(), MAX_LINE + 1 - len(output))
                require(chunk, 'peer closed before response')
                output.extend(chunk)
                require(len(output) <= MAX_LINE and b'\n' not in output[:-1], 'invalid peer response frame')
            response = parse(output)
            event['response'] = response
            require(isinstance(response, dict) and response.get('ok') is True
                    and isinstance(response.get('result'), dict), f'{self.actor} rejected {operation}: {response!r}')
            return response['result']
        except (OSError, TypeError, ValueError) as error:
            event['error'] = str(error)
            raise
        finally:
            self.events.append(dict(event, finished_ns=time.monotonic_ns()))

    def close(self):
        if self.process.stdin.closed:
            return
        self.process.stdin.close()
        self.process.stdout.close()
        try:
            self.process.wait(timeout=1)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(self.process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.process.wait(timeout=2)


def check(response, expected_digest, expected_holder=None, expected_result=None):
    require(response.get('sha256') == expected_digest and response.get('held') == expected_holder,
            'probe bytes or expected lock holder changed')
    if expected_result is not None:
        require(response.get('result') == expected_result, f'expected lock {expected_result}')


def connect_volume(stack, actors, volume, volume_report):
    events, name = volume_report['events'], volume_report['name']
    peers = {}
    for role in ROLES:
        actor = actors[role]
        peer = Connection(role, actor['command'], volume_report['timeout_seconds'], events)
        stack.callback(peer.close)
        peers[role] = peer
        actual = peer.ask('configure', manifest_dir=actor['manifest_dir'], probe_dir=actor['probe_dir'],
                          name=name, gid=volume['gid'])
        require(actual.get('boot_id') == actor['boot_id'] and actual.get('uid') == actor['uid'],
                f'{role} does not match the approved kernel and identity')
        for field in ('manifest_inode', 'probe_root_inode'):
            identity = actual.get(field)
            require(isinstance(identity, list) and len(identity) == 2
                    and all(type(item) is int and item >= 0 for item in identity), 'missing local storage identity')
        volume_report['actor_observations'][role] = actual
    return peers


def check_volume_aliases(reports):
    primary, backup = (reports[source]['actor_observations'] for source in SOURCES)
    for (primary_role, first), (backup_role, second) in itertools.product(primary.items(), backup.items()):
        if first['boot_id'] != second['boot_id']:
            continue
        fields = ('manifest_inode', 'probe_root_inode')
        for first_field, second_field in itertools.product(fields, repeat=2):
            require(first[first_field] != second[second_field],
                    f'volumes alias on one kernel: primary/{primary_role}/{first_field} '
                    f'and backup/{backup_role}/{second_field}')


def exercise(actors, peers, volume_report, token=secrets.token_hex):
    creator = peers['parser-a']
    complete = False
    try:
        current = digest(b'')
        check(creator.ask('attach', create=True), current)
        nonce = token(32)
        check(creator.ask('hold', mode='exclusive', nonce=nonce), current, ['exclusive', nonce], 'acquired')
        value = token(32)
        current = digest(value.encode('ascii'))
        check(creator.ask('update', value=value), current, ['exclusive', nonce])
        check(creator.ask('release', nonce=nonce), current)
        for role in ROLES[1:]:
            check(peers[role].ask('attach'), current)

        for holder_role, contender_role in itertools.permutations(ROLES, 2):
            holder, contender = peers[holder_role], peers[contender_role]
            for mode in LOCK:
                nonce = token(32)
                held = [mode, nonce]
                check(holder.ask('hold', mode=mode, nonce=nonce), current, held, 'acquired')
                for peer, expected_holder in ((holder, held), (contender, None)):
                    check(peer.ask('probe', mode='shared'), current, expected_holder,
                          'acquired' if mode == 'shared' else 'conflict')
                    check(peer.ask('probe', mode='exclusive'), current, expected_holder, 'conflict')
                check(holder.ask('inspect'), current, held)
                check(holder.ask('release', nonce=nonce), current)
                nonce = token(32)
                held = ['exclusive', nonce]
                check(contender.ask('hold', mode='exclusive', nonce=nonce), current, held, 'acquired')
                value = token(32)
                current = digest(value.encode('ascii'))
                check(contender.ask('update', value=value), current, held)
                check(contender.ask('release', nonce=nonce), current)
                for peer in peers.values():
                    check(peer.ask('probe', mode='shared'), current, expected_result='acquired')
                volume_report['pairs'].append(dict(holder=holder_role, contender=contender_role, mode=mode,
                                                   cross_node=actors[holder_role]['boot_id'] != actors[contender_role]['boot_id']))
        # NFS can leave a .nfs* entry if the creating client unlinks an open file.
        for role in ROLES:
            check(peers[role].ask('detach'), current)
        complete = True
    finally:
        if not complete:
            # Failed cases may still have a contender holding or using the probe.
            for role in ROLES[1:]:
                peers[role].close()
        try:
            volume_report['removed'] = creator.ask('cleanup').get('removed') is True
        except (OSError, ValueError) as error:
            volume_report['cleanup_error'] = str(error)
    require(volume_report['removed'], 'probe cleanup not verified')


def collect(args):
    plan = read_plan(args.plan, args.plan_sha256)
    report = dict(version=1, verdict='FAIL', scope=plan['scope'], plan_sha256=args.plan_sha256,
                  independently_attested_topology=False, volumes={}, observation={
                      'started_unix_ns': time.time_ns(), 'started_monotonic_ns': time.monotonic_ns()})
    # Reserve the private report before any remote resource can be created.
    fd = os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, 'w', encoding='utf-8') as report_file, ExitStack() as stack:
        try:
            volume_peers = {}
            for source in SOURCES:
                volume = plan['volumes'][source]
                actors = volume['actors']
                volume_report = dict(volume_id=volume['volume_id'], name=f'.xone-rwx-probe-{secrets.token_hex(16)}',
                                     timeout_seconds=args.timeout, events=[], pairs=[], removed=False, actor_observations={},
                                     actors={role: {k: v for k, v in actor.items() if k != 'command'}
                                             for role, actor in actors.items()})
                report['volumes'][source] = volume_report
                volume_peers[source] = connect_volume(stack, actors, volume, volume_report)
            check_volume_aliases(report['volumes'])
            for source in SOURCES:
                # Revalidate both exchange roots on the original sessions before any create.
                for name, peers in volume_peers.items():
                    for role, peer in peers.items():
                        require(peer.ask('attest') == report['volumes'][name]['actor_observations'][role],
                                f'{name}/{role} exchange identity changed before probe')
                exercise(plan['volumes'][source]['actors'], volume_peers[source], report['volumes'][source])
            report['verdict'] = 'PASS'
        except (OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
            report['error'] = str(error)
        finally:
            report['observation'].update(ended_monotonic_ns=time.monotonic_ns(), ended_unix_ns=time.time_ns())
            json.dump(report, report_file, indent=2)
            report_file.write('\n')
    if report['verdict'] != 'PASS':
        raise ValueError(report['error'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('peer', help='serve a probe session on stdin and stdout')
    collector = commands.add_parser('collect', help='run the approved actors and save JSON evidence')
    collector.add_argument('--plan', type=Path, required=True)
    collector.add_argument('--plan-sha256', required=True)
    collector.add_argument('--output', type=Path, required=True, help='new private JSON report path')
    collector.add_argument('--timeout', type=int, choices=range(1, 21), default=8, metavar='1..20',
                           help='seconds per actor response (default: 8)')
    args = parser.parse_args()
    try:
        peer_loop() if args.command == 'peer' else collect(args)
    except (OSError, ValueError) as error:
        parser.exit(1, f'Bank RWX probe: {error}\n')


if __name__ == '__main__':
    main()
