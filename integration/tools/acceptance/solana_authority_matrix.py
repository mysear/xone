#!/usr/bin/env python3
"""Run the controlled Yellowstone authority scenarios on isolated local PG/Kafka pairs."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess

from infrastructure import Infrastructure, ROOT
from parser_stage1_solana_sources import TIP_ROLES, anchored_tip, archived_source_lineage, verify_transition
from r01_public_catalog_solana_rebuild import canonical_json_digest
from r03_authority_process import TEST as RECOVERY
from weighted_evidence import require, write_result


FAILOVER = 'actual_postgres_kafka_failover_commits_verified_stream_source'
NORMAL_TOPIC = 'canonical.solana-localnet.v1'
TOPICS = {
    FAILOVER: NORMAL_TOPIC,
    RECOVERY: NORMAL_TOPIC,
    'actual_postgres_kafka_empty_owner_rejects_finalized_bank_regression':
        'canonical.solana-localnet-floor-r67.v1',
    'actual_postgres_kafka_checks_history_budget_after_aligning_the_bank_floor':
        'canonical.solana-localnet-gap-budget-r69.v1',
    'actual_postgres_kafka_stale_bank_cannot_stage_static_price_window':
        'canonical.solana-localnet-static-floor-r68.v1',
}


def sha(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def check_log(test, text):
    passed = re.findall(r'^test (\w+) \.\.\. ok$', text, re.MULTILINE)
    summaries = [line for line in text.splitlines() if line.startswith('test result:')]
    require(passed == [test] and len(summaries) == 1 and
            summaries[0].startswith('test result: ok. 1 passed; 0 failed; 0 ignored;'),
            'Expected exactly one successful authority test')
    if test != RECOVERY:
        return {}
    cases = [json.loads(line)['recovery_case'] for line in text.splitlines()
             if line.startswith('{"recovery_case":')]
    expected = [(1, False), (24, False), (720, False), (720, True)]
    require(len(cases) == len(expected), 'Missing recovery case')
    slot = 130
    generation = 0
    for case, (hours, empty) in zip(cases, expected, strict=True):
        slot += hours * 9000
        require(case['equivalent_offline_hours'] == hours and case['empty_owner_kv'] is empty
                and case['current_slot'] == slot and case['online_generation'] > generation
                and case['source_frames_sent'] == 2 and case['resume_from_slot'] is None
                and case['wallclock_downtime_simulated'] is False, 'Invalid HEAD_FIRST recovery')
        generation = case['online_generation']
    return {'recovery_cases': [{k: case[k] for k in ('equivalent_offline_hours', 'empty_owner_kv',
                                'current_slot', 'online_generation', 'first_qualified_scope_ms')}
                               for case in cases]}


def bank_lineage(manifest_path, slot, pin, observation, bank):
    owner, ref = observation['owner_source'], observation['snapshot_ref']
    selected = bank['bank_evidence']['selected']
    raw = manifest_path.read_bytes()
    manifest = json.loads(raw)
    block = ref['block']
    identity = dict(slot=slot, bank_id=owner['bank_id'])
    require(selected['bank'] == identity and selected['block'] == block
            and block['number_or_slot'] == slot and block['chain_key'] == 'solana:localnet'
            and manifest['bank'] == dict(identity, blockhash=block['hash'])
            and manifest['version'] == 5 and manifest['chain_key'] == block['chain_key']
            and manifest['timestamp_ms'] == block['timestamp_ms']
            and all(manifest[k] == owner[k] for k in ('session_id', 'source_id', 'catalog_identity'))
            and all(selected[k] == owner[k] for k in ('session_id', 'source_id', 'wal_generation'))
            and all(selected[k] == ref[k] for k in ('scope_hash', 'adapter_set_hash'))
            and selected['cursor']['record_sha256'] == owner['wal_record_sha256']
            and selected['cursor']['sequence'] == owner['wal_cursor'],
            'Unexpected archived Bank identity')
    filename = f"{owner['session_id']}-{slot}-{owner['bank_id']}.json"
    sealed = [path for path in (manifest_path.parent.parent / 'sealed-wal').glob('*/NATIVE_MANIFESTS/*.json')
              if path.name == filename]
    require(len(sealed) == 1 and sealed[0].read_bytes() == raw and owner['manifest_bytes'] == len(raw)
            and canonical_json_digest(manifest) == owner['manifest_sha256'] == selected['manifest_sha256'],
            'Bank manifest mismatch')
    lineage = archived_source_lineage(pin, owner, selected['pools'])
    require(lineage is not None and selected['pools'], 'Missing archived source or pools')
    lineage['bank_account_boundary'] = bank['bank_account_boundary']
    return lineage


def check_failover(directory):
    def read(name):
        return json.loads((directory / name).read_bytes())

    summary = read('source-failover.json')
    require(summary['scope'] == 'LOCAL_CONTROLLED_YELLOWSTONE_FAILOVER_PG_KAFKA'
            and summary['withdrawn_http_status'] == 503, 'Missing source withdrawal')
    config = read('fixture-sources.json')
    endpoints = {s['source_id']: hashlib.sha256(s['endpoint'].encode()).hexdigest()
                 for s in (config, *config['failover_sources'])}
    require(read('finalized-rpc.json')['observations'] and endpoints == summary['source_endpoints_sha256']
            and read('catalog.json') and any((directory / 'sealed-wal').glob('*/OWNER_SEGMENT.json')),
            'Missing local archive or witness')
    projections, tips, boundaries, selections = [], [], [], []
    for role, source, start in [('primary', 'public-geyser', 100), ('backup', 'backup-geyser', 102)]:
        pair = read(f'{role}-pair.json')['observations']
        archived = read(f'{role}-archived-pair.json')
        for slot, observation, bank in zip(range(start, start + 2), pair, archived, strict=True):
            name = f'{role}-{slot}'
            receipt = read(f'{name}/kafka-tip.json')
            projection = read(f'{name}/committed-stream-source.json')
            ref = observation['snapshot_ref']
            boundary = bank['bank_account_boundary']
            require(receipt['topic_id'] == summary['topic_id']
                    and receipt['topic_sha256'] == hashlib.sha256(NORMAL_TOPIC.encode()).hexdigest(),
                    'Unexpected local Bank or topic')
            pin = dict(source_id=source, endpoint_sha256=endpoints[source])
            lineage = bank_lineage(directory / name / 'bank-manifest.json', slot, pin, observation, bank)
            tips.append(anchored_tip(receipt, projection, sha(directory / name / 'journal-unit.pb'), ref, lineage))
            projections.append(projection)
            boundaries.append(boundary)
            selections.append(bank['bank_evidence']['selected'])
    cross = read('cross-source-archived-pair.json')
    require(summary['projections'] == projections[1:]
            and [bank['bank_evidence']['selected'] for bank in cross] == selections[1:3]
            and [bank['bank_account_boundary'] for bank in cross] == boundaries[1:3]
            and boundaries[0]['bank_state'] == boundaries[1]['parent_state'],
            'Inconsistent archived source transition')
    verify_transition(dict(zip(TIP_ROLES, tips[1:], strict=True)), expected_chain='solana:localnet')
    return dict(topic_id=summary['topic_id'], unit_sha256=[tip['unit_sha256'] for tip in tips])


def scenario(test, binaries, output):
    directory = output / test
    directory.mkdir()
    log = directory / 'process.log'
    row = dict(test=test, topic=TOPICS[test], passed=False)
    try:
        with Infrastructure(topics=[TOPICS[test]]) as infra:
            env = os.environ.copy()
            for key in ('XONE_AUTHORITY_TEST_PG_CONTAINER', 'XONE_FAILOVER_EVIDENCE_OUTPUT'):
                env.pop(key, None)
            env.update(XONE_AUTHORITY_TEST_DSN_FILE=str(infra.dsnfile),
                       XONE_AUTHORITY_TEST_BROKER=infra.broker,
                       XONE_GO_SOURCE_EVIDENCE=str(binaries['go_evidence']),
                       XONE_SOURCE_EVIDENCE_RUST=str(binaries['rust_evidence']))
            if infra.pg_container:
                env['XONE_AUTHORITY_TEST_PG_CONTAINER'] = infra.pg_container
            if test == FAILOVER:
                evidence = directory / 'evidence'
                evidence.mkdir()
                env['XONE_FAILOVER_EVIDENCE_OUTPUT'] = str(evidence)
            with log.open('wb') as stream:
                result = subprocess.run([binaries['binary'], '--exact', test, '--include-ignored',
                                         '--nocapture', '--test-threads=2'],
                                        cwd=ROOT / 'chain-parser-rust/crates/solana-ingest', env=env,
                                        stdout=stream, stderr=subprocess.STDOUT, timeout=300)
            row['exit_code'] = result.returncode
            require(result.returncode == 0, 'Authority scenario failed')
            row.update(check_log(test, log.read_text()))
            if test == FAILOVER:
                row.update(check_failover(evidence))
        row['passed'] = True
    except (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError, RuntimeError) as exc:
        # Tool errors can include local DSNs and environment details.
        row['failure'] = type(exc).__name__
    row['artifacts'] = {str(p.relative_to(directory)): sha(p)
                        for p in sorted(directory.rglob('*')) if p.is_file()}
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ('--binary', '--go-evidence', '--rust-evidence', '--output'):
        parser.add_argument(flag, required=True, type=Path)
    parser.add_argument('--jobs', type=int, choices=(1, 2, 3), default=1)
    args = parser.parse_args()
    binaries = {key: getattr(args, key).resolve(strict=True) for key in ('binary', 'go_evidence', 'rust_evidence')}
    output = args.output.resolve()
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    pins = {key: sha(path) for key, path in binaries.items()}
    report = dict(scope='LOCAL_CONTROLLED_YELLOWSTONE_ISOLATED_POSTGRES_KAFKA',
                  production_ready=False, mainnet_verified=False, independent_fault_domains=False,
                  passed=False, binary_sha256=pins, runner_sha256=sha(Path(__file__)))
    write_result(output / 'report.json', report)
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        rows = list(pool.map(lambda test: scenario(test, binaries, output), TOPICS))
    unchanged = all(sha(path) == pins[key] for key, path in binaries.items())
    report.update(scenarios=rows, binaries_unchanged=unchanged,
                  passed=unchanged and all(row['passed'] for row in rows))
    write_result(output / 'report.json', report)
    print(json.dumps({row['test']: row['passed'] for row in rows}))
    require(report['passed'], 'Authority matrix failed, inspect the local report and process logs')


if __name__ == '__main__':
    main()
