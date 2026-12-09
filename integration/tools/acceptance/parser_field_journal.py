"""Reverify the bounded read-committed Kafka interval of a field takeover."""

import json
from pathlib import Path
import subprocess
import tempfile

from parser_build_manifest import verify_build_artifact
from parser_field_evidence import digest, fields, json_object, owner_block, owner_fence, require, uint
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_field_writer import PAYLOAD_CHECKPOINT_VERSION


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
PAYLOAD_INTERVAL_VERSION = 3
NATIVE_UNIT_SCOPE = 'PARSER_COMMITTED_JOURNAL_UNITS_VERIFIED'


def interval_units(interval, checkpoints, side):
    old = checkpoints['old']
    new = checkpoints.get('continued', checkpoints['new'])
    minimum_version = 2 if 'continued' in checkpoints else 1
    require(fields(interval, INTERVAL_FIELDS) and uint(interval['version'], minimum_version, PAYLOAD_INTERVAL_VERSION)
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
    has_payload_pins = interval['version'] == PAYLOAD_INTERVAL_VERSION
    unit_fields = UNIT_FIELDS | {'commit_payload_sha256'} if has_payload_pins else UNIT_FIELDS
    for row in rows:
        require(fields(row, unit_fields) and uint(row['begin_offset'], 0, MAX_OFFSET)
                and uint(row['next_offset'], row['begin_offset'] + 3, MAX_OFFSET)
                and digest(row['unit_sha256']) and uint(row['producer_id'], 0, MAX_OFFSET)
                and uint(row['producer_epoch'], 0, 32767), 'FIELD_JOURNAL_UNIT_FIELDS')
        if has_payload_pins:
            require(row['commit_payload_sha256'] == row['unit_sha256'], 'FIELD_JOURNAL_COMMIT_PAYLOAD_PIN')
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
    if 'continued' in checkpoints:
        verify_recovery_units(rows, checkpoints, side['chain_key'])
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


def verify_recovery_units(rows, checkpoints, chain_key):
    beginning = rows[0]['reference']['journal_seq']
    indices = {}
    for name in ('new', 'recovered'):
        anchor = checkpoints[name]
        index = anchor['reference']['journal_seq'] - beginning
        require(0 < index < len(rows) - 1 and all(rows[index][key] == anchor[key] for key in ANCHOR_FIELDS),
                'FIELD_JOURNAL_INTERIOR_ANCHOR_MISMATCH')
        indices[name] = index
    recovered = indices['recovered']
    require(indices['new'] <= recovered, 'FIELD_JOURNAL_RECOVERY_ANCHOR_ORDER')
    require(all(uint(checkpoints[name]['version'], 2, PAYLOAD_CHECKPOINT_VERSION) for name in ('recovered', 'continued')),
            'FIELD_JOURNAL_RECOVERY_TIP_REQUIRED')
    solana = chain_key.startswith('solana:')
    for previous, row in zip(rows[recovered:-1], rows[recovered + 1:], strict=True):
        old, new = previous['reference'], row['reference']
        earlier, later = old['block'], new['block']
        baseline = row['unit_kind'] == 'ONLINE_BASELINE_COMMIT'
        require((row['unit_kind'] == 'BLOCK_COMMIT'
                 or solana and baseline and new['online_generation'] == old['online_generation'] + 1)
                and later['number_or_slot'] > earlier['number_or_slot'], 'FIELD_JOURNAL_NO_CANONICAL_PROGRESS')
        distance = later['number_or_slot'] - earlier['number_or_slot']
        if solana or distance == 1:
            require(later['parent_hash'] == earlier['hash'], 'FIELD_JOURNAL_RECOVERY_PARENT_MISMATCH')
        else:
            # Native v2 verifies the first normalized block of an Avalanche settlement batch.
            require(chain_key == 'evm:43114', 'FIELD_JOURNAL_RECOVERY_BLOCK_GAP')


def verify_committed_interval(approval_path, approval_sha256, checkpoints, capture, report, manifest_sha256,
                              capture_sha256, sides, **native_options):
    return replay_committed_interval(approval_path, approval_sha256, checkpoints, capture, report, manifest_sha256,
                                     capture_sha256, sides, **native_options)[0]


def verify_native_units(candidate, auditor, interval_path, interval_pin, units_directory, expected, timeout):
    require(candidate is not None and auditor is not None and uint(timeout, 1, 3600), 'FIELD_JOURNAL_NATIVE_VERIFIER')
    verifier_pin = verify_build_artifact(candidate, 'go-source-evidence', auditor)
    with tempfile.TemporaryFile() as output:
        try:
            result = subprocess.run([str(Path(auditor).absolute()), '--verify-parser-journal-units',
                                     '--interval', str(interval_path), '--expected-interval-sha256', interval_pin,
                                     '--units-dir', str(units_directory)], stdout=output, stderr=subprocess.DEVNULL,
                                    timeout=timeout, check=False)
        except (OSError, subprocess.TimeoutExpired):
            raise ValueError('FIELD_JOURNAL_NATIVE_VERIFICATION') from None
        require(result.returncode == 0, 'FIELD_JOURNAL_NATIVE_VERIFICATION')
        output.seek(0)
        raw = output.read(MAX_POLICY_BYTES + 1)
    require(0 < len(raw) <= MAX_POLICY_BYTES, 'FIELD_JOURNAL_NATIVE_VERIFICATION')
    report = json.loads(raw, object_pairs_hook=json_object)
    require(report == expected and uint(report['version'], 2, 2)
            and uint(report['unit_count'], 2, MAX_UNITS) and uint(report['begin_offset'])
            and uint(report['next_offset'], report['begin_offset'] + 1), 'FIELD_JOURNAL_NATIVE_REPORT')
    require(verify_build_artifact(candidate, 'go-source-evidence', auditor) == verifier_pin, 'FIELD_JOURNAL_NATIVE_VERIFIER')
    return verifier_pin


def replay_committed_interval(approval_path, approval_sha256, checkpoints, capture, report, manifest_sha256,
                              capture_sha256, sides, *, candidate=None, auditor=None, timeout=120):
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True
            and checkpoints['scope'] == 'FIELD_PARSER_WRITER_CHECKPOINTS'
            and checkpoints['writer_checkpoint_evidence_verified'] is True, 'FIELD_JOURNAL_REQUIRES_BOUND_TAKEOVER')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    require((fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1)
             or fields(approval, APPROVAL_FIELDS | {'units_directory'}) and uint(approval['version'], 2, 2))
            and approval['capture_sha256'] == capture_sha256 and approval['manifest_sha256'] == manifest_sha256
            and approval['event_id'] == report['event_id'] and approval['nonce'] == capture['event']['nonce']
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and uint(approval['max_archive_delay_ms'], 1, 3_600_000), 'FIELD_JOURNAL_APPROVAL')
    entry = approval['interval']
    require(fields(entry, {'path', 'sha256'}) and isinstance(entry['path'], str) and bool(entry['path']),
            'FIELD_JOURNAL_INPUT')
    interval_path = approval_path.parent / entry['path']
    interval = pinned_json(interval_path, entry['sha256'], MAX_INTERVAL_BYTES)
    points = checkpoints['checkpoints']
    extended = uint(checkpoints['version'], 2, 2)
    endpoint = points['continued'] if extended else points['new']
    rows = interval_units(interval, points, sides['old'])
    times = interval['observation_unix_ms']
    require(isinstance(times, list) and len(times) == 2 and uint(times[0], 1) and uint(times[1], times[0]),
            'FIELD_JOURNAL_OBSERVATION_CLOCK')
    started, finished = times
    uncertainty = approval['observer_clock_uncertainty_ms']
    recovered = max(wire['unix_ms'] for wire in capture['old_return'].values())
    sampler_clock = sides['old']['clock_uncertainty_ms']
    new_checkpoint_end = endpoint['observation_unix_ms'][1]
    checkpoint_clock = checkpoints['observer_clock_uncertainty_ms']
    last_capture = max(capture[role]['closing']['config']['unix_ms'] - sides[role]['clock_uncertainty_ms']
                       for role in ('old', 'new'))
    require(started >= recovered + sampler_clock + uncertainty + 2
            and started >= new_checkpoint_end + checkpoint_clock + uncertainty + 2
            and finished + uncertainty + 2 <= last_capture + approval['max_archive_delay_ms'],
            'FIELD_JOURNAL_OBSERVATION_WINDOW')
    result = dict(version=checkpoints['version'], scope='FIELD_PARSER_COMMITTED_JOURNAL_INTERVAL',
                  approval_sha256=approval_sha256, evidence_sha256=entry['sha256'],
                  writer_journal_interval_verified=True, unit_count=len(rows),
                  begin_offset=rows[0]['begin_offset'], next_offset=rows[-1]['next_offset'], observation_unix_ms=times,
                  raw_units_verified=False)
    if approval['version'] == 2:
        require(interval['version'] == PAYLOAD_INTERVAL_VERSION, 'FIELD_JOURNAL_COMMIT_PAYLOAD_REQUIRED')
        directory = approval['units_directory']
        require(isinstance(directory, str) and directory and '\0' not in directory, 'FIELD_JOURNAL_NATIVE_INPUT')
        expected = dict(version=2, scope=NATIVE_UNIT_SCOPE, verdict='PASS', interval_sha256=entry['sha256'],
                        unit_count=len(rows), topic_id=interval['topic_id'], begin_offset=result['begin_offset'],
                        next_offset=result['next_offset'])
        verifier = verify_native_units(candidate, auditor, interval_path, entry['sha256'], approval_path.parent / directory,
                                       expected, timeout)
        result.update(raw_units_verified=True, raw_unit_verifier_sha256=verifier)
    if extended:
        recovered_seq = points['recovered']['reference']['journal_seq']
        continued_seq = endpoint['reference']['journal_seq']
        result.update(writer_journal_verified=True, post_return_units=continued_seq - recovered_seq,
                      recovered_journal_seq=recovered_seq, continued_journal_seq=continued_seq)
    return result, rows
