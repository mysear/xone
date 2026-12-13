#!/usr/bin/env python3
"""Install the pinned, offline Router test inputs without modifying existing data."""
from hashlib import sha256
import json
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
FIXTURES = ROOT / 'dex-router/test/fixtures'
REFERENCE = ROOT / 'integration/tools/reference'


def router_evm_files():
    catalog = Path('deployment-catalog/evidence')
    for name in [
        'avalanche-lfj-v21-101598757.tar.gz',
        'base-aerodrome-v2-exact-source-63280446.tar.gz',
        'bsc-pancake-v2-exact-source-136183024.tar.gz',
        'optimism-velodrome-v2-exact-source-160123776.tar.gz',
    ]:
        yield ROOT / 'integration/test/source' / catalog / name, FIXTURES / catalog / name

    for folder, name in [
        ('native-contract-storage', 'avalanche-99661976'),
        ('native-contract-storage', 'avalanche-99661976-v3-post-access-state'),
        ('native-contract-storage', 'avalanche-99661976-window-state'),
        ('native-contract-storage', 'avalanche-99661976-v3-access-state'),
        ('native-state-proof', 'avalanche-99656725'),
    ]:
        relative = Path(folder) / 'testdata' / (name + '.json.gz')
        yield ROOT / 'chain-parser-go/test/fixtures' / relative, FIXTURES / relative

    local = FIXTURES / 'evm-execution'
    for name in ['package.json', 'package-lock.json']:
        yield REFERENCE / 'singleton-cl' / name, local / name
    reference = REFERENCE / 'evm-execution'
    manifest = reference / 'source-pins.json'
    yield manifest, local / manifest.name
    pins = {row['path']: row['sha256']
            for package in json.loads(manifest.read_bytes())['packages']
            for row in package['files']}
    for artifact in [
        'core/build/UniswapV2Factory', 'core/build/UniswapV2Pair',
        'periphery/build/WETH9', 'periphery/build/UniswapV2Router02', 'periphery/build/ERC20',
    ]:
        name = f'packages/{artifact}.json'
        source = reference / name
        if not source.is_file() or sha256(source.read_bytes()).hexdigest() != pins[name]:
            raise SystemExit(f'Missing or mismatched {name}. Run integration/tools/ci/evm-execution-fetch.py')
        yield source, local / name


def main():
    pending = {}
    for source, target in router_evm_files():
        if target.resolve() != target:
            raise SystemExit(f'Nonlocal fixture path: {target}')
        data = source.read_bytes()
        if target.exists():
            if target.read_bytes() != data:
                raise SystemExit(f'Refusing to replace modified fixture: {target}')
        else:
            pending[target] = data
    for target, data in pending.items():
        target.parent.mkdir(parents=True, exist_ok=True)
        with target.open('xb') as stream:
            stream.write(data)
    print(f'Installed {len(pending)} Router EVM fixtures.')


if __name__ == '__main__':
    main()
