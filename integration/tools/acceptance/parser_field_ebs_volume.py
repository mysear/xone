"""Bind an AWS EBS data volume detach and reattach to a retained Parser takeover."""

from pathlib import Path

from parser_ebs_volume_evidence import describe_volumes, verify_data_devices, volume_lifecycle_actions
from parser_ec2_node_evidence import describe_nodes
from parser_field_ec2_node import (
    APPROVAL_FIELDS, MAX_AUDIT_BYTES, MAX_DESCRIBE_BYTES, bind_old_return, read_provider_input,
    target_instances, verify_provider_windows,
)
from parser_field_evidence import fields, matches, require, uint
from parser_field_fault import NS_PER_MS, sampler_origin
from parser_field_placement import EBS_DRIVER, EBS_VOLUME
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json


SCOPE = 'FIELD_EBS_VOLUME_DETACH_ATTACH'
LABEL = 'FIELD_EBS_VOLUME'
PHASES = ('before', 'detached', 'held', 'resumed')
INPUT_SCOPES = {'volumes': 'AWS_EC2_DESCRIBE_VOLUMES', 'instances': 'AWS_EC2_DESCRIBE_INSTANCES'}


def volume_targets(placement):
    volumes = placement['volumes']
    require(fields(volumes, {'old', 'new'}) and all(
        fields(volume, {'csi_driver', 'volume_handle'}) and volume['csi_driver'] == EBS_DRIVER
        and matches(EBS_VOLUME, volume['volume_handle']) for volume in volumes.values()),
        'FIELD_EBS_VOLUME_CSI')
    ids = {role: volume['volume_handle'] for role, volume in volumes.items()}
    require(ids['old'] != ids['new'], 'FIELD_EBS_VOLUME_CSI')
    return ids


def read_phase(root, inputs, approval):
    require(fields(inputs, INPUT_SCOPES.keys()), 'FIELD_EBS_VOLUME_PHASE')
    observations, windows, hashes = {}, [], {}
    for kind, scope in INPUT_SCOPES.items():
        pin = inputs[kind]
        observations[kind], window = read_provider_input(root, pin, approval, scope, 'observation_unix_ns',
                                                         MAX_DESCRIBE_BYTES, label=LABEL)
        windows.append(window)
        hashes[kind] = pin['sha256']
    return observations, [min(row[0] for row in windows), max(row[1] for row in windows)], hashes


def verify_observed_owners(capture, report, sides, times, uncertainty, qualified):
    require(all(row['result'] != 'QUALIFIED' for row in report['observations']['new']['samples'][:qualified]),
            'FIELD_EBS_VOLUME_EARLY_NEW_OWNER')
    lower, upper = sampler_origin(capture, sides)
    detached = times['detached'][1] + uncertainty
    held = times['held'][0] - uncertainty
    for row in report['observations']['old']['samples']:
        started = lower + row['started_ms'] * NS_PER_MS
        finished = upper + (row['started_ms'] + row['sample_elapsed_ms'] + 1) * NS_PER_MS
        if started <= held and finished >= detached:
            require(row['ready'] is not True and row['ready_after'] is not True,
                    'FIELD_EBS_VOLUME_OLD_READY_WHILE_DETACHED')


def verify_audit_covers_return(capture, sides, audit_window, uncertainty):
    _, upper = sampler_origin(capture, sides)
    finished = max(wire['finished_ms']
                   for group in (capture['old_return'], capture['old']['closing'], capture['new']['closing'])
                   for wire in group.values() if wire is not None)
    require(audit_window[1] >= upper + (finished + 1) * NS_PER_MS + uncertainty,
            'FIELD_EBS_VOLUME_AUDIT_COVERAGE')


def verify_ebs_volume_fault(approval_path, approval_sha256, capture, report, manifest_sha256, capture_sha256, sides,
                            placement, writer_journal, old_periods, runtime_receipts):
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True,
            'FIELD_EBS_VOLUME_REQUIRES_BOUND_TAKEOVER')
    require(placement['version'] == 2 and placement['parser_placement_verified'] is True
            and placement['parser_kv_mount_verified'] is True and placement.get('ebs_nvme_mounts_verified') is True
            and writer_journal.get('writer_journal_verified') is True
            and uint(writer_journal.get('post_return_units'), 1),
            'FIELD_EBS_VOLUME_REQUIRES_NVME_PLACEMENT_AND_JOURNAL')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    event = capture['event']
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == manifest_sha256 and approval['capture_sha256'] == capture_sha256
            and approval['placement_approval_sha256'] == placement['approval_sha256']
            and approval['writer_journal_approval_sha256'] == writer_journal['approval_sha256']
            and approval['event_id'] == report['event_id'] and approval['nonce'] == event['nonce']
            and approval['chain_key'] == report['chain_key'] and approval['cluster_id'] == placement['cluster_id']
            and matches(r'[0-9]{12}', approval['account_id'])
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and fields(approval['phases'], set(PHASES)), 'FIELD_EBS_VOLUME_APPROVAL')
    region, targets = target_instances(placement)
    ids = volume_targets(placement)
    root = approval_path.parent
    addresses, devices, attached_at, times, hashes = {}, {}, {}, {}, {}
    for phase in PHASES:
        raw, times[phase], hashes[phase] = read_phase(root, approval['phases'][phase], approval)
        addresses[phase] = describe_nodes(raw['instances'], approval['account_id'], targets, old_state='running')
        devices[phase], attached_at[phase] = describe_volumes(
            raw['volumes'], targets, ids, old_detached=phase in ('detached', 'held'))
        verify_data_devices(raw['instances'], targets, ids, devices[phase])
    require(len({value for inputs in hashes.values() for value in inputs.values()}) == 2 * len(PHASES),
            'FIELD_EBS_VOLUME_DUPLICATE_PHASE')
    require(devices['before'] == devices['resumed']
            and all(row['new'] == devices['before']['new'] for row in devices.values())
            and all(row['new'] == attached_at['before']['new'] for row in attached_at.values()),
            'FIELD_EBS_VOLUME_ATTACHMENT_CHANGED')
    require(event['receipt'] is not None and hashes['detached']['volumes'] == event['receipt']['fault_evidence_sha256'],
            'FIELD_EBS_VOLUME_ACK_BINDING')
    raw_audit, audit_window = read_provider_input(root, approval['audit'], approval, 'AWS_CLOUDTRAIL_MANAGEMENT_AUDIT',
                                                  'covered_unix_ns', MAX_AUDIT_BYTES, label=LABEL)
    uncertainty = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    verify_audit_covers_return(capture, sides, audit_window, uncertainty)
    actions = volume_lifecycle_actions(raw_audit, approval['account_id'], region, targets, ids, devices['before'],
                                       covered_unix_ns=audit_window)
    qualified = verify_provider_windows(tuple(times[phase] for phase in PHASES), audit_window,
                                        (actions['detach']['unix_ns'], actions['attach']['unix_ns']),
                                        capture, report, sides, uncertainty, label=LABEL)
    require(all(when <= times['before'][1] + uncertainty for when in attached_at['before'].values())
            and actions['attach']['unix_ns'] - uncertainty <= attached_at['resumed']['old']
            <= times['resumed'][1] + uncertainty
            and attached_at['before']['old'] < attached_at['resumed']['old'], 'FIELD_EBS_VOLUME_ATTACHMENT_CLOCK')
    verify_observed_owners(capture, report, sides, times, uncertainty, qualified)
    require(all(placement['pod_ips'][role] in addresses['before'][role] for role in ('old', 'new')),
            'FIELD_EBS_VOLUME_PREFLIGHT_ADDRESS')
    sample = capture['new']['samples'][qualified]
    require(all(sample[key] is not None and sample[key].get('tls_peer_ip') in addresses['held']['new']
                for key in ('status', 'status_after')), 'FIELD_EBS_VOLUME_SURVIVOR_ADDRESS')
    returned = bind_old_return(capture, sides, placement, old_periods, runtime_receipts, addresses['resumed']['old'],
                               same_boot=True, label=LABEL)
    return dict(version=1, scope=SCOPE, approval_sha256=approval_sha256, volume_fault_execution_verified=True,
                faulted_volume_id=ids['old'], survivor_volume_id=ids['new'], region=region, observation_unix_ns=times,
                receipt_sha256=hashes, audit_sha256=approval['audit']['sha256'], actions=actions,
                attachment_unix_ns=attached_at,
                returned_runtime_receipt_sha256=returned)
