#!/usr/bin/env python3
"""Replay the archived Avalanche swap and its following settlement window in Coreth."""

import argparse
import hashlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
from urllib.request import urlopen


ROOT = Path(__file__).resolve().parents[3]
REVISION = '983815fd993acf846a27749b598f0fea4d876a75'
SOURCE = f'https://codeload.github.com/ava-labs/avalanchego/tar.gz/{REVISION}'
SOURCE_SHA256 = '21a9ae1b90bb5049cf2f54363c97e3c3b076302e31467b16b63690789c68f0bc'
SOURCE_LIMIT = 16 << 20
GO_IMAGE = 'golang:1.26.10-bookworm@sha256:5de7c99eb78ca5e515a4c340235d0955ec5964a5071c492c15503d7c267da473'
FIXTURES = ROOT / 'chain-parser-go/test/fixtures/native-contract-storage/testdata'
TEST = Path(__file__).with_name('reference') / 'avalanche_coreth_replay_test.go'
GO_TEST = ['go', 'test', './vms/saevm/cchain', '-run', '^TestXoneReplayHistoricalCorethSwap$', '-count=1', '-v']
CAPTURES = (
    '99661975-v3-parent',
    '99661976',
    '99661976-beacon-roots',
    '99661976-v3-access-state',
    '99661976-v3-signed',
    '99661976-window-state',
    '99661977-99661981-window',
)


def run_linux(source):
    payload = io.BytesIO()
    with tarfile.open(fileobj=payload, mode='w') as archive:
        source_entry = tarfile.TarInfo('source.tar.gz')
        source_entry.size = len(source)
        archive.addfile(source_entry, io.BytesIO(source))
        archive.add(TEST, arcname='replay_test.go')
        for tag in CAPTURES:
            name = f'avalanche-{tag}.json.gz'
            archive.add(FIXTURES / name, arcname=f'fixtures/{name}')
    script = '''
set -eu
mkdir -p /tmp/xone/upstream
cd /tmp/xone
tar -xf -
tar -xzf source.tar.gz -C upstream --strip-components=1
cp replay_test.go upstream/vms/saevm/cchain/xone_historical_replay_test.go
cd upstream
exec "$@"
'''
    return subprocess.run([
        'docker', 'run', '--rm', '--interactive', '--platform', 'linux/amd64',
        '--env', 'GOPROXY',
        '--env', 'XONE_CORETH_REPLAY_FIXTURES=/tmp/xone/fixtures',
        GO_IMAGE,
        '/bin/sh', '-c', script, 'sh',
        *GO_TEST,
    ], input=payload.getvalue()).returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--linux-container', action='store_true', help='run in the Linux amd64 Go toolchain image')
    args = parser.parse_args()

    with urlopen(SOURCE, timeout=60) as response:
        source = response.read(SOURCE_LIMIT + 1)
    if len(source) > SOURCE_LIMIT or hashlib.sha256(source).hexdigest() != SOURCE_SHA256:
        raise ValueError('pinned AvalancheGo source archive changed')

    if args.linux_container:
        return run_linux(source)

    with tempfile.TemporaryDirectory(prefix='xone-coreth-replay-') as directory:
        with tarfile.open(fileobj=io.BytesIO(source), mode='r:gz') as archive:
            archive.extractall(directory, filter='data')
        checkout = Path(directory) / f'avalanchego-{REVISION}'
        shutil.copy2(TEST, checkout / 'vms/saevm/cchain/xone_historical_replay_test.go')
        env = {
            **os.environ,
            'GOTOOLCHAIN': 'go1.26.10',
            'XONE_CORETH_REPLAY_FIXTURES': str(FIXTURES),
        }
        return subprocess.call(GO_TEST, cwd=checkout, env=env)


if __name__ == '__main__':
    sys.exit(main())
