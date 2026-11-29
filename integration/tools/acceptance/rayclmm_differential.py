#!/usr/bin/env python3
"""Run the common CLMM checks and write evidence for each requested corpus."""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path


RUNNER = Path(__file__).resolve()
ROOT = RUNNER.parents[3]
OUT = ROOT / 'integration/artifacts/local'
PROFILES = {
    'rayclmm': 'raydium-clmm-static-input-classic-spl-finalized-base-bitmap',
    'rayclmm-token-fee': 'raydium-clmm-token-fee-classic-spl-finalized-base-bitmap',
    'rayclmm-bitmap': 'raydium-clmm-static-bitmap-extension-classic-spl-finalized',
    'rayclmm-seed': 'raydium-clmm-customizable-v2-nonzero-seed-classic-spl-finalized',
    'rayclmm-dynamic': 'raydium-clmm-dynamic-classic-spl-finalized',
}


def corpus_report(scope):
    path = Path('integration/test/contracts') / f'{scope}-quotes.json'
    raw = (ROOT / path).read_bytes()
    golden = json.loads(raw)
    digest = hashlib.sha256(raw).hexdigest()
    native = scope in ('rayclmm-seed', 'rayclmm-dynamic')
    generation_name = 'native-source' if native else 'golden-generation'
    generation = json.loads((OUT / f'{scope}-{generation_name}.json').read_text())
    expected_digest = generation['outputs'][path.as_posix()] if native else generation['golden_sha256']
    counts = generation['counts']
    if digest != expected_digest or len(golden['cases']) != counts['cases']:
        raise ValueError(f'{scope}: reference fixture/report drift')
    tool = RUNNER.with_name(scope.replace('-', '_') + '_differential.py')
    report = {
        'scope': PROFILES[scope],
        'production_ready': False,
        'case_count': counts['cases'],
        'golden_sha256': digest,
        'reference': golden['reference'],
        'sequence_count': counts['sequences'],
        'sequence_steps': counts['sequence_steps'],
        'tool_sha256': hashlib.sha256(tool.read_bytes()).hexdigest(),
        'runner_sha256': hashlib.sha256(RUNNER.read_bytes()).hexdigest(),
    }
    if scope == 'rayclmm':
        report['tick_vectors'] = generation['tick_vectors']
    else:
        report['fee_modes'] = [1, 2] if scope == 'rayclmm-token-fee' else [0, 1, 2]
        if scope == 'rayclmm-dynamic':
            report['time_invariance_probes'] = len(golden['time_invariance_probes'])
            report['admission_probes'] = len(golden['admission_probes'])
        else:
            report['independent_base_vectors'] = len(golden['independent_vectors'])
    return report


def run_differential(scopes):
    reports = {scope: corpus_report(scope) for scope in scopes}
    cargo_bin = Path.home() / '.cargo/bin'
    cargo_test = [str(cargo_bin / 'cargo'), '+1.90.0', 'test', '--locked']
    env = dict(os.environ, PATH=str(cargo_bin) + os.pathsep + os.environ['PATH'])
    commands = {
        'chain-parser-go': [
            'go', 'test', './internal/domain', './internal/config',
            './internal/chain/evm', './internal/journal', './internal/reducer',
        ],
        'dex-router': [
            *cargo_test, '-p', 'xone-domain', '-p', 'xone-config',
            '-p', 'xone-protocol-math', '-p', 'xone-routing', '-p', 'xone-optimizer',
            '-p', 'xone-execution-plan', '-p', 'xone-kafka-transport',
        ],
        'chain-parser-rust': [
            *cargo_test, '-p', 'xone-domain', '-p', 'xone-config',
            '-p', 'xone-kafka-transport', '-p', 'xone-solana-ingest',
        ],
    }
    with tempfile.TemporaryDirectory(prefix='rayclmm-differential-', dir=OUT) as temporary:
        directory = Path(temporary)
        results = []
        for project, command in commands.items():
            log = directory / project
            started = time.monotonic()
            with log.open('w') as stream:
                process = subprocess.run(
                    command, cwd=ROOT / project, env=env, stdout=stream, stderr=subprocess.STDOUT,
                )
            results.append({
                'project': project,
                'exit_code': process.returncode,
                'elapsed_ms': round((time.monotonic() - started) * 1000),
            })
            if process.returncode:
                with log.open('rb') as stream:
                    stream.seek(max(0, log.stat().st_size - 3900))
                    print(stream.read().decode(errors='replace'))
                break
        passed = len(results) == len(commands) and all(row['exit_code'] == 0 for row in results)
        measured = int(time.time() * 1000)
        for scope, report in reports.items():
            entries = []
            for row in results:
                project = row['project']
                name = f'{scope}-differential-{project}.log'
                shutil.copyfile(directory / project, directory / name)
                (directory / name).replace(OUT / name)
                entries.append(dict(row, log=name))
            report.update(commands=entries, passed=passed, measured_at_unix_ms=measured)
            name = f'{scope}-differential.json'
            contents = json.dumps(report, indent=2)
            (directory / name).write_text(contents + '\n')
            (directory / name).replace(OUT / name)
            print(contents)
    return 0 if passed else 1


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--all', action='store_true', help='verify all five CLMM corpora in one run')
    args = parser.parse_args()
    raise SystemExit(run_differential(PROFILES if args.all else ('rayclmm',)))
