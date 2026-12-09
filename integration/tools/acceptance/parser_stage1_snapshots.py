"""Verify portable owner checkpoints with the candidate Router and retained journal evidence."""

from hashlib import sha256
from pathlib import Path
import subprocess

from parser_build_manifest import verify_build_artifact
from parser_field_evidence import digest, fields, matches, nonempty, require, uint
from parser_field_operational import identifier
from parser_field_router import checked_gaps, checked_history_gap_archive, snapshot_key
from parser_field_sampler import pinned_json
from parser_field_writer import PAYLOAD_CHECKPOINT_VERSION, valid_checkpoint_shape


SCOPE = 'PARSER_STAGE1_ROUTER_CHECKPOINTS'
ROUTER_SCOPE = 'ROUTER_OFFLINE_CHECKPOINT_REPLAY'
STATE_SCOPE = 'ROUTER_OFFLINE_CHECKPOINT_POOL_STATE'
MAX_APPROVAL_BYTES = 5 << 20
MAX_MANIFEST_BYTES = 64 << 10
MAX_PAYLOAD_BYTES = 64 << 20
MAX_REPORT_BYTES = 16 << 20
MAX_POOL_STATE_BYTES = 128 << 20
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
    require(valid_checkpoint_shape(anchor, minimum_version=2)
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
    return anchor['version'] == PAYLOAD_CHECKPOINT_VERSION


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


def matches_solana_bank(verified, anchor, report):
    pair = verified['retained_kafka_pair']
    unit = pair['units'][-1]
    return (pair['topic_id'] == anchor['topic_id'] and pair['topic_sha256'] == anchor['topic_sha256']
            and snapshot_key(unit['reference']) == snapshot_key(report['reference'])
            and all(unit[key] == anchor[key] for key in ('begin_offset', 'next_offset', 'unit_sha256', 'unit_kind')))


def covered_rows(chain, report, pools, anchored_in_field, evidence, replay, windows, profiles, *, evm_state, anchor):
    outcomes = {row['run']: row for row in windows if row.get('chain_key') == chain}
    evm_witnesses = {row['planned_protocol']: row for row in evidence['evm_states'] if row['chain_key'] == chain}
    qualified = replay['qualifying_runs']
    evm = chain.startswith('evm:')
    covered = set()
    for row in qualified['evm' if evm else 'solana']:
        if row['chain_key'] != chain:
            continue
        planned = row['planned_protocol']
        if evm and planned not in evm_witnesses:
            continue
        for verified in row['qualifying_runs']:
            run = verified['run']
            ref = verified['reference'] if evm else verified['snapshot_refs'][-1]
            if not anchored_in_field and snapshot_key(ref) != snapshot_key(report['reference']):
                continue
            observed = outcomes[run]['pools']
            if evm:
                prior = evm_witnesses[planned]
                witnessed = {pool['pool_id'] for pool in prior['witnessed_pools'] if pool['run'] == run
                             and pool['same_case_pool_and_block'] and not pool['missing_fields']
                             and pool['owner_endpoint_hosts_checked'] and pool['restart_replayed']}
                observed = [pool for pool in observed if pool['pool_id'] in witnessed
                            and any(state['pool_id'] == pool['pool_id'] and state['protocol'] == pool['protocol']
                                    and (state['protocol'], state['adapter_version']) == pools.get(state['pool_id'])
                                    and set(prior['required_fields']) <= set(state['fields']) for state in evm_state)]
            elif not matches_solana_bank(verified, anchor, report):
                continue
            if any(pool['protocol'] in profiles[planned] and pool['pool_id'] in pools
                   and pools[pool['pool_id']][0] == pool['protocol'] for pool in observed):
                covered.add(planned)
    return sorted(covered)


def read_pool_state(path, report, pools):
    from launch_parser_windows import read_object

    state, _ = read_object(path, MAX_POOL_STATE_BYTES)
    require(fields(state, {'version', 'scope', 'payload_sha256', 'reference', 'pools'})
            and uint(state['version'], 1, 1) and state['scope'] == STATE_SCOPE
            and state['payload_sha256'] == report['payload_sha256']
            and snapshot_key(state['reference']) == snapshot_key(report['reference'])
            and isinstance(state['pools'], list) and len(state['pools']) == len(pools),
            'STAGE1_CHECKPOINT_POOL_STATE')
    identities = []
    for pool in state['pools']:
        require(isinstance(pool, dict) and pool.get('chain_key') == report['reference']['block']['chain_key']
                and all(nonempty(pool.get(key)) for key in ('pool_id', 'protocol', 'adapter_version')),
                'STAGE1_CHECKPOINT_POOL_STATE')
        identities.append({key: pool[key] for key in ('pool_id', 'protocol', 'adapter_version')})
    require(pool_identity(identities) == pools, 'STAGE1_CHECKPOINT_POOL_STATE')
    return state['pools']


def same_retained_witness(windows, case, pin, report):
    block = report['reference']['block']
    for window in windows:
        proof = window.get('independent_pool_state', {})
        if (window.get('status') == 'PASSED' and window.get('case') == case
                and window.get('last') == block and proof.get('status') == 'PASSED'
                and proof.get('owner_endpoint_hosts_checked') is True
                and pin == proof.get('independent_evidence_sha256') == proof.get('evidence_sha256')):
            return True
    return False


def verify_evm_state(root, witnesses, report, pools, anchor, field_case, field_sources, windows, directory):
    from parser_delivered_evm_state import MAX_WITNESS_BUNDLE_BYTES, verify_delivered_evm_state

    chain = report['reference']['block']['chain_key']
    topology = field_sources.get('chains', {}).get(chain, {})
    endpoints = (topology.get('source_endpoints', [])
                 if topology.get('verdict') == 'PASS' and topology.get('topic_id') == anchor['topic_id'] else [])
    verified, pins, files, seen = [], [], [], set()
    for index, entry in enumerate(witnesses, 1):
        require(fields(entry, {'case', 'capture', 'witness_urls'}) and identifier(entry['case']),
                'STAGE1_CHECKPOINT_STATE_WITNESS')
        raw, pin = approved_blob(root, entry['capture'])
        require(pin not in seen, 'STAGE1_CHECKPOINT_STATE_WITNESS_DUPLICATE')
        seen.add(pin)
        if not endpoints and (field_case is not None or not same_retained_witness(windows, entry['case'], pin, report)):
            continue
        local = directory / f'evm-state-witness-{index}.json'
        copy_checkpoint(raw, pin, local, MAX_WITNESS_BUNDLE_BYTES)
        evidence = pinned_json(local, pin, MAX_WITNESS_BUNDLE_BYTES)
        verified.extend(verify_delivered_evm_state(entry['case'], report['reference'], pools, evidence,
                                                   entry['witness_urls'], endpoints))
        pins.append(pin)
        files.append(local)
    return verified, pins, files


def verify_snapshot(root, entry, directory, router, target, evidence, replay, field, field_sources, windows, profiles,
                    timeout):
    expected_pools = pool_identity(entry['expected_pools'])
    field_case = entry['field_case']
    require(field_case is None or (fields(field_case, {'name', 'router_approval_sha256'})
            and identifier(field_case['name']) and digest(field_case['router_approval_sha256'])),
            'STAGE1_CHECKPOINT_FIELD_CASE')
    chain = entry['chain_key']
    state_witnesses = entry.get('evm_state_witnesses', [])
    require(isinstance(state_witnesses, list) and len(state_witnesses) <= 16
            and (not state_witnesses or chain.startswith('evm:')), 'STAGE1_CHECKPOINT_STATE_WITNESSES')
    directory.mkdir(mode=0o700)
    files, pins = {}, {}
    for key, filename, limit in (('checkpoint_manifest', 'manifest.json', MAX_MANIFEST_BYTES),
                                 ('checkpoint_payload', 'bootstrap.pb', MAX_PAYLOAD_BYTES),
                                 ('journal_observation', 'checkpoint.json', MAX_MANIFEST_BYTES),
                                 ('journal_unit', 'unit.pb', MAX_PAYLOAD_BYTES)):
        source, pins[key] = approved_blob(root, entry[key])
        files[key] = directory / filename
        copy_checkpoint(source, pins[key], files[key], limit)
    anchor = pinned_json(files['journal_observation'], pins['journal_observation'], MAX_MANIFEST_BYTES)
    report_file = directory / 'router-load.json'
    state_file = directory / 'pool-state.json'
    command = [router, '--verify-routing-checkpoint', '--checkpoint-manifest', files['checkpoint_manifest'],
               '--checkpoint-manifest-sha256', pins['checkpoint_manifest'], '--checkpoint-payload',
               files['checkpoint_payload'], '--checkpoint-payload-sha256', pins['checkpoint_payload'],
               '--checkpoint-journal-unit', files['journal_unit'], '--checkpoint-journal-unit-sha256',
               pins['journal_unit']]
    if state_witnesses:
        command.extend(('--checkpoint-pool-state-out', state_file))
    with report_file.open('xb') as output:
        report_file.chmod(0o600)
        process = subprocess.run(command, stdout=output, stderr=subprocess.DEVNULL, timeout=timeout, check=False)
    require(process.returncode == 0, 'STAGE1_CHECKPOINT_ROUTER_LOAD')
    from launch_parser_windows import read_object

    report, report_sha256 = read_object(report_file, MAX_REPORT_BYTES)
    raw_payload_verified = verify_checkpoint(anchor, report, chain, target['owner'], pins, expected_pools)
    evm_state, evm_pins, state_files = [], [], []
    if state_witnesses:
        pools = read_pool_state(state_file, report, expected_pools)
        evm_state, evm_pins, state_files = verify_evm_state(root, state_witnesses, report, pools, anchor, field_case,
                                                             field_sources, windows, directory)
        state_files.append(state_file)
    witnessed = field_case is not None and same_field_checkpoint(field_case, field['router_handoffs'], anchor, report)
    protocols = covered_rows(chain, report, expected_pools, witnessed, evidence, replay, windows, profiles,
                             evm_state=evm_state, anchor=anchor)
    if not raw_payload_verified or (field_case is not None and not witnessed):
        protocols = []
    reason = ('CHECKPOINT_COMMIT_PAYLOAD_UNPROVEN' if not raw_payload_verified
              else 'FIELD_CHECKPOINT_NOT_WITNESSED' if field_case is not None and not witnessed
              else 'CHECKPOINT_STATE_OR_PARSER_WINDOW_UNPROVEN' if not protocols else None)
    result = dict(verdict='PASS' if protocols else 'INCONCLUSIVE', reason=reason, chain_key=chain,
                covered_protocols=protocols, field_case=field_case['name'] if witnessed else None,
                checkpoint_manifest_sha256=pins['checkpoint_manifest'],
                checkpoint_payload_sha256=pins['checkpoint_payload'],
                journal_observation_sha256=pins['journal_observation'], journal_unit_sha256=pins['journal_unit'],
                raw_kafka_payload_verified=raw_payload_verified,
                evm_state_witness_sha256=evm_pins,
                kafka_topic_id=anchor['topic_id'], reference=report['reference'], cursor=report['cursor'],
                history_gaps=report['history_gaps'], router_report_sha256=report_sha256,
                files={path.name: f'{directory.parent.name}/{directory.name}/{path.name}'
                       for path in (*files.values(), report_file, *state_files)})
    if 'history_gap_archive' in report:
        result['history_gap_archive'] = report['history_gap_archive']
    return result


def verify_stage1_snapshots(approval_path, approval_sha256, *, manifest, manifest_sha256, targets, targets_sha256,
                            router, output, evidence, replay, field, windows, profiles, timeout, field_sources=None):
    planned = {(chain, protocol) for chain, target in targets.items() for protocol in target['planned_protocols']}
    checked = {}
    if approval_path is not None:
        approval = pinned_json(approval_path, approval_sha256, MAX_APPROVAL_BYTES)
        require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
                and approval['manifest_sha256'] == manifest_sha256 and approval['targets_sha256'] == targets_sha256
                and isinstance(approval['snapshots'], dict) and 1 <= len(approval['snapshots']) <= 64
                and all(identifier(name) and (fields(row, ENTRY_FIELDS) or fields(row, ENTRY_FIELDS | {'evm_state_witnesses'}))
                        and row['chain_key'] in targets
                        for name, row in approval['snapshots'].items()), 'STAGE1_CHECKPOINT_APPROVAL')
        verify_build_artifact(manifest, 'dex-router', router)
        output.mkdir(mode=0o700)
        for name, entry in sorted(approval['snapshots'].items()):
            try:
                checked[name] = verify_snapshot(approval_path.parent, entry, output / name, router,
                                                targets[entry['chain_key']], evidence, replay, field, field_sources or {},
                                                windows, profiles, timeout)
            except (OSError, ValueError, TypeError, KeyError, RecursionError, subprocess.TimeoutExpired) as error:
                reason = str(error)
                checked[name] = dict(verdict='INVALID_ARTIFACT',
                                     reason=reason if reason.startswith(('STAGE1_CHECKPOINT_', 'DELIVERED_EVM_'))
                                     else 'STAGE1_CHECKPOINT_REJECTED')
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
