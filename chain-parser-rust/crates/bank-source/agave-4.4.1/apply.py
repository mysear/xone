#!/usr/bin/env python3
"""Check the pinned Agave and Yellowstone sources and install the native observer."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess


def git(root, *command, **options):
    return subprocess.run(['git', '-C', str(root), *command], check=True, **options)


def verify_checkout(root, commit, files):
    top = git(root, 'rev-parse', '--show-toplevel', capture_output=True, text=True).stdout.rstrip('\n')
    head = git(root, 'rev-parse', 'HEAD', capture_output=True, text=True).stdout.strip()
    if Path(top).resolve() != root or head != commit:
        raise ValueError(f'Expected upstream checkout {commit}: {root}')
    if git(root, 'status', '--porcelain=v1', '-z', '--untracked-files=all', capture_output=True).stdout:
        raise ValueError(f'Expected a clean upstream checkout: {root}')
    for record in files:
        path = root / record['path']
        if hashlib.sha256(path.read_bytes()).hexdigest() != record['upstream_sha256']:
            raise ValueError(f'Upstream source digest mismatch: {path}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--agave-root', type=Path, required=True)
    parser.add_argument('--yellowstone-root', type=Path, required=True)
    parser.add_argument('--apply', action='store_true')
    args = parser.parse_args()
    release = Path(__file__).resolve().parent
    agave = args.agave_root.resolve()
    yellowstone = args.yellowstone_root.resolve()
    try:
        pins = json.loads((release / 'source-pin.json').read_bytes())
        plugin = pins['yellowstone']
        verify_checkout(agave, pins['agave_commit'], pins['files'])
        verify_checkout(yellowstone, plugin['commit'], plugin['files'])
        patch = (release / 'native-observer.patch').read_bytes()
        if hashlib.sha256(patch).hexdigest() != pins['patch_sha256']:
            raise ValueError('Native observer patch digest mismatch')
        source_path = json.dumps(str(release.parent), ensure_ascii=False)[1:-1]
        content = patch.replace(b'__XONE_NATIVE_SOURCE__', source_path.encode())
        git(agave, 'apply', '--check', '-', input=content)
        if args.apply:
            git(agave, 'apply', '-', input=content)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'{error}\n')
    print(f"Agave {pins['tag']} / Yellowstone {plugin['tag']}: "
          + ('native observer applied' if args.apply else 'exact inputs and patch verified'))


if __name__ == '__main__':
    main()
