"""Verify retained AWS Health and EC2 observations of a real zonal outage.

These payloads establish the provider-visible failure of the approved
instances in one physical zone. The caller binds the independent read
requests, observation times, service deployment and surviving work.
"""

from ipaddress import ip_address
import re

from parser_ec2_node_evidence import INSTANCE_ID, REGION, ROLES, describe_nodes, state_matches
from parser_field_evidence import fields, matches, require
from parser_fis_zone_evidence import HEX_ID, ZONE_ID, aws_time, describe_subnets, items


PHASES = ('before', 'impaired', 'held', 'resumed')
AWS_PARTITION = r'aws(?:-[a-z0-9]+)*'
EVENT_TYPE = r'AWS_EC2_[A-Z0-9_]{1,180}'
IMPACTED = ('impaired', 'held')


def health_rows(raw, key):
    require(isinstance(raw, dict) and raw.get('nextToken') is None and raw.get('NextToken') is None
            and isinstance(raw.get(key), list) and all(isinstance(row, dict) for row in raw[key]),
            'FIELD_AZ_OUTAGE_HEALTH_INCOMPLETE')
    return raw[key]


def health_event(raw, event_arn, region, zone):
    rows = health_rows(raw, 'events')
    require(len(rows) == 1 and rows[0].get('arn') == event_arn, 'FIELD_AZ_OUTAGE_HEALTH_EVENT')
    event = rows[0]
    arn = re.fullmatch(rf'arn:({AWS_PARTITION}):health:{re.escape(region)}::event/EC2/({EVENT_TYPE})/([A-Za-z0-9_-]+)',
                       event_arn)
    require(arn is not None and event.get('eventTypeCode') == arn[2] and event.get('service') == 'EC2'
            and event.get('eventScopeCode') == 'ACCOUNT_SPECIFIC' and event.get('eventTypeCategory') == 'issue'
            and event.get('statusCode') == 'closed' and event.get('region') == region
            and event.get('availabilityZone') == zone, 'FIELD_AZ_OUTAGE_HEALTH_EVENT')
    start, end, updated = (aws_time(event.get(key)) for key in ('startTime', 'endTime', 'lastUpdatedTime'))
    require(start[0] + start[1] < end[0] and end[0] <= updated[0] + updated[1], 'FIELD_AZ_OUTAGE_HEALTH_TIMELINE')
    return arn[1], start, end


def affected_instance(entity, partition, region, account_id):
    value = entity.get('entityValue')
    if matches(INSTANCE_ID, value):
        return value
    if not isinstance(value, str):
        raise ValueError('FIELD_AZ_OUTAGE_HEALTH_ENTITY')
    # Some SDKs/exports expose the resource ARN as the entity value. A health
    # entity ARN alone is opaque and cannot substitute for an EC2 instance ID.
    if value.startswith('arn:') and ':instance/' not in value and ':instance:' not in value:
        return None
    if value.startswith('arn:'):
        match = re.fullmatch(rf'arn:{re.escape(partition)}:ec2:{re.escape(region)}:{account_id}:instance/({INSTANCE_ID})',
                             value)
        require(match is not None, 'FIELD_AZ_OUTAGE_HEALTH_ENTITY')
        return match[1]
    return None


def health_entities(raw, *, event_arn, partition, account_id, region, instances, start, end):
    rows = health_rows(raw, 'entities')
    matched = {}
    for entity in rows:
        require(entity.get('eventArn') == event_arn, 'FIELD_AZ_OUTAGE_HEALTH_ENTITY')
        instance = affected_instance(entity, partition, region, account_id)
        if instance not in instances.values():
            continue
        role = 'old' if instance == instances['old'] else 'new'
        account = entity.get('awsAccountId')
        arn = entity.get('entityArn')
        arn_owned = matches(rf'arn:{re.escape(partition)}:health:[a-z0-9-]+:{account_id}:entity/[A-Za-z0-9_-]+', arn)
        require(role not in matched and account in (None, account_id) and (arn is None or arn_owned)
                and (account == account_id or arn_owned), 'FIELD_AZ_OUTAGE_HEALTH_ENTITY_ACCOUNT')
        status = entity.get('statusCode')
        require(status == ('IMPAIRED' if role == 'old' else 'UNIMPAIRED'), 'FIELD_AZ_OUTAGE_HEALTH_ENTITY_STATUS')
        update, precision = aws_time(entity.get('lastUpdatedTime'))
        require(start[0] <= update and update + precision <= end[0], 'FIELD_AZ_OUTAGE_HEALTH_ENTITY_TIME')
        matched[role] = [update, precision]
    require('old' in matched, 'FIELD_AZ_OUTAGE_HEALTH_ENTITY_MISSING')
    return matched['old']


def ec2_phase(raw, *, account_id, region, vpc_id, zone_ids, instances, impacted):
    require(fields(raw, {'subnets', 'instances', 'status'}), 'FIELD_AZ_OUTAGE_EC2_INPUT')
    subnets = describe_subnets(raw['subnets'], account_id, region, vpc_id)
    zone_names, instance_subnets = {}, {}
    roles = {value: role for role, value in instances.items()}
    for reservation in items(raw['instances'], 'Reservations', 'FIELD_AZ_OUTAGE_EC2_PLACEMENT'):
        for instance in items(reservation, 'Instances', 'FIELD_AZ_OUTAGE_EC2_PLACEMENT'):
            role, subnet = roles.get(instance.get('InstanceId')), instance.get('SubnetId')
            require(role is not None and role not in zone_names and isinstance(subnet, str) and subnet in subnets
                    and instance.get('VpcId') == vpc_id, 'FIELD_AZ_OUTAGE_EC2_PLACEMENT')
            zone_id, zone, _ = subnets[subnet]
            placement = instance.get('Placement')
            require(zone_id == zone_ids[role] and matches(rf'{re.escape(region)}[a-z]', zone)
                    and isinstance(placement, dict) and placement.get('AvailabilityZone') == zone
                    and placement.get('AvailabilityZoneId', zone_id) == zone_id, 'FIELD_AZ_OUTAGE_EC2_ZONES')
            zone_names[role], instance_subnets[role] = zone, subnet
    require(fields(zone_names, set(ROLES)) and zone_names['old'] != zone_names['new']
            and all((zone == zone_names[role]) == (zone_id == zone_ids[role])
                    for zone_id, zone, _ in subnets.values() for role in ROLES), 'FIELD_AZ_OUTAGE_EC2_ZONES')
    targets = {role: (zone_names[role], instances[role]) for role in ROLES}
    addresses = describe_nodes(raw['instances'], account_id, targets, old_state='running')
    for role, assigned in addresses.items():
        geometry = subnets[instance_subnets[role]][2]
        require(any(any(ip_address(address) in network for network in geometry if network.version == 4)
                    for address in assigned), 'FIELD_AZ_OUTAGE_EC2_ADDRESS')

    impaired_since = None
    observed = set()
    for row in items(raw['status'], 'InstanceStatuses', 'FIELD_AZ_OUTAGE_EC2_STATUS'):
        role = roles.get(row.get('InstanceId'))
        require(role is not None and role not in observed
                and row.get('AvailabilityZone') == zone_names[role]
                and row.get('AvailabilityZoneId', zone_ids[role]) == zone_ids[role]
                and state_matches(row.get('InstanceState'), 'running', name='Name', code='Code'),
                'FIELD_AZ_OUTAGE_EC2_STATUS_BINDING')
        observed.add(role)
        system = row.get('SystemStatus')
        expected_impairment = role == 'old' and impacted
        details = items(system, 'Details', 'FIELD_AZ_OUTAGE_EC2_SYSTEM_STATUS')
        reachability = [detail for detail in details if detail.get('Name') == 'reachability']
        require(len(reachability) == 1, 'FIELD_AZ_OUTAGE_EC2_SYSTEM_STATUS')
        if expected_impairment:
            require(system.get('Status') == 'impaired' and reachability[0].get('Status') == 'failed',
                    'FIELD_AZ_OUTAGE_EC2_SYSTEM_IMPAIRMENT')
            impaired_since = aws_time(reachability[0].get('ImpairedSince'))
        else:
            instance_status = row.get('InstanceStatus')
            require(system.get('Status') == 'ok' and reachability[0].get('Status') == 'passed'
                    and isinstance(instance_status, dict) and instance_status.get('Status') == 'ok',
                    'FIELD_AZ_OUTAGE_EC2_HEALTHY_INSTANCE')
    require(observed == set(ROLES), 'FIELD_AZ_OUTAGE_EC2_STATUS_SCOPE')
    return dict(subnets=subnets, instance_subnets=instance_subnets, zone_names=zone_names,
                addresses=addresses, impaired_since=impaired_since)


def verify_aws_zone_outage(health, affected, phases, *, account_id, region, vpc_id, zone_ids, instances, event_arn):
    require(matches(r'[0-9]{12}', account_id) and matches(REGION, region) and matches('vpc-' + HEX_ID, vpc_id)
            and fields(zone_ids, set(ROLES)) and all(matches(ZONE_ID, value) for value in zone_ids.values())
            and fields(instances, set(ROLES)) and all(matches(INSTANCE_ID, value) for value in instances.values())
            and zone_ids['old'] != zone_ids['new'] and instances['old'] != instances['new']
            and isinstance(event_arn, str) and len(event_arn) <= 1600 and fields(phases, set(PHASES)),
            'FIELD_AZ_OUTAGE_PROVIDER_INPUTS')
    checked = {phase: ec2_phase(phases[phase], account_id=account_id, region=region, vpc_id=vpc_id,
                                zone_ids=zone_ids, instances=instances, impacted=phase in IMPACTED)
               for phase in PHASES}
    before = checked['before']
    require(all(row[key] == before[key] for row in checked.values() for key in ('subnets', 'instance_subnets', 'zone_names')),
            'FIELD_AZ_OUTAGE_EC2_PLACEMENT_CHANGED')
    partition, start, end = health_event(health, event_arn, region, before['zone_names']['old'])
    affected_update = health_entities(affected, event_arn=event_arn, partition=partition, account_id=account_id,
                                      region=region, instances=instances, start=start, end=end)
    impaired, held = (checked[phase]['impaired_since'] for phase in IMPACTED)
    require(impaired == held and start[0] <= impaired[0] and impaired[0] + impaired[1] <= end[0],
            'FIELD_AZ_OUTAGE_EC2_IMPAIRMENT_TIME')
    subnets = before['subnets']
    return dict(event_arn=event_arn, outage_unix_ns=[start[0], end[0]], outage_precision_ns=[start[1], end[1]],
                zone_ids=zone_ids, target_subnets=sorted(key for key, row in subnets.items() if row[0] == zone_ids['old']),
                survivor_subnets=sorted(key for key, row in subnets.items() if row[0] == zone_ids['new']),
                addresses={phase: row['addresses'] for phase, row in checked.items()},
                impaired_since_unix_ns={phase: checked[phase]['impaired_since'][0] for phase in IMPACTED},
                impaired_since_precision_ns={phase: checked[phase]['impaired_since'][1] for phase in IMPACTED},
                affected_entity_update_unix_ns=affected_update)
