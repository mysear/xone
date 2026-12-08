"""Reverify physical PostgreSQL promotion and isolated PITR on a field writer interval.

Field observers retain the single read-only SELECT below from direct approved
endpoints. Separately approved inventory resolves endpoint digests to actual
compute, storage and network domains. The offline verifier never connects to
PostgreSQL or runs promotion, restore, or fencing commands.
"""

from datetime import datetime, timezone
from hashlib import sha256
import json
from pathlib import Path
import re

from parser_field_evidence import digest, fields, json_object, matches, require, uint
from parser_field_router import approved_input, snapshot_key
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json


SCOPE = 'FIELD_PARSER_POSTGRES_RECOVERY'
OBSERVATION_SCOPE = 'POSTGRESQL_CONTROL_STATE_OBSERVATION'
TOPOLOGY_SCOPE = 'INDEPENDENT_POSTGRESQL_ENDPOINT_INVENTORY'
ISOLATION_SCOPE = 'INDEPENDENT_POSTGRESQL_RESTORE_ISOLATION'
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'capture_sha256', 'event_id', 'nonce', 'chain_key',
                   'writer_checkpoint_approval_sha256', 'writer_journal_approval_sha256', 'cluster_id',
                   'observer_clock_uncertainty_ms', 'max_sample_distance_ms', 'topology', 'promotion', 'backup_restore'}
ENDPOINT_DIGESTS = {'endpoint_sha256', 'server_socket_sha256'}
ENDPOINT_FIELDS = ENDPOINT_DIGESTS | {'instance_id', 'host_id', 'disk_id', 'zone_id', 'network_id'}
OBSERVATION_FIELDS = {'version', 'scope', 'event_id', 'nonce', 'endpoint_sha256', 'observation_unix_ms', 'state'}
STATE_FIELDS = {'system_identifier', 'server_socket_sha256', 'timeline_id', 'in_recovery', 'read_only', 'fsync', 'checkpoint_lsn',
                'flush_lsn', 'replay_lsn', 'replay_pause_state', 'wal_receiver_count', 'upstream_configured',
                'target_lsn', 'target_action', 'target_inclusive', 'target_timeline', 'wal_segment_bytes',
                'server_unix_ms', 'postmaster_started_unix_ms', 'lease'}
FENCE_FIELDS = ('owner_service', 'owner_assignment_version', 'writer_epoch', 'canonical_epoch', 'online_generation', 'journal_seq')
LEASE_FIELDS = {'chain_key', 'topic_id', 'topic_sha256', 'holder_sha256', 'expires_unix_ms', 'audit_id'} | set(FENCE_FIELDS)
PROMOTION_PHASES = {
    'primary_before': ('primary', 'old', False),
    'standby_before': ('standby', 'old', True),
    'former_primary': ('primary', 'new', True),
    'promoted': ('standby', 'new', False),
    'continued': ('standby', 'continued', False),
    'former_primary_after': ('primary', 'continued', True),
}
MAX_ARCHIVE_BYTES = 64 << 20
MAX_TIME_MS = 3_600_000

# Invoke via psql with a safely bound :'chain' on an independently approved
# direct endpoint. A read-only observer role is sufficient.
# Only this SELECT runs. No connection string or stored holder is exported.
OBSERVE_SQL = """
 SELECT json_build_object(
   'system_identifier', sys.system_identifier::text,
   'server_socket_sha256', encode(sha256(convert_to(
     CASE WHEN family(inet_server_addr())=6 THEN '[' || host(inet_server_addr()) || ']'
          ELSE host(inet_server_addr()) END || ':' || inet_server_port()::text, 'UTF8')), 'hex'),
   'timeline_id', checkpoint.timeline_id,
   'in_recovery', state.recovering,
   'read_only', current_setting('transaction_read_only')::boolean,
   'fsync', current_setting('fsync')::boolean,
   'checkpoint_lsn', checkpoint.checkpoint_lsn::text,
   'flush_lsn', CASE WHEN NOT state.recovering THEN pg_current_wal_flush_lsn()::text END,
   'replay_lsn', CASE WHEN state.recovering THEN pg_last_wal_replay_lsn()::text END,
   'replay_pause_state', CASE WHEN state.recovering THEN pg_get_wal_replay_pause_state() END,
   'wal_receiver_count', (SELECT count(*) FROM pg_stat_wal_receiver),
   'upstream_configured', NULLIF(current_setting('primary_conninfo',true), '') IS NOT NULL,
   'target_lsn', NULLIF(current_setting('recovery_target_lsn',true), ''),
   'target_action', current_setting('recovery_target_action',true),
   'target_inclusive', current_setting('recovery_target_inclusive',true)::boolean,
   'target_timeline', current_setting('recovery_target_timeline',true),
   'wal_segment_bytes', pg_size_bytes(current_setting('wal_segment_size')),
   'server_unix_ms', floor(extract(epoch FROM clock_timestamp())*1000)::bigint,
   'postmaster_started_unix_ms', floor(extract(epoch FROM pg_postmaster_start_time())*1000)::bigint,
   'lease', json_build_object(
     'chain_key', l.chain_key, 'owner_service', r.owner_service,
     'owner_assignment_version', r.assignment_version, 'writer_epoch', l.writer_epoch,
     'canonical_epoch', l.canonical_epoch, 'online_generation', l.online_generation,
     'journal_seq', l.journal_seq, 'expires_unix_ms', floor(extract(epoch FROM l.expires_at)*1000)::bigint,
     'holder_sha256', encode(sha256(convert_to(l.holder,'UTF8')),'hex'),
     'topic_sha256', encode(sha256(convert_to(j.topic_name,'UTF8')),'hex'),
     'topic_id', replace(j.topic_id::text,'-',''), 'audit_id', audit.id)
 )
 FROM xone.chain_lease l
 JOIN xone.chain_registry r USING (chain_key)
 JOIN xone.chain_journal_binding j USING (chain_key)
 JOIN LATERAL (
   SELECT a.id FROM xone.control_audit a
   WHERE a.chain_key=l.chain_key AND a.holder=l.holder AND a.writer_epoch=l.writer_epoch
     AND a.event IN ('LEASE_ACQUIRED','BASELINE_ALLOCATED')
   ORDER BY a.id DESC LIMIT 1
 ) audit ON true
 CROSS JOIN pg_control_system() sys
 CROSS JOIN pg_control_checkpoint() checkpoint
 CROSS JOIN LATERAL (SELECT pg_is_in_recovery() AS recovering OFFSET 0) state
 WHERE l.chain_key=:'chain';
"""


def valid_digest(value):
    return digest(value) and value != '0' * 64


def identifier(value):
    return matches(r'[A-Za-z0-9][A-Za-z0-9._:/-]{0,255}', value)


def postgres_lsn(value):
    require(matches(r'[0-9A-Fa-f]{1,8}/[0-9A-Fa-f]{1,8}', value), 'FIELD_POSTGRES_LSN')
    high, low = value.split('/')
    return int(high, 16) << 32 | int(low, 16)


def system_identifier(value):
    require(matches(r'[1-9][0-9]{0,19}', value) and uint(int(value), 1),
            'FIELD_POSTGRES_SYSTEM_IDENTIFIER')
    return value


def observation_interval(value):
    require(isinstance(value, list) and len(value) == 2 and uint(value[0], 1) and uint(value[1], value[0]),
            'FIELD_POSTGRES_CLOCK')
    return value


def artifact(root, pin, limit=MAX_POLICY_BYTES):
    path, expected = approved_input(root, pin)
    return pinned_json(path, expected, limit)


def raw_artifact(root, pin, limit):
    path, expected = approved_input(root, pin)
    require(path.is_file() and not path.is_symlink(), 'FIELD_POSTGRES_ARTIFACT')
    with path.open('rb') as stream:
        raw = stream.read(limit + 1)
    require(0 < len(raw) <= limit and sha256(raw).hexdigest() == expected, 'FIELD_POSTGRES_ARTIFACT_DIGEST')
    return path, raw


def endpoint_topology(root, approval):
    topology = artifact(root, approval['topology'])
    require(fields(topology, {'version', 'scope', 'event_id', 'nonce', 'cluster_id', 'observation_unix_ms', 'endpoints'})
            and uint(topology['version'], 1, 1) and topology['scope'] == TOPOLOGY_SCOPE
            and all(topology[key] == approval[key] for key in ('event_id', 'nonce', 'cluster_id'))
            and fields(topology['endpoints'], {'primary', 'standby'}), 'FIELD_POSTGRES_TOPOLOGY')
    endpoints = topology['endpoints']
    require(all(fields(row, ENDPOINT_FIELDS) and all(valid_digest(row[key]) for key in ENDPOINT_DIGESTS)
                and all(identifier(row[key]) for key in ENDPOINT_FIELDS - ENDPOINT_DIGESTS)
                for row in endpoints.values()), 'FIELD_POSTGRES_ENDPOINTS')
    require(all(endpoints['primary'][key] != endpoints['standby'][key] for key in ENDPOINT_FIELDS - {'network_id'}),
            'FIELD_POSTGRES_SHARED_FAULT_DOMAIN')
    return endpoints, observation_interval(topology['observation_unix_ms'])


def native_observation(root, pin, endpoint, approval, checkpoint, *, in_recovery, historical=False):
    observed = artifact(root, pin)
    require(fields(observed, OBSERVATION_FIELDS) and uint(observed['version'], 1, 1)
            and observed['scope'] == OBSERVATION_SCOPE
            and observed['endpoint_sha256'] == endpoint['endpoint_sha256']
            and all(observed[key] == approval[key] for key in ('event_id', 'nonce')), 'FIELD_POSTGRES_OBSERVATION')
    start, end = observation_interval(observed['observation_unix_ms'])
    margin = approval['observer_clock_uncertainty_ms'] + 2
    s = observed['state']
    require(fields(s, STATE_FIELDS) and s['in_recovery'] is in_recovery and type(s['read_only']) is bool
            and (not in_recovery or s['read_only'])
            and s['fsync'] is True and uint(s['timeline_id'], 1, (1 << 32) - 1)
            and s['server_socket_sha256'] == endpoint['server_socket_sha256']
            and sha256(system_identifier(s['system_identifier']).encode('ascii')).hexdigest() == approval['cluster_id']
            and uint(s['server_unix_ms'], max(1, start - margin), end + margin)
            and uint(s['postmaster_started_unix_ms'], 1, s['server_unix_ms'])
            and uint(s['wal_segment_bytes'], 1 << 20, 1 << 30)
            and s['wal_segment_bytes'] & (s['wal_segment_bytes'] - 1) == 0
            and type(s['upstream_configured']) is bool and uint(s['wal_receiver_count'], 0, 1),
            'FIELD_POSTGRES_NATIVE_STATE')
    if in_recovery:
        require(s['flush_lsn'] is None and s['replay_pause_state'] in ('paused', 'not paused'),
                'FIELD_POSTGRES_NATIVE_STATE')
    else:
        require(s['replay_lsn'] is None and s['replay_pause_state'] is None and s['wal_receiver_count'] == 0,
                'FIELD_POSTGRES_NATIVE_STATE')
    durable = postgres_lsn(s['replay_lsn'] if in_recovery else s['flush_lsn'])
    require(0 < postgres_lsn(s['checkpoint_lsn']) <= durable, 'FIELD_POSTGRES_DURABLE_LSN')
    lease, reference = s['lease'], checkpoint['reference']
    require(fields(lease, LEASE_FIELDS) and lease['chain_key'] == approval['chain_key']
            and all(lease[key] == checkpoint[key] for key in ('holder_sha256', 'topic_id', 'topic_sha256'))
            and all(uint(lease[key], 1) for key in FENCE_FIELDS if key != 'owner_service')
            and all(lease[key] == reference[key] for key in FENCE_FIELDS)
            and uint(lease['audit_id'], 1) and uint(lease['expires_unix_ms'], 1), 'FIELD_POSTGRES_KAFKA_FENCE')
    if historical:
        require(lease['expires_unix_ms'] < start - margin, 'FIELD_POSTGRES_RESTORED_LEASE_MAY_BE_ACTIVE')
    else:
        old, new = observation_interval(checkpoint['observation_unix_ms'])
        distance = max(new, end) - min(old, start) + 2 * margin
        require(distance <= approval['max_sample_distance_ms'] and lease['expires_unix_ms'] > end + margin,
                'FIELD_POSTGRES_ACTIVE_LEASE_WINDOW')
    return dict(state=s, low=start - margin, high=end + margin, lsn=durable)


def timeline_fork(root, pin, previous, next_timeline):
    path, raw = raw_artifact(root, pin, MAX_POLICY_BYTES)
    require(path.name == f'{next_timeline:08X}.history', 'FIELD_POSTGRES_TIMELINE_FILE')
    parent, switch = 0, 0
    for line in raw.decode('utf-8').splitlines():
        line = line.strip()
        if not line or line.startswith('#'):
            continue
        row = line.split(maxsplit=2)
        require(len(row) == 3 and matches(r'[1-9][0-9]{0,9}', row[0]), 'FIELD_POSTGRES_TIMELINE_HISTORY')
        timeline, lsn = int(row[0]), postgres_lsn(row[1])
        require(parent < timeline < next_timeline and switch < lsn, 'FIELD_POSTGRES_TIMELINE_HISTORY')
        parent, switch = timeline, lsn
    require(parent == previous and switch > 0, 'FIELD_POSTGRES_TIMELINE_PARENT')
    return switch


def verify_promotion(root, approval, checkpoints, capture_window):
    plan = approval['promotion']
    if plan is None:
        return dict(verdict='INCONCLUSIVE', missing=list(PROMOTION_PHASES) + ['timeline_history']), {}
    require(fields(plan, {'observations', 'timeline_history'}) and isinstance(plan['observations'], dict)
            and plan['observations'].keys() <= PROMOTION_PHASES.keys(), 'FIELD_POSTGRES_PROMOTION_INPUTS')
    endpoints, topology_window = endpoint_topology(root, approval)
    ready = {}
    for phase, pin in plan['observations'].items():
        role, anchor, recovery = PROMOTION_PHASES[phase]
        row = native_observation(root, pin, endpoints[role], approval, checkpoints[anchor], in_recovery=recovery)
        require(max(capture_window[0], topology_window[0]) <= row['low'] <= row['high']
                <= min(capture_window[1], topology_window[1]), 'FIELD_POSTGRES_PROMOTION_OBSERVATION_WINDOW')
        ready[phase] = row
    missing = sorted(PROMOTION_PHASES.keys() - ready.keys())
    if missing or plan['timeline_history'] is None:
        return dict(verdict='INCONCLUSIVE',
                    missing=missing + (['timeline_history'] if plan['timeline_history'] is None else [])), ready
    primary, standby, former, promoted, continued, former_after = (ready[phase] for phase in PROMOTION_PHASES)
    require(all(left['high'] <= right['low'] for left, right in
                ((primary, standby), (standby, former), (former, promoted), (promoted, continued), (continued, former_after))),
            'FIELD_POSTGRES_PROMOTION_ORDER')
    old_timeline, new_timeline = (row['state']['timeline_id'] for row in (primary, promoted))
    require(old_timeline == standby['state']['timeline_id'] < new_timeline
            and all(row['state']['timeline_id'] == new_timeline for row in (former, continued, former_after))
            and all(row['state']['wal_segment_bytes'] == primary['state']['wal_segment_bytes'] for row in ready.values()),
            'FIELD_POSTGRES_PROMOTION_TIMELINE')
    switch = timeline_fork(root, plan['timeline_history'], old_timeline, new_timeline)
    require(primary['lsn'] <= standby['lsn'] <= switch <= former['lsn'] <= promoted['lsn']
            < continued['lsn'] <= former_after['lsn']
            and all(row['state']['replay_pause_state'] == 'not paused' for row in (standby, former, former_after)),
            'FIELD_POSTGRES_PROMOTION_WAL_CONTINUITY')
    require(primary['state']['lease']['audit_id'] == standby['state']['lease']['audit_id']
            and primary['state']['lease']['audit_id'] < promoted['state']['lease']['audit_id']
            and former['state']['lease']['audit_id'] == promoted['state']['lease']['audit_id']
            and former_after['state']['lease']['audit_id'] == continued['state']['lease']['audit_id']
            and promoted['state']['lease']['audit_id'] <= continued['state']['lease']['audit_id'],
            'FIELD_POSTGRES_PROMOTION_LEASE_AUDIT')
    return dict(verdict='PASS', timeline_before=old_timeline, timeline_after=new_timeline, switch_lsn=switch,
                old_flush_lsn=primary['lsn'], continued_flush_lsn=continued['lsn'],
                timeline_history_sha256=plan['timeline_history']['sha256']), ready


def physical_manifest(root, pin, system_id, timeline):
    _, raw = raw_artifact(root, pin, MAX_ARCHIVE_BYTES)
    manifest = json.loads(raw, object_pairs_hook=json_object)
    require(fields(manifest, {'PostgreSQL-Backup-Manifest-Version', 'System-Identifier', 'Files', 'WAL-Ranges',
                              'Manifest-Checksum'})
            and uint(manifest['PostgreSQL-Backup-Manifest-Version'], 2, 2)
            and uint(manifest['System-Identifier'], 1) and str(manifest['System-Identifier']) == system_id,
            'FIELD_POSTGRES_BACKUP_MANIFEST')
    lines = raw.splitlines(keepends=True)
    checksum = manifest['Manifest-Checksum']
    require(valid_digest(checksum) and len(lines) >= 2 and b'"Manifest-Checksum"' in lines[-1]
            and sha256(b''.join(lines[:-1])).hexdigest() == checksum, 'FIELD_POSTGRES_BACKUP_CHECKSUM')
    files, wal = manifest['Files'], manifest['WAL-Ranges']
    require(isinstance(files, list) and {'global/pg_control', 'backup_label'} <=
            {row.get('Path') for row in files if isinstance(row, dict) and isinstance(row.get('Path'), str)}
            and isinstance(wal, list) and len(wal) == 1 and fields(wal[0], {'Timeline', 'Start-LSN', 'End-LSN'})
            and uint(wal[0]['Timeline'], timeline, timeline), 'FIELD_POSTGRES_BACKUP_MANIFEST_WAL')
    start, end = (postgres_lsn(wal[0][key]) for key in ('Start-LSN', 'End-LSN'))
    require(0 < start < end, 'FIELD_POSTGRES_BACKUP_MANIFEST_WAL')
    return start, end


def isolated_endpoint(root, pin, approval, endpoints):
    isolation = artifact(root, pin)
    require(fields(isolation, {'version', 'scope', 'event_id', 'nonce', 'cluster_id', 'observation_unix_ms',
                               'restore_endpoint', 'network_policy_id', 'connections'})
            and uint(isolation['version'], 1, 1) and isolation['scope'] == ISOLATION_SCOPE
            and all(isolation[key] == approval[key] for key in ('event_id', 'nonce', 'cluster_id'))
            and identifier(isolation['network_policy_id']), 'FIELD_POSTGRES_RESTORE_ISOLATION')
    endpoint = isolation['restore_endpoint']
    require(fields(endpoint, ENDPOINT_FIELDS) and all(valid_digest(endpoint[key]) for key in ENDPOINT_DIGESTS)
            and all(identifier(endpoint[key]) for key in ENDPOINT_FIELDS - ENDPOINT_DIGESTS)
            and all(endpoint[key] != production[key] for production in endpoints.values() for key in
                    ENDPOINT_FIELDS - {'zone_id'}), 'FIELD_POSTGRES_RESTORE_ENDPOINT')
    # The independent provider observer records the effective allow list,
    # including default-deny in both directions, from the isolated network.
    connections = isolation['connections']
    require(fields(connections, {'default_ingress', 'default_egress', 'ingress', 'egress'})
            and connections['default_ingress'] == connections['default_egress'] == 'deny',
            'FIELD_POSTGRES_RESTORE_NETWORK_POLICY')
    for direction, purpose, port in (('ingress', 'observer', 5432), ('egress', 'archive', 443)):
        rules = connections[direction]
        require(isinstance(rules, list) and len(rules) == 1 and fields(rules[0], {'purpose', 'peer_id', 'port'})
                and rules[0]['purpose'] == purpose and uint(rules[0]['port'], port, port)
                and identifier(rules[0]['peer_id']), 'FIELD_POSTGRES_RESTORE_NETWORK_POLICY')
    require(connections['ingress'][0]['peer_id'] != connections['egress'][0]['peer_id'],
            'FIELD_POSTGRES_RESTORE_NETWORK_POLICY')
    return endpoint, observation_interval(isolation['observation_unix_ms'])


def log_unix_ms(value):
    require(matches(r'[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3} UTC', value),
            'FIELD_POSTGRES_PITR_LOG_CLOCK')
    stamp = datetime.fromisoformat(value[:-4]).replace(tzinfo=timezone.utc)
    return int(stamp.timestamp()) * 1000 + stamp.microsecond // 1000


def wal_segment(timeline, lsn, segment_bytes):
    high, low = divmod(lsn // segment_bytes, (1 << 32) // segment_bytes)
    return f'{timeline:08X}{high:08X}{low:08X}'


def verify_recovery_log(root, pin, target, timeline, row, backup_range):
    _, raw = raw_artifact(root, pin, MAX_ARCHIVE_BYTES)
    raw_lsn = r'([0-9A-Fa-f]{1,8}/[0-9A-Fa-f]{1,8})'
    lsn_pattern = '"' + raw_lsn + '"'
    backup_started, backup_completed = [], []
    started, restored, stopped, paused = [], [], [], []
    for line in raw.splitlines():
        entry = json.loads(line, object_pairs_hook=json_object)
        require(isinstance(entry, dict) and isinstance(entry.get('message'), str), 'FIELD_POSTGRES_PITR_LOG')
        if entry.get('backend_type') != 'startup':
            continue
        message = entry['message']
        require(entry.get('error_severity') not in ('FATAL', 'PANIC'), 'FIELD_POSTGRES_PITR_LOG_FAILURE')
        if entry.get('error_severity') != 'LOG':
            continue
        time = log_unix_ms(entry.get('timestamp'))
        session = entry.get('session_id')
        require(matches(r'[0-9a-f]+\.[0-9a-f]+', session), 'FIELD_POSTGRES_PITR_LOG_SESSION')
        if match := re.fullmatch(r'starting backup recovery with redo LSN ' + raw_lsn
                                 + r', checkpoint LSN ' + raw_lsn + r', on timeline ID ([0-9]{1,10})', message):
            backup_started.append((session, time, postgres_lsn(match[1]), int(match[3])))
        elif match := re.fullmatch(r'completed backup recovery with redo LSN ' + raw_lsn + r' and end LSN '
                                   + raw_lsn, message):
            backup_completed.append((session, time, postgres_lsn(match[1]), postgres_lsn(match[2])))
        elif match := re.fullmatch(r'starting point-in-time recovery to WAL location \(LSN\) ' + lsn_pattern, message):
            started.append((session, time, postgres_lsn(match[1])))
        elif match := re.fullmatch(r'restored log file "([0-9A-F]{24})" from archive', message):
            restored.append((session, time, match[1]))
        elif match := re.fullmatch(r'recovery stopping after WAL location \(LSN\) ' + lsn_pattern, message):
            stopped.append((session, time, postgres_lsn(match[1])))
        elif message == 'pausing at the end of recovery':
            paused.append((session, time))
    require(len(backup_started) == len(backup_completed) == len(started) == len(stopped) == len(paused) == 1,
            'FIELD_POSTGRES_PITR_LOG_MILESTONES')
    base_session, base_start, redo_lsn, base_timeline = backup_started[0]
    completion_session, base_done, done_redo, done_end = backup_completed[0]
    session, start, configured = started[0]
    stop_session, stop, stop_lsn = stopped[0]
    pause_session, pause = paused[0]
    require(configured == target <= stop_lsn <= row['lsn'] and session == stop_session == pause_session
            and session == base_session == completion_session and base_timeline == timeline
            and (redo_lsn, done_end) == backup_range and done_redo == redo_lsn
            and row['state']['postmaster_started_unix_ms'] <= base_start <= start <= base_done <= stop <= pause <= row['low'],
            'FIELD_POSTGRES_PITR_LOG_SEQUENCE')
    wanted_segment = wal_segment(timeline, stop_lsn, row['state']['wal_segment_bytes'])
    require(any(found_session == session and start <= time <= stop and segment == wanted_segment
                for found_session, time, segment in restored), 'FIELD_POSTGRES_PITR_WAL_FROM_ARCHIVE')
    return base_start, pause


def verify_backup(root, approval, checkpoints, promotion, rows):
    plan = approval['backup_restore']
    if plan is None:
        return dict(verdict='INCONCLUSIVE', missing=['backup_manifest', 'pitr_observation', 'recovery_jsonlog', 'isolation'])
    expected = {'backup_manifest', 'pitr_observation', 'recovery_jsonlog', 'isolation', 'target_lsn', 'max_restore_ms'}
    require(fields(plan, expected) and uint(plan['max_restore_ms'], 1, MAX_TIME_MS), 'FIELD_POSTGRES_BACKUP_INPUTS')
    target = postgres_lsn(plan['target_lsn'])
    missing = sorted(key for key in expected - {'target_lsn', 'max_restore_ms'} if plan[key] is None)
    if promotion['verdict'] != 'PASS':
        missing.append('verified_production_timeline')
    if missing:
        return dict(verdict='INCONCLUSIVE', missing=missing)
    endpoints, _ = endpoint_topology(root, approval)
    endpoint, isolation = isolated_endpoint(root, plan['isolation'], approval, endpoints)
    restored = native_observation(root, plan['pitr_observation'], endpoint, approval, checkpoints['old'],
                                  in_recovery=True, historical=True)
    state = restored['state']
    timeline = promotion['timeline_before']
    require(state['timeline_id'] == timeline and state['replay_pause_state'] == 'paused'
            and state['wal_receiver_count'] == 0 and state['upstream_configured'] is False
            and state['target_action'] == 'pause' and state['target_timeline'] == str(timeline)
            and state['target_inclusive'] is True and postgres_lsn(state['target_lsn']) == target,
            'FIELD_POSTGRES_PITR_TARGET')
    backup_range = physical_manifest(root, plan['backup_manifest'], state['system_identifier'], timeline)
    primary = rows['primary_before']
    require(backup_range[1] < target <= restored['lsn'] <= promotion['switch_lsn']
            and state['lease']['audit_id'] == primary['state']['lease']['audit_id'],
            'FIELD_POSTGRES_PITR_DURABLE_HISTORY')
    start, pause = verify_recovery_log(root, plan['recovery_jsonlog'], target, timeline, restored, backup_range)
    margin = approval['observer_clock_uncertainty_ms'] + 2
    require(rows['continued']['high'] <= start - margin and isolation[0] <= start - margin
            and restored['high'] <= isolation[1], 'FIELD_POSTGRES_PITR_ISOLATED_WINDOW')
    upper = restored['high'] - start + margin
    verdict = 'PASS' if upper <= plan['max_restore_ms'] else 'INCONCLUSIVE'
    return dict(verdict=verdict, timeline=timeline, target_lsn=target, replay_lsn=restored['lsn'],
                archived_backup_manifest_sha256=plan['backup_manifest']['sha256'],
                recovery_log_sha256=plan['recovery_jsonlog']['sha256'], recovery_pause_unix_ms=pause,
                restore_upper_ms=upper)


def verify_postgres_recovery(approval_path, approval_sha256, *, parser_release, capture, sides, journal_units):
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    report = parser_release['observation']
    writer = parser_release['writer_checkpoints']
    journal = parser_release['writer_journal_interval']
    require(report['scope'] == 'FIELD' and report['serving_observation_verdict'] == 'PASS'
            and report['old_read_rejection_verified'] is True and parser_release['field_release_verified'] is True
            and writer['version'] == journal['version'] == 2 and writer['writer_checkpoint_evidence_verified'] is True
            and journal['writer_journal_verified'] is True and uint(journal['post_return_units'], 1)
            and valid_digest(journal['evidence_sha256']), 'FIELD_POSTGRES_REQUIRES_COMMITTED_JOURNAL')
    expected = dict(manifest_sha256=parser_release['manifest_sha256'], capture_sha256=parser_release['capture_sha256'],
                    event_id=report['event_id'], chain_key=report['chain_key'], nonce=capture['event']['nonce'],
                    writer_checkpoint_approval_sha256=writer['approval_sha256'],
                    writer_journal_approval_sha256=journal['approval_sha256'])
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and all(approval[key] == value for key, value in expected.items()) and valid_digest(approval['cluster_id'])
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and uint(approval['max_sample_distance_ms'], 1, MAX_TIME_MS), 'FIELD_POSTGRES_APPROVAL')
    checkpoints = writer['checkpoints']
    old = checkpoints['old']
    require(matches(r'[0-9a-f]{32}', old['topic_id']) and old['topic_id'] != '0' * 32, 'FIELD_POSTGRES_KAFKA_TOPIC')
    anchor_rows = {row['reference']['journal_seq']: row for row in journal_units}
    for label in ('old', 'new', 'continued'):
        anchor = checkpoints[label]
        row = anchor_rows.get(anchor['reference']['journal_seq'])
        require(row is not None and anchor['reference']['block']['chain_key'] == approval['chain_key']
                and all(anchor[key] == old[key] for key in ('topic_id', 'topic_sha256'))
                and snapshot_key(anchor['reference']) == snapshot_key(row['reference'])
                and all(anchor[key] == row[key] for key in ('unit_sha256', 'begin_offset', 'next_offset')),
                'FIELD_POSTGRES_KAFKA_ANCHOR')
    first = min(capture[role]['opening']['config']['started_unix_ms'] + sides[role]['clock_uncertainty_ms']
                for role in ('old', 'new'))
    last = max(capture[role]['closing']['config']['unix_ms'] - sides[role]['clock_uncertainty_ms']
               for role in ('old', 'new'))
    root = approval_path.parent
    promotion, rows = verify_promotion(root, approval, checkpoints, (first, last))
    backup = verify_backup(root, approval, checkpoints, promotion, rows)
    verdict = 'PASS' if promotion['verdict'] == backup['verdict'] == 'PASS' else 'INCONCLUSIVE'
    return dict(version=1, scope=SCOPE, verdict=verdict, approval_sha256=approval_sha256,
                manifest_sha256=expected['manifest_sha256'], capture_sha256=expected['capture_sha256'],
                chain_key=expected['chain_key'], event_id=expected['event_id'], postgres_cluster_id=approval['cluster_id'],
                topic_id=old['topic_id'], evidence_interval_sha256=journal['evidence_sha256'],
                promotion=promotion, backup_restore=backup)
