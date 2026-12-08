"""Reverify observed Linux Parser exit and native block-device error evidence."""

import base64
from pathlib import Path
import re
import select

from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS, sampler_origin
from parser_field_placement import (
    EBS_DRIVER, EBS_VOLUME, KV_FIELDS, MOUNT_FIELDS, runtime_period_for_wire,
)
from parser_field_release import instance_key
from parser_field_router import approved_input, snapshot_key
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_runtime_receipt import validate_receipt


FAULT_SCOPES = {
    'process_exit': ('FIELD_LINUX_PARSER_TERMINAL_EXIT', 'terminal_exit_verified'),
    'local_disk_fault': ('FIELD_LINUX_PARSER_BLOCK_IO_ERROR', 'block_io_fault_verified'),
}
EXIT_SCOPE = 'LINUX_PARSER_PIDFD_EXIT'
DISK_SCOPE = 'LINUX_PARSER_EBS_BLOCK_DEVICE'
KMSG_SCOPE = 'LINUX_PARSER_KERNEL_BLOCK_IO'
NATIVE_HEADER = {'version', 'scope', 'event_id', 'nonce'}
EXIT_FIELDS = NATIVE_HEADER | {'runtime', 'boot_id', 'alive_checked_unix_ns', 'exit_observed_unix_ns', 'poll_mask'}
DISK_FIELDS = NATIVE_HEADER | {'boot_id', 'mount_sha256', 'observation_unix_ns', 'monotonic_ns', 'device'}
KMSG_FIELDS = NATIVE_HEADER | {'boot_id', 'mount_sha256', 'records_base64', 'observation_unix_ns', 'monotonic_ns'}
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'capture_sha256', 'event_id', 'nonce', 'chain_key',
                   'placement_approval_sha256', 'writer_journal_approval_sha256',
                   'observer_clock_uncertainty_ms', 'fault'}
DISK_DEVICE_FIELDS = {'name', 'disk_name', 'device_major', 'device_minor', 'diskseq',
                      'ebs_nvme_volume_id', 'start_sector', 'sectors'}
RUNTIME_FIELDS = ('provider_ids', 'pod_ips', 'runtime_receipt_sha256')
MAX_RECORDS = 128
MAX_RECORD_BYTES = 4096
MAX_KERNEL_CAPTURE_BYTES = 1 << 20
NAMESPACE = r'nvme[0-9]+n[0-9]+'
KMSG_HEADER = re.compile(rb'([0-9]{1,6}),([0-9]{1,20}),([0-9]{1,20}),-')
NATIVE_ERROR = re.compile(
    rb'(?:blk_update_request: )?(?:I/O|critical medium|critical target|critical nexus) error, dev '
    rb'(nvme[0-9]+n[0-9]+), sector ([0-9]{1,20}) op 0x([12]):\((WRITE|FLUSH)\) flags 0x[0-9A-Fa-f]+'
    rb' phys_seg [0-9]+(?: prio class [0-9]+)?'
)


def times(value):
    require(isinstance(value, list) and len(value) == 2 and uint(value[0], 1) and uint(value[1], value[0]),
            'FIELD_TERMINAL_CLOCK')
    return value


def native_header(document, expected, scope, approval):
    require(fields(document, expected) and uint(document['version'], 1, 1) and document['scope'] == scope
            and all(document[key] == approval[key] for key in ('event_id', 'nonce')), 'FIELD_TERMINAL_NATIVE_HEADER')


def artifact(base, entry, limit=MAX_POLICY_BYTES):
    path, pin = approved_input(base, entry)
    return pinned_json(path, pin, limit)


def parser_periods(capture, sides, placement, bindings, receipts):
    require(all(fields(placement.get(key), {'old', 'new'}) for key in RUNTIME_FIELDS)
            and placement['provider_ids']['old'] != placement['provider_ids']['new']
            and placement['pod_ips']['old'] != placement['pod_ips']['new'], 'FIELD_TERMINAL_PLACEMENT')
    clock = sides['old']['clock_uncertainty_ms']
    initial = runtime_period_for_wire(bindings['old'], capture['old']['opening']['config'], clock)
    wires = capture['old_return'].values()
    require(all(wire.get('status') is not None for wire in wires), 'FIELD_TERMINAL_OLD_RETURN')
    periods = [runtime_period_for_wire(bindings['old'], wire, clock) for wire in wires]
    require(periods and all(period == periods[0] for period in periods), 'FIELD_TERMINAL_OLD_RETURN')
    returned = periods[0]
    original_runtime, returned_runtime = (receipts[period['before_sha256']] for period in (initial, returned))
    require(initial['before_sha256'] == placement['runtime_receipt_sha256']['old']
            and all(period['tls_peer_ip'] == placement['pod_ips']['old'] for period in (initial, returned))
            and initial['tls_peer_port'] == returned['tls_peer_port']
            and all(original_runtime[key] == returned_runtime[key] for key in ('role', 'machine', 'executable', 'listener'))
            and original_runtime['process']['boot_id'] == returned_runtime['process']['boot_id'],
            'FIELD_TERMINAL_RETURNED_OWNER_IDENTITY')
    return initial, original_runtime, returned, returned_runtime


def observation_windows(capture, report, sides):
    lower, upper = sampler_origin(capture, sides)
    event = capture['event']
    arm_ms, ack_ms = event['armed_ms'], event['acknowledged_ms']
    first = next((row for row in report['observations']['new']['samples']
                  if row['result'] == 'QUALIFIED' and row['started_ms'] >= ack_ms), None)
    require(first is not None, 'FIELD_TERMINAL_NEW_OWNER_UNWITNESSED')
    return (upper + (arm_ms + 1) * NS_PER_MS, lower + ack_ms * NS_PER_MS,
            upper + (first['started_ms'] + first['sample_elapsed_ms'] + 1) * NS_PER_MS,
            lower + report['old_return']['started_ms'] * NS_PER_MS)


def prove_exit(base, approval, capture, candidate, original, returned, brackets):
    fault = approval['fault']
    require(fields(fault, {'exit'}), 'FIELD_TERMINAL_EXIT_INPUTS')
    raw = artifact(base, fault['exit'])
    native_header(raw, EXIT_FIELDS, EXIT_SCOPE, approval)
    initial, old_runtime = original
    later, new_runtime = returned
    runtime = validate_receipt(raw['runtime'], candidate, approval['manifest_sha256'])
    require(all(runtime[key] == old_runtime[key] for key in ('process', 'role', 'machine', 'executable', 'listener'))
            and raw['boot_id'] == runtime['process']['boot_id']
            and instance_key(old_runtime) != instance_key(new_runtime)
            and new_runtime['process']['start_ticks'] > old_runtime['process']['start_ticks'],
            'FIELD_TERMINAL_PIDFD_IDENTITY')
    alive, exited = raw['alive_checked_unix_ns'], raw['exit_observed_unix_ns']
    arm, ack, _, _ = brackets
    margin = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    require(uint(alive, 1) and uint(exited, alive + 1)
            and raw['poll_mask'] in (select.POLLIN, select.POLLIN | select.POLLHUP)
            and type(raw['poll_mask']) is int
            and initial['opening_unix_ns'] <= runtime['observation_unix_ns'][0] <= runtime['observation_unix_ns'][1] <= alive
            and alive <= initial['closing_unix_ns']
            and arm <= alive - margin and alive - margin >= initial['opening_unix_ns']
            and exited + margin <= min(ack, later['opening_unix_ns']),
            'FIELD_TERMINAL_PIDFD_EXIT_WINDOW')
    require(fault['exit']['sha256'] == capture['event']['receipt']['fault_evidence_sha256'],
            'FIELD_TERMINAL_ACK_BINDING')
    return dict(fault_evidence_sha256=fault['exit']['sha256'], exit_unix_ns=[alive - margin, exited + margin],
                restarted_runtime_receipt_sha256=later['before_sha256'])


def validate_device(device):
    require(fields(device, DISK_DEVICE_FIELDS) and matches(NAMESPACE, device['disk_name'])
            and matches(re.escape(device['disk_name']) + r'(?:p[1-9][0-9]*)?', device['name'])
            and uint(device['device_major'], 1, (1 << 32) - 1) and uint(device['device_minor'], 0, (1 << 32) - 1)
            and uint(device['diskseq'], 1) and matches(EBS_VOLUME, device['ebs_nvme_volume_id'])
            and uint(device['start_sector']) and uint(device['sectors'], 1)
            and (device['start_sector'] == 0) == (device['disk_name'] == device['name']),
            'FIELD_TERMINAL_BLOCK_DEVICE')


def native_kernel_record(raw, device):
    """Read one original /dev/kmsg record and return a matching block failure."""
    if not isinstance(raw, bytes) or len(raw) > MAX_RECORD_BYTES:
        return None
    prefix, sep, body = raw.partition(b';')
    match = KMSG_HEADER.fullmatch(prefix)
    message = NATIVE_ERROR.fullmatch(body.rstrip(b'\n'))
    if not sep or match is None or message is None or int(match[1]) != 3:
        return None
    name, sector, opcode, operation = message.groups()
    if name != device['disk_name'].encode('ascii'):
        return None
    sector = int(sector)
    if (opcode, operation) == (b'1', b'WRITE'):
        if not device['start_sector'] <= sector < device['start_sector'] + device['sectors']:
            return None
    elif (opcode, operation) != (b'2', b'FLUSH'):
        return None
    sequence, usec = int(match[2]), int(match[3])
    if not uint(sequence, 1) or not uint(usec, 1):
        return None
    return dict(sequence=sequence, monotonic_ns=usec * 1000, operation=operation.decode('ascii'))


def host_clock(raw, uncertainty):
    wall = times(raw['observation_unix_ns'])
    mono = times(raw['monotonic_ns'])
    require(mono[1] - mono[0] <= wall[1] - wall[0] + 2 * uncertainty, 'FIELD_TERMINAL_BLOCK_CLOCK')
    # The sampler obtains UTC before the first CLOCK_MONOTONIC read and after the second.
    return wall[0] - mono[0] - uncertainty, wall[1] - mono[1] + uncertainty


def prove_disk(base, approval, capture, placement, candidate, original, brackets):
    fault = approval['fault']
    require(fields(fault, {'mount', 'before', 'kernel', 'held'}), 'FIELD_TERMINAL_BLOCK_INPUTS')
    require(placement.get('ebs_nvme_mounts_verified') is True
            and placement['mount_sha256']['old'] == fault['mount']['sha256'], 'FIELD_TERMINAL_BLOCK_MOUNT')
    mount = artifact(base, fault['mount'])
    _, old_runtime = original
    runtime = validate_receipt(mount['runtime'], candidate, approval['manifest_sha256'])
    require(fields(mount, MOUNT_FIELDS | KV_FIELDS | {'ebs_nvme_volume_id'}) and uint(mount['version'], 3, 3)
            and mount['scope'] == 'LINUX_PARSER_STATE_MOUNT' and mount['chain_key'] == approval['chain_key']
            and all(runtime[key] == old_runtime[key] for key in ('process', 'role', 'machine', 'executable', 'listener'))
            and placement['volumes']['old'] == {'csi_driver': EBS_DRIVER, 'volume_handle': mount['ebs_nvme_volume_id']},
            'FIELD_TERMINAL_BLOCK_MOUNT')
    before, held = (artifact(base, fault[name]) for name in ('before', 'held'))
    raw = artifact(base, fault['kernel'], MAX_KERNEL_CAPTURE_BYTES)
    for phase in (before, held):
        native_header(phase, DISK_FIELDS, DISK_SCOPE, approval)
        validate_device(phase['device'])
        require(phase['device']['ebs_nvme_volume_id'] == mount['ebs_nvme_volume_id']
                and all(phase['device'][key] == mount[key] for key in ('device_major', 'device_minor')),
                'FIELD_TERMINAL_BLOCK_MOUNT')
    native_header(raw, KMSG_FIELDS, KMSG_SCOPE, approval)
    require(all(row['boot_id'] == runtime['process']['boot_id'] and row['mount_sha256'] == fault['mount']['sha256']
                for row in (before, raw, held)), 'FIELD_TERMINAL_BLOCK_BOOT')
    require(before['device'] == held['device'], 'FIELD_TERMINAL_BLOCK_DEVICE_CHANGED')
    require(fault['kernel']['sha256'] == capture['event']['receipt']['fault_evidence_sha256'],
            'FIELD_TERMINAL_ACK_BINDING')
    margin = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    origins = [host_clock(row, margin) for row in (before, raw, held)]
    oldest, latest = max(origin[0] for origin in origins), min(origin[1] for origin in origins)
    arm, ack, qualified, old_return = brackets
    pre, read, post = (row['observation_unix_ns'] for row in (before, raw, held))
    require(oldest <= latest and arm <= pre[0] - margin and pre[1] + margin <= read[0] - margin
            and read[1] + margin <= ack and qualified <= post[0] - margin and post[1] + margin <= old_return,
            'FIELD_TERMINAL_BLOCK_EVIDENCE_WINDOW')
    records = raw['records_base64']
    require(isinstance(records, list) and 1 <= len(records) <= MAX_RECORDS, 'FIELD_TERMINAL_BLOCK_RECORDS')
    accepted = []
    for encoded in records:
        require(isinstance(encoded, str) and len(encoded) <= 4 * ((MAX_RECORD_BYTES + 2) // 3),
                'FIELD_TERMINAL_BLOCK_RECORDS')
        event = native_kernel_record(base64.b64decode(encoded, validate=True), before['device'])
        require(event is not None and (not accepted or event['sequence'] > accepted[-1]['sequence']),
                'FIELD_TERMINAL_BLOCK_RECORDS')
        clock = event['monotonic_ns']
        require(before['monotonic_ns'][1] < clock <= raw['monotonic_ns'][1]
                and pre[1] + margin <= oldest + clock <= latest + clock <= read[1] + margin,
                'FIELD_TERMINAL_BLOCK_ERROR_WINDOW')
        accepted.append(event)
    return dict(fault_evidence_sha256=fault['kernel']['sha256'], native_error_count=len(accepted),
                native_operations=sorted({row['operation'] for row in accepted}),
                old_ebs_volume_id=before['device']['ebs_nvme_volume_id'], diskseq=before['device']['diskseq'])


def verify_terminal_fault(plan, pin, *, mode, capture, parser_release, sides, candidate, bindings, receipts, journal_units):
    require(mode in FAULT_SCOPES, 'FIELD_TERMINAL_MODE')
    scope, verified = FAULT_SCOPES[mode]
    plan = Path(plan)
    approval = pinned_json(plan, pin, MAX_POLICY_BYTES)
    report = parser_release['observation']
    placement = parser_release['placement']
    journal, writer = parser_release['writer_journal_interval'], parser_release['writer_checkpoints']
    require(report['scope'] == 'FIELD' and parser_release['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True
            and placement['parser_placement_verified'] is True and placement['parser_kv_mount_verified'] is True
            and writer['version'] == journal['version'] == 2 and writer['writer_checkpoint_evidence_verified'] is True
            and journal['writer_journal_verified'] is True and uint(journal['post_return_units'], 1)
            and digest(journal['evidence_sha256']), 'FIELD_TERMINAL_REQUIRES_PROVEN_TAKEOVER')
    expected = dict(manifest_sha256=parser_release['manifest_sha256'], capture_sha256=parser_release['capture_sha256'],
                    event_id=report['event_id'], nonce=capture['event']['nonce'], chain_key=report['chain_key'],
                    placement_approval_sha256=placement['approval_sha256'],
                    writer_journal_approval_sha256=journal['approval_sha256'])
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == scope
            and all(approval[key] == value for key, value in expected.items())
            and matches(r'[0-9a-f]{32}', approval['nonce']) and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000),
            'FIELD_TERMINAL_APPROVAL')
    old, new, continued = (writer['checkpoints'][name] for name in ('old', 'new', 'continued'))
    topic_id = old['topic_id']
    require(matches(r'[0-9a-f]{32}', topic_id) and topic_id != '0' * 32 and topic_id == new['topic_id'] == continued['topic_id']
            and snapshot_key(journal_units[0]['reference']) == snapshot_key(old['reference'])
            and snapshot_key(journal_units[-1]['reference']) == snapshot_key(continued['reference'])
            and all(continued[key] == journal_units[-1][key] for key in ('next_offset', 'unit_sha256')),
            'FIELD_TERMINAL_JOURNAL_ANCHORS')
    result = dict(version=1, scope=scope, approval_sha256=pin, manifest_sha256=expected['manifest_sha256'],
                  event_id=expected['event_id'], capture_sha256=expected['capture_sha256'], chain_key=expected['chain_key'],
                  topic_id=topic_id, evidence_interval_sha256=journal['evidence_sha256'])
    if approval['fault'] is None:
        return dict(result, verdict='INCONCLUSIVE', **{verified: False})
    require(isinstance(capture['event']['receipt'], dict), 'FIELD_TERMINAL_ACK_BINDING')
    initial, old_runtime, later, returned_runtime = parser_periods(capture, sides, placement, bindings, receipts)
    brackets = observation_windows(capture, report, sides)
    original = initial, old_runtime
    if mode == 'process_exit':
        evidence = prove_exit(plan.parent, approval, capture, candidate, original, (later, returned_runtime), brackets)
    else:
        evidence = prove_disk(plan.parent, approval, capture, placement, candidate, original, brackets)
    return dict(result, verdict='PASS', **{verified: True}, **evidence)
