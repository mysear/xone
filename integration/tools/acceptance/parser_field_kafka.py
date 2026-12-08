"""Reverify Kafka broker and KRaft leader recovery during a measured AZ isolation."""

from base64 import urlsafe_b64decode, urlsafe_b64encode
from ipaddress import ip_address, ip_network
from pathlib import Path

from parser_field_capacity_workload import isolation_window
from parser_field_dependencies import MAX_BROKER_ID, broker_ids, kafka_metrics
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_journal import ANCHOR_FIELDS, MAX_UNITS
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_fis_zone_evidence import INSTANCE_ID, describe_subnets, items


SCOPE = 'FIELD_PARSER_KAFKA_KRAFT_RECOVERY'
NATIVE_SCOPE = 'PARSER_KAFKA_TOPOLOGY_TAIL'
PHASES = ('before', 'held_open', 'held_close', 'resumed')
POLICY_FIELDS = {'version', 'scope', 'manifest_sha256', 'capture_sha256', 'chain_key', 'event_id', 'nonce',
                 'zone_approval_sha256', 'journal_approval_sha256', 'kafka_cluster_id', 'account_id',
                 'observer_clock_uncertainty_ms', 'max_observation_ms', 'max_phase_gap_ms', 'phases'}
CAPTURE_FIELDS = {'version', 'scope', 'chain_key', 'event_id', 'nonce', 'topic_sha256',
                  'observation_unix_ns', 'topology', 'tip'}
PLACEMENT_FIELDS = {'version', 'scope', 'account_id', 'vpc_id', 'event_id', 'nonce', 'observation_unix_ns',
                    'describe_instances', 'describe_subnets'}
MAX_INPUT_BYTES = 2 << 20
MAX_NODES = 128
MAX_TIME = (1 << 63) - 1
PRIVATE_V4 = tuple(map(ip_network, ('10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16')))


def read_input(parent, entry):
    require(fields(entry, {'path', 'sha256'}) and isinstance(entry['path'], str) and bool(entry['path'])
            and digest(entry['sha256']), 'FIELD_KAFKA_INPUT')
    return pinned_json(parent / entry['path'], entry['sha256'], MAX_INPUT_BYTES)


def observation_window(raw, policy):
    require(isinstance(raw, list) and len(raw) == 2 and uint(raw[0], 1, MAX_TIME)
            and uint(raw[1], raw[0] + 1, MAX_TIME)
            and raw[1] - raw[0] <= policy['max_observation_ms'] * NS_PER_MS, 'FIELD_KAFKA_OBSERVATION_CLOCK')
    clock = policy['observer_clock_uncertainty_ms'] * NS_PER_MS
    return raw[0] - clock, raw[1] + clock


def private_address(raw, code):
    require(isinstance(raw, str), code)
    try:
        address = ip_address(raw)
    except ValueError:
        raise ValueError(code) from None
    require(str(address) == raw and any(address in network for network in PRIVATE_V4), code)
    return address


def node_host(raw, code):
    require(isinstance(raw, str), code)
    try:
        ip_address(raw)
    except ValueError:
        require(len(raw) <= 253 and '.' in raw and all(
            matches(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?', label)
            for label in raw.split('.')), code)
        return raw
    return str(private_address(raw, code))


def cluster_uuid(raw):
    if not matches(r'[A-Za-z0-9_-]{22}', raw):
        return False
    value = urlsafe_b64decode(raw + '==')
    return any(value) and urlsafe_b64encode(value).decode('ascii').rstrip('=') == raw


def native_nodes(rows, *, voter=False):
    code = 'FIELD_KAFKA_VOTERS' if voter else 'FIELD_KAFKA_BROKERS'
    keys = {'id', 'host', 'port'} | ({'directory_id', 'log_end_offset', 'last_caught_up_unix_ms'} if voter else set())
    require(isinstance(rows, list) and 0 < len(rows) <= MAX_NODES, code)
    nodes = {}
    for node in rows:
        require(fields(node, keys) and uint(node['id'], 0, MAX_BROKER_ID)
                and uint(node['port'], 1, 65535) and node['id'] not in nodes, code)
        node_host(node['host'], code)
        if voter:
            require(matches(r'[0-9a-f]{32}', node['directory_id'])
                    and uint(node['log_end_offset'], -1, MAX_TIME)
                    and uint(node['last_caught_up_unix_ms'], -1, MAX_TIME), code)
        nodes[node['id']] = node
    require(list(nodes) == sorted(nodes) and len({node['host'] for node in rows}) == len(nodes), code)
    if voter:
        directories = [node['directory_id'] for node in rows if node['directory_id'] != '0' * 32]
        require(len(directories) == len(set(directories)), code)
    return nodes


def ec2_placement(raw, policy, zone):
    code = 'FIELD_KAFKA_EC2_PLACEMENT'
    require(fields(raw, PLACEMENT_FIELDS) and uint(raw['version'], 1, 1)
            and raw['scope'] == 'EC2_KAFKA_NODE_PLACEMENT' and raw['vpc_id'] == zone['vpc_id']
            and all(raw[key] == policy[key] for key in ('account_id', 'event_id', 'nonce')), code)
    subnets = describe_subnets(raw['describe_subnets'], policy['account_id'], zone['region'], zone['vpc_id'])
    affected = {subnet for subnet, (zone_id, _, _) in subnets.items() if zone_id == zone['zone_ids']['old']}
    require(affected == set(zone['target_subnets']), code)
    addresses, ids = {}, set()
    for reservation in items(raw['describe_instances'], 'Reservations', code):
        require(reservation.get('OwnerId') == policy['account_id'], code)
        for instance in items(reservation, 'Instances', code):
            instance_id, subnet = instance.get('InstanceId'), instance.get('SubnetId')
            require(matches(INSTANCE_ID, instance_id) and instance_id not in ids and isinstance(subnet, str)
                    and subnet in subnets and instance.get('VpcId') == zone['vpc_id'], code)
            zone_id, az, networks = subnets[subnet]
            raw_placement, state = instance.get('Placement'), instance.get('State')
            require(isinstance(raw_placement, dict) and raw_placement.get('AvailabilityZone') == az
                    and raw_placement.get('AvailabilityZoneId', zone_id) == zone_id
                    and isinstance(state, dict) and state.get('Name') == 'running'
                    and uint(state.get('Code'), 0, 65535) and state['Code'] & 255 == 16, code)
            address = private_address(instance.get('PrivateIpAddress'), code)
            require(str(address) not in addresses and any(address in network for network in networks), code)
            location = (instance_id, subnet, zone_id)
            addresses[str(address)] = location
            dns = instance.get('PrivateDnsName')
            if dns:
                require(node_host(dns, code) == dns and dns not in addresses, code)
                addresses[dns] = location
            ids.add(instance_id)
    require(0 < len(ids) <= MAX_NODES, code)
    return subnets, addresses, observation_window(raw['observation_unix_ns'], policy)


def read_topology(raw, policy, writer, positions):
    require(fields(raw, CAPTURE_FIELDS) and uint(raw['version'], 1, 1) and raw['scope'] == NATIVE_SCOPE
            and all(raw[key] == policy[key] for key in ('chain_key', 'event_id', 'nonce'))
            and raw['topic_sha256'] == writer['topic_sha256'], 'FIELD_KAFKA_CAPTURE_BINDING')
    topology, tip = raw['topology'], raw['tip']
    require(fields(topology, {'partition', 'brokers', 'quorum'}) and fields(tip, set(ANCHOR_FIELDS))
            and uint(tip['next_offset'], 1, MAX_TIME), 'FIELD_KAFKA_CAPTURE_SHAPE')
    index = positions.get(tip['next_offset'])
    require(index is not None and all(tip[key] == index[key] for key in ANCHOR_FIELDS), 'FIELD_KAFKA_TIP_BINDING')
    state = topology['partition']
    # Reuse native partition shape/identity validation. The recovery evidence
    # separately checks adequate actual ISR and fault-domain placement.
    metrics = kafka_metrics(state, dict(policy, kafka_expected_min_isr=1, min_kafka_isr_headroom=0), writer)
    quorum = topology['quorum']
    require(fields(quorum, {'leader_id', 'leader_epoch', 'high_watermark', 'voters'})
            and uint(quorum['high_watermark'], 0, MAX_TIME) and uint(quorum['leader_epoch'], 0, MAX_BROKER_ID)
            and uint(quorum['leader_id'], 0, MAX_BROKER_ID), 'FIELD_KAFKA_QUORUM')
    brokers, voters = native_nodes(topology['brokers']), native_nodes(quorum['voters'], voter=True)
    require(quorum['leader_id'] in voters and brokers.keys().isdisjoint(voters)
            and all(node in brokers for node in state['isr'])
            and {node['host'] for node in brokers.values()}.isdisjoint(node['host'] for node in voters.values()),
            'FIELD_KAFKA_ROLES_OR_MEMBERSHIP')
    return dict(state=state, quorum=quorum, brokers=brokers, voters=voters, tip=tip,
                window=observation_window(raw['observation_unix_ns'], policy),
                isr_adequate=metrics['isr_headroom_met'])


def phase_window(phase, observed, placements, policy, zone, isolation):
    start = min(observed[0], placements[0])
    end = max(observed[1], placements[1])
    max_gap = policy['max_phase_gap_ms'] * NS_PER_MS
    require(end - start <= max_gap, 'FIELD_KAFKA_PHASE_PAIR_SKEW')
    if phase == 'before':
        boundary = zone['action_unix_ns'][0] - zone['observer_clock_uncertainty_ns']
        require(0 <= boundary - end <= max_gap, 'FIELD_KAFKA_BEFORE_FAULT')
    elif phase == 'resumed':
        boundary = zone['action_unix_ns'][1] + zone['action_precision_ns'][1] + zone['observer_clock_uncertainty_ns']
        require(0 <= start - boundary <= max_gap, 'FIELD_KAFKA_AFTER_FAULT')
    else:
        require(isolation[0] <= start <= end <= isolation[1], 'FIELD_KAFKA_DURING_FAULT')
    return start, end


def check_recovery(phases, domains, affected_zone):
    before, opening, closing, resumed = [phases[phase] for phase in PHASES]
    broker_domains = {node: domains[endpoint['host']][2] for node, endpoint in before['brokers'].items()}
    voter_domains = {node: domains[endpoint['host']][2] for node, endpoint in before['voters'].items()}
    replicas = broker_ids(before['state']['replicas'])
    require(replicas <= broker_domains.keys() and before['brokers'] == resumed['brokers'], 'FIELD_KAFKA_BROKER_REASSIGNMENT')
    start_min_isr = before['state']['min_isr']
    voter_ids = {node: (row['host'], row['port'], row['directory_id']) for node, row in before['voters'].items()}
    for index, row in enumerate((before, opening, closing, resumed)):
        observed_voters = {node: (voter['host'], voter['port'], voter['directory_id']) for node, voter in row['voters'].items()}
        require(observed_voters == voter_ids and broker_ids(row['state']['replicas']) == replicas
                and row['state']['min_isr'] == start_min_isr
                and all(before['brokers'].get(node) == endpoint for node, endpoint in row['brokers'].items()),
                'FIELD_KAFKA_MEMBERSHIP_CHANGED')
        if index:
            previous = (before, opening, closing, resumed)[index - 1]
            require(previous['window'][1] < row['window'][0]
                    and row['tip']['next_offset'] >= previous['tip']['next_offset']
                    and row['quorum']['high_watermark'] >= previous['quorum']['high_watermark'],
                    'FIELD_KAFKA_OBSERVATION_ORDER')
            for key in ('state', 'quorum'):
                old, new = previous[key], row[key]
                require(new['leader_epoch'] >= old['leader_epoch']
                        and (new['leader_id'] == old['leader_id'] or new['leader_epoch'] > old['leader_epoch']),
                        'FIELD_KAFKA_EPOCH_REGRESSION')

    target_brokers = {node for node in replicas if broker_domains[node] == affected_zone}
    target_voters = {node for node, zone in voter_domains.items() if zone == affected_zone}
    held = opening, closing
    checks = dict(
        durable_isr=all(row['isr_adequate'] for row in phases.values()),
        controller_quorum_survives_zone=len(voter_domains) >= 3 and len(voter_domains) - len(target_voters) > len(voter_domains) // 2,
        independent_replica_zones=len({broker_domains[node] for node in replicas}) >= 2,
        initial_leaders_affected=before['state']['leader_id'] in target_brokers and before['quorum']['leader_id'] in target_voters,
        broker_failover=all(row['state']['leader_id'] not in target_brokers
                            and row['state']['leader_epoch'] > before['state']['leader_epoch']
                            and target_brokers.isdisjoint(row['state']['isr']) for row in held),
        controller_failover=all(row['quorum']['leader_id'] not in target_voters
                                and row['quorum']['leader_epoch'] > before['quorum']['leader_epoch'] for row in held),
        controller_metadata_progress=closing['quorum']['high_watermark'] > before['quorum']['high_watermark'],
        held_commit_progress=opening['tip']['next_offset'] < closing['tip']['next_offset'],
        resumed_commit_progress=closing['tip']['next_offset'] < resumed['tip']['next_offset'],
        broker_rejoined=target_brokers <= set(resumed['state']['isr']),
        controller_caught_up=all(resumed['voters'][node]['log_end_offset'] >= resumed['quorum']['high_watermark']
                                 for node in target_voters),
    )
    return checks


def verify_field_kafka(approval_path, approval_sha256, parser_release, journal_units, *, capture_nonce):
    zone, journal = parser_release.get('zone_fault', {}), parser_release.get('writer_journal_interval', {})
    checkpoints = parser_release.get('writer_checkpoints', {}).get('checkpoints', {})
    writer = checkpoints.get('new')
    require(parser_release.get('field_release_verified') is True
            and journal.get('writer_journal_verified') is True and uint(journal.get('version'), 2, 2)
            and digest(journal.get('evidence_sha256')) and digest(zone.get('native_event_id')) and isinstance(writer, dict)
            and parser_release.get('router_consumption', {}).get('router_native_topic_identity_verified') is True,
            'FIELD_KAFKA_REQUIRES_NATIVE_JOURNAL_AND_ROUTER')
    isolation = isolation_window(zone)
    path = Path(approval_path)
    policy = pinned_json(path, approval_sha256, MAX_POLICY_BYTES)
    experiment = zone['experiment_arn'].split(':', 5)
    require(fields(policy, POLICY_FIELDS) and uint(policy['version'], 1, 1) and policy['scope'] == SCOPE
            and all(policy[key] == parser_release[key] for key in ('manifest_sha256', 'capture_sha256'))
            and policy['event_id'] == parser_release['observation']['event_id']
            and policy['chain_key'] == writer['reference']['block']['chain_key']
            and policy['zone_approval_sha256'] == zone['approval_sha256']
            and policy['journal_approval_sha256'] == journal['approval_sha256']
            and matches(r'[0-9a-f]{32}', capture_nonce) and policy['nonce'] == capture_nonce
            and matches(r'[0-9]{12}', policy['account_id'])
            and len(experiment) == 6 and policy['account_id'] == experiment[4]
            and cluster_uuid(policy['kafka_cluster_id'])
            and uint(policy['observer_clock_uncertainty_ms'], 0, 60_000)
            and uint(policy['max_observation_ms'], 1, 60_000) and uint(policy['max_phase_gap_ms'], 1, 3_600_000)
            and fields(policy['phases'], set(PHASES)), 'FIELD_KAFKA_APPROVAL')
    require(isinstance(journal_units, (tuple, list)) and 2 <= len(journal_units) <= MAX_UNITS, 'FIELD_KAFKA_JOURNAL')
    positions = {row['next_offset']: row for row in journal_units}
    require(len(positions) == len(journal_units), 'FIELD_KAFKA_JOURNAL')

    phases, placements, inventory, used = {}, None, None, set()
    for phase in PHASES:
        entries = policy['phases'][phase]
        require(fields(entries, {'topology', 'ec2_placement'}), 'FIELD_KAFKA_PHASE')
        row = read_topology(read_input(path.parent, entries['topology']), policy, writer, positions)
        subnets, addresses, placement_time = ec2_placement(read_input(path.parent, entries['ec2_placement']), policy, zone)
        require(inventory is None or (subnets == inventory and addresses == placements), 'FIELD_KAFKA_PLACEMENT_CHANGED')
        inventory, placements = subnets, addresses
        require(all(node['host'] in placements for node in (*row['brokers'].values(), *row['voters'].values())),
                'FIELD_KAFKA_ENDPOINT_PLACEMENT')
        hashes = {entry['sha256'] for entry in entries.values()}
        require(len(hashes) == len(entries) and not used.intersection(hashes), 'FIELD_KAFKA_REUSED_CAPTURE')
        used.update(hashes)
        row['window'] = phase_window(phase, row['window'], placement_time, policy, zone, isolation)
        phases[phase] = row
    expected_hosts = {node['host'] for key in ('brokers', 'voters') for node in phases['before'][key].values()}
    expected_instances = {placements[host][0] for host in expected_hosts}
    require(len(expected_instances) == len(expected_hosts)
            and expected_instances == {instance for instance, _, _ in placements.values()},
            'FIELD_KAFKA_UNBOUND_EC2_NODE')
    checks = check_recovery(phases, placements, zone['zone_ids']['old'])
    verdict = 'PASS' if all(checks.values()) else 'FAIL' if not checks['durable_isr'] else 'INCONCLUSIVE'
    return dict(version=1, scope=SCOPE, verdict=verdict, approval_sha256=approval_sha256, checks=checks,
                chain_key=policy['chain_key'], event_id=policy['event_id'], capture_sha256=policy['capture_sha256'],
                manifest_sha256=policy['manifest_sha256'], topic_id=writer['topic_id'], native_event_id=zone['native_event_id'],
                evidence_interval_sha256=journal['evidence_sha256'],
                missing=[name for name, passed in checks.items() if not passed],
                tips={name: row['tip'] for name, row in phases.items()},
                broker_leaders={name: row['state']['leader_id'] for name, row in phases.items()},
                controller_leaders={name: row['quorum']['leader_id'] for name, row in phases.items()})
