"""Reverify a Solana source transition using physical Kafka tips and audited native Banks."""

from pathlib import Path

from launch_quote_windows import run_case
from parser_build_manifest import verify_build_artifact
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_router import approved_input, snapshot_key
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_field_writer import PAYLOAD_CHECKPOINT_VERSION, valid_checkpoint_shape
from r01_public_catalog_solana_rebuild import canonical_json_digest


SCOPE = 'STAGE1_SOLANA_SOURCE_TRANSITION'
UNIT_SCOPE = 'SOLANA_COMMITTED_STREAM_SOURCE'
RAW_KAFKA_PAYLOADS_UNVERIFIED = 'SOLANA_RETAINED_KAFKA_PAYLOADS_UNVERIFIED'
CHAIN = 'solana:mainnet-beta'
TIP_ROLES = ('primary', 'backup_first', 'backup_continued')
SOURCE_FIELDS = ('source_id', 'session_id', 'proto_commit', 'bank_id', 'wal_generation', 'wal_cursor',
                 'wal_record_sha256', 'manifest_sha256', 'manifest_bytes', 'catalog_revision', 'catalog_identity')
WITNESS_FIELDS = ('source_sha256', 'slot', 'blockhash', 'parent_slot', 'previous_blockhash')
ACCOUNT_FIELDS = ('scope_sha256', 'state_sha256')
REPORT_FIELDS = {'version', 'scope', 'reference', 'unit_sha256', 'unit_kind', 'pool_state_sha256', 'source'}
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'targets_sha256', 'chain_key', 'sources',
                   'primary_capture_sha256', 'backup_capture_sha256', 'checkpoints'}
REFERENCE_FENCE = ('schema_version', 'owner_service', 'owner_assignment_version', 'canonical_epoch',
                   'scope_hash', 'adapter_set_hash')


def source_projection(source):
    if not isinstance(source, dict) or not all(key in source for key in SOURCE_FIELDS):
        return None
    witness, accounts = source.get('finalized_witness'), source.get('bank_account_state')
    if (not isinstance(witness, dict) or not all(key in witness for key in WITNESS_FIELDS)
            or not isinstance(accounts, dict) or not all(key in accounts for key in ACCOUNT_FIELDS)):
        return None
    return dict({key: source[key] for key in SOURCE_FIELDS},
                finalized_witness={key: witness[key] for key in WITNESS_FIELDS},
                bank_account_state={key: accounts[key] for key in ACCOUNT_FIELDS})


def archived_source_lineage(pin, source, pools):
    projected = source_projection(source)
    if projected is None:
        return None
    require(fields(pin, {'source_id', 'endpoint_sha256'}) and digest(pin['endpoint_sha256'])
            and pin['source_id'] == projected['source_id'], 'STAGE1_SOLANA_SOURCE_ARCHIVE_PIN')
    ordered = sorted(pools, key=lambda pool: pool['pool_id'])
    return dict(endpoint_sha256=pin['endpoint_sha256'], source=projected,
                pool_state_sha256=canonical_json_digest(ordered))


def validate_approval(approval, manifest_sha256, targets_sha256):
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == manifest_sha256 and approval['targets_sha256'] == targets_sha256
            and approval['chain_key'] == CHAIN and fields(approval['sources'], {'primary', 'backup'})
            and all(digest(approval[field]) for field in ('primary_capture_sha256', 'backup_capture_sha256'))
            and approval['primary_capture_sha256'] != approval['backup_capture_sha256']
            and fields(approval['checkpoints'], set(TIP_ROLES)), 'STAGE1_SOLANA_SOURCE_APPROVAL')
    sources = approval['sources']
    require(all(fields(row, {'source_id', 'operator', 'endpoint_sha256'})
                and matches(r'[A-Za-z0-9][A-Za-z0-9._-]{0,127}', row['source_id'])
                and matches(r'[a-z0-9][a-z0-9._-]{0,127}', row['operator'])
                and digest(row['endpoint_sha256']) for row in sources.values())
            and all(sources['primary'][field] != sources['backup'][field]
                    for field in ('source_id', 'operator', 'endpoint_sha256')), 'STAGE1_SOLANA_SOURCE_INDEPENDENCE')


def strict_pair_runs(replay):
    return {entry['run'] for row in replay['qualifying_runs']['solana'] for entry in row['qualifying_runs']}


def qualified_pair(capture_pin, source, replay, windows):
    replayable = strict_pair_runs(replay)
    # A pair rejected only at the raw Kafka gate can still be used for legacy
    # source diagnostics. It cannot qualify the resulting transition for sealing.
    replayable.update(entry['run'] for row in replay['qualifying_runs']['solana'] for entry in row.get('rejected_runs', [])
                      if entry['reason'] == RAW_KAFKA_PAYLOADS_UNVERIFIED)
    candidates = [row for row in windows if row['run'] in replayable
                  and row.get('independent_capture_manifest_sha256') == row.get('capture_manifest_sha256') == capture_pin]
    if len(candidates) != 1:
        return None
    window = candidates[0]
    for bank in window['banks']:
        lineage = bank.get('source_lineage')
        if (lineage is None or lineage['source']['source_id'] != source['source_id']
                or lineage['endpoint_sha256'] != source['endpoint_sha256']):
            return None
    return window


def anchored_tip(receipt, report, unit_sha256, reference, lineage):
    require(valid_checkpoint_shape(receipt, minimum_version=2)
            and receipt['scope'] == 'PARSER_COMMITTED_CHECKPOINT'
            and receipt['unit_kind'] == 'ONLINE_BASELINE_COMMIT'
            and receipt['unit_sha256'] == unit_sha256 and digest(unit_sha256)
            and all(digest(receipt[key]) for key in ('holder_sha256', 'topic_sha256'))
            and matches(r'[0-9a-f]{32}', receipt['topic_id']) and receipt['topic_id'] != '0' * 32
            and uint(receipt['partition'], 0, 0) and uint(receipt['begin_offset'])
            and uint(receipt['next_offset'], receipt['begin_offset'] + 3, (1 << 63) - 1)
            and snapshot_key(receipt['reference']) == snapshot_key(reference), 'STAGE1_SOLANA_SOURCE_COMMITTED_TIP')
    times = receipt['observation_unix_ms']
    require(isinstance(times, list) and len(times) == 2 and uint(times[0], 1) and uint(times[1], times[0]),
            'STAGE1_SOLANA_SOURCE_OBSERVATION_TIME')
    require(fields(report, REPORT_FIELDS) and uint(report['version'], 1, 1) and report['scope'] == UNIT_SCOPE
            and report['unit_sha256'] == unit_sha256 and report['unit_kind'] == receipt['unit_kind']
            and snapshot_key(report['reference']) == snapshot_key(reference)
            and snapshot_key(report['source']) == snapshot_key(lineage['source'])
            and report['pool_state_sha256'] == lineage['pool_state_sha256'], 'STAGE1_SOLANA_SOURCE_UNIT_ARCHIVE_MISMATCH')
    result = dict(reference=reference, source=report['source'], topic_id=receipt['topic_id'],
                topic_sha256=receipt['topic_sha256'], holder_sha256=receipt['holder_sha256'],
                begin_offset=receipt['begin_offset'], next_offset=receipt['next_offset'],
                observation_unix_ms=times, unit_sha256=unit_sha256, pool_state_sha256=report['pool_state_sha256'])
    if receipt['version'] == PAYLOAD_CHECKPOINT_VERSION:
        result['commit_payload_sha256'] = receipt['commit_payload_sha256']
    if 'bank_account_boundary' in lineage:
        boundary = lineage['bank_account_boundary']
        require(fields(boundary, {'parent_state', 'bank_state'})
                and all(fields(state, set(ACCOUNT_FIELDS)) and all(digest(value) for value in state.values())
                        for state in boundary.values())
                and boundary['bank_state'] == report['source']['bank_account_state'],
                'STAGE1_SOLANA_SOURCE_ACCOUNT_BOUNDARY')
        result['bank_account_boundary'] = boundary
    return result


def verify_transition(tips, *, expected_chain=CHAIN):
    primary, first, continued = (tips[key] for key in TIP_ROLES)
    old, new, last = (row['reference'] for row in (primary, first, continued))
    values = (primary, first, continued)
    require(all(row['reference']['block']['chain_key'] == expected_chain for row in values)
            and all(old[key] == new[key] == last[key] for key in REFERENCE_FENCE)
            and all(primary[key] == first[key] == continued[key] for key in ('holder_sha256', 'topic_sha256', 'topic_id'))
            and old['writer_epoch'] <= new['writer_epoch'] == last['writer_epoch']
            and old['journal_seq'] < new['journal_seq'] and new['journal_seq'] + 1 == last['journal_seq']
            and old['online_generation'] < new['online_generation'] <= last['online_generation']
            and primary['source']['source_id'] != first['source']['source_id'] == continued['source']['source_id']
            and primary['source']['session_id'] != first['source']['session_id']
            and primary['source']['catalog_identity'] == first['source']['catalog_identity'] == continued['source']['catalog_identity'],
            'STAGE1_SOLANA_SOURCE_TRANSITION')
    for earlier, later in zip(values[:-1], values[1:], strict=True):
        parent, block = (row['reference']['block'] for row in (earlier, later))
        witness = later['source']['finalized_witness']
        require(earlier['next_offset'] <= later['begin_offset']
                and earlier['observation_unix_ms'][1] <= later['observation_unix_ms'][0]
                and parent['number_or_slot'] < block['number_or_slot'] and parent['hash'] == block['parent_hash']
                and parent['timestamp_ms'] <= block['timestamp_ms']
                and witness['parent_slot'] == parent['number_or_slot'],
                'STAGE1_SOLANA_SOURCE_BANK_CONTINUITY')
        previous_state = earlier.get('bank_account_boundary')
        next_state = later.get('bank_account_boundary')
        require(previous_state is not None and next_state is not None
                and previous_state['bank_state'] == next_state['parent_state'],
                'STAGE1_SOLANA_SOURCE_ACCOUNT_BOUNDARY')


def verify_stage1_solana_sources(approval_path, pin, *, candidate, manifest_sha256, targets_sha256,
                                 auditor, output, replay, windows, timeout):
    result = dict(version=1, scope=SCOPE, verdict='NOT_EVALUATED', approval_sha256=pin, raw_kafka_payloads_verified=False)
    if approval_path is None:
        return result
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, pin, MAX_POLICY_BYTES)
    validate_approval(approval, manifest_sha256, targets_sha256)
    sources = approval['sources']
    primary, backup = (qualified_pair(approval[f'{name}_capture_sha256'], sources[name], replay, windows)
                       for name in ('primary', 'backup'))
    if primary is None or backup is None:
        return dict(result, verdict='INCONCLUSIVE', reason='STAGE1_SOLANA_SOURCE_CAPTURE_UNQUALIFIED')
    verify_build_artifact(candidate, 'rust-source-evidence', auditor)
    output.mkdir(mode=0o700)
    targets = ((primary, 1), (backup, 0), (backup, 1))
    tips = {}
    strict = strict_pair_runs(replay)
    raw_payloads = primary['run'] in strict and backup['run'] in strict
    for role, (window, index) in zip(TIP_ROLES, targets, strict=True):
        entry = approval['checkpoints'][role]
        require(fields(entry, {'observation', 'unit'}), 'STAGE1_SOLANA_SOURCE_CHECKPOINT_INPUT')
        observation_path, observation_pin = approved_input(approval_path.parent, entry['observation'])
        unit_path, unit_pin = approved_input(approval_path.parent, entry['unit'])
        receipt = pinned_json(observation_path, observation_pin, MAX_POLICY_BYTES)
        report_path = output / f'{role}.json'
        ran = run_case([str(auditor), '--verify-committed-stream-source', str(unit_path),
                        '--expected-unit-sha256', unit_pin], report_path, timeout)
        require(ran['status'] == 'PASSED', 'STAGE1_SOLANA_SOURCE_UNIT_VALIDATION')
        from launch_parser_windows import read_object

        decoded, decoded_pin = read_object(report_path, 64 << 10)
        checked = anchored_tip(receipt, decoded, unit_pin, window['snapshot_refs'][index],
                               window['banks'][index]['source_lineage'])
        require(checked['topic_sha256'] == window.get('owner_kafka_topic_sha256'),
                'STAGE1_SOLANA_SOURCE_ARCHIVE_TOPIC')
        broker = window['retained_kafka_pair']
        require(checked['topic_id'] == broker['topic_id']
                and all(checked[key] == broker['units'][index][key]
                        for key in ('begin_offset', 'next_offset', 'unit_sha256')),
                'STAGE1_SOLANA_SOURCE_ARCHIVE_POSITION')
        if broker.get('raw_kafka_payloads_verified') is True and 'commit_payload_sha256' in checked:
            require(checked['commit_payload_sha256'] == broker['units'][index].get('commit_payload_sha256'),
                    'STAGE1_SOLANA_SOURCE_COMMIT_PAYLOAD')
        else:
            raw_payloads = False
        tips[role] = dict(checked, observation_sha256=observation_pin, decoded_sha256=decoded_pin,
                          endpoint_sha256=window['banks'][index]['source_lineage']['endpoint_sha256'])
    verify_transition(tips)
    verify_build_artifact(candidate, 'rust-source-evidence', auditor)
    return dict(result, verdict='PASS', manifest_sha256=manifest_sha256, targets_sha256=targets_sha256,
                raw_kafka_payloads_verified=raw_payloads,
                chain_key=CHAIN, primary_capture_sha256=approval['primary_capture_sha256'],
                backup_capture_sha256=approval['backup_capture_sha256'], checkpoints=tips)
