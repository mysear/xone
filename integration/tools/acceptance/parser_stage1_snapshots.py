"""Verify portable owner checkpoints with the candidate Router and retained journal evidence."""

from hashlib import sha256
from pathlib import Path
import subprocess

from parser_build_manifest import verify_build_artifact
from parser_field_evidence import digest, fields, matches, nonempty, require, uint
from parser_field_operational import identifier
from parser_field_router import checked_gaps, checked_history_gap_archive, snapshot_key
from parser_field_sampler import pinned_json
from parser_field_writer import CHECKPOINT_FIELDS


SCOPE = 'PARSER_STAGE1_ROUTER_CHECKPOINTS'
ROUTER_SCOPE = 'ROUTER_OFFLINE_CHECKPOINT_REPLAY'
MAX_APPROVAL_BYTES = 5 << 20
MAX_MANIFEST_BYTES = 64 << 10
MAX_PAYLOAD_BYTES = 64 << 20
MAX_REPORT_BYTES = 16 << 20
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'targets_sha256', 'snapshots'}
ENTRY_FIELDS = {'chain_key', 'checkpoint_manifest', 'checkpoint_payload', 'journal_observation', 'journal_unit',
                'expected_pools', 'field_case'}
RESULT_FIELDS = {'version', 'scope', 'manifest_sha256', 'payload_sha256', 'journal_unit_sha256', 'journal_unit_kind',
                 'reference', 'cursor', 'history_gaps', 'pools', 'quote_view_id', 'graph_version'}
SERVING_KINDS = {'ONLINE_BASELINE_COMMIT', 'BLOCK_COMMIT', 'REORG_COMMIT'}


def approved_blob(root, pin):
    require(fields(pin, {'path', 'sha256'}) and nonempty(pin['path']) and '\x00' not in pin['path']
            and digest(pin['sha256']), 'STAGE1_CHECKPOINT_INPUT')
    return root / pin['path'], pin['sha256']


def copy_checkpoint(path, expected, output, limit):
    require(path.is_file() and not path.is_symlink(), 'STAGE1_CHECKPOINT_FILE')
    with path.open('rb') as source:
        raw = source.read(limit + 1)
    require(0 < len(raw) <= limit and sha256(raw).hexdigest() == expected, 'STAGE1_CHECKPOINT_BYTES')
    with output.open('xb') as target:
        output.chmod(0o600)
        target.write(raw)


def pool_identity(rows):
    require(isinstance(rows, list) and rows
            and all(fields(row, {'pool_id', 'protocol', 'adapter_version'})
                    and all(nonempty(value) for value in row.values()) for row in rows),
            'STAGE1_CHECKPOINT_POOL_IDENTITIES')
    identities = {row['pool_id']: (row['protocol'], row['adapter_version']) for row in rows}
    require(len(identities) == len(rows), 'STAGE1_CHECKPOINT_DUPLICATE_POOL')
    return identities


def verify_checkpoint(anchor, report, chain, expected_owner, pins, expected_pools):
    result_fields = RESULT_FIELDS
    if isinstance(report, dict) and 'history_gap_archive' in report:
        result_fields = result_fields | {'history_gap_archive'}
    require(fields(anchor, CHECKPOINT_FIELDS) and uint(anchor['version'], 2, 2)
            and anchor['scope'] == 'PARSER_COMMITTED_CHECKPOINT'
            and matches(r'[0-9a-f]{32}', anchor['topic_id']) and anchor['topic_id'] != '0' * 32
            and all(digest(anchor[key]) for key in ('holder_sha256', 'topic_sha256', 'unit_sha256'))
            and uint(anchor['partition'], 0, 0) and uint(anchor['begin_offset'])
            and uint(anchor['next_offset'], anchor['begin_offset'] + 3, (1 << 63) - 1)
            and anchor['unit_kind'] in SERVING_KINDS and anchor['unit_sha256'] == pins['journal_unit']
            and fields(report, result_fields) and uint(report['version'], 1, 1) and report['scope'] == ROUTER_SCOPE
            and report['manifest_sha256'] == pins['checkpoint_manifest']
            and report['payload_sha256'] == pins['checkpoint_payload']
            and report['journal_unit_sha256'] == anchor['unit_sha256']
            and report['journal_unit_kind'] == anchor['unit_kind']
            and digest(report['quote_view_id']) and uint(report['graph_version'], 1), 'STAGE1_CHECKPOINT_OBSERVATION')
    times = anchor['observation_unix_ms']
    require(isinstance(times, list) and len(times) == 2 and uint(times[0], 1) and uint(times[1], times[0]),
            'STAGE1_CHECKPOINT_OBSERVATION_TIME')
    reference, cursor = report['reference'], report['cursor']
    require(isinstance(reference, dict) and isinstance(reference.get('block'), dict)
            and reference['block'].get('chain_key') == chain and reference.get('owner_service') == expected_owner
            and snapshot_key(reference) == snapshot_key(anchor['reference'])
            and fields(cursor, {'topic', 'partition', 'offset'}) and nonempty(cursor['topic'])
            and uint(cursor['partition'], anchor['partition'], anchor['partition'])
            and uint(cursor['offset'], anchor['next_offset'], anchor['next_offset'])
            and sha256(cursor['topic'].encode()).hexdigest() == anchor['topic_sha256'],
            'STAGE1_CHECKPOINT_REFERENCE_OR_CURSOR')
    checked_gaps(report['history_gaps'])
    checked_history_gap_archive(report, chain)
    require(pool_identity(report['pools']) == expected_pools, 'STAGE1_CHECKPOINT_APPROVED_SCOPE')


def same_field_checkpoint(field_case, handoffs, anchor, report):
    handoff = handoffs.get(field_case['name'])
    if handoff is None:
        return False
    continued = handoff['checkpoints']['continued']
    return (handoff['approval_sha256'] == field_case['router_approval_sha256']
            and handoff['kafka_topic_id'] == anchor['topic_id'] and handoff['kafka_topic_sha256'] == anchor['topic_sha256']
            and continued['next_offset'] == anchor['next_offset'] and continued['unit_sha256'] == anchor['unit_sha256']
            and continued['unit_kind'] == anchor['unit_kind']
            and snapshot_key(continued['reference']) == snapshot_key(report['reference'])
            and continued['history_gaps'] == report['history_gaps']
            and continued.get('history_gap_archive') == report.get('history_gap_archive'))


def covered_rows(chain, report, pools, anchored_in_field, evidence, replay, windows, profiles):
    outcomes = {row['run']: row for row in windows if row.get('chain_key') == chain}
    evm_witnesses = {row['planned_protocol']: row['witnessed_pools'] for row in evidence['evm_states']
                     if row['chain_key'] == chain}
    qualified = replay['qualifying_runs']
    covered = set()
    for row in qualified['evm'] + qualified['solana']:
        if row['chain_key'] != chain:
            continue
        planned = row['planned_protocol']
        for verified in row['qualifying_runs']:
            run = verified['run']
            ref = verified['reference'] if planned in evm_witnesses else verified['snapshot_refs'][-1]
            if not anchored_in_field and snapshot_key(ref) != snapshot_key(report['reference']):
                continue
            observed = outcomes[run]['pools']
            if planned in evm_witnesses:
                witnessed = {pool['pool_id'] for pool in evm_witnesses[planned] if pool['run'] == run
                             and pool['same_case_pool_and_block'] and not pool['missing_fields']
                             and pool['owner_endpoint_hosts_checked'] and pool['restart_replayed']}
                observed = [pool for pool in observed if pool['pool_id'] in witnessed]
            if any(pool['protocol'] in profiles[planned] and pool['pool_id'] in pools
                   and pools[pool['pool_id']][0] == pool['protocol'] for pool in observed):
                covered.add(planned)
    return sorted(covered)


def verify_snapshot(root, entry, directory, router, target, evidence, replay, field, windows, profiles, timeout):
    expected_pools = pool_identity(entry['expected_pools'])
    field_case = entry['field_case']
    require(field_case is None or (fields(field_case, {'name', 'router_approval_sha256'})
            and identifier(field_case['name']) and digest(field_case['router_approval_sha256'])),
            'STAGE1_CHECKPOINT_FIELD_CASE')
    manifest, payload, journal, unit = (
        approved_blob(root, entry[key])
        for key in ('checkpoint_manifest', 'checkpoint_payload', 'journal_observation', 'journal_unit')
    )
    chain = entry['chain_key']
    anchor = pinned_json(journal[0], journal[1], MAX_MANIFEST_BYTES)
    directory.mkdir(mode=0o700)
    local_manifest, local_payload = directory / 'manifest.json', directory / 'bootstrap.pb'
    copy_checkpoint(*manifest, local_manifest, MAX_MANIFEST_BYTES)
    copy_checkpoint(*payload, local_payload, MAX_PAYLOAD_BYTES)
    require(unit[0].is_file() and not unit[0].is_symlink(), 'STAGE1_CHECKPOINT_UNIT_FILE')
    report_file = directory / 'router-load.json'
    with report_file.open('xb') as output:
        report_file.chmod(0o600)
        process = subprocess.run(
            [router, '--verify-routing-checkpoint', '--checkpoint-manifest', local_manifest,
             '--checkpoint-manifest-sha256', manifest[1], '--checkpoint-payload', local_payload,
             '--checkpoint-payload-sha256', payload[1], '--checkpoint-journal-unit', unit[0],
             '--checkpoint-journal-unit-sha256', unit[1]],
            stdout=output, stderr=subprocess.DEVNULL, timeout=timeout, check=False)
    require(process.returncode == 0, 'STAGE1_CHECKPOINT_ROUTER_LOAD')
    from launch_parser_windows import read_object

    report, report_sha256 = read_object(report_file, MAX_REPORT_BYTES)
    verify_checkpoint(anchor, report, chain, target['owner'],
                      dict(checkpoint_manifest=manifest[1], checkpoint_payload=payload[1], journal_unit=unit[1]),
                      expected_pools)
    witnessed = field_case is not None and same_field_checkpoint(field_case, field['router_handoffs'], anchor, report)
    protocols = covered_rows(chain, report, expected_pools, witnessed, evidence, replay, windows, profiles)
    if field_case is not None and not witnessed:
        protocols = []
    reason = ('FIELD_CHECKPOINT_NOT_WITNESSED' if field_case is not None and not witnessed
              else 'NO_QUALIFIED_PARSER_WINDOW' if not protocols else None)
    result = dict(verdict='PASS' if protocols else 'INCONCLUSIVE', reason=reason, chain_key=chain,
                covered_protocols=protocols, field_case=field_case['name'] if witnessed else None,
                checkpoint_manifest_sha256=manifest[1], checkpoint_payload_sha256=payload[1],
                journal_observation_sha256=journal[1], journal_unit_sha256=unit[1],
                kafka_topic_id=anchor['topic_id'], reference=report['reference'], cursor=report['cursor'],
                history_gaps=report['history_gaps'], router_report_sha256=report_sha256,
                files={path.name: f'{directory.parent.name}/{directory.name}/{path.name}'
                       for path in (local_manifest, local_payload, report_file)})
    if 'history_gap_archive' in report:
        result['history_gap_archive'] = report['history_gap_archive']
    return result


def verify_stage1_snapshots(approval_path, approval_sha256, *, manifest, manifest_sha256, targets, targets_sha256,
                            router, output, evidence, replay, field, windows, profiles, timeout):
    planned = {(chain, protocol) for chain, target in targets.items() for protocol in target['planned_protocols']}
    checked = {}
    if approval_path is not None:
        approval = pinned_json(approval_path, approval_sha256, MAX_APPROVAL_BYTES)
        require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
                and approval['manifest_sha256'] == manifest_sha256 and approval['targets_sha256'] == targets_sha256
                and isinstance(approval['snapshots'], dict) and 1 <= len(approval['snapshots']) <= 64
                and all(identifier(name) and fields(row, ENTRY_FIELDS) and row['chain_key'] in targets
                        for name, row in approval['snapshots'].items()), 'STAGE1_CHECKPOINT_APPROVAL')
        verify_build_artifact(manifest, 'dex-router', router)
        output.mkdir(mode=0o700)
        for name, entry in sorted(approval['snapshots'].items()):
            try:
                checked[name] = verify_snapshot(approval_path.parent, entry, output / name, router,
                                                targets[entry['chain_key']], evidence, replay, field, windows,
                                                profiles, timeout)
            except (OSError, ValueError, TypeError, KeyError, RecursionError, subprocess.TimeoutExpired) as error:
                reason = str(error)
                checked[name] = dict(verdict='INVALID_ARTIFACT',
                                     reason=reason if reason.startswith('STAGE1_CHECKPOINT_') else 'STAGE1_CHECKPOINT_REJECTED')
        verify_build_artifact(manifest, 'dex-router', router)
    coverage = {(row['chain_key'], protocol) for row in checked.values() if row['verdict'] == 'PASS'
                for protocol in row['covered_protocols']}
    missing = [dict(chain_key=chain, planned_protocol=protocol) for chain, protocol in sorted(planned - coverage)]
    if approval_path is None:
        verdict = 'NOT_EVALUATED'
    elif any(row['verdict'] == 'INVALID_ARTIFACT' for row in checked.values()):
        verdict = 'INVALID_ARTIFACT'
    elif not missing:
        verdict = 'PASS'
    else:
        verdict = 'INCONCLUSIVE'
    return dict(version=1, scope=SCOPE, verdict=verdict, approval_sha256=approval_sha256, snapshots=checked,
                verified_combinations=len(coverage), missing_combinations=missing)
