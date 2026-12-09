#!/usr/bin/env python3
"""Retain authenticated Router consumption or archive recovery observations."""

import argparse
from base64 import b64decode
import json
from pathlib import Path
import sys
import time
from urllib.parse import quote, urlsplit

from parser_build_manifest import file_identity
from parser_field_evidence import (
    MAX_INTERVAL_MS, MAX_POLICY_BYTES, MAX_SAMPLE_MS, MAX_SAMPLES, MAX_WINDOW_MS,
    digest, fields, matches, nonempty, require, uint,
)
from parser_field_sampler import ParserTLS, Sampler, atomic_json, endpoint, pinned_json, read_token


POLICY_SCOPE = 'FIELD_ROUTER_CONSUMPTION_POLICY'
CAPTURE_SCOPE = 'FIELD_ROUTER_CONSUMPTION_CAPTURE'
ARCHIVE_CAPTURE_SCOPE = 'FIELD_ROUTER_ARCHIVE_RECOVERY_CAPTURE'
POLICY_FIELDS = {'version', 'scope', 'chain_key', 'router_url_sha256', 'config', 'sample_count',
                 'interval_ms', 'max_sample_ms', 'clock_uncertainty_ms', 'max_sample_gap_ms',
                 'max_recovery_ms', 'max_reference_lag_ms'}
CONFIG_FIELDS = {'release', 'public_hash', 'economic_hash'}
MAX_ENDPOINT_BYTES = 8192


def validate_router_policy(policy):
    require(fields(policy, POLICY_FIELDS) and uint(policy['version'], 1, 1) and policy['scope'] == POLICY_SCOPE,
            'FIELD_ROUTER_POLICY')
    chain = policy['chain_key']
    evm = matches(r'evm:[1-9][0-9]{0,19}', chain) and uint(int(chain[4:]), 1)
    solana = matches(r'solana:[A-Za-z0-9_-]+', chain)
    require(evm or solana, 'FIELD_ROUTER_POLICY_CHAIN')
    config = policy['config']
    require(digest(policy['router_url_sha256']) and fields(config, CONFIG_FIELDS) and nonempty(config['release'])
            and digest(config['public_hash']) and digest(config['economic_hash']), 'FIELD_ROUTER_POLICY_IDENTITY')
    count, interval, budget = (policy[key] for key in ('sample_count', 'interval_ms', 'max_sample_ms'))
    require(uint(count, 3, MAX_SAMPLES) and uint(interval, 1, MAX_INTERVAL_MS) and uint(budget, 1, MAX_SAMPLE_MS)
            and count * budget + (count - 1) * interval <= MAX_WINDOW_MS
            and uint(policy['clock_uncertainty_ms'], 0, MAX_WINDOW_MS)
            and uint(policy['max_sample_gap_ms'], interval, MAX_WINDOW_MS)
            and uint(policy['max_recovery_ms'], 1, MAX_WINDOW_MS)
            and uint(policy['max_reference_lag_ms'], 1, MAX_WINDOW_MS), 'FIELD_ROUTER_POLICY_WINDOW')
    return policy


def read_router_url(path):
    require(path.is_file(), 'FIELD_ROUTER_URL_FILE')
    with path.open('rb') as stream:
        raw = stream.read(MAX_ENDPOINT_BYTES + 1)
    require(0 < len(raw) <= MAX_ENDPOINT_BYTES, 'FIELD_ROUTER_URL_FILE')
    return raw.rstrip(b'\r\n').decode('ascii')


def replica_path(chain):
    return '/internal/chains/' + quote(chain, safe=':') + '/replica-evidence'


def archive_path(chain):
    return '/internal/chains/' + quote(chain, safe=':') + '/archive-recovery-evidence'


def collect(args, policy):
    router_url = read_router_url(args.router_url_file)
    endpoint(router_url, policy['router_url_sha256'], parser=True)
    require(urlsplit(router_url).scheme == 'https', 'FIELD_ROUTER_HTTPS_REQUIRED')
    require(args.router_token_file.is_file(), 'FIELD_ROUTER_TOKEN_FILE')
    token = read_token(args.router_token_file)
    require(len(token) >= 24, 'FIELD_ROUTER_TOKEN_FILE')
    tls = ParserTLS(args.router_tls_ca_file, args.router_tls_cert_file, args.router_tls_key_file)
    sampler = Sampler(policy, router_url, '', token, parser_tls=tls, owner_pid=getattr(args, 'owner_pid', None))
    archive = getattr(args, 'archive_recovery', False)
    route = archive_path(policy['chain_key']) if archive else replica_path(policy['chain_key'])
    output = args.output
    output.mkdir(mode=0o700)
    samples = []
    secrets = {router_url.rstrip('/').encode('ascii'), token.encode('ascii'), json.dumps(token)[1:-1].encode('ascii')}
    for index in range(policy['sample_count']):
        if index:
            time.sleep(policy['interval_ms'] / 1000)
        wire, _ = sampler.owner_read(route, time.monotonic() + policy['max_sample_ms'] / 1000)
        if wire['body_base64'] is not None:
            body = b64decode(wire['body_base64'], validate=True)
            require(not any(secret in body for secret in secrets), 'FIELD_ROUTER_CAPTURE_PRIVATE_BODY')
        samples.append(wire)
    path = output / 'capture.json'
    atomic_json(path, dict(version=1, scope=ARCHIVE_CAPTURE_SCOPE if archive else CAPTURE_SCOPE,
                           policy_sha256=args.policy_sha256, samples=samples))
    return dict(capture_sha256=file_identity(path)['sha256'], sample_count=len(samples))


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--policy', type=Path, required=True)
    cli.add_argument('--policy-sha256', required=True)
    cli.add_argument('--router-url-file', type=Path, required=True)
    cli.add_argument('--router-token-file', type=Path, required=True)
    for part in ('ca', 'cert', 'key'):
        cli.add_argument(f'--router-tls-{part}-file', type=Path, required=True)
    cli.add_argument('--owner-pid', type=int, help='Linux host PID of the Router accepting these TLS connections')
    cli.add_argument('--output', type=Path, required=True)
    cli.add_argument('--archive-recovery', action='store_true',
                     help='capture the private archive recovery evidence route')
    args = cli.parse_args()
    try:
        policy = validate_router_policy(pinned_json(args.policy, args.policy_sha256, MAX_POLICY_BYTES))
        result = collect(args, policy)
    except (OSError, ValueError, TypeError, KeyError, RecursionError):
        print('Router field collection inputs or transport rejected.', file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        return 130
    print(json.dumps(result))
    return 0


if __name__ == '__main__':
    sys.exit(main())
