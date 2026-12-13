#!/usr/bin/env python3
"""Prepare the ordered V2 replay runtime without running npm ci over user data."""
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory


ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / 'test/fixtures/evm-execution'
RUNTIME = ROOT / '.runtime/singleton-reference'


def check_modules(modules, dependencies):
    for name, version in dependencies.items():
        manifest = modules / name / 'package.json'
        if (manifest.resolve() != manifest or not manifest.is_file()
                or json.loads(manifest.read_bytes()).get('version') != version):
            raise SystemExit(f'Expected {name}@{version} in {modules}')


def main():
    manifests = {name: (SOURCE / name).read_bytes() for name in ['package.json', 'package-lock.json']}
    dependencies = json.loads(manifests['package.json'])['dependencies']
    modules = RUNTIME / 'node_modules'
    if modules.resolve() != modules:
        raise SystemExit(f'Nonlocal runtime path: {modules}')
    RUNTIME.mkdir(parents=True, exist_ok=True)
    for name, data in manifests.items():
        target = RUNTIME / name
        if target.is_symlink() or (target.exists() and target.read_bytes() != data):
            raise SystemExit(f'Refusing to replace modified runtime file: {target}')
        if modules.exists() and not target.exists():
            raise SystemExit(f'Cannot reuse runtime without {target}')
    if modules.exists():
        check_modules(modules, dependencies)
        return

    with TemporaryDirectory(dir=RUNTIME) as directory:
        stage = Path(directory)
        for name, data in manifests.items():
            (stage / name).write_bytes(data)
        subprocess.run(['npm', 'ci', '--prefer-offline', '--ignore-scripts', '--no-audit',
                        '--no-fund'], cwd=stage, check=True)
        check_modules(stage / 'node_modules', dependencies)
        for name, data in manifests.items():
            target = RUNTIME / name
            if not target.exists():
                with target.open('xb') as stream:
                    stream.write(data)
        (stage / 'node_modules').rename(modules)


if __name__ == '__main__':
    main()
