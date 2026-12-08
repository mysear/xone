#!/usr/bin/env python3
"""Collect one native read-only field observation from a direct PostgreSQL endpoint."""

import argparse
from hashlib import sha256
from ipaddress import ip_address
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import NamedTemporaryFile, TemporaryFile
import time
from urllib.parse import parse_qs, unquote, urlsplit

from parser_field_evidence import fields, json_object, matches, require, uint
from parser_field_postgres import OBSERVATION_SCOPE, OBSERVE_SQL, STATE_FIELDS


LIBPQ_TLS_FILES = {
    'sslrootcert': 'PGSSLROOTCERT', 'sslcert': 'PGSSLCERT', 'sslkey': 'PGSSLKEY',
    'sslcrl': 'PGSSLCRL', 'sslcrldir': 'PGSSLCRLDIR', 'passfile': 'PGPASSFILE',
}
MAX_DSN_BYTES = 8192
MAX_OBSERVATION_BYTES = 64 << 10


def canonical_endpoint(value, port):
    require(isinstance(value, str) and '%' not in value, 'FIELD_POSTGRES_COLLECT_ENDPOINT')
    try:
        address = ip_address(value)
    except ValueError:
        host = value.lower().removesuffix('.')
        require(0 < len(host) <= 253 and all(
            re.fullmatch(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?', part)
            for part in host.split('.')), 'FIELD_POSTGRES_COLLECT_ENDPOINT')
        return host, f'{host}:{port}'
    host = str(address)
    return host, f'[{host}]:{port}' if address.version == 6 else f'{host}:{port}'


def connection_environment(dsn_file, timeout_ms):
    with dsn_file.open('rb') as source:
        raw = source.read(MAX_DSN_BYTES + 1)
    require(0 < len(raw) <= MAX_DSN_BYTES, 'FIELD_POSTGRES_COLLECT_DSN')
    try:
        dsn = raw.decode('utf-8').strip()
        require(not any(ord(ch) <= 32 for ch in dsn), 'FIELD_POSTGRES_COLLECT_DSN')
        url = urlsplit(dsn)
        options = parse_qs(url.query, keep_blank_values=True, strict_parsing=True, max_num_fields=10)
        port = url.port if url.port is not None else 5432
        user = unquote(url.username or '', errors='strict')
        password = unquote(url.password or '', errors='strict')
        database = unquote(url.path.removeprefix('/'), errors='strict')
    except (UnicodeError, ValueError):
        raise ValueError('FIELD_POSTGRES_COLLECT_DSN') from None
    require(url.scheme in ('postgresql', 'postgres') and not url.fragment and uint(port, 1, 65535)
            and url.path.startswith('/') and matches(r'[^\x00-\x20/=:]{1,255}', database)
            and bool(user) and '\0' not in user and '\0' not in password,
            'FIELD_POSTGRES_COLLECT_DSN')
    require(options.keys() <= (LIBPQ_TLS_FILES.keys() | {'sslmode'})
            and options.get('sslmode') == ['verify-full']
            and all(len(values) == 1 and values[0] and '\0' not in values[0] for values in options.values()),
            'FIELD_POSTGRES_COLLECT_TLS')
    host, identity = canonical_endpoint(url.hostname, port)
    env = {key: value for key, value in os.environ.items() if not key.startswith('PG')}
    env.update(PGHOST=host, PGPORT=str(port), PGDATABASE=database, PGUSER=user, PGSSLMODE='verify-full',
               PGGSSENCMODE='disable',
               PGCONNECT_TIMEOUT=str(max(2, (timeout_ms + 999) // 1000)),
               PGOPTIONS=f'-c statement_timeout={timeout_ms}')
    if url.password is not None:
        env['PGPASSWORD'] = password
    for name, variable in LIBPQ_TLS_FILES.items():
        if name in options:
            env[variable] = options[name][0]
    return env, sha256(identity.encode('ascii')).hexdigest()


def collect(dsn_file, chain, event, nonce, timeout_ms):
    require(matches(r'(?:evm:[1-9][0-9]*|solana:[a-zA-Z0-9_-]+)', chain) and len(chain) <= 128
            and matches(r'[A-Za-z0-9][A-Za-z0-9._-]{0,127}', event)
            and matches(r'[0-9a-f]{32}', nonce) and uint(timeout_ms, 100, 60_000),
            'FIELD_POSTGRES_COLLECT_ARGUMENTS')
    env, endpoint_sha256 = connection_environment(dsn_file, timeout_ms)
    started = time.time_ns() // 1_000_000
    with TemporaryFile() as output:
        try:
            result = subprocess.run(
                ['psql', '-XAtwq', '-v', 'ON_ERROR_STOP=1', '-v', f'chain={chain}'],
                env=env, input=OBSERVE_SQL.encode('utf-8'), stdout=output, stderr=subprocess.DEVNULL,
                timeout=timeout_ms / 1000, check=False)
        except (OSError, subprocess.TimeoutExpired):
            raise ValueError('FIELD_POSTGRES_COLLECT_QUERY') from None
        ended = time.time_ns() // 1_000_000
        require(result.returncode == 0 and 0 < started <= ended, 'FIELD_POSTGRES_COLLECT_QUERY')
        output.seek(0)
        raw = output.read(MAX_OBSERVATION_BYTES + 1)
    require(0 < len(raw) <= MAX_OBSERVATION_BYTES, 'FIELD_POSTGRES_COLLECT_OUTPUT')
    try:
        state = json.loads(raw, object_pairs_hook=json_object)
    except (ValueError, RecursionError):
        raise ValueError('FIELD_POSTGRES_COLLECT_OUTPUT') from None
    require(fields(state, STATE_FIELDS), 'FIELD_POSTGRES_COLLECT_OUTPUT')
    return dict(version=1, scope=OBSERVATION_SCOPE, event_id=event, nonce=nonce, endpoint_sha256=endpoint_sha256,
                observation_unix_ms=[started, ended], state=state)


def write_observation(path, report):
    with NamedTemporaryFile(dir=path.parent) as temporary:
        data = json.dumps(report, separators=(',', ':'), allow_nan=False) + '\n'
        temporary.write(data.encode('utf-8'))
        temporary.flush()
        os.fsync(temporary.fileno())
        os.link(temporary.name, path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--dsn-file', required=True, type=Path)
    parser.add_argument('--chain', required=True)
    parser.add_argument('--event-id', required=True)
    parser.add_argument('--nonce', required=True)
    parser.add_argument('--timeout-ms', type=int, default=8000)
    parser.add_argument('--out', required=True, type=Path)
    args = parser.parse_args()
    try:
        write_observation(args.out, collect(args.dsn_file, args.chain, args.event_id, args.nonce, args.timeout_ms))
    except OSError:
        print('FIELD_POSTGRES_COLLECT_FILE', file=sys.stderr)
        return 1
    except ValueError as error:
        reason = str(error)
        print(reason if matches(r'FIELD_POSTGRES_COLLECT_[A-Z_]+', reason)
              else 'FIELD_POSTGRES_COLLECT_UNAVAILABLE', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
