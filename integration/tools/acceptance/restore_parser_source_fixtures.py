#!/usr/bin/env python3
"""Restore the mirrored OP and Beacon public regression inputs."""

import json
from pathlib import Path, PurePosixPath
import subprocess


ROOT = Path(__file__).resolve().parents[3]
REVISION = 'ed2f487273d86eb97450f8576a7af7290f9db1a1'
FIXTURE_ROOT = PurePosixPath('chain-parser-go/test/fixtures/source/testdata')
SOURCE_ROOT = PurePosixPath('integration/test/source')
DIRECTORIES = ('beacon-fork-handover', 'op-mainnet-batches', 'op-mainnet-withdrawals')


def restore():
    paths = [str(FIXTURE_ROOT / entry) for entry in DIRECTORIES]
    names = subprocess.check_output(['git', 'ls-tree', '-rz', '--name-only', REVISION, '--', *paths], cwd=ROOT)
    entries = [PurePosixPath(name.decode()) for name in names.split(b'\0') if name]
    if len(entries) != 20 or any(item.parent not in {PurePosixPath(path) for path in paths}
                                 or item.suffixes != ['.json', '.gz'] for item in entries):
        raise ValueError('Parser source fixture membership differs from the pinned archive')
    files = []
    for item in entries:
        contents = subprocess.check_output(['git', 'show', f'{REVISION}:{item}'], cwd=ROOT)
        source = SOURCE_ROOT / item.relative_to(FIXTURE_ROOT)
        if subprocess.check_output(['git', 'show', f'{REVISION}:{source}'], cwd=ROOT) != contents:
            raise ValueError(f'Mirrored parser fixture differs in the pinned archive {source}')
        for destination in (item, source):
            path = ROOT / destination
            if path.is_symlink() or any(parent.is_symlink() for parent in path.parents if parent.is_relative_to(ROOT)):
                raise ValueError(f'Symlink in parser fixture destination {destination}')
            if path.exists() and (not path.is_file() or path.read_bytes() != contents):
                raise ValueError(f'Parser fixture destination differs from the pinned archive {destination}')
            files.append((path, contents))
    for path, contents in files:
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.exists():
            with path.open('xb') as target:
                target.write(contents)
    return dict(source_commit=REVISION, files=len(entries), fixture_root=str(FIXTURE_ROOT),
                integration_source_root=str(SOURCE_ROOT), network_requests=0)


if __name__ == '__main__':
    print(json.dumps(restore()))
