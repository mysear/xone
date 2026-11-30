#!/usr/bin/env python3
"""Restore the pinned Uniswap V2 artifacts used by the local EVM references."""

import base64
from hashlib import sha256, sha512
from io import BytesIO
import json
from pathlib import Path, PurePosixPath
import tarfile
from urllib.parse import urlsplit
from urllib.request import urlopen


REFERENCE = Path(__file__).resolve().parent.parent / 'reference/evm-execution'
MAX_TARBALL_BYTES = 16 * 1024 * 1024


def pinned_files(reference):
    manifest = json.loads((reference / 'source-pins.json').read_bytes())
    for package in manifest['packages']:
        files = {PurePosixPath(row['path']): row['sha256'] for row in package['files']}
        folder = next(iter(files)).parts[1]
        if any(path.parts[:2] != ('packages', folder) or '..' in path.parts for path in files):
            raise ValueError(f'Invalid package member path for {folder}')
        missing = {}
        for path, digest in files.items():
            target = reference / path
            if target.resolve() != target:
                raise ValueError(f'Invalid cache path {path}')
            if not target.exists():
                missing[path] = digest
            elif sha256(target.read_bytes()).hexdigest() != digest:
                raise ValueError(f'Existing reference file differs from pin: {path}')
        if not missing:
            continue
        metadata = (reference / f'{folder}-registry.json').read_bytes()
        if sha256(metadata).hexdigest() != package['metadata_sha256']:
            raise ValueError(f'Registry metadata digest differs for {folder}')
        info = json.loads(metadata)
        if 'versions' in info:
            info = info['versions'][package['version']]
        dist = info['dist']
        url = urlsplit(dist['tarball'])
        if url.scheme != 'https' or url.netloc != 'registry.npmjs.org' or dist['integrity'] != package['integrity']:
            raise ValueError(f'Invalid pinned distribution for {folder}')
        with urlopen(dist['tarball'], timeout=30) as response:
            tarball = response.read(MAX_TARBALL_BYTES + 1)
        integrity = 'sha512-' + base64.b64encode(sha512(tarball).digest()).decode('ascii')
        if (len(tarball) > MAX_TARBALL_BYTES or integrity != package['integrity']
                or sha256(tarball).hexdigest() != package['tarball_sha256']):
            raise ValueError(f'Tarball integrity check failed for {folder}')
        staged = {}
        with tarfile.open(fileobj=BytesIO(tarball), mode='r:gz') as archive:
            for path, digest in missing.items():
                member = archive.getmember('package/' + '/'.join(path.parts[2:]))
                if not member.isfile():
                    raise ValueError(f'Expected regular file: {path}')
                with archive.extractfile(member) as stream:
                    data = stream.read()
                if sha256(data).hexdigest() != digest:
                    raise ValueError(f'Package member digest differs: {path}')
                staged[path] = data
        yield from staged.items()


def main():
    files = dict(pinned_files(REFERENCE))
    for path, data in files.items():
        target = REFERENCE / path
        target.parent.mkdir(parents=True, exist_ok=True)
        with target.open('xb') as stream:
            stream.write(data)
    print(f'Restored {len(files)} pinned EVM execution reference files.')


if __name__ == '__main__':
    main()
