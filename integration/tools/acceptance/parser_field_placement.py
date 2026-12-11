"""Verify field Parser placement from Kubernetes, host and infrastructure observations."""

from pathlib import Path, PurePosixPath

from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_runtime_receipt import validate_receipt


ROLES = ('old', 'new')
NS_PER_MS = 1_000_000
APPROVAL_FIELDS = {'version', 'manifest_sha256', 'capture_sha256', 'event_id', 'nonce', 'max_inventory_age_ms',
                   'observer_clock_uncertainty_ms', 'cluster_id', 'instances', 'pre', 'survivor',
                   'infrastructure', 'mounts'}
KUBE_FIELDS = {'version', 'scope', 'cluster_id', 'observation_unix_ns', 'instances'}
POD_FIELDS = {'namespace', 'pod_name', 'pod_uid', 'pod_ip', 'container', 'container_id', 'container_restart_count',
              'container_started_unix_ns', 'node_name', 'node_uid', 'provider_id', 'boot_id', 'region', 'zone',
              'mount_path', 'claim_name', 'claim_uid', 'pv_name', 'pv_uid', 'csi_driver', 'volume_handle',
              'attachment_uid'}
INFRA_FIELDS = {'version', 'scope', 'cluster_id', 'observation_unix_ns', 'nodes', 'volumes'}
NODE_FIELDS = {'provider_id', 'host_id', 'region', 'zone', 'zone_id'}
VOLUME_FIELDS = {'csi_driver', 'volume_handle', 'disk_id', 'storage_domain', 'provider_id', 'region', 'zone', 'zone_id'}
MOUNT_FIELDS = {'version', 'scope', 'runtime', 'state_path', 'mount_path', 'mount_id', 'mount_namespace',
                'device_major', 'device_minor', 'filesystem', 'observation_unix_ns', 'container_id'}
KV_FIELDS = {'chain_key', 'kv_lock_inode', 'kv_lock_kind'}
EBS_VOLUME = r'vol-(?:[a-f0-9]{8}|[a-f0-9]{17})'
EBS_DRIVER = 'ebs.csi.aws.com'


def identifier(value):
    return matches(r'[A-Za-z0-9][A-Za-z0-9._:/-]{0,255}', value)


def absolute_path(value):
    if not isinstance(value, str) or len(value) > 4096 or not value.startswith('/') or value.startswith('//') or '\0' in value:
        return False
    path = PurePosixPath(value)
    return str(path) == value and '..' not in path.parts


def approved_input(directory, entry):
    require(fields(entry, {'path', 'sha256'}) and isinstance(entry['path'], str) and bool(entry['path'])
            and digest(entry['sha256']), 'FIELD_PLACEMENT_INPUT')
    return pinned_json(directory / entry['path'], entry['sha256'], MAX_POLICY_BYTES)


def window(document):
    interval = document['observation_unix_ns']
    require(isinstance(interval, list) and len(interval) == 2 and uint(interval[0], 1)
            and uint(interval[1], interval[0]), 'FIELD_PLACEMENT_CLOCK')
    return interval


def deployment_snapshot(snapshot, cluster, sides):
    require(fields(snapshot, KUBE_FIELDS) and uint(snapshot['version'], 1, 1)
            and snapshot['scope'] == 'KUBERNETES_PARSER_PLACEMENT' and snapshot['cluster_id'] == cluster
            and fields(snapshot['instances'], sides), 'FIELD_PLACEMENT_KUBERNETES_SNAPSHOT')
    for row in snapshot['instances'].values():
        require(fields(row, POD_FIELDS) and absolute_path(row['mount_path']) and row['mount_path'] != '/'
                and uint(row['container_restart_count']) and uint(row['container_started_unix_ns'], 1)
                and matches(r'[a-z][a-z0-9-]*://[a-f0-9]{64}', row['container_id'])
                and matches(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}', row['boot_id'])
                and isinstance(row['pod_ip'], str)
                and all(identifier(row[key]) for key in POD_FIELDS - {'mount_path', 'pod_ip',
                    'container_restart_count', 'container_started_unix_ns'}), 'FIELD_PLACEMENT_KUBERNETES_INSTANCE')
    return snapshot['instances']


def infrastructure(document, cluster, placements):
    require(fields(document, INFRA_FIELDS) and uint(document['version'], 1, 1)
            and document['scope'] == 'INDEPENDENT_PARSER_INFRASTRUCTURE' and document['cluster_id'] == cluster,
            'FIELD_PLACEMENT_INFRASTRUCTURE')
    for name, names in (('nodes', NODE_FIELDS), ('volumes', VOLUME_FIELDS)):
        require(isinstance(document[name], list) and len(document[name]) == 2
                and all(fields(row, names) and all(identifier(value) for value in row.values()) for row in document[name]),
                'FIELD_PLACEMENT_INFRASTRUCTURE_ROWS')
    nodes = {row['provider_id']: row for row in document['nodes']}
    volumes = {(row['csi_driver'], row['volume_handle']): row for row in document['volumes']}
    domains = {}
    for role, pod in placements.items():
        node = nodes.get(pod['provider_id'])
        volume = volumes.get((pod['csi_driver'], pod['volume_handle']))
        require(node is not None and volume is not None
                and all(node[key] == volume[key] == pod[key] for key in ('provider_id', 'region', 'zone'))
                and node['zone_id'] == volume['zone_id'], 'FIELD_PLACEMENT_PROVIDER_MISMATCH')
        domains[role] = dict(host_id=node['host_id'], region=node['region'], zone_id=node['zone_id'],
                             disk_id=volume['disk_id'], storage_domain=volume['storage_domain'])
    old, new = (domains[role] for role in ROLES)
    require(old['region'] == new['region']
            and all(old[key] != new[key] for key in ('host_id', 'zone_id', 'disk_id', 'storage_domain')),
            'FIELD_PLACEMENT_SHARED_INFRASTRUCTURE')
    return domains


def runtime_period_for_wire(periods, wire, clock):
    margin = 2 * clock + 1
    for period in periods:
        if (period['opening_unix_ns'] <= (wire['started_unix_ms'] - margin) * NS_PER_MS
                and (wire['unix_ms'] + margin) * NS_PER_MS <= period['closing_unix_ns']
                and all(period[key] == wire[key] for key in ('tls_peer_ip', 'tls_peer_port', 'tls_peer_sha256'))):
            return period
    raise ValueError('FIELD_PLACEMENT_RUNTIME_PERIOD')


def bind_mount(raw, pod, approved, period, runtime, manifest_sha256, candidate, chain_key):
    version = raw.get('version') if isinstance(raw, dict) else None
    uses_kv_lock = uint(version, 2, 3)
    expected = MOUNT_FIELDS | KV_FIELDS if uses_kv_lock else MOUNT_FIELDS
    if version == 3:
        expected |= {'ebs_nvme_volume_id'}
    require(fields(raw, expected) and uint(version, 1, 3) and raw['scope'] == 'LINUX_PARSER_STATE_MOUNT'
            and uint(raw['mount_id'], 1) and uint(raw['mount_namespace'], 1)
            and uint(raw['device_major']) and uint(raw['device_minor'])
            and identifier(raw['filesystem']) and raw['filesystem'] not in ('tmpfs', 'ramfs', 'overlay', 'rootfs')
            and matches(r'[a-f0-9]{64}', raw['container_id'])
            and raw['container_id'] == pod['container_id'].split('://', 1)[1]
            and raw['state_path'] == approved['state_path'] and raw['mount_path'] == pod['mount_path']
            and PurePosixPath(raw['state_path']).is_relative_to(raw['mount_path']), 'FIELD_PLACEMENT_MOUNT')
    if uses_kv_lock:
        require(raw['chain_key'] == chain_key and uint(raw['kv_lock_inode'], 1)
                and raw['kv_lock_kind'] in ('FLOCK', 'POSIX'), 'FIELD_PLACEMENT_KV_LOCK')
    if version == 3:
        require(pod['csi_driver'] == EBS_DRIVER and matches(EBS_VOLUME, raw['ebs_nvme_volume_id'])
                and raw['ebs_nvme_volume_id'] == pod['volume_handle'], 'FIELD_PLACEMENT_EBS_NVME_VOLUME')
    actual = validate_receipt(raw['runtime'], candidate, manifest_sha256)
    require(all(actual[key] == runtime[key] for key in ('process', 'listener', 'role', 'executable', 'machine'))
            and pod['boot_id'] == runtime['process']['boot_id'] and pod['pod_ip'] == period['tls_peer_ip']
            and pod['container_started_unix_ns'] <= runtime['observation_unix_ns'][0],
            'FIELD_PLACEMENT_PROCESS_MISMATCH')
    started, ended = window(raw)
    native_start, native_end = actual['observation_unix_ns']
    require(period['opening_unix_ns'] <= started <= native_start <= native_end <= ended <= period['closing_unix_ns'],
            'FIELD_PLACEMENT_MOUNT_WINDOW')
    return uses_kv_lock


def verify_parser_placement(approval_path, approval_sha256, capture, report, manifest_sha256, capture_sha256, sides,
                            candidate, bindings, receipts):
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True,
            'FIELD_PLACEMENT_REQUIRES_BOUND_TAKEOVER')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 2)
            and approval['manifest_sha256'] == manifest_sha256 and approval['capture_sha256'] == capture_sha256
            and approval['event_id'] == report['event_id'] and approval['nonce'] == capture['event']['nonce']
            and matches(r'[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}', approval['cluster_id'])
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and uint(approval['max_inventory_age_ms'], 1, 3_600_000)
            and fields(approval['instances'], set(ROLES)),
            'FIELD_PLACEMENT_APPROVAL')
    requires_kv = approval['version'] == 2
    mount_names = (*ROLES, 'survivor') if requires_kv else ROLES
    require(fields(approval['mounts'], set(mount_names)), 'FIELD_PLACEMENT_APPROVAL')
    root, cluster = approval_path.parent, approval['cluster_id']
    pre, survivor, provider = (approved_input(root, approval[key]) for key in ('pre', 'survivor', 'infrastructure'))
    placed = deployment_snapshot(pre, cluster, set(ROLES))
    after = deployment_snapshot(survivor, cluster, {'new'})
    require(placed['new'] == after['new'], 'FIELD_PLACEMENT_SURVIVOR_CHANGED')
    old, new = (placed[role] for role in ROLES)
    require(old['region'] == new['region'] and all(old[key] != new[key] for key in (
        'pod_uid', 'pod_ip', 'container_id', 'node_uid', 'provider_id', 'boot_id', 'zone', 'claim_uid', 'pv_uid',
        'attachment_uid')) and (old['csi_driver'], old['volume_handle']) != (new['csi_driver'], new['volume_handle']),
        'FIELD_PLACEMENT_SHARED_KUBERNETES_RESOURCE')
    domains = infrastructure(provider, cluster, placed)

    mounts = {}
    periods = {}
    runtime_receipt_pins = {}
    for role in ROLES:
        selected = approval['instances'][role]
        require(fields(selected, {'pod_uid', 'state_path'}) and selected['pod_uid'] == placed[role]['pod_uid']
                and absolute_path(selected['state_path']), 'FIELD_PLACEMENT_APPROVED_INSTANCE')
        clock = sides[role]['clock_uncertainty_ms']
        period = runtime_period_for_wire(bindings[role], capture[role]['opening']['config'], clock)
        if role == 'old':
            first = capture[role]['samples'][0]
            require(all(runtime_period_for_wire(bindings[role], first[key], clock) == period
                        for key in ('status', 'status_after')), 'FIELD_PLACEMENT_INITIAL_RUNTIME_CHANGED')
        if role == 'new':
            require(runtime_period_for_wire(bindings[role], capture[role]['closing']['config'], clock) == period,
                    'FIELD_PLACEMENT_SURVIVOR_RUNTIME_CHANGED')
        periods[role] = period
        runtime_receipt_pins[role] = period['before_sha256']
    for name in mount_names:
        role = 'new' if name == 'survivor' else name
        period = periods[role]
        mounts[name] = approved_input(root, approval['mounts'][name])
        uses_kv_lock = bind_mount(mounts[name], placed[role], approval['instances'][role], period,
                                  receipts[period['before_sha256']], manifest_sha256, candidate, report['chain_key'])
        require(not requires_kv or uses_kv_lock, 'FIELD_PLACEMENT_KV_REQUIRED')
    if requires_kv:
        current_mount, survivor_mount = ({key: value for key, value in mounts[name].items()
                                         if key not in ('runtime', 'observation_unix_ns')}
                                        for name in ('new', 'survivor'))
        require(current_mount == survivor_mount, 'FIELD_PLACEMENT_SURVIVOR_KV_CHANGED')
    verify_inventory_times(pre, survivor, provider, mounts, capture, sides, approval)
    return dict(version=approval['version'], scope='FIELD_PARSER_PLACEMENT', approval_sha256=approval_sha256,
                parser_placement_verified=True, parser_kv_mount_verified=requires_kv, cluster_id=cluster, domains=domains,
                parser_nodes={role: {key: pod[key] for key in ('namespace', 'pod_name', 'pod_uid', 'node_name',
                                                               'node_uid', 'provider_id', 'boot_id', 'region', 'zone',
                                                               'container', 'container_id')}
                              for role, pod in placed.items()},
                ebs_nvme_mounts_verified=requires_kv and all(mount['version'] == 3 for mount in mounts.values()),
                provider_ids={role: pod['provider_id'] for role, pod in placed.items()},
                pod_ips={role: pod['pod_ip'] for role, pod in placed.items()},
                container_ids={role: pod['container_id'].split('://', 1)[1] for role, pod in placed.items()},
                volumes={role: {key: pod[key] for key in ('csi_driver', 'volume_handle')}
                         for role, pod in placed.items()},
                runtime_receipt_sha256=runtime_receipt_pins,
                inventory_sha256={key: approval[key]['sha256'] for key in ('pre', 'survivor', 'infrastructure')},
                mount_sha256={name: approval['mounts'][name]['sha256'] for name in mount_names})


def verify_inventory_times(pre, survivor, provider, mounts, capture, sides, approval):
    clock = {role: sides[role]['clock_uncertainty_ms'] + 1 for role in ROLES}
    opened = {role: capture[role]['opening']['config']['started_unix_ms'] for role in ROLES}
    closed = {role: max(wire['unix_ms'] for wire in capture[role]['closing'].values() if wire is not None)
              for role in ROLES}
    first_lower = min(opened[role] - clock[role] for role in ROLES) * NS_PER_MS
    first_upper = min(opened[role] + clock[role] for role in ROLES) * NS_PER_MS
    last_lower = max(closed[role] - clock[role] for role in ROLES) * NS_PER_MS
    last_upper = max(closed[role] + clock[role] for role in ROLES) * NS_PER_MS
    margin = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    budget = approval['max_inventory_age_ms'] * NS_PER_MS
    for document in (pre, provider, mounts['old'], mounts['new']):
        start, end = window(document)
        require(end + margin <= first_lower and first_upper - (start - margin) <= budget,
                'FIELD_PLACEMENT_PRE_CAPTURE_WINDOW')
    for document in (survivor, mounts.get('survivor')):
        if document is not None:
            start, end = window(document)
            require(start - margin >= last_upper and end + margin - last_lower <= budget,
                    'FIELD_PLACEMENT_SURVIVOR_WINDOW')
