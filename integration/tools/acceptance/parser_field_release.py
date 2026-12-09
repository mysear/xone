#!/usr/bin/env python3
"""Bind retained FIELD Parser responses to approved instances of a Linux candidate release."""

import argparse
import json
from pathlib import Path
import sys

from parser_build_manifest import read_build_manifest
from parser_field_evidence import ACCEPTED_SOCKET_FIELDS, digest, fields, report_capture, require, uint
from parser_field_fault import verify_process_fault
from parser_field_journal import replay_committed_interval
from parser_field_placement import verify_parser_placement
from parser_field_sampler import MAX_CAPTURE_BYTES, MAX_POLICY_BYTES, pinned_json
from parser_field_takeover import RETURN_ROUTES, ROLES, read_policies, report_takeover
from parser_field_writer import verify_writer_checkpoints
from parser_runtime_receipt import listener_address, read_runtime_receipt, validate_accepted_socket


APPROVAL_FIELDS = {'version', 'capture_sha256', 'manifest_sha256', 'instances'}
PEER_FIELDS = ('tls_peer_sha256', 'tls_peer_ip', 'tls_peer_port')
PERIOD_FIELDS = set(PEER_FIELDS) | {'before_sha256', 'after_sha256'}
NS_PER_MS = 1_000_000


def instance_key(receipt):
    process = receipt['process']
    return tuple(process[key] for key in ('boot_id', 'pid_namespace', 'namespace_pid', 'start_ticks'))


def socket_key(receipt):
    process = receipt['process']
    return tuple(process[key] for key in ('boot_id', 'network_namespace', 'socket_inode'))


def owner_wires(capture, returned):
    for key in ('opening', 'closing'):
        yield capture[key]['config']
        if capture[key]['source_evidence'] is not None:
            yield capture[key]['source_evidence']
    for sample in capture['samples']:
        yield sample['status']
        if sample['status_after'] is not None:
            yield sample['status_after']
    if returned is not None:
        yield from returned.values()


def approved_periods(approval, receipts, role):
    require(isinstance(approval, list) and bool(approval), 'FIELD_RELEASE_INSTANCE_PERIODS')
    periods = []
    for row in approval:
        require(fields(row, PERIOD_FIELDS) and all(digest(row[key]) for key in ('tls_peer_sha256', 'before_sha256', 'after_sha256'))
                and isinstance(row['tls_peer_ip'], str) and uint(row['tls_peer_port'], 1, 65535),
                'FIELD_RELEASE_PERIOD_FIELDS')
        before = receipts.get(row['before_sha256'])
        after = receipts.get(row['after_sha256'])
        require(before is not None and after is not None and before['role'] == role == after['role'],
                'FIELD_RELEASE_RUNTIME_RECEIPTS')
        require(before['process'] == after['process'] and before['listener'] == after['listener'],
                'FIELD_RELEASE_RUNTIME_CHANGED')
        peer = listener_address(row['tls_peer_ip'])
        bound = listener_address(before['listener']['address'])
        require(str(peer) == row['tls_peer_ip'] and not peer.is_unspecified
                and (peer == bound or bound.is_unspecified and (bound.version == 6 or peer.version == 4))
                and row['tls_peer_port'] == before['listener']['port'], 'FIELD_RELEASE_RUNTIME_LISTENER')
        start, end = before['observation_unix_ns'][1], after['observation_unix_ns'][0]
        require(start < end, 'FIELD_RELEASE_RUNTIME_ORDER')
        periods.append((start, end, row, before))
    periods.sort(key=lambda period: period[0])
    require(all(previous[1] <= following[0] for previous, following in zip(periods, periods[1:])),
            'FIELD_RELEASE_OVERLAPPING_PERIODS')
    return periods


def ordered_responses(wires, clock):
    responses = sorted((wire for wire in wires if wire['status'] is not None),
                       key=lambda wire: (wire['started_ms'], wire['started_unix_ms'], wire['finished_ms'], wire['unix_ms']))
    for wire in responses:
        duration = wire['unix_ms'] - wire['started_unix_ms']
        require(duration >= 0 and abs(duration - (wire['finished_ms'] - wire['started_ms'])) <= clock + 2,
                'FIELD_RELEASE_WIRE_CLOCK')
    for previous, wire in zip(responses, responses[1:]):
        wall_gap = wire['started_unix_ms'] - previous['unix_ms']
        monotonic_gap = wire['started_ms'] - previous['finished_ms']
        require(min(wall_gap, monotonic_gap) >= 0 and abs(wall_gap - monotonic_gap) <= clock + 2,
                'FIELD_RELEASE_WIRE_CLOCK')
    return responses


def bind_instance(policy, capture, approval, receipts, *, returned=None):
    require(policy['scope'] == 'FIELD', 'FIELD_RELEASE_REQUIRES_FIELD_SCOPE')
    require(all(capture[key]['config']['status'] == 200 for key in ('opening', 'closing'))
            and any(sample['status']['status'] is not None for sample in capture['samples']),
            'FIELD_RELEASE_CONFIG_AND_STATUS_REQUIRED')
    if returned is not None:
        require(fields(returned, set(RETURN_ROUTES)) and all(wire['status'] is not None for wire in returned.values()),
                'FIELD_RELEASE_OLD_RETURN_RESPONSES_REQUIRED')
    role = 'rust-parser' if policy['chain_key'].startswith('solana:') else 'go-parser'
    return bind_runtime_wires(owner_wires(capture, returned), approval, receipts, role, policy['clock_uncertainty_ms'])


def bind_runtime_wires(wires, approval, receipts, role, clock):
    periods = approved_periods(approval, receipts, role)
    # Use the approved uncertainty for each host clock and the wire's ms rounding.
    margin = 2 * clock + 1
    used = set()
    observed_sockets = set()
    for wire in ordered_responses(wires, clock):
        require(all(key in wire for key in PEER_FIELDS), 'FIELD_RELEASE_MISSING_TLS_PEER')
        started, ended = wire['started_unix_ms'], wire['unix_ms']
        for index, (start, end, row, receipt) in enumerate(periods):
            if start <= (started - margin) * NS_PER_MS and (ended + margin) * NS_PER_MS <= end:
                require(all(row[key] == wire[key] for key in PEER_FIELDS), 'FIELD_RELEASE_TLS_PEER_MISMATCH')
                if not ACCEPTED_SOCKET_FIELDS.isdisjoint(wire):
                    require(ACCEPTED_SOCKET_FIELDS <= wire.keys() and uint(
                        wire['socket_observed_unix_ns'], started * NS_PER_MS, (ended + 1) * NS_PER_MS - 1),
                        'FIELD_RELEASE_ACCEPTED_SOCKET_TIME')
                    accepted = validate_accepted_socket(wire['accepted_socket'], receipt['process'],
                                                        wire['tls_peer_ip'], wire['tls_peer_port'])
                    key = (socket_key(receipt), accepted['socket_inode'], accepted['local']['address'],
                           accepted['local']['port'], accepted['remote']['address'], accepted['remote']['port'])
                    require(key not in observed_sockets, 'FIELD_RELEASE_ACCEPTED_SOCKET_REUSED')
                    observed_sockets.add(key)
                used.add(index)
                break
        else:
            raise ValueError('FIELD_RELEASE_RESPONSE_OUTSIDE_RUNTIME_PERIOD')
    require(bool(used) and len(used) == len(periods), 'FIELD_RELEASE_UNUSED_RUNTIME_PERIOD')
    return [dict(row, role=receipt['role'], executable_sha256=receipt['executable']['sha256'],
                 opening_unix_ns=start, closing_unix_ns=end) for start, end, row, receipt in periods]


def verify_release(args):
    process_fault = getattr(args, 'process_fault', None)
    ec2_node_fault = getattr(args, 'ec2_node_fault', None)
    ebs_volume_fault = getattr(args, 'ebs_volume_fault', None)
    zone_fault = getattr(args, 'zone_fault', None)
    process_exit = getattr(args, 'process_exit', None)
    local_disk_fault = getattr(args, 'local_disk_fault', None)
    router_consumption = getattr(args, 'router_consumption', None)
    replica_placement = getattr(args, 'replica_placement', None)
    capacity = getattr(args, 'capacity', None)
    dependencies = getattr(args, 'dependencies', None)
    archive_recovery = getattr(args, 'archive_recovery', None)
    kafka_recovery = getattr(args, 'kafka_recovery', None)
    postgres_recovery = getattr(args, 'postgres_recovery', None)
    native_faults = (process_fault, ec2_node_fault, ebs_volume_fault, zone_fault, process_exit, local_disk_fault)
    require(sum(value is not None for value in native_faults) <= 1,
            'FIELD_EC2_NODE_CONFLICTING_ACK')
    require(capacity is None or (args.mode == 'takeover' and zone_fault is not None and router_consumption is not None),
            'FIELD_CAPACITY_REQUIRES_ZONE_AND_ROUTER')
    require(dependencies is None or capacity is not None, 'FIELD_DEPENDENCIES_REQUIRE_CAPACITY')
    require(archive_recovery is None or (args.mode == 'takeover' and zone_fault is not None
                                        and router_consumption is not None), 'FIELD_ARCHIVE_REQUIRES_ZONE_AND_ROUTER')
    require(replica_placement is None or (args.mode == 'takeover' and getattr(args, 'placement', None) is not None
                                         and router_consumption is not None), 'STAGE1_REPLICA_REQUIRES_PLACEMENT_AND_ROUTER')
    require(kafka_recovery is None or (args.mode == 'takeover' and zone_fault is not None
                                      and router_consumption is not None), 'FIELD_KAFKA_RECOVERY_REQUIRES_ZONE_AND_ROUTER')
    require(postgres_recovery is None or (args.mode == 'takeover' and router_consumption is not None),
            'FIELD_POSTGRES_RECOVERY_REQUIRES_ROUTER')
    require((process_exit is None and local_disk_fault is None)
            or (args.mode == 'takeover' and getattr(args, 'placement', None) is not None and router_consumption is not None),
            'FIELD_TERMINAL_FAULT_REQUIRES_PLACEMENT_AND_ROUTER')
    candidate = read_build_manifest(args.manifest, args.manifest_sha256)
    receipts = {sha256: read_runtime_receipt(Path(path), sha256, candidate, args.manifest_sha256)
                for path, sha256 in args.runtime_receipt}
    require(len(receipts) == len(args.runtime_receipt), 'FIELD_RELEASE_DUPLICATE_RUNTIME_RECEIPT')
    approval = pinned_json(args.approval, args.approval_sha256, MAX_POLICY_BYTES)
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1)
            and approval['capture_sha256'] == args.capture_sha256
            and approval['manifest_sha256'] == args.manifest_sha256, 'FIELD_RELEASE_APPROVAL_BINDING')
    takeover = args.mode == 'takeover'
    names = set(ROLES) if takeover else {'parser'}
    require(fields(approval['instances'], names), 'FIELD_RELEASE_APPROVAL_INSTANCES')
    capture = pinned_json(args.capture, args.capture_sha256, (2 if takeover else 1) * MAX_CAPTURE_BYTES)
    if takeover:
        policy, sides = read_policies(args)
        report = report_takeover(policy, sides, capture, args.policy_sha256)
        captures = {side: capture[side] for side in ROLES}
        observations = report['observations']
        all_wires = (wire for side in ROLES
                     for wire in owner_wires(captures[side], capture['old_return'] if side == 'old' else None))
        ordered_responses(all_wires, min(side['clock_uncertainty_ms'] for side in sides.values()))
    else:
        policy = pinned_json(args.policy, args.policy_sha256, MAX_POLICY_BYTES)
        report = report_capture(policy, capture, args.policy_sha256)
        captures, sides, observations = {'parser': capture}, {'parser': policy}, {'parser': report}
    bindings = {}
    tls_peers = set()
    processes = set()
    sockets = set()
    parser_accepted_sockets_verified = True
    for side in sorted(names):
        require(not observations[side]['binding_errors'], 'FIELD_RELEASE_CAPTURE_IDENTITY')
        returned = capture['old_return'] if side == 'old' else None
        bindings[side] = bind_instance(sides[side], captures[side], approval['instances'][side], receipts,
                                       returned=returned)
        parser_accepted_sockets_verified &= all(ACCEPTED_SOCKET_FIELDS <= wire.keys()
                                                 for wire in owner_wires(captures[side], returned)
                                                 if wire['status'] is not None)
        side_peers = {period['tls_peer_sha256'] for period in bindings[side]}
        side_processes = {instance_key(receipts[period['before_sha256']]) for period in bindings[side]}
        side_sockets = {socket_key(receipts[period['before_sha256']]) for period in bindings[side]}
        require(tls_peers.isdisjoint(side_peers) and processes.isdisjoint(side_processes) and sockets.isdisjoint(side_sockets),
                'FIELD_RELEASE_TAKEOVER_INSTANCE_REUSED')
        tls_peers.update(side_peers)
        processes.update(side_processes)
        sockets.update(side_sockets)
        observations[side]['field_release_verified'] = True
    used = {period[key] for periods in bindings.values() for period in periods for key in ('before_sha256', 'after_sha256')}
    require(used == receipts.keys(), 'FIELD_RELEASE_UNREFERENCED_RUNTIME_RECEIPT')
    report['field_release_verified'] = True
    result = dict(version=1, scope='FIELD_PARSER_RELEASE_BINDING', approval_sha256=args.approval_sha256,
                  capture_sha256=args.capture_sha256, manifest_sha256=args.manifest_sha256, source=candidate['source'],
                  field_release_verified=True, parser_accepted_sockets_verified=parser_accepted_sockets_verified,
                  instances=bindings, observation=report)
    journal_units = None
    if takeover and process_fault is not None:
        plan, pin = process_fault
        result['process_fault'] = verify_process_fault(plan, pin, capture, report, args.manifest_sha256,
                                                      args.capture_sha256, sides, candidate, bindings['old'], receipts)
        report['fault_execution_verified'] = True
        report['reason'] = 'WRITER_JOURNAL_AND_PHYSICAL_FAULT_DOMAINS_REQUIRED'
    if takeover and getattr(args, 'writer_checkpoints', None) is not None:
        plan, pin = args.writer_checkpoints
        result['writer_checkpoints'] = verify_writer_checkpoints(plan, pin, capture, report, args.manifest_sha256,
                                                                args.capture_sha256, sides)
    if takeover and getattr(args, 'writer_journal_interval', None) is not None:
        require('writer_checkpoints' in result, 'FIELD_JOURNAL_REQUIRES_WRITER_CHECKPOINTS')
        plan, pin = args.writer_journal_interval
        auditor = getattr(args, 'source_evidence_bin', None)
        if auditor is None:
            auditor = Path(args.manifest).absolute().parent / candidate['artifacts']['go-source-evidence']['path']
        result['writer_journal_interval'], journal_units = replay_committed_interval(
            plan, pin, result['writer_checkpoints'], capture, report, args.manifest_sha256, args.capture_sha256, sides,
            candidate=candidate, auditor=auditor, timeout=getattr(args, 'journal_audit_timeout', 120))
        if result['writer_journal_interval'].get('writer_journal_verified') is True:
            report['writer_journal_verified'] = True
            if report['fault_execution_verified']:
                report['reason'] = 'PHYSICAL_FAULT_DOMAINS_REQUIRED'
    if takeover and getattr(args, 'placement', None) is not None:
        plan, pin = args.placement
        result['placement'] = verify_parser_placement(plan, pin, capture, report, args.manifest_sha256,
                                                      args.capture_sha256, sides, candidate, bindings, receipts)
        report['parser_placement_verified'] = True
        report['parser_kv_mount_verified'] = result['placement']['parser_kv_mount_verified']
    if takeover and ec2_node_fault is not None:
        from parser_field_ec2_node import verify_ec2_node_fault

        require('placement' in result and 'writer_journal_interval' in result,
                'FIELD_EC2_NODE_REQUIRES_PLACEMENT_AND_JOURNAL')
        plan, pin = ec2_node_fault
        result['ec2_node_fault'] = verify_ec2_node_fault(
            plan, pin, capture, report, args.manifest_sha256, args.capture_sha256, sides,
            result['placement'], result['writer_journal_interval'], bindings['old'], receipts)
        report['node_fault_execution_verified'] = True
        report['fault_execution_verified'] = True
        report['reason'] = 'FAULT_DOMAIN_CAMPAIGN_AND_CAPACITY_REQUIRED'
    if takeover and ebs_volume_fault is not None:
        from parser_field_ebs_volume import verify_ebs_volume_fault

        require('placement' in result and 'writer_journal_interval' in result,
                'FIELD_EBS_VOLUME_REQUIRES_NVME_PLACEMENT_AND_JOURNAL')
        plan, pin = ebs_volume_fault
        result['ebs_volume_fault'] = verify_ebs_volume_fault(
            plan, pin, capture, report, args.manifest_sha256, args.capture_sha256, sides,
            result['placement'], result['writer_journal_interval'], bindings['old'], receipts)
        report['volume_fault_execution_verified'] = True
        report['fault_execution_verified'] = True
        report['reason'] = 'FAULT_DOMAIN_CAMPAIGN_AND_CAPACITY_REQUIRED'
    if takeover and zone_fault is not None:
        from parser_field_zone import verify_zone_fault

        require('placement' in result and 'writer_journal_interval' in result,
                'FIELD_ZONE_REQUIRES_PLACEMENT_AND_JOURNAL')
        plan, pin = zone_fault
        result['zone_fault'] = verify_zone_fault(
            plan, pin, capture, report, args.manifest_sha256, args.capture_sha256, sides,
            result['placement'], result['writer_journal_interval'], bindings['old'], receipts)
        report['zone_fault_execution_verified'] = True
        report['fault_execution_verified'] = True
        report['reason'] = 'FAULT_DOMAIN_CAMPAIGN_AND_CAPACITY_REQUIRED'
    if takeover and router_consumption is not None:
        from parser_field_router import replay_router_consumption

        require(journal_units is not None, 'FIELD_ROUTER_REQUIRES_COMMITTED_JOURNAL')
        plan, pin = router_consumption
        parser_instances = [(instance_key(receipt), socket_key(receipt)) for receipt in receipts.values()]
        router_replay = replay_router_consumption(
            plan, pin, capture, result, journal_units, sides, candidate, parser_instances)
        result['router_consumption'], router_samples, router_receipts = router_replay
        report['router_consumption_verified'] = True
        report['router_native_topic_identity_verified'] = result['router_consumption']['router_native_topic_identity_verified']
        if replica_placement is not None:
            from parser_stage1_field_placement import verify_replica_placement

            plan, pin = replica_placement
            result['replica_placement'] = verify_replica_placement(
                plan, pin, capture=capture, parser_release=result, units=journal_units, sides=sides, candidate=candidate,
                parser_instances=parser_instances, first_router=router_replay)
        if kafka_recovery is not None:
            from parser_field_kafka import verify_field_kafka

            plan, pin = kafka_recovery
            result['kafka_recovery'] = verify_field_kafka(
                plan, pin, result, journal_units, capture_nonce=capture['event']['nonce'])
        if postgres_recovery is not None:
            from parser_field_postgres import verify_postgres_recovery

            plan, pin = postgres_recovery
            result['postgres_recovery'] = verify_postgres_recovery(
                plan, pin, parser_release=result, capture=capture, sides=sides, journal_units=journal_units)
        for mode, approved in (('process_exit', process_exit), ('local_disk_fault', local_disk_fault)):
            if approved is None:
                continue
            from parser_field_terminal_fault import verify_terminal_fault

            plan, pin = approved
            result[mode] = verify_terminal_fault(
                plan, pin, mode=mode, parser_release=result, capture=capture, sides=sides,
                candidate=candidate, bindings=bindings, receipts=receipts, journal_units=journal_units)
            if result[mode]['verdict'] == 'PASS':
                report['fault_execution_verified'] = True
                report['reason'] = 'FAULT_DOMAIN_CAMPAIGN_AND_CAPACITY_REQUIRED'
    if capacity is not None:
        from parser_field_capacity import verify_field_capacity

        plan, pin = capacity
        result['capacity'] = verify_field_capacity(
            plan, pin, parser_release=result, candidate=candidate, capture=capture, sides=sides, runtime_receipts=receipts,
            router_runtime_receipts=router_receipts, router_samples=router_samples, journal_units=journal_units)
    if dependencies is not None:
        from parser_field_dependencies import verify_field_dependencies

        plan, pin = dependencies
        result['dependencies'] = verify_field_dependencies(plan, pin, result, journal_units)
    if archive_recovery is not None:
        from parser_field_archive import verify_archive_recovery

        plan, pin = archive_recovery
        result['archive_recovery'] = verify_archive_recovery(
            plan, pin, parser_release=result, candidate=candidate, capture=capture,
            journal_units=journal_units, parser_instances=parser_instances)
    return result


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    commands = cli.add_subparsers(dest='mode', required=True)
    sample = commands.add_parser('sample')
    takeover = commands.add_parser('takeover')
    execution = takeover.add_mutually_exclusive_group()
    execution.add_argument('--process-fault', nargs=2, metavar=('APPROVAL', 'SHA256'),
                           help='bind observed Linux process suspension and recovery to this takeover')
    execution.add_argument('--ec2-node-fault', nargs=2, metavar=('APPROVAL', 'SHA256'),
                           help='bind approved EC2 stop/start audit and independent node observations')
    execution.add_argument('--ebs-volume-fault', nargs=2, metavar=('APPROVAL', 'SHA256'),
                           help='bind approved EBS volume detach/attach and independent provider observations')
    execution.add_argument('--zone-fault', nargs=2, metavar=('APPROVAL', 'SHA256'),
                           help='bind observed zonal network isolation or an independently witnessed provider outage')
    execution.add_argument('--process-exit', nargs=2, metavar=('APPROVAL', 'SHA256'),
                           help='reverify a witnessed Parser process exit and fenced replacement')
    execution.add_argument('--local-disk-fault', nargs=2, metavar=('APPROVAL', 'SHA256'),
                           help='reverify native block I/O errors on the active Parser disk and independent takeover')
    takeover.add_argument('--writer-checkpoints', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='bind independent PostgreSQL and Kafka checkpoint observations to this capture')
    takeover.add_argument('--writer-journal-interval', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='reverify every committed Kafka unit between the bound checkpoints')
    takeover.add_argument('--source-evidence-bin', type=Path,
                          help='candidate Go source-evidence executable for retained raw Kafka units')
    takeover.add_argument('--router-consumption', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='bind a surviving Router view and cursor to the committed takeover interval')
    takeover.add_argument('--placement', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='bind Parser deployment and mounted volume placement to this takeover')
    takeover.add_argument('--replica-placement', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='reverify two physically separated Router runtimes and their common committed takeover interval')
    takeover.add_argument('--capacity', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='reverify live Kafka work and Parser/Router resource headroom during zonal isolation')
    takeover.add_argument('--dependencies', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='reverify Kafka ISR and PostgreSQL primary headroom during the same observed workload')
    takeover.add_argument('--kafka-recovery', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='reverify native Kafka partition and KRaft recovery for this zonal exercise')
    takeover.add_argument('--postgres-recovery', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='reverify PostgreSQL promotion and isolated backup restore against the committed journal')
    takeover.add_argument('--archive-recovery', nargs=2, metavar=('APPROVAL', 'SHA256'),
                          help='reverify a Router restore from the archive and Kafka within the observed isolation')
    for name in ROLES:
        takeover.add_argument(f'--{name}-policy', required=True, type=Path)
    for command in (sample, takeover):
        for name in ('policy', 'capture', 'manifest', 'approval'):
            command.add_argument(f'--{name}', required=True, type=Path)
            command.add_argument(f'--{name}-sha256', required=True)
        command.add_argument('--runtime-receipt', required=True, action='append', nargs=2, metavar=('FILE', 'SHA256'))
    args = cli.parse_args()
    try:
        report = verify_release(args)
    except (OSError, ValueError, RecursionError) as error:
        # Only print locally defined validation codes. File names and captured data may be private.
        reason = str(error)
        prefixes = ('FIELD_RELEASE_', 'FIELD_FAULT_', 'FIELD_WRITER_', 'FIELD_JOURNAL_', 'FIELD_PLACEMENT_',
                    'FIELD_EC2_NODE_', 'FIELD_EBS_', 'FIELD_ZONE_', 'FIELD_AZ_OUTAGE_', 'FIELD_FIS_', 'FIELD_ROUTER_',
                    'FIELD_CAPACITY_', 'FIELD_CGROUP_', 'FIELD_DEPENDENCIES_', 'FIELD_DEPENDENCY_', 'FIELD_ARCHIVE_',
                    'FIELD_KAFKA_', 'FIELD_POSTGRES_', 'FIELD_TERMINAL_', 'STAGE1_REPLICA_')
        print(reason if reason.startswith(prefixes) else 'Field release inputs rejected.', file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2, allow_nan=False))
    return int(any(scope in report and report[scope]['verdict'] != 'PASS'
                   for scope in ('capacity', 'dependencies', 'archive_recovery', 'kafka_recovery',
                                 'postgres_recovery', 'process_exit', 'local_disk_fault')))


if __name__ == '__main__':
    sys.exit(main())
