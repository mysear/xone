"""Verify Parser and Router replicas for one independently approved field case."""

from pathlib import Path

from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_placement import KUBE_FIELDS, NODE_FIELDS, POD_FIELDS, ROLES as PARSER_ROLES, identifier, window
from parser_field_router import approved_input, replay_router_consumption, snapshot_key
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_kubernetes_placement import ROUTER_ROLES, ROUTER_SCOPE


PLAN_SCOPE = 'FIELD_PARSER_ROUTER_REPLICA_PLACEMENT_APPROVAL'
SCOPE = 'FIELD_PARSER_ROUTER_REPLICA_PLACEMENT'
PROVIDER_SCOPE = 'INDEPENDENT_ROUTER_NODE_INVENTORY'
DESIGN_SCOPE = 'per_chain_owner_and_router_replica_placement_across_independent_failure_domains'
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'parser_capture_sha256', 'event_id', 'nonce',
                   'parser_placement_approval_sha256', 'first_router_approval_sha256', 'second_router',
                   'before', 'after', 'infrastructure', 'observer_clock_uncertainty_ms', 'max_inventory_age_ms'}
WORKLOAD_FIELDS = POD_FIELDS - {'mount_path', 'claim_name', 'claim_uid', 'pv_name', 'pv_uid', 'csi_driver',
                                'volume_handle', 'attachment_uid'}
UNIQUE_WORKLOAD_KEYS = ('pod_uid', 'pod_ip', 'container_id', 'node_uid', 'provider_id', 'boot_id', 'zone')
NODE_IDENTITIES = ('node_name', 'node_uid', 'provider_id', 'boot_id')
NS_PER_MS = 1_000_000


def observed_inventory(root, pins):
    path, pin = approved_input(root, pins)
    return pinned_json(path, pin, MAX_POLICY_BYTES)


def workloads(document, cluster):
    require(fields(document, KUBE_FIELDS) and uint(document['version'], 1, 1)
            and document['scope'] == ROUTER_SCOPE and document['cluster_id'] == cluster
            and fields(document['instances'], ROUTER_ROLES), 'STAGE1_REPLICA_KUBERNETES')
    rows = document['instances']
    for row in rows.values():
        require(fields(row, WORKLOAD_FIELDS)
                and uint(row['container_restart_count'], 0, (1 << 31) - 1)
                and uint(row['container_started_unix_ns'], 1)
                and matches(r'[a-z][a-z0-9-]*://[a-f0-9]{64}', row['container_id'])
                and matches(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}', row['boot_id'])
                and all(identifier(row[field]) for field in WORKLOAD_FIELDS -
                        {'container_restart_count', 'container_started_unix_ns'}), 'STAGE1_REPLICA_WORKLOAD')
    require(all(rows['first'][key] != rows['second'][key] for key in UNIQUE_WORKLOAD_KEYS),
            'STAGE1_REPLICA_SHARED_WORKLOAD')
    return rows


def node_domains(document, cluster, instances):
    require(fields(document, {'version', 'scope', 'cluster_id', 'observation_unix_ns', 'nodes'})
            and uint(document['version'], 1, 1) and document['scope'] == PROVIDER_SCOPE
            and document['cluster_id'] == cluster and isinstance(document['nodes'], list)
            and len(document['nodes']) == len(ROUTER_ROLES)
            and all(fields(row, NODE_FIELDS) and all(identifier(value) for value in row.values())
                    for row in document['nodes']), 'STAGE1_REPLICA_PROVIDER_INVENTORY')
    nodes = {node['provider_id']: node for node in document['nodes']}
    require(nodes.keys() == {row['provider_id'] for row in instances.values()}, 'STAGE1_REPLICA_PROVIDER_BINDING')
    domains = {}
    for role, workload in instances.items():
        node = nodes[workload['provider_id']]
        require(all(node[key] == workload[key] for key in ('region', 'zone')), 'STAGE1_REPLICA_PROVIDER_BINDING')
        domains[role] = {key: node[key] for key in ('host_id', 'zone_id', 'region')}
    first, second = domains['first'], domains['second']
    require(first['region'] == second['region'] and all(first[key] != second[key] for key in ('host_id', 'zone_id')),
            'STAGE1_REPLICA_SHARED_PROVIDER_DOMAIN')
    return domains


def compare_node_inventories(placement, instances, domains):
    parsers = placement.get('parser_nodes')
    parser_domains = placement.get('domains')
    require(fields(parsers, set(PARSER_ROLES)) and fields(parser_domains, set(PARSER_ROLES)),
            'STAGE1_REPLICA_PARSER_PLACEMENT')
    for side, parser in parsers.items():
        physical = parser_domains[side]
        require(isinstance(parser, dict) and isinstance(physical, dict)
                and all(identifier(parser.get(key)) for key in (*NODE_IDENTITIES, 'region', 'zone'))
                and all(identifier(physical.get(key)) for key in ('region', 'host_id', 'zone_id')),
                'STAGE1_REPLICA_PARSER_PLACEMENT')
        for role, router in instances.items():
            domain = domains[role]
            require(domain['region'] == physical['region'] == parser['region'], 'STAGE1_REPLICA_REGION')
            # A shared worker must have one identity in both inventories. Distinct
            # VMs may share a physical host, but that host belongs to one zone.
            if any(parser[key] == router[key] for key in NODE_IDENTITIES):
                require(all(parser[key] == router[key] for key in (*NODE_IDENTITIES, 'zone'))
                        and physical['host_id'] == domain['host_id'], 'STAGE1_REPLICA_NODE_CONFLICT')
            if physical['host_id'] == domain['host_id']:
                require(physical['zone_id'] == domain['zone_id'], 'STAGE1_REPLICA_NODE_CONFLICT')


def bind_workloads(instances, before, after, inventory, routers, approval):
    from parser_field_release import instance_key, socket_key

    times, processes, sockets, peers = [], set(), set(), set()
    for role, (result, rows, receipts) in routers.items():
        runtime = result['runtime']
        first_receipt = receipts[0]
        pod = instances[role]
        require(pod['pod_ip'] == runtime['tls_peer_ip'] and pod['boot_id'] == first_receipt['process']['boot_id']
                and all(receipt.get('container_id') == pod['container_id'].split('://', 1)[1] for receipt in receipts)
                and pod['container_started_unix_ns'] <= first_receipt['observation_unix_ns'][0],
                'STAGE1_REPLICA_RUNTIME_PLACEMENT')
        processes.add(instance_key(first_receipt))
        sockets.add(socket_key(first_receipt))
        peers.add(runtime['tls_peer_sha256'])
        times.extend((rows[0]['started'], rows[-1]['ended']))
    require(len(processes) == len(sockets) == len(peers) == len(ROUTER_ROLES), 'STAGE1_REPLICA_ROUTER_REUSED')
    margin = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    budget = approval['max_inventory_age_ms'] * NS_PER_MS
    low, high = min(times), max(times)
    for snapshot in (before, inventory):
        start, end = window(snapshot)
        require(low - budget <= start - margin <= end + margin <= low, 'STAGE1_REPLICA_INVENTORY_WINDOW')
    start, end = window(after)
    require(high <= start - margin <= end + margin <= high + budget, 'STAGE1_REPLICA_INVENTORY_WINDOW')


def verify_replica_placement(approval_path, pin, *, capture, parser_release, units, sides, candidate,
                             parser_instances, first_router):
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, pin, MAX_POLICY_BYTES)
    placement = parser_release.get('placement')
    report = parser_release['observation']
    first, _, _ = first_router
    require(isinstance(placement, dict) and placement.get('scope') == 'FIELD_PARSER_PLACEMENT'
            and placement.get('parser_placement_verified') is True
            and placement.get('parser_kv_mount_verified') is True, 'STAGE1_REPLICA_PARSER_PLACEMENT')
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == PLAN_SCOPE
            and approval['manifest_sha256'] == parser_release['manifest_sha256']
            and approval['parser_capture_sha256'] == parser_release['capture_sha256']
            and approval['event_id'] == report['event_id'] and approval['nonce'] == capture['event']['nonce']
            and approval['parser_placement_approval_sha256'] == placement['approval_sha256']
            and approval['first_router_approval_sha256'] == first['approval_sha256']
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and uint(approval['max_inventory_age_ms'], 1, 3_600_000), 'STAGE1_REPLICA_APPROVAL')
    root, cluster = approval_path.parent, placement['cluster_id']
    before, after, inventory = (observed_inventory(root, approval[name]) for name in ('before', 'after', 'infrastructure'))
    instances = workloads(before, cluster)
    require(instances == workloads(after, cluster), 'STAGE1_REPLICA_PLACEMENT_CHANGED')
    domains = node_domains(inventory, cluster, instances)
    compare_node_inventories(placement, instances, domains)
    second_plan, second_pin = approved_input(root, approval['second_router'])
    require(second_pin != first['approval_sha256'], 'STAGE1_REPLICA_ROUTER_REUSED')
    second_router = replay_router_consumption(second_plan, second_pin, capture, parser_release, units, sides, candidate,
                                             parser_instances)
    second, _, _ = second_router
    require(all(result['router_consumption_verified'] is True and result['router_native_topic_identity_verified'] is True
                for result in (first, second))
            and digest(first['evidence_interval_sha256'])
            and first['capture_sha256'] != second['capture_sha256']
            and all(first[key] == second[key] for key in ('kafka_topic_id', 'kafka_topic_sha256', 'evidence_interval_sha256'))
            and snapshot_key(first['checkpoints']) == snapshot_key(second['checkpoints']),
            'STAGE1_REPLICA_ROUTER_JOURNAL')
    routers = dict(first=first_router, second=second_router)
    bind_workloads(instances, before, after, inventory, routers, approval)
    return dict(version=1, scope=SCOPE, verdict='PASS', approval_sha256=pin,
                manifest_sha256=parser_release['manifest_sha256'], event_id=report['event_id'], chain_key=report['chain_key'],
                parser_capture_sha256=parser_release['capture_sha256'], parser_placement_approval_sha256=placement['approval_sha256'],
                kafka_topic_id=first['kafka_topic_id'], kafka_topic_sha256=first['kafka_topic_sha256'],
                evidence_interval_sha256=first['evidence_interval_sha256'],
                router_accepted_sockets_verified=all(result.get('router_accepted_sockets_verified') is True
                                                     for result in (first, second)),
                router_approvals={role: result[0]['approval_sha256'] for role, result in routers.items()},
                inventory_sha256={key: approval[key]['sha256'] for key in ('before', 'after', 'infrastructure')},
                router_domains=domains, parser_cluster_id=placement['cluster_id'],
                parser_nodes=placement['parser_nodes'], parser_domains=placement['domains'],
                parser_container_ids=placement.get('container_ids', {}))
