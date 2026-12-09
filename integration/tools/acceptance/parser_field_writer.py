"""Bind independent PostgreSQL/Kafka checkpoint observations to a field takeover."""

import base64
import json
from pathlib import Path

from parser_field_evidence import digest, fields, json_object, matches, require, uint
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json


SCOPE = 'PARSER_COMMITTED_CHECKPOINT'
APPROVAL_FIELDS = {'version', 'capture_sha256', 'manifest_sha256', 'event_id', 'nonce', 'topic_id', 'topic_sha256',
                   'max_sample_distance_ms', 'observer_clock_uncertainty_ms', 'instances'}
INSTANCE_FIELDS = {'holder_sha256', 'path', 'sha256'}
CHECKPOINT_FIELDS = {'version', 'scope', 'reference', 'holder_sha256', 'topic_id', 'topic_sha256', 'partition',
                     'begin_offset', 'next_offset', 'unit_kind', 'unit_sha256', 'observation_unix_ms'}
PAYLOAD_CHECKPOINT_VERSION = 3


def valid_checkpoint_shape(row, minimum_version=1):
    if not isinstance(row, dict) or not uint(row.get('version'), minimum_version, PAYLOAD_CHECKPOINT_VERSION):
        return False
    if row['version'] == PAYLOAD_CHECKPOINT_VERSION:
        return (fields(row, CHECKPOINT_FIELDS | {'commit_payload_sha256'}) and digest(row['unit_sha256'])
                and row['commit_payload_sha256'] == row['unit_sha256'])
    return fields(row, CHECKPOINT_FIELDS)


def read_checkpoint(approval, role, approval_path, *, require_tip=False):
    entry = approval['instances'][role]
    require(fields(entry, INSTANCE_FIELDS) and digest(entry['holder_sha256'])
            and isinstance(entry['path'], str) and bool(entry['path']), 'FIELD_WRITER_CHECKPOINT_INPUT')
    row = pinned_json(approval_path.parent / entry['path'], entry['sha256'], MAX_POLICY_BYTES)
    minimum_version = 2 if require_tip or role in ('recovered', 'continued') else 1
    require(valid_checkpoint_shape(row, minimum_version) and row['scope'] == SCOPE
            and row['holder_sha256'] == entry['holder_sha256'] and row['topic_id'] == approval['topic_id']
            and row['topic_sha256'] == approval['topic_sha256'] and uint(row['partition'], 0, 0)
            and uint(row['begin_offset']) and uint(row['next_offset'], row['begin_offset'] + 1)
            and row['unit_kind'] in ('ONLINE_BASELINE_COMMIT', 'BLOCK_COMMIT', 'REORG_COMMIT') and digest(row['unit_sha256'])
            and isinstance(row['reference'], dict), 'FIELD_WRITER_CHECKPOINT_BINDING')
    interval = row['observation_unix_ms']
    require(isinstance(interval, list) and len(interval) == 2 and uint(interval[0], 1) and uint(interval[1], interval[0]),
            'FIELD_WRITER_CHECKPOINT_CLOCK')
    return row


def matched_sample(role, checkpoint, approval, capture, side, report, *, old_clock=None):
    owner = 'old' if role == 'old' else 'new'
    raw_side = capture[owner]
    acknowledged_ms = capture['event']['acknowledged_ms']
    before, after = checkpoint['observation_unix_ms']
    sampler_clock = side['clock_uncertainty_ms']
    observer_clock = approval['observer_clock_uncertainty_ms']
    margin = sampler_clock + observer_clock + 2  # Clock uncertainty plus ms rounding.
    opening = raw_side['opening']['config']['started_unix_ms']
    closing = raw_side['closing']['config']['unix_ms']
    require(before - margin >= opening and after + margin <= closing, 'FIELD_WRITER_OUTSIDE_CAPTURE')
    fence = report[owner + '_fence']
    require(isinstance(fence, dict), 'FIELD_WRITER_FENCE_MISSING')
    if old_clock is not None and owner == 'new':
        old_margin = old_clock + observer_clock + 2
        raw_return = capture['old_return'].values()
        if role == 'new':
            boundary = min(wire['started_unix_ms'] for wire in raw_return)
            require(after + old_margin <= boundary, 'FIELD_WRITER_INITIAL_AFTER_OLD_RETURN')
        else:
            boundary = max(wire['unix_ms'] for wire in raw_return)
            require(before - old_margin >= boundary, 'FIELD_WRITER_TIP_PRECEDES_OLD_RETURN')
    wanted = json.dumps(checkpoint['reference'], sort_keys=True)
    samples = report['observations'][owner]['samples']
    for index, (sample, recorded) in enumerate(zip(samples, raw_side['samples'], strict=True)):
        if sample['result'] != 'QUALIFIED' or sample['owner_fence']['writer_epoch'] != fence['writer_epoch']:
            continue
        wire = recorded['status']
        if old_clock is not None and role == 'new' and wire['finished_ms'] > report['old_return']['started_ms']:
            continue
        if role in ('recovered', 'continued') and wire['started_ms'] < report['old_return']['finished_ms']:
            continue
        observed = json.loads(base64.b64decode(wire['body_base64'], validate=True), object_pairs_hook=json_object)
        if json.dumps(observed['snapshot_ref'], sort_keys=True) != wanted:
            continue
        ack_wall = wire['started_unix_ms'] + acknowledged_ms - wire['started_ms']
        pre = wire['finished_ms'] <= acknowledged_ms and after + margin <= ack_wall
        post = wire['started_ms'] >= acknowledged_ms and before - margin >= ack_wall
        if not (pre if role == 'old' else post):
            continue
        distance = max(wire['started_unix_ms'] - before, after - wire['unix_ms'], 0) + margin
        if distance <= approval['max_sample_distance_ms']:
            return index, distance
    raise ValueError('FIELD_WRITER_NO_MATCHING_STATUS_' + role.upper())


def verify_writer_checkpoints(approval_path, approval_sha256, capture, report, manifest_sha256, capture_sha256, sides):
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS', 'FIELD_WRITER_REQUIRES_BOUND_TAKEOVER')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    event = capture['event']
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 2)
            and approval['manifest_sha256'] == manifest_sha256 and approval['capture_sha256'] == capture_sha256
            and approval['event_id'] == report['event_id'] and approval['nonce'] == event['nonce']
            and matches(r'[0-9a-f]{32}', approval['nonce']) and uint(event['acknowledged_ms'], 1)
            and matches(r'[0-9a-f]{32}', approval['topic_id']) and approval['topic_id'] != '0' * 32
            and digest(approval['topic_sha256']) and uint(approval['max_sample_distance_ms'], 1, 3_600_000)
            and uint(approval['observer_clock_uncertainty_ms']),
            'FIELD_WRITER_CHECKPOINT_APPROVAL')
    extended = approval['version'] == 2
    roles = ('old', 'new', 'recovered', 'continued') if extended else ('old', 'new')
    require(fields(approval['instances'], set(roles)), 'FIELD_WRITER_CHECKPOINT_APPROVAL')
    checkpoints = {}
    for role in roles:
        checkpoint = read_checkpoint(approval, role, approval_path)
        owner = 'old' if role == 'old' else 'new'
        sample, distance = matched_sample(role, checkpoint, approval, capture, sides[owner], report,
                                          old_clock=sides['old']['clock_uncertainty_ms'] if extended else None)
        checkpoints[role] = dict(checkpoint, matched_sample_index=sample, sample_distance_upper_ms=distance,
                                 evidence_sha256=approval['instances'][role]['sha256'])
    old, new = (checkpoints[role] for role in ('old', 'new'))
    require(old['holder_sha256'] != new['holder_sha256'] and old['unit_sha256'] != new['unit_sha256']
            and old['next_offset'] <= new['begin_offset'] and old['reference']['writer_epoch'] < new['reference']['writer_epoch']
            and old['reference']['journal_seq'] < new['reference']['journal_seq']
            and old['observation_unix_ms'][1] <= new['observation_unix_ms'][0], 'FIELD_WRITER_CHECKPOINT_ORDER')
    if extended:
        verify_recovered_checkpoints(checkpoints)
    return dict(version=approval['version'], scope='FIELD_PARSER_WRITER_CHECKPOINTS', approval_sha256=approval_sha256,
                observer_clock_uncertainty_ms=approval['observer_clock_uncertainty_ms'],
                writer_checkpoint_evidence_verified=True, checkpoints=checkpoints)


def verify_recovered_checkpoints(points):
    new, recovered, continued = (points[role] for role in ('new', 'recovered', 'continued'))
    initial, recovered_ref, advanced = (point['reference'] for point in (new, recovered, continued))
    require(len({point['evidence_sha256'] for point in points.values()}) == len(points)
            and new['holder_sha256'] == recovered['holder_sha256'] == continued['holder_sha256']
            and all(initial[key] == recovered_ref[key] == advanced[key]
                    for key in ('writer_epoch', 'canonical_epoch', 'owner_service', 'owner_assignment_version',
                                'scope_hash', 'adapter_set_hash')), 'FIELD_WRITER_RECOVERED_HOLDER_OR_FENCE')
    require(new['matched_sample_index'] < recovered['matched_sample_index'] < continued['matched_sample_index']
            and new['observation_unix_ms'][1] <= recovered['observation_unix_ms'][0]
            and recovered['observation_unix_ms'][1] <= continued['observation_unix_ms'][0]
            and initial['journal_seq'] <= recovered_ref['journal_seq'] < advanced['journal_seq']
            and recovered_ref['block']['number_or_slot'] < advanced['block']['number_or_slot']
            and recovered['next_offset'] <= continued['begin_offset'], 'FIELD_WRITER_RECOVERED_PROGRESS')
