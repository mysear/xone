#!/usr/bin/env python3
"""Run the Yellowstone or writer recovery scenarios on isolated local PG/Kafka pairs."""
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
WRITER = 'service::startup_isolation::tests::writer_recovery::'
EXPIRED = WRITER + 'finalized_rpc_cold_fully_expired_journal_recovers_exact_floor'
LEDGER = WRITER + 'finalized_rpc_committed_history_gap_pages_survive_restart'
CAPACITY = WRITER + 'oversized_baseline_leaves_authority_and_prepared_state_unchanged'
TAKEOVER = WRITER + 'finalized_rpc_takeover_rejects_stale_and_conflicting_source_at_the_kafka_tip'
FINAL_GATE = WRITER + 'final_gate_lease_loss_prevents_visible_kafka_commit'
WRITER_TOPICS = {
    FINAL_GATE: ['test.rust-final-gate-fence'],
    LEDGER: ['test.rust-committed-history-gaps'],
    EXPIRED: ['test.rust-expired-committed-floor'],
    CAPACITY: ['test.rust-baseline-payload-capacity'],
    TAKEOVER: ['test.rust-finalized-rpc-takeover', 'test.rust-replacement-cold'],
    WRITER + 'solana_old_generation_revocation_projects_and_recovers': ['test.rust-old-generation-revocation'],
    WRITER + 'rust_post_open_store_failure_releases_lease_and_keeps_peer_ready':
        ['test.rust-startup-post-open-a', 'test.rust-startup-post-open-b'],
    WRITER + 'slow_peer_and_cancelled_tick_preserve_authority_and_kafka_commit':
        ['test.rust-chain-actor-a', 'test.rust-chain-actor-b'],
}


def sha(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def gap(start, reason='FINALIZED_RPC_HISTORY_GAP'):
    return {'from': start, 'to': start + 1, 'reason': reason}


def check_ledger(row):
    flags = ('prepared_only_excluded', 'same_disk_reopen_verified', 'partial_archive_hidden',
             'altered_page_rejected', 'cold_owner_recovered_exact_pin', 'next_gap_extends_restored_pin',
             'incomplete_seal_kept_inline_gaps', 'unavailable_archive_kept_owner_ready',
             'unavailable_archive_pending_survived_reopen', 'pending_archival_inputs_replayed_once',
             'online_archive_restored_without_revocation', 'online_page_retry_verified')
    require(row.get('scope') == 'LOCAL_CONTROLLED_COMMITTED_SOLANA_HISTORY_GAP_LEDGER'
            and all(row.get(key) is True for key in flags), 'Incomplete history recovery')
    page = row['latest_page']
    records = page['records']
    require(len(records) == 3 and page['pending'] is False and page['next_after'] is None,
            'Missing committed history prefix')
    for index, record in enumerate(records, 1):
        require(record['ordinal'] == index and record['gap'] == gap(101 + 3 * index)
                and record['cursor']['topic'] == WRITER_TOPICS[LEDGER][0]
                and record['reference']['block']['number_or_slot'] == 103 + 3 * index,
                'Wrong committed history record')
    pins = [row['older_pin'], page['pin'], row['extended_pin'], row['repaired_archive_tail'],
            row['continued_archive_tail']]
    require([p['ordinal'] for p in pins] == [2, 3, 5, 6, 7]
            and all(re.fullmatch('[0-9a-f]{64}', p['sha256']) for p in pins)
            and pins[0]['sha256'] == records[1]['sha256'] and pins[1]['sha256'] == records[2]['sha256']
            and row['sealed_archive'] == dict(through=3, sha256=pins[1]['sha256']),
            'Wrong history archive pins')
    # The pending owner is closed before the online repair. The new owner
    # reopens the same block but advances the writer epoch and journal.
    refs = [row[k] for k in ('sealed_reference', 'cold_continued_reference', 'pending_recovery_reference',
                             'online_repair_reference', 'continued_after_online_repair')]
    pending, current, published = refs[-3:]
    require([r['block']['number_or_slot'] for r in refs] == [115, 118, 121, 121, 124]
            and all(a['journal_seq'] < b['journal_seq'] for a, b in zip(refs, refs[1:]))
            and pending['block'] == current['block']
            and pending['writer_epoch'] < current['writer_epoch'] == published['writer_epoch']
            and published['journal_seq'] == current['journal_seq'] + 1
            and row['sealed_inline_gaps'] == [gap(113)]
            and row['cold_continued_inline_gaps'] == [gap(113), gap(116)],
            'Wrong history recovery sequence')
    return dict(topic_id=row['topic_id'], archive_ordinals=[p['ordinal'] for p in pins])


def check_writer(test, text):
    # Rust also emits structured service logs. Only the test prints these top-level keys.
    rows = [json.loads(line) for line in text.splitlines()
            if line.startswith('{') and ('"scope":' in line or '"expired_through":' in line)]
    rows = [row for row in rows if 'scope' in row or 'expired_through' in row]
    require(len(rows) == 1, 'Expected one writer receipt')
    row = rows[0]
    if test == FINAL_GATE:
        fields = ('before_seq', 'reopened_seq', 'continued_seq')
        require(row.get('scope') == 'LOCAL_CONTROLLED_FINAL_GATE_LEASE_LOSS'
                and row.get('topic') == WRITER_TOPICS[FINAL_GATE][0]
                and all(type(row.get(k)) is int and 0 < row[k] < 2**64 for k in fields)
                and row['before_seq'] == row['reopened_seq'] < row['continued_seq'],
                'Wrong final gate recovery')
        return {key: row[key] for key in fields}
    if test in (EXPIRED, LEDGER):
        require(re.fullmatch('[0-9a-f]{32}', row['topic_id']) and row['topic_id'] != '0' * 32,
                'Missing physical topic')
    if test == LEDGER:
        return check_ledger(row)
    if test == EXPIRED:
        previous, resumed = row['previous'], row['resumed']
        require(row['expired_through'] > 0 and previous['block']['number_or_slot'] == 106
                and resumed['block']['number_or_slot'] == 109
                and resumed['journal_seq'] == previous['journal_seq'] + 1
                and resumed['writer_epoch'] > previous['writer_epoch']
                and row['history_gaps'] == [gap(104), gap(107, 'HEAD_FIRST_HISTORY_DECOUPLED')],
                'Wrong expired journal recovery')
        return dict(topic_id=row['topic_id'], expired_through=row['expired_through'],
                    resumed_seq=resumed['journal_seq'])
    if test == TAKEOVER:
        require(row.get('scope') == 'LOCAL_CONTROLLED_FINALIZED_RPC_HISTORY_TAKEOVER'
                and row['refreshed_slot'] == 109 and row['reopened_slot'] == 112
                and row['refreshed_gaps'] == [gap(104), gap(107)]
                and row['reopened_gaps'] == [gap(104), gap(107), gap(110, 'HEAD_FIRST_HISTORY_DECOUPLED')],
                'Wrong takeover gaps')
        return dict(refreshed_slot=row['refreshed_slot'], reopened_slot=row['reopened_slot'])
    require(row.get('scope') == 'LOCAL_CONTROLLED_BASELINE_PAYLOAD_CAPACITY'
            and row['max_bytes'] > 0 and row['next_seq'] == row['unchanged_seq'] + 1
            and row['next_generation'] == row['unchanged_generation'] + 1, 'Wrong capacity recovery')
    return {key: row[key] for key in ('max_bytes', 'next_seq', 'next_generation')}


def check_log(test, text):
    passed = re.findall(r'^test ([\w:]+) \.\.\. ok$', text, re.MULTILINE)
    summaries = [line for line in text.splitlines() if line.startswith('test result:')]
    require(passed == [test] and len(summaries) == 1 and
            summaries[0].startswith('test result: ok. 1 passed; 0 failed; 0 ignored;'),
            'Expected exactly one successful authority test')
    if test in (EXPIRED, LEDGER, TAKEOVER, CAPACITY, FINAL_GATE):
        return check_writer(test, text)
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
    writer = 'writer_binary' in binaries
    topics = WRITER_TOPICS[test] if writer else [TOPICS[test]]
    row = dict(test=test, topics=topics, passed=False)
    if not writer:
        row['topic'] = topics[0]
    try:
        with Infrastructure(topics=topics) as infra:
            env = os.environ.copy()
            for key in ('XONE_AUTHORITY_TEST_PG_CONTAINER', 'XONE_FAILOVER_EVIDENCE_OUTPUT',
                        'XONE_GO_SOURCE_EVIDENCE', 'XONE_SOURCE_EVIDENCE_RUST'):
                env.pop(key, None)
            env.update(XONE_AUTHORITY_TEST_DSN_FILE=str(infra.dsnfile),
                       XONE_AUTHORITY_TEST_BROKER=infra.broker)
            if not writer:
                env.update(XONE_GO_SOURCE_EVIDENCE=str(binaries['go_evidence']),
                           XONE_SOURCE_EVIDENCE_RUST=str(binaries['rust_evidence']))
            if infra.pg_container:
                env['XONE_AUTHORITY_TEST_PG_CONTAINER'] = infra.pg_container
            if test == FAILOVER:
                evidence = directory / 'evidence'
                evidence.mkdir()
                env['XONE_FAILOVER_EVIDENCE_OUTPUT'] = str(evidence)
            with log.open('wb') as stream:
                binary = binaries['writer_binary' if writer else 'binary']
                result = subprocess.run([binary, '--exact', test, '--include-ignored',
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
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--binary', type=Path)
    mode.add_argument('--writer-binary', type=Path)
    parser.add_argument('--go-evidence', type=Path)
    parser.add_argument('--rust-evidence', type=Path)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--jobs', type=int, choices=(1, 2, 3), default=1)
    args = parser.parse_args()
    if args.writer_binary:
        if args.go_evidence or args.rust_evidence:
            parser.error('writer mode does not use evidence binaries')
        binaries = dict(writer_binary=args.writer_binary.resolve(strict=True))
        tests = WRITER_TOPICS
        scope = 'LOCAL_CONTROLLED_SOLANA_WRITER_RECOVERY_ISOLATED_POSTGRES_KAFKA'
    else:
        if not args.go_evidence or not args.rust_evidence:
            parser.error('--binary requires --go-evidence and --rust-evidence')
        binaries = {key: getattr(args, key).resolve(strict=True) for key in ('binary', 'go_evidence', 'rust_evidence')}
        tests = TOPICS
        scope = 'LOCAL_CONTROLLED_YELLOWSTONE_ISOLATED_POSTGRES_KAFKA'
    output = args.output.resolve()
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    pins = {key: sha(path) for key, path in binaries.items()}
    report = dict(scope=scope,
                  production_ready=False, mainnet_verified=False, independent_fault_domains=False,
                  passed=False, binary_sha256=pins, runner_sha256=sha(Path(__file__)))
    write_result(output / 'report.json', report)
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        rows = list(pool.map(lambda test: scenario(test, binaries, output), tests))
    unchanged = all(sha(path) == pins[key] for key, path in binaries.items())
    report.update(scenarios=rows, binaries_unchanged=unchanged,
                  passed=unchanged and all(row['passed'] for row in rows))
    write_result(output / 'report.json', report)
    print(json.dumps({row['test']: row['passed'] for row in rows}))
    require(report['passed'], 'Authority matrix failed, inspect the local report and process logs')


if __name__ == '__main__':
    main()
