#!/usr/bin/env python3
"""Verify and apply the Agave 4.5.0 native observer and its Yellowstone build pin."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess


def git(root, *command, **options):
    return subprocess.run(['git', '-C', str(root), *command], check=True, **options)


def digest(content):
    return hashlib.sha256(content).hexdigest()


def verify_checkout(root, pin):
    top = git(root, 'rev-parse', '--show-toplevel', capture_output=True, text=True).stdout.strip()
    head = git(root, 'rev-parse', 'HEAD', capture_output=True, text=True).stdout.strip()
    if Path(top).resolve() != root or head != pin['commit']:
        raise ValueError(f"Expected upstream checkout {pin['commit']}: {root}")
    if git(root, 'status', '--porcelain=v1', '-z', '--untracked-files=all', capture_output=True).stdout:
        raise ValueError(f'Expected a clean upstream checkout: {root}')
    for record in pin['files']:
        path = root / record['path']
        if digest(path.read_bytes()) != record['upstream_sha256']:
            raise ValueError(f'Upstream source digest mismatch: {path}')


def check_patch(release, pin):
    path = release / pin['patch']
    content = path.read_bytes()
    if digest(content) != pin['patch_sha256']:
        raise ValueError(f'Patch digest mismatch: {path}')
    return content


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
        verify_checkout(agave, pins['agave'])
        verify_checkout(yellowstone, pins['yellowstone'])
        source_path = json.dumps(str(release.parent), ensure_ascii=False)[1:-1]
        native = check_patch(release, pins['agave'])
        native = native.replace(b'__XONE_NATIVE_SOURCE__', source_path.encode())
        plugin = check_patch(release, pins['yellowstone'])
        git(agave, 'apply', '--check', '-', input=native)
        git(yellowstone, 'apply', '--check', '-', input=plugin)
        if args.apply:
            git(agave, 'apply', '-', input=native)
            try:
                git(yellowstone, 'apply', '-', input=plugin)
            except subprocess.CalledProcessError:
                git(agave, 'apply', '--reverse', '-', input=native)
                raise
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'{error}\n')
    pair = f"Agave {pins['agave']['tag']} / Yellowstone {pins['yellowstone']['tag']}"
    print(pair + (': candidate patches applied' if args.apply else ': exact inputs and patches verified'))


if __name__ == '__main__':
    main()
