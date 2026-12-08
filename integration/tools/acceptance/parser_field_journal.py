"""Reverify the bounded read-committed Kafka interval of a field takeover."""

from pathlib import Path

from parser_field_evidence import digest, fields, owner_block, owner_fence, require, uint
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json


MAX_INTERVAL_BYTES = 64 << 20
MAX_OFFSET = (1 << 63) - 1
MAX_INTERVAL_OFFSETS = 100_000  # Matches the Go journal reader's maximum bound.
MAX_UNITS = MAX_INTERVAL_OFFSETS // 3  # BEGIN, at least one DATA, and COMMIT per unit.
APPROVAL_FIELDS = {'version', 'capture_sha256', 'manifest_sha256', 'event_id', 'nonce',
                   'observer_clock_uncertainty_ms', 'max_archive_delay_ms', 'interval'}
INTERVAL_FIELDS = {'version', 'scope', 'topic_id', 'topic_sha256', 'partition', 'old_checkpoint_sha256',
                   'new_checkpoint_sha256', 'observation_unix_ms', 'units'}
ANCHOR_FIELDS = ('begin_offset', 'next_offset', 'reference', 'unit_kind', 'unit_sha256')
UNIT_FIELDS = set(ANCHOR_FIELDS) | {'producer_id', 'producer_epoch'}


def interval_units(interval, checkpoints, side):
    old, new = (checkpoints[role] for role in ('old', 'new'))
    require(fields(interval, INTERVAL_FIELDS) and uint(interval['version'], 1, 1)
            and interval['scope'] == 'PARSER_COMMITTED_JOURNAL_INTERVAL' and uint(interval['partition'], 0, 0)
            and all(interval[key] == old[key] == new[key] for key in ('topic_id', 'topic_sha256'))
            and interval['old_checkpoint_sha256'] == old['evidence_sha256']
            and interval['new_checkpoint_sha256'] == new['evidence_sha256'], 'FIELD_JOURNAL_INTERVAL_BINDING')
    rows = interval['units']
    require(isinstance(rows, list) and 2 <= len(rows) <= MAX_UNITS, 'FIELD_JOURNAL_UNIT_COUNT')
    old_ref, new_ref = old['reference'], new['reference']
    require(new['next_offset'] - old['begin_offset'] <= MAX_INTERVAL_OFFSETS
            and new_ref['journal_seq'] - old_ref['journal_seq'] == len(rows) - 1,
            'FIELD_JOURNAL_WINDOW_OR_SEQUENCE')
    solana = side['chain_key'].startswith('solana:')
    ready = {'readiness_scope': 'PARSER_STATE_SCOPE'}
    producers = {}
    previous = None
    for row in rows:
        require(fields(row, UNIT_FIELDS) and uint(row['begin_offset'], 0, MAX_OFFSET)
                and uint(row['next_offset'], row['begin_offset'] + 3, MAX_OFFSET)
                and digest(row['unit_sha256']) and uint(row['producer_id'], 0, MAX_OFFSET)
                and uint(row['producer_epoch'], 0, 32767), 'FIELD_JOURNAL_UNIT_FIELDS')
        ref, kind = row['reference'], row['unit_kind']
        block = owner_block(ref, solana)
        require(fields(ref, old_ref.keys()) and fields(block, old_ref['block'].keys())
                and owner_fence(side, ready, ref, block, solana) is not None
                and ref['canonical_epoch'] == old_ref['canonical_epoch']
                and ref['writer_epoch'] in (old_ref['writer_epoch'], new_ref['writer_epoch']),
                'FIELD_JOURNAL_UNIT_REFERENCE')
        writer = ref['writer_epoch']
        producer = (row['producer_id'], row['producer_epoch'])
        require(producers.setdefault(writer, producer) == producer, 'FIELD_JOURNAL_WRITER_PRODUCER_CHANGED')
        if previous is not None:
            verify_transition(previous, row)
        previous = row
    for row, anchor in ((rows[0], old), (rows[-1], new)):
        require(all(row[key] == anchor[key] for key in ANCHOR_FIELDS), 'FIELD_JOURNAL_ENDPOINT_MISMATCH')
    old_producer, new_producer = (producers[ref['writer_epoch']] for ref in (old_ref, new_ref))
    require(old_producer[0] != new_producer[0] or old_producer[1] < new_producer[1],
            'FIELD_JOURNAL_PRODUCER_NOT_FENCED')
    return rows


def verify_transition(previous, current):
    old, new = previous['reference'], current['reference']
    old_block, new_block = old['block'], new['block']
    require(previous['next_offset'] <= current['begin_offset'] and new['journal_seq'] == old['journal_seq'] + 1
            and new['writer_epoch'] >= old['writer_epoch'], 'FIELD_JOURNAL_COMMITTED_ORDER')
    require(new_block['number_or_slot'] >= old_block['number_or_slot']
            and new_block['timestamp_ms'] >= old_block['timestamp_ms']
            and (new_block['number_or_slot'] != old_block['number_or_slot'] or new_block == old_block),
            'FIELD_JOURNAL_BLOCK_ORDER')
    kind = current['unit_kind']
    require((kind == 'BLOCK_COMMIT' and new['online_generation'] == old['online_generation']
             and new['writer_epoch'] == old['writer_epoch'])
            or (kind == 'ONLINE_BASELINE_COMMIT' and new['online_generation'] > old['online_generation']),
            'FIELD_JOURNAL_GENERATION_OR_KIND')


def verify_committed_interval(approval_path, approval_sha256, checkpoints, capture, report, manifest_sha256,
                              capture_sha256, sides):
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True
            and checkpoints['scope'] == 'FIELD_PARSER_WRITER_CHECKPOINTS'
            and checkpoints['writer_checkpoint_evidence_verified'] is True, 'FIELD_JOURNAL_REQUIRES_BOUND_TAKEOVER')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1)
            and approval['capture_sha256'] == capture_sha256 and approval['manifest_sha256'] == manifest_sha256
            and approval['event_id'] == report['event_id'] and approval['nonce'] == capture['event']['nonce']
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and uint(approval['max_archive_delay_ms'], 1, 3_600_000), 'FIELD_JOURNAL_APPROVAL')
    entry = approval['interval']
    require(fields(entry, {'path', 'sha256'}) and isinstance(entry['path'], str) and bool(entry['path']),
            'FIELD_JOURNAL_INPUT')
    interval = pinned_json(approval_path.parent / entry['path'], entry['sha256'], MAX_INTERVAL_BYTES)
    points = checkpoints['checkpoints']
    rows = interval_units(interval, points, sides['old'])
    times = interval['observation_unix_ms']
    require(isinstance(times, list) and len(times) == 2 and uint(times[0], 1) and uint(times[1], times[0]),
            'FIELD_JOURNAL_OBSERVATION_CLOCK')
    started, finished = times
    uncertainty = approval['observer_clock_uncertainty_ms']
    recovered = max(wire['unix_ms'] for wire in capture['old_return'].values())
    sampler_clock = sides['old']['clock_uncertainty_ms']
    new_checkpoint_end = points['new']['observation_unix_ms'][1]
    checkpoint_clock = checkpoints['observer_clock_uncertainty_ms']
    last_capture = max(capture[role]['closing']['config']['unix_ms'] - sides[role]['clock_uncertainty_ms']
                       for role in ('old', 'new'))
    require(started >= recovered + sampler_clock + uncertainty + 2
            and started >= new_checkpoint_end + checkpoint_clock + uncertainty + 2
            and finished + uncertainty + 2 <= last_capture + approval['max_archive_delay_ms'],
            'FIELD_JOURNAL_OBSERVATION_WINDOW')
    return dict(version=1, scope='FIELD_PARSER_COMMITTED_JOURNAL_INTERVAL', approval_sha256=approval_sha256,
                evidence_sha256=entry['sha256'], writer_journal_interval_verified=True, unit_count=len(rows),
                begin_offset=rows[0]['begin_offset'], next_offset=rows[-1]['next_offset'],
                observation_unix_ms=times)
