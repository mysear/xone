#!/usr/bin/env python3
"""Recompile the four factory deployments retained in the public recapture."""

import argparse
import json
from pathlib import Path
from shutil import copyfileobj
import subprocess
from tempfile import TemporaryDirectory

from r01_native_catalog_fixtures import open_archive, read_member
from r01_public_catalog import CatalogError, load_json, preflight_exact_source, replay_exact_sources, require, sha256


CATALOG = Path('integration/test/source/deployment-catalog')
STAGE = 'recapture-2026-11-28.JK5g7GVQ'
EXACT_CASES = {
    'base-aerodrome-v2': ('base-aerodrome-v2-exact-source-63280446.tar.gz',
                         'af6521be684b7705341ebde54ac1d12087d38512f3c14bfc753d30d00b3c38b8'),
    'base-aerodrome-slipstream': ('base-slipstream-exact-source-63280446.tar.gz',
                                 'b5200de8cb062fb13e27b2e217aca61d723e186240e3144250683fca04f4007b'),
    'optimism-velodrome-v2': ('optimism-velodrome-v2-exact-source-160123776.tar.gz',
                             '40236c6eaa898f0444e19e214d2ad1fac9a09161d1de4fc523ee7bcc57a6d389'),
    'bsc-pancake-v2': ('bsc-pancake-v2-exact-source-136183024.tar.gz',
                       '4cbdc30a1e26065d6182d10a361421272fbf96f5d245d793da15c9a4a15418a4'),
}


def fixture_path(deployment_id):
    return CATALOG / 'metadata-exact' / deployment_id


def stage_fixtures(root):
    (root / 'integration/artifacts/local').mkdir(parents=True)
    for deployment_id, (archive_name, digest) in EXACT_CASES.items():
        prefix = fixture_path(deployment_id)
        (root / prefix).mkdir(parents=True)
        with open_archive(archive_name, digest) as archive:
            for member in archive:
                path = Path(member.name)
                require(path.parent == prefix and path.name != '..' and
                        member.isfile() and member.size <= 32 << 20,
                        f'EXACT_RECAPTURE_ARCHIVE_MEMBER:{path}')
                with archive.extractfile(member) as source, (root / path).open('xb') as target:
                    copyfileobj(source, target)


def load_deployment(root, deployment_id):
    directory = fixture_path(deployment_id)
    row = load_json(root / directory / 'deployment.json')

    def ref(name):
        path = directory / name
        return {'path': path.as_posix(), 'sha256': sha256((root / path).read_bytes())}

    row['exact_source_compilation'] = {
        'entry_id': deployment_id,
        'input_manifest': ref('manifest.json'),
        'report': ref('report.json'),
    }
    return row


def verify_recapture(root):
    with open_archive('eight-chain-deployments-2026-11-28.tar.gz',
                      'd7dfea4ce9388f7be14c7555501b72577486f31a525a17e45ea03eec1e419b23') as archive:
        catalog = read_member(archive, (CATALOG / STAGE / 'catalog.json').as_posix())
    retained = [row for row in catalog['deployments'] if row['id'] in EXACT_CASES]
    captured = {row['id']: row for row in retained}
    require(len(retained) == len(EXACT_CASES) and set(captured) == set(EXACT_CASES),
            'EXACT_RECAPTURE_DEPLOYMENT_SCOPE')

    entries, results = [], []
    for deployment_id in EXACT_CASES:
        row = load_deployment(root, deployment_id)
        original = captured[deployment_id]
        require(row['id'] == original['id'] and row['address'] == original['address'] and
                row['anchor'] == {key: original['anchor'][key] for key in ('height', 'hash')} and
                row['runtime']['sha256'] == original['runtime']['sha256'] and
                row['runtime']['observation']['sha256'] == original['runtime']['observation']['sha256'],
                f'EXACT_RECAPTURE_DEPLOYMENT_BINDING:{deployment_id}')
        entry, report = preflight_exact_source(root, row)
        entries.append(entry)
        results.append((row, original['chain'], report))

    replayed = replay_exact_sources(root, entries)
    require(set(replayed) == set(EXACT_CASES), 'EXACT_RECAPTURE_REPLAY_SCOPE')
    for row, _, report in results:
        require(replayed[row['id']] == report, f'EXACT_RECAPTURE_REPLAY_DIFFERENCE:{row["id"]}')
    return {
        'schema_version': 1,
        'scope': 'fixed-public-rpc-factory-runtime-and-exact-source-replay',
        'entries': [{**report, 'chain': chain, 'address': row['address'], 'anchor': row['anchor']}
                    for row, chain, report in results],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path)
    args = parser.parse_args()
    try:
        with TemporaryDirectory(prefix='xone-r01-exact-recapture-') as directory:
            root = Path(directory)
            stage_fixtures(root)
            report = verify_recapture(root)
        output = json.dumps(report, indent=2) + '\n'
        if args.out:
            with args.out.open('x') as file:
                file.write(output)
        else:
            print(output, end='')
    except (CatalogError, OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f'{error}\n')


if __name__ == '__main__':
    main()
