"""Bind a native Solana archive and its pool state to retained transactional Kafka units."""

from pathlib import Path

from launch_quote_windows import run_case
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_journal import MAX_OFFSET, UNIT_FIELDS
from parser_field_router import approved_input, snapshot_key
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_stage1_solana_sources import REPORT_FIELDS, UNIT_SCOPE


SCOPE = 'STAGE1_SOLANA_KAFKA_PAIR'
OBSERVATION_SCOPE = 'SOLANA_RETAINED_COMMITTED_PAIR'
PAYLOAD_PAIR_VERSION = 2
APPROVAL_FIELDS = {'version', 'scope', 'capture_manifest_sha256', 'topic_id', 'observation', 'first_unit', 'second_unit'}
OBSERVATION_FIELDS = {'version', 'scope', 'topic_id', 'topic_sha256', 'partition', 'observation_unix_ms', 'units'}
UNIT_ROLES = ('first_unit', 'second_unit')


def native_topic_id(value):
    return matches(r'[0-9a-f]{32}', value) and value != '0' * 32


def validate_pair_observation(approval, observation, window):
    topic_sha256 = window.get('owner_kafka_topic_sha256')
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and digest(approval['capture_manifest_sha256']) and native_topic_id(approval['topic_id'])
            and window.get('owner_kafka_topic_id', approval['topic_id']) == approval['topic_id']
            and approval['capture_manifest_sha256'] == window.get('independent_capture_manifest_sha256')
            == window['capture_manifest_sha256'] and window.get('owner_kafka_publications_verified') is True
            and window.get('owner_journal_transport') == 'kafka'
            and digest(topic_sha256) and topic_sha256 != '0' * 64, 'STAGE1_SOLANA_KAFKA_PAIR_APPROVAL')
    require(fields(observation, OBSERVATION_FIELDS) and uint(observation['version'], 1, PAYLOAD_PAIR_VERSION)
            and observation['scope'] == OBSERVATION_SCOPE and native_topic_id(observation['topic_id'])
            and observation['topic_id'] == approval['topic_id'] and observation['topic_sha256'] == topic_sha256
            and uint(observation['partition'], 0, 0), 'STAGE1_SOLANA_KAFKA_PAIR_TOPIC')
    times = observation['observation_unix_ms']
    require(isinstance(times, list) and len(times) == 2 and uint(times[0], 1) and uint(times[1], times[0]),
            'STAGE1_SOLANA_KAFKA_PAIR_TIME')
    units = observation['units']
    require(isinstance(units, list) and len(units) == 2, 'STAGE1_SOLANA_KAFKA_PAIR_UNITS')
    raw_payloads = observation['version'] == PAYLOAD_PAIR_VERSION
    unit_fields = UNIT_FIELDS | {'commit_payload_sha256'} if raw_payloads else UNIT_FIELDS
    for unit, ref in zip(units, window['snapshot_refs'], strict=True):
        require(fields(unit, unit_fields) and uint(unit['begin_offset'], 0, MAX_OFFSET)
                and uint(unit['next_offset'], unit['begin_offset'] + 3, MAX_OFFSET)
                and uint(unit['producer_id'], 0, MAX_OFFSET) and uint(unit['producer_epoch'], 0, 32767)
                and digest(unit['unit_sha256']) and unit['unit_sha256'] != '0' * 64
                and unit['unit_kind'] == 'ONLINE_BASELINE_COMMIT'
                and snapshot_key(unit['reference']) == snapshot_key(ref), 'STAGE1_SOLANA_KAFKA_PAIR_REFERENCE')
        if raw_payloads:
            require(unit['commit_payload_sha256'] == unit['unit_sha256'], 'STAGE1_SOLANA_KAFKA_PAIR_COMMIT_PAYLOAD')
    first, second = units
    require(first['next_offset'] <= second['begin_offset'] and first['unit_sha256'] != second['unit_sha256']
            and all(first[key] == second[key] for key in ('producer_id', 'producer_epoch'))
            and first['reference']['writer_epoch'] == second['reference']['writer_epoch']
            and first['reference']['journal_seq'] < second['reference']['journal_seq'], 'STAGE1_SOLANA_KAFKA_PAIR_ORDER')
    return units


def verify_pair_projection(decoded, unit, bank):
    lineage = bank.get('source_lineage')
    require(isinstance(lineage, dict) and fields(decoded, REPORT_FIELDS) and uint(decoded['version'], 1, 1)
            and decoded['scope'] == UNIT_SCOPE and decoded['unit_sha256'] == unit['unit_sha256']
            and decoded['unit_kind'] == unit['unit_kind']
            and snapshot_key(decoded['reference']) == snapshot_key(unit['reference'])
            and snapshot_key(decoded['source']) == snapshot_key(lineage['source'])
            and digest(decoded['pool_state_sha256']) and decoded['pool_state_sha256'] == lineage['pool_state_sha256'],
            'STAGE1_SOLANA_KAFKA_PAIR_BODY')


def verify_solana_retained_pair(approval_path, approval_pin, window, auditor, directory, timeout):
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_pin, MAX_POLICY_BYTES)
    require(fields(approval, APPROVAL_FIELDS), 'STAGE1_SOLANA_KAFKA_PAIR_APPROVAL')
    observation_path, observation_pin = approved_input(approval_path.parent, approval['observation'])
    observation = pinned_json(observation_path, observation_pin, MAX_POLICY_BYTES)
    units = validate_pair_observation(approval, observation, window)
    for index, (role, unit, bank) in enumerate(zip(UNIT_ROLES, units, window['banks'], strict=True)):
        unit_file, unit_pin = approved_input(approval_path.parent, approval[role])
        require(unit_pin == unit['unit_sha256'], 'STAGE1_SOLANA_KAFKA_PAIR_UNIT_PIN')
        result_path = directory / f'kafka-bank-{index + 1}.json'
        ran = run_case([str(auditor), '--verify-committed-stream-source', str(unit_file),
                        '--expected-unit-sha256', unit_pin], result_path, timeout)
        require(ran['status'] == 'PASSED', 'STAGE1_SOLANA_KAFKA_PAIR_UNIT_VALIDATION')
        from launch_parser_windows import read_object

        decoded, _ = read_object(result_path, MAX_POLICY_BYTES)
        verify_pair_projection(decoded, unit, bank)
    return dict(verdict='PASS', scope=SCOPE, approval_sha256=approval_pin, observation_sha256=observation_pin,
                raw_kafka_payloads_verified=observation['version'] == PAYLOAD_PAIR_VERSION,
                topic_id=observation['topic_id'], topic_sha256=observation['topic_sha256'], units=units)
