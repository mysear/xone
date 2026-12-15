#!/usr/bin/env python3
"""Run the Go journal suites against one isolated PostgreSQL and Kafka fixture."""
import argparse
import json
from pathlib import Path
import subprocess
import time

from infrastructure import Infrastructure, ROOT


SERVICE_TESTS = (
    'TestChainActorsKeepHealthyKafkaWriterAndLeaseWhilePeerRPCBlocked',
    'TestParserGETsFenceAnUnexpiredOwnerWhenPostgresAssignmentChanges',
    'TestStartupSessionFailureReleasesAcquiredLease',
    'TestWriterRechecksScopeBeforeKafkaCommit',
)


def service_results(stdout):
    # Go exits with status zero for skipped tests and empty selections.
    results = dict.fromkeys(SERVICE_TESTS, 'missing')
    for line in stdout.splitlines():
        event = json.loads(line)
        name = event.get('Test')
        if (event.get('Package') == 'xone/chain-parser-go/internal/service'
                and name in results and event['Action'] in ('pass', 'skip', 'fail')):
            results[name] = event['Action']
    return results


def run_suites(infra, out):
    pg = ['--control-test-dsn-file', str(infra.dsnfile)]
    kafka = ['--kafka-test-broker', infra.broker]
    suites = [
        ('control', pg),
        ('journal', kafka),
        ('reducer', ['--reducer-kafka-broker', infra.broker]),
        ('service', pg + kafka),
    ]
    report = {'profile': 'real-local-postgres-kafka', 'production_ready': False, 'commands': []}
    for index, (package, flags) in enumerate(suites):
        cmd = ['go', 'test', '-tags=integration', './internal/' + package, '-count=1']
        if package == 'service':
            cmd.extend(['-json', '-run', '^(' + '|'.join(SERVICE_TESTS) + ')$'])
        else:
            cmd.append('-v')
        print(f'Running dedicated integration test {index + 1} ({package})', flush=True)
        started = time.monotonic()
        process = subprocess.run([*cmd, '-args', *flags], cwd=ROOT / 'chain-parser-go',
                                 capture_output=True, text=True, timeout=90)
        log = out / f'journal-integration-{index}.log'
        log.write_text(process.stdout + process.stderr)
        result = dict(index=index, package=package, exit_code=process.returncode,
                      elapsed_ms=round((time.monotonic() - started) * 1000), log=log.name,
                      passed=process.returncode == 0)
        if package == 'service':
            result['tests'] = service_results(process.stdout)
            result['passed'] &= all(status == 'pass' for status in result['tests'].values())
        report['commands'].append(result)
        print((process.stdout + process.stderr)[-4000:])
        if not result['passed']:
            break
    report['measured_at_unix_ms'] = int(time.time() * 1000)
    report['passed'] = len(report['commands']) == len(suites) and all(c['passed'] for c in report['commands'])
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, help='new directory for this run')
    args = parser.parse_args()
    out = args.out or ROOT / 'integration/artifacts/local'
    out.mkdir(parents=True, exist_ok=args.out is None)
    with Infrastructure() as infra:
        report = run_suites(infra, out)
    rendered = json.dumps(report, indent=2)
    (out / 'journal-integration.json').write_text(rendered + '\n')
    print(rendered)
    return 0 if report['passed'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
