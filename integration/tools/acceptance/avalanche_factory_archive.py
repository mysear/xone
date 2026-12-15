#!/usr/bin/env python3
"""Supplement a fixed Avalanche LFJ replay with per-anchor V3 factory bytecode."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import re

from grid_parity import parse_json, require


CASE = 'avalanche-lfj-follow'


def _read(path, digest, limit):
    with path.open('rb') as stream:
        raw = stream.read(limit + 1)
    require(len(raw) <= limit and hashlib.sha256(raw).hexdigest() == digest, 'FACTORY_APPENDIX_DIGEST')
    return parse_json(raw)


def _requests(case, recorded):
    from r02_public_factory_process import rpc_request_key

    require(len(case.sources) == len(recorded) == 2 and set(case.sources) == recorded.keys(),
            'FACTORY_APPENDIX_SOURCES')
    pins = {case.probe_height: case.probe_hash, case.creation_height: case.creation_hash,
            case.quote_height: case.quote_hash}
    pins.update(enumerate(case.quote_successors, case.quote_height + 1))
    previous = None
    requests = []
    for height in range(case.probe_height, case.quote_height + len(case.quote_successors) + 1):
        key = rpc_request_key('eth_getBlockByNumber', [hex(height), False])
        left, right = (source.get(key) for source in recorded.values())
        require(isinstance(left, dict) and isinstance(right, dict)
                and left.get('number') == right.get('number') == hex(height)
                and left.get('parentHash') == right.get('parentHash')
                and (previous is None or left['parentHash'] == previous)
                and left.get('hash') == right.get('hash') and isinstance(left.get('hash'), str)
                and re.fullmatch('0x[0-9a-f]{64}', left['hash'])
                and left['hash'] == pins.get(height, left['hash']), 'FACTORY_APPENDIX_HEADERS')
        previous = left['hash']
        params = [case.static_pool['v3']['expected_factory'], dict(blockHash=previous, requireCanonical=True)]
        requests.append(dict(jsonrpc='2.0', id=height, method='eth_getCode', params=params))
    return [dict(source=source, height=req['id'], request=req) for source in case.sources for req in requests]


def _validated(archive, case, recorded, expected_factory_digest):
    from r02_public_factory_process import rpc_request_key

    rows = archive.get('rows')
    expected = _requests(case, recorded)
    require(type(archive.get('version')) is int and archive['version'] == 1 and archive.get('case') == CASE
            and isinstance(rows, list) and len(rows) == len(expected), 'FACTORY_APPENDIX_COVERAGE')
    extra = {url: {} for url in case.sources}
    for row, wanted in zip(rows, expected, strict=True):
        req, source = wanted['request'], wanted['source']
        require(isinstance(row, dict) and row.keys() == {*wanted, 'response'}
                and all(row[k] == v for k, v in wanted.items())
                and type(row['height']) is int and type(row['request']['id']) is int
                and row['request']['params'][1]['requireCanonical'] is True, 'FACTORY_APPENDIX_REQUEST')
        reply = row['response']
        require(isinstance(reply, dict) and reply.get('jsonrpc') == '2.0' and 'error' not in reply
                and type(reply.get('id')) is int and reply['id'] == req['id']
                and isinstance(reply.get('result'), str) and re.fullmatch('0x[0-9a-fA-F]+', reply['result'])
                and len(reply['result']) % 2 == 0, 'FACTORY_APPENDIX_RESPONSE')
        code = reply['result']
        require(hashlib.sha256(bytes.fromhex(code[2:])).hexdigest() == expected_factory_digest,
                'FACTORY_APPENDIX_CODE')
        key = rpc_request_key(req['method'], req['params'])
        require(key not in recorded[source] and key not in recorded[source].get('rpc_errors', {})
                and key not in extra[source], 'FACTORY_APPENDIX_COLLISION')
        extra[source][key] = code
    return extra


def load_archive(path, digest, case, recorded, expected_factory_digest):
    archive = _read(path, digest, 8 << 20)
    # Never expose a partial set to the replay proxies.
    for source, additions in _validated(archive, case, recorded, expected_factory_digest).items():
        recorded[source].update(additions)


def main():
    from r02_public_factory_process import CASES, capture_rpc_reply, factory_rpc_archive

    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--replay-directory', type=Path, required=True)
    cli.add_argument('--expected-capture-sha256', required=True)
    cli.add_argument('--output', type=Path, required=True)
    args = cli.parse_args()
    manifest = _read(args.replay_directory / 'capture.json', args.expected_capture_sha256, 64 << 10)
    case = CASES[CASE]
    require(manifest['case'] == CASE and len(manifest['rpc_sha256']) == 2, 'FACTORY_APPENDIX_CAPTURE')
    recorded = {source: factory_rpc_archive(args.replay_directory, 'lfj', i, expected=manifest['rpc_sha256'][i])
                for i, source in enumerate(case.sources)}

    def fetch(row):
        reply = capture_rpc_reply(row['source'], row['request'], 'eth_getCode')
        return dict(row, response=reply)

    with ThreadPoolExecutor(max_workers=4) as pool:
        rows = list(pool.map(fetch, _requests(case, recorded)))
    archive = dict(version=1, case=CASE, rows=rows)
    _validated(archive, case, recorded, CASES['avalanche'].factory['factory_code_sha256'])
    raw = json.dumps(archive, separators=(',', ':')).encode()
    with args.output.open('xb') as stream:
        stream.write(raw)
    print(hashlib.sha256(raw).hexdigest(), args.output)


if __name__ == '__main__':
    main()
