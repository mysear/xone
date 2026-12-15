#!/usr/bin/env python3
"""Capture and replay the two public Base blocks preceding the sealed Slipstream successors."""
import argparse
from datetime import datetime, timezone
import gzip
from hashlib import sha256
import io
import json
from pathlib import Path
import subprocess
import tarfile

from configuration import ROOT
from grid_parity import parse_json, require


ARCHIVE = ROOT / ('integration/test/source/deployment-catalog/evidence/'
                  'base-slipstream-fixed-prefix-48157125-48157126.tar.gz')
ARCHIVE_SHA256 = 'fe8f97bf4575b5791dd112913997c5da259d326bf3f8fde0f642cf65bc4cba8a'
SOURCES = dict(base='https://mainnet.base.org', tenderly='https://base.gateway.tenderly.co')
BLOCKS = {
    48157125: '0xd75271fe737c04b572c7f42426e5108221fa31b49cc15097c4387ee41ade0b02',
    48157126: '0xd23d6e329b6eda9087d73d0d30c8abd427e4fe552b65bd9d1465eec47867ab92',
}
LIMIT = 1 << 20


def requests(label):
    for height, block_hash in BLOCKS.items():
        for kind, method, params in (('block', 'eth_getBlockByHash', [block_hash, True]),
                                     ('receipts', 'eth_getBlockReceipts', [block_hash])):
            yield height, f'{label}-{height}-{kind}.json', dict(jsonrpc='2.0', id=1, method=method, params=params)


def entry(height, name, request, raw, received):
    require(0 < len(raw) <= LIMIT, 'PREFIX_SIZE')
    reply = parse_json(raw)
    require(isinstance(reply, dict) and reply.keys() == {'id', 'jsonrpc', 'result'}
            and reply['jsonrpc'] == '2.0' and type(reply['id']) is int and reply['id'] == 1, 'PREFIX_RESPONSE')
    value = reply['result']
    if request['method'] == 'eth_getBlockByHash':
        require(isinstance(value, dict) and isinstance(value.get('transactions'), list), 'PREFIX_BLOCK')
        count = dict(transaction_count=len(value['transactions']))
    else:
        require(isinstance(value, list), 'PREFIX_RECEIPTS')
        count = dict(receipt_count=len(value))
    require(isinstance(received, str) and datetime.fromisoformat(received).tzinfo == timezone.utc, 'PREFIX_TIME')
    return value, dict(height=height, request=request, received_utc=received, http_status=200, path=name,
                       bytes=len(raw), sha256=sha256(raw).hexdigest(), **count)


def verify_files(files):
    manifest = parse_json(files['capture.json'])
    require(manifest.keys() == {'chain_id', 'sources'} and type(manifest['chain_id']) is int
            and manifest['chain_id'] == 8453 and manifest['sources'].keys() == SOURCES.keys(), 'PREFIX_CHAIN')
    records, commitments = {}, {}
    for label, endpoint in SOURCES.items():
        source = manifest['sources'][label]
        require(source.keys() == {'endpoint', 'rpc'} and source['endpoint'] == endpoint
                and len(source['rpc']) == 2 * len(BLOCKS), 'PREFIX_SOURCE')
        values = []
        for item, (height, name, request) in zip(source['rpc'], requests(label), strict=True):
            value, expected = entry(height, name, request, files[name], item['received_utc'])
            require(json.dumps(item, sort_keys=True) == json.dumps(expected, sort_keys=True), 'PREFIX_REQUEST')
            values.append(value)
        for height, block_hash in BLOCKS.items():
            block, receipts = values[:2]
            del values[:2]
            txs = block['transactions']
            require(block['number'] == hex(height) and block['hash'] == block_hash
                    and (height - 1 not in BLOCKS or block['parentHash'] == BLOCKS[height - 1])
                    and len(txs) == len(receipts) == len({tx['hash'] for tx in txs}) > 0, 'PREFIX_IDENTITY')
            for i, (tx, receipt) in enumerate(zip(txs, receipts, strict=True)):
                require(tx['blockHash'] == receipt['blockHash'] == block_hash
                        and tx['blockNumber'] == receipt['blockNumber'] == hex(height)
                        and tx['transactionIndex'] == receipt['transactionIndex'] == hex(i)
                        and tx['hash'] == receipt['transactionHash'], 'PREFIX_TRANSACTION')
            roots = (block['parentHash'], block['stateRoot'], block['transactionsRoot'], block['receiptsRoot'],
                     [tx['hash'] for tx in txs])
            require(commitments.setdefault(height, roots) == roots, 'PREFIX_SOURCES_DISAGREE')
            records[endpoint, height] = block, receipts
    return records


def pack(files):
    output = io.BytesIO()
    with gzip.GzipFile(fileobj=output, mode='wb', mtime=0) as zipped:
        with tarfile.open(fileobj=zipped, mode='w', format=tarfile.USTAR_FORMAT) as archive:
            for name, raw in sorted(files.items()):
                info = tarfile.TarInfo(name)
                info.size = len(raw)
                archive.addfile(info, io.BytesIO(raw))
    return output.getvalue()


def verify_archive(path, digest):
    with path.open('rb') as source:
        raw = source.read(LIMIT + 1)
    require(len(raw) <= LIMIT and sha256(raw).hexdigest() == digest, 'PREFIX_DIGEST')
    names = {'capture.json'} | {name for label in SOURCES for _, name, _ in requests(label)}
    files = {}
    with tarfile.open(fileobj=io.BytesIO(raw), mode='r:gz') as archive:
        for item in archive:
            require(item.isfile() and item.name in names and item.name not in files
                    and 0 < item.size <= LIMIT, 'PREFIX_MEMBER')
            files[item.name] = archive.extractfile(item).read(LIMIT + 1)
            require(len(files[item.name]) == item.size, 'PREFIX_MEMBER')
    require(files.keys() == names, 'PREFIX_FILES')
    return verify_files(files)


def capture(directory, archive):
    directory.mkdir(mode=0o700)
    files, sources = {}, {}
    for label, endpoint in SOURCES.items():
        rows = []
        for height, name, request in requests(label):
            result = subprocess.run(
                ['curl', '-q', '--silent', '--show-error', '--fail', '--proto', '=https', '--max-time', '20',
                 '--max-filesize', str(LIMIT), '--write-out', '%{http_code}', '-H', 'Content-Type: application/json',
                 '--data-binary', '@-', endpoint], input=json.dumps(request).encode(), stdout=subprocess.PIPE,
                check=True, timeout=25)
            received = datetime.now(timezone.utc).isoformat()
            require(result.stdout[-3:] == b'200', 'PREFIX_HTTP_STATUS')
            raw = files[name] = result.stdout[:-3]
            _, item = entry(height, name, request, raw, received)
            rows.append(item)
            (directory / name).write_bytes(raw)
        sources[label] = dict(endpoint=endpoint, rpc=rows)
    files['capture.json'] = (json.dumps(dict(chain_id=8453, sources=sources), indent=2) + '\n').encode()
    (directory / 'capture.json').write_bytes(files['capture.json'])
    verify_files(files)
    data = pack(files)
    require(len(data) <= LIMIT, 'PREFIX_ARCHIVE_SIZE')
    with archive.open('xb') as stream:
        stream.write(data)
    return sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    create = commands.add_parser('capture')
    create.add_argument('directory', type=Path)
    create.add_argument('archive', type=Path)
    verify = commands.add_parser('verify')
    verify.add_argument('archive', type=Path)
    verify.add_argument('sha256')
    args = parser.parse_args()
    digest = capture(args.directory, args.archive) if args.command == 'capture' else args.sha256
    records = verify_archive(args.archive, digest)
    print(json.dumps(dict(sha256=digest, chain_id=8453, blocks=list(BLOCKS),
                          receipts=sum(len(records[SOURCES['base'], h][1]) for h in BLOCKS))))


if __name__ == '__main__':
    main()
