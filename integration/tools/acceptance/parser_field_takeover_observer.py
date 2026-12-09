#!/usr/bin/env python3
"""Collect Parser takeover observations on a Linux owner node over stdio."""

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import stat
import sys

from parser_build_manifest import unique_object
from parser_field_evidence import MAX_POLICY_BYTES, fields, require, uint, validate_policy
from parser_field_sampler import (add_parser_tls_arguments, configured_sampler, endpoint, parser_tls_from_args, pinned_json,
                                  read_endpoint)


MAX_REQUEST_BYTES = 4096
MAX_REPLY_BYTES = 12 << 20
MAX_PID_BYTES = 32
MAX_PID = (1 << 31) - 1


def read_owner_pid(path, *, previous=None):
    try:
        descriptor = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    except FileNotFoundError:
        require(previous is not None, 'TAKEOVER_OBSERVER_OWNER_PID_UNAVAILABLE')
        return previous
    with os.fdopen(descriptor, 'rb') as stream:
        require(stat.S_ISREG(os.fstat(stream.fileno()).st_mode), 'TAKEOVER_OBSERVER_OWNER_PID')
        raw = stream.read(MAX_PID_BYTES + 1)
    digits = raw.strip()
    require(0 < len(raw) <= MAX_PID_BYTES and digits.isdigit() and uint(int(digits), 1, MAX_PID),
            'TAKEOVER_OBSERVER_OWNER_PID')
    return int(digits)


def load_observer(args):
    policy = validate_policy(pinned_json(args.policy, args.policy_sha256, MAX_POLICY_BYTES))
    parser_tls = parser_tls_from_args(args)
    require(parser_tls is not None, 'TAKEOVER_OBSERVER_MTLS_REQUIRED')
    parser_url = read_endpoint(args.parser_url_file)
    witness_url = read_endpoint(args.witness_url_file)
    host, port, _ = endpoint(parser_url, policy['parser_url_sha256'], parser=True)
    endpoint_sha256 = sha256(json.dumps([host, port], separators=(',', ':')).encode('ascii')).hexdigest()
    sampler = configured_sampler(policy, parser_url, witness_url, args.parser_token_file, parser_tls=parser_tls,
                                 owner_pid=read_owner_pid(args.owner_pid_file))
    return sampler, endpoint_sha256


def serve(sampler, role, policy_sha256, endpoint_sha256, owner_pid_file, source, sink):
    # The existing collector supplies the same fixed post-return owner reads.
    from parser_field_takeover import observe_old_return

    groups = {'identity': sampler.identity, 'sample': sampler.sample}
    if role == 'old':
        groups['old_return'] = lambda: observe_old_return(sampler)
    last_id = 0
    # A second hello can calibrate the clock after the transport starts.
    hello_left = 2
    requests_left = sampler.policy['sample_count'] + 5
    while True:
        raw = source.readline(MAX_REQUEST_BYTES + 1)
        if not raw:
            require(last_id > 0, 'TAKEOVER_OBSERVER_HELLO_REQUIRED')
            return
        require(requests_left > 0 and len(raw) <= MAX_REQUEST_BYTES and raw.endswith(b'\n'),
                'TAKEOVER_OBSERVER_REQUEST_LIMIT')
        message = json.loads(raw.decode('utf-8'), object_pairs_hook=unique_object)
        require(fields(message, {'id', 'op'}) and uint(message['id'], last_id + 1)
                and isinstance(message['op'], str), 'TAKEOVER_OBSERVER_REQUEST')
        request_id, operation = message['id'], message['op']
        if operation == 'hello':
            require(hello_left > 0, 'TAKEOVER_OBSERVER_OPERATION')
            hello_left -= 1
            result = dict(offset_ms=sampler.offset(), sampler_policy_sha256=policy_sha256, endpoint_sha256=endpoint_sha256)
        else:
            require(last_id > 0, 'TAKEOVER_OBSERVER_HELLO_REQUIRED')
            require(operation in groups, 'TAKEOVER_OBSERVER_OPERATION')
            hello_left = 0
            sampler.owner_pid = read_owner_pid(owner_pid_file, previous=sampler.owner_pid)
            result = groups[operation]()
        reply = json.dumps(dict(id=request_id, result=result), separators=(',', ':'), allow_nan=False).encode('ascii')
        require(len(reply) + 1 <= MAX_REPLY_BYTES, 'TAKEOVER_OBSERVER_REPLY_LIMIT')
        sink.write(reply + b'\n')
        sink.flush()
        last_id = request_id
        requests_left -= 1


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--role', choices=('old', 'new'), required=True)
    cli.add_argument('--policy', type=Path, required=True)
    cli.add_argument('--policy-sha256', required=True)
    cli.add_argument('--parser-url-file', type=Path, required=True)
    cli.add_argument('--witness-url-file', type=Path, required=True)
    cli.add_argument('--parser-token-file', type=Path)
    add_parser_tls_arguments(cli)
    cli.add_argument('--owner-pid-file', type=Path, required=True)
    args = cli.parse_args()
    try:
        sampler, endpoint_sha256 = load_observer(args)
        serve(sampler, args.role, args.policy_sha256, endpoint_sha256, args.owner_pid_file,
              sys.stdin.buffer, sys.stdout.buffer)
    except (OSError, ValueError, TypeError, KeyError, RecursionError):
        # Local configuration paths and response bodies may contain credentials.
        print('Parser takeover observer rejected local configuration or protocol message.', file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        return 130
    return 0


if __name__ == '__main__':
    sys.exit(main())
