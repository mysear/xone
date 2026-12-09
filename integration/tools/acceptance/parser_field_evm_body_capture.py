#!/usr/bin/env python3
"""Retain one direct mTLS observation of a committed EVM body-source receipt."""

import argparse
from hashlib import sha256
from http.client import HTTPException, HTTPSConnection
import json
import os
from pathlib import Path
import sys
import tempfile
import time
from urllib.parse import urlsplit

from parser_field_evidence import MAX_SAMPLE_MS, digest, require, uint
from parser_field_evm_body_runtime import MAX_RECEIPT_BYTES, NS_PER_MS, body_receipt_path
from parser_field_sampler import (add_parser_tls_arguments, endpoint, owner_tls_peer, parser_tls_from_args,
                                  read_token, request_deadline)
from parser_runtime_receipt import capture_accepted_socket


def read_receipt(origin, tls, token, path, timeout_ms, stream, *, owner_pid=None):
    context = tls.context()
    context.set_alpn_protocols(['http/1.1'])
    deadline = time.monotonic() + timeout_ms / 1000
    started_unix_ms = time.time_ns() // NS_PER_MS
    body_sha256 = sha256()
    body_bytes = 0
    socket_evidence = {}
    with request_deadline(deadline) as remaining:
        connection = HTTPSConnection(origin.hostname, origin.port, timeout=remaining, context=context)
        try:
            connection.connect()
            peer = owner_tls_peer(connection.sock)
            if owner_pid is not None:
                try:
                    accepted = capture_accepted_socket(owner_pid, server_endpoint=connection.sock.getpeername(),
                                                       client_endpoint=connection.sock.getsockname())
                except (ValueError, OSError, IndexError, StopIteration):
                    raise ValueError('FIELD_EVM_BODY_CAPTURE_ACCEPTED_SOCKET') from None
                socket_evidence = dict(accepted_socket=accepted, socket_observed_unix_ns=time.time_ns())
            connection.request('GET', path, headers={
                'Authorization': 'Bearer ' + token,
                'Accept': 'application/json',
                'Accept-Encoding': 'identity',
                'Connection': 'close',
            })
            with connection.getresponse() as response:
                require(response.status == 200, 'FIELD_EVM_BODY_CAPTURE_HTTP_STATUS')
                require(response.headers.get('Content-Encoding') is None, 'FIELD_EVM_BODY_CAPTURE_CONTENT_ENCODING')
                lengths = response.headers.get_all('Content-Length', [])
                require(len(lengths) <= 1, 'FIELD_EVM_BODY_CAPTURE_CONTENT_LENGTH')
                expected = None
                if lengths:
                    value = lengths[0]
                    require(len(value) <= len(str(MAX_RECEIPT_BYTES)) and value.isascii() and value.isdecimal(),
                            'FIELD_EVM_BODY_CAPTURE_CONTENT_LENGTH')
                    expected = int(value)
                    require(0 < expected <= MAX_RECEIPT_BYTES, 'FIELD_EVM_BODY_CAPTURE_LIMIT')
                while True:
                    chunk = response.read(min(64 << 10, MAX_RECEIPT_BYTES + 1 - body_bytes))
                    if not chunk:
                        break
                    body_bytes += len(chunk)
                    require(body_bytes <= MAX_RECEIPT_BYTES, 'FIELD_EVM_BODY_CAPTURE_LIMIT')
                    body_sha256.update(chunk)
                    stream.write(chunk)
                require(body_bytes > 0 and (expected is None or body_bytes == expected),
                        'FIELD_EVM_BODY_CAPTURE_INCOMPLETE')
                unix_ms = time.time_ns() // NS_PER_MS
        finally:
            connection.close()
    require(uint(started_unix_ms, 1) and uint(unix_ms, started_unix_ms) and (not socket_evidence or uint(
        socket_evidence['socket_observed_unix_ns'], started_unix_ms * NS_PER_MS, (unix_ms + 1) * NS_PER_MS - 1)),
        'FIELD_EVM_BODY_CAPTURE_CLOCK')
    return dict(request={'path': path}, started_unix_ms=started_unix_ms, unix_ms=unix_ms,
                status=200, **peer, **socket_evidence, body_sha256=body_sha256.hexdigest(), body_bytes=body_bytes)


def capture(*, parser_url, parser_url_sha256, chain_key, sequence, unit_sha256, parser_token_file, parser_tls,
            output_directory, timeout_ms=10_000, owner_pid=None):
    require(digest(parser_url_sha256) and parser_url_sha256 != '0' * 64
            and uint(timeout_ms, 1, MAX_SAMPLE_MS), 'FIELD_EVM_BODY_CAPTURE_INPUT')
    require(owner_pid is None or uint(owner_pid, 1), 'FIELD_EVM_BODY_CAPTURE_OWNER_PID')
    path = body_receipt_path(chain_key, sequence, unit_sha256)
    origin = urlsplit(parser_url)
    require(origin.scheme == 'https' and parser_tls is not None and parser_token_file is not None,
            'FIELD_EVM_BODY_CAPTURE_MTLS_REQUIRED')
    endpoint(parser_url, parser_url_sha256, parser=True)
    output_directory = Path(output_directory)
    require(not output_directory.exists() and not output_directory.is_symlink(), 'FIELD_EVM_BODY_CAPTURE_EXISTS')
    token = read_token(parser_token_file)

    # Stage on the destination filesystem, keep partial network reads out of
    # the result directory, and publish only into a newly reserved directory.
    with tempfile.TemporaryDirectory(prefix='.evm-body-source-', dir=output_directory.parent) as staging:
        staged_body = Path(staging) / 'receipt.json'
        staged_wire = Path(staging) / 'wire.json'
        with staged_body.open('xb') as stream:
            os.fchmod(stream.fileno(), 0o600)
            wire = read_receipt(origin, parser_tls, token, path, timeout_ms, stream, owner_pid=owner_pid)
            stream.flush()
            os.fsync(stream.fileno())
        with staged_wire.open('x', encoding='utf-8') as stream:
            os.fchmod(stream.fileno(), 0o600)
            stream.write(json.dumps(wire, separators=(',', ':')) + '\n')
            stream.flush()
            os.fsync(stream.fileno())

        output_directory.mkdir(mode=0o700)
        written = []
        try:
            for source in (staged_body, staged_wire):
                target = output_directory / source.name
                os.link(source, target)
                written.append(target)
        except OSError:
            for target in written:
                target.unlink()
            output_directory.rmdir()
            raise
    return wire


def main():
    command = argparse.ArgumentParser(description=__doc__)
    command.add_argument('--parser-url', required=True)
    command.add_argument('--parser-url-sha256', required=True)
    command.add_argument('--chain-key', required=True)
    command.add_argument('--sequence', type=int, required=True)
    command.add_argument('--unit-sha256', required=True)
    command.add_argument('--parser-token-file', type=Path, required=True)
    add_parser_tls_arguments(command)
    command.add_argument('--owner-pid', type=int, help='bind the request to this Linux Parser process before HTTP')
    command.add_argument('--output-directory', type=Path, required=True)
    command.add_argument('--timeout-ms', type=int, default=10_000)
    args = command.parse_args()
    try:
        wire = capture(parser_url=args.parser_url, parser_url_sha256=args.parser_url_sha256,
                       chain_key=args.chain_key, sequence=args.sequence, unit_sha256=args.unit_sha256,
                       parser_token_file=args.parser_token_file, parser_tls=parser_tls_from_args(args),
                       output_directory=args.output_directory, timeout_ms=args.timeout_ms, owner_pid=args.owner_pid)
    except (HTTPException, OSError, ValueError) as error:
        code = str(error)
        if not code.startswith('FIELD_EVM_BODY_CAPTURE_'):
            code = 'FIELD_EVM_BODY_CAPTURE_FAILED'
        print(code, file=sys.stderr)
        return 1
    print(json.dumps(wire, separators=(',', ':')))
    return 0


if __name__ == '__main__':
    sys.exit(main())
