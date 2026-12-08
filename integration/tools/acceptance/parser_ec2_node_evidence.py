"""Project independently retained EC2 and CloudTrail evidence for two Parser nodes."""

from calendar import timegm
from datetime import datetime
from ipaddress import IPv4Address
import re

from parser_field_evidence import fields, matches, require, uint


ROLES = ('old', 'new')
STATE_CODES = {'pending': 0, 'running': 16, 'shutting-down': 32, 'terminated': 48, 'stopping': 64, 'stopped': 80}
INSTANCE_ID = r'i-(?:[a-f0-9]{8}|[a-f0-9]{17})'
REGION = r'[a-z]{2}(?:-[a-z0-9]+)+-[0-9]+'
UUID = r'[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}'
NS_PER_SECOND = 1_000_000_000
TRANSITIONS = {'StopInstances': ('stop', 'running', 'stopping'), 'StartInstances': ('start', 'stopped', 'pending')}


def target_roles(account_id, targets):
    require(matches(r'[0-9]{12}', account_id) and fields(targets, set(ROLES)), 'FIELD_EC2_TARGETS')
    roles = {}
    for role in ROLES:
        row = targets[role]
        require(isinstance(row, (tuple, list)) and len(row) == 2 and isinstance(row[0], str) and bool(row[0])
                and matches(INSTANCE_ID, row[1]) and row[1] not in roles, 'FIELD_EC2_TARGETS')
        roles[row[1]] = role
    return roles


def state_matches(state, expected, *, name, code):
    return (isinstance(state, dict) and state.get(name) == expected and uint(state.get(code), 0, 65535)
            and state[code] & 255 == STATE_CODES[expected])


def ipv4(value):
    require(isinstance(value, str), 'FIELD_EC2_PRIVATE_ADDRESS')
    try:
        address = IPv4Address(value)
    except ValueError:
        raise ValueError('FIELD_EC2_PRIVATE_ADDRESS') from None
    require(str(address) == value and not (address.is_unspecified or address.is_loopback or address.is_multicast
                                          or address.is_link_local), 'FIELD_EC2_PRIVATE_ADDRESS')
    return value


def private_addresses(instance):
    addresses = set()
    if 'PrivateIpAddress' in instance:
        addresses.add(ipv4(instance['PrivateIpAddress']))
    interfaces = instance.get('NetworkInterfaces', [])
    require(isinstance(interfaces, list), 'FIELD_EC2_PRIVATE_ADDRESS')
    for interface in interfaces:
        require(isinstance(interface, dict), 'FIELD_EC2_PRIVATE_ADDRESS')
        attachment = interface.get('Attachment')
        if attachment is None:
            continue
        require(isinstance(attachment, dict)
                and attachment.get('InstanceId', instance['InstanceId']) == instance['InstanceId'],
                'FIELD_EC2_PRIVATE_ADDRESS')
        if attachment.get('Status') != 'attached':
            continue
        if 'PrivateIpAddress' in interface:
            addresses.add(ipv4(interface['PrivateIpAddress']))
        rows = interface.get('PrivateIpAddresses', [])
        require(isinstance(rows, list), 'FIELD_EC2_PRIVATE_ADDRESS')
        for row in rows:
            require(isinstance(row, dict), 'FIELD_EC2_PRIVATE_ADDRESS')
            addresses.add(ipv4(row.get('PrivateIpAddress')))
    require(bool(addresses), 'FIELD_EC2_PRIVATE_ADDRESS')
    return addresses


def describe_nodes(response, account_id, targets, *, old_state):
    """Check exact instance reservations and return their explicitly assigned IPv4 addresses."""
    roles = target_roles(account_id, targets)
    require(isinstance(old_state, str) and old_state in STATE_CODES, 'FIELD_EC2_EXPECTED_STATE')
    require(isinstance(response, dict) and isinstance(response.get('Reservations'), list)
            and response.get('NextToken') is None, 'FIELD_EC2_DESCRIBE_RESPONSE')
    observed = {}
    for reservation in response['Reservations']:
        require(isinstance(reservation, dict) and reservation.get('OwnerId') == account_id
                and isinstance(reservation.get('Instances'), list) and bool(reservation['Instances']),
                'FIELD_EC2_DESCRIBE_RESERVATION')
        for instance in reservation['Instances']:
            require(isinstance(instance, dict) and matches(INSTANCE_ID, instance.get('InstanceId')),
                    'FIELD_EC2_DESCRIBE_INSTANCE')
            role = roles.get(instance['InstanceId'])
            require(role is not None and role not in observed, 'FIELD_EC2_DESCRIBE_INSTANCE')
            placement = instance.get('Placement')
            require(isinstance(placement, dict) and placement.get('AvailabilityZone') == targets[role][0],
                    'FIELD_EC2_DESCRIBE_ZONE')
            require(state_matches(instance.get('State'), old_state if role == 'old' else 'running',
                                  name='Name', code='Code'), 'FIELD_EC2_DESCRIBE_STATE')
            observed[role] = private_addresses(instance)
    require(set(observed) == set(ROLES) and observed['old'].isdisjoint(observed['new']), 'FIELD_EC2_DESCRIBE_SCOPE')
    return observed


def event_time(value):
    require(matches(r'[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z', value),
            'FIELD_EC2_CLOUDTRAIL_TIME')
    try:
        utc = datetime.strptime(value, '%Y-%m-%dT%H:%M:%SZ')
    except ValueError:
        raise ValueError('FIELD_EC2_CLOUDTRAIL_TIME') from None
    return timegm(utc.timetuple()) * NS_PER_SECOND


def instance_items(document):
    require(isinstance(document, dict) and isinstance(document.get('instancesSet'), dict),
            'FIELD_EC2_CLOUDTRAIL_INSTANCE_SET')
    rows = document['instancesSet'].get('items')
    require(isinstance(rows, list) and bool(rows) and all(
        isinstance(row, dict) and matches(INSTANCE_ID, row.get('instanceId')) for row in rows),
        'FIELD_EC2_CLOUDTRAIL_INSTANCE_SET')
    require(len({row['instanceId'] for row in rows}) == len(rows), 'FIELD_EC2_CLOUDTRAIL_INSTANCE_SET')
    return rows


def affected_instances(event):
    instances = set()
    for name in ('requestParameters', 'responseElements', 'serviceEventDetails'):
        document = event.get(name)
        if not isinstance(document, dict):
            continue
        if 'instancesSet' in document:
            instances.update(row['instanceId'] for row in instance_items(document))
        if 'instanceId' in document:
            require(matches(INSTANCE_ID, document['instanceId']), 'FIELD_EC2_CLOUDTRAIL_INSTANCE_SET')
            instances.add(document['instanceId'])
        if 'instanceIds' in document:
            ids = document['instanceIds']
            require(isinstance(ids, list) and bool(ids) and all(matches(INSTANCE_ID, item) for item in ids),
                    'FIELD_EC2_CLOUDTRAIL_INSTANCE_SET')
            instances.update(ids)
        if matches(INSTANCE_ID, document.get('resourceId')):
            instances.add(document['resourceId'])
    # CloudTrail can also identify EC2 targets through resource ARNs.
    resources = event.get('resources', [])
    require(isinstance(resources, list) and all(isinstance(resource, dict) for resource in resources),
            'FIELD_EC2_CLOUDTRAIL_RESOURCE_SCOPE')
    for resource in resources:
        arn = resource.get('ARN')
        pattern = rf'arn:[a-z0-9-]+:ec2:({REGION}):([0-9]{{12}}):instance/({INSTANCE_ID})'
        match = re.fullmatch(pattern, arn) if isinstance(arn, str) else None
        if resource.get('type') == 'AWS::EC2::Instance':
            require(match is not None, 'FIELD_EC2_CLOUDTRAIL_RESOURCE_SCOPE')
        if match is not None:
            require(event.get('awsRegion') == match[1] and event.get('recipientAccountId') == match[2]
                    and resource.get('accountId', match[2]) == match[2], 'FIELD_EC2_CLOUDTRAIL_RESOURCE_SCOPE')
            instances.add(match[3])
    return instances


def validate_action(event, name, old_instance, instances, unix_ns):
    label, previous, current = TRANSITIONS[name]
    request, response = event.get('requestParameters'), event.get('responseElements')
    requested, changed = instance_items(request), instance_items(response)
    require(instances == {old_instance} and len(requested) == len(changed) == 1
            and requested[0]['instanceId'] == changed[0]['instanceId'] == old_instance,
            'FIELD_EC2_CLOUDTRAIL_ACTION_TARGET')
    require(event.get('eventType') == 'AwsApiCall' and event.get('managementEvent') is True
            and event.get('eventCategory', 'Management') == 'Management' and event.get('readOnly') is False
            and 'errorCode' not in event and 'errorMessage' not in event and request.get('dryRun', False) is False,
            'FIELD_EC2_CLOUDTRAIL_ACTION_STATUS')
    if label == 'stop':
        require(request.get('skipOsShutdown') is True and request.get('hibernate', False) is False,
                'FIELD_EC2_CLOUDTRAIL_STOP_OPTIONS')
    require(state_matches(changed[0].get('previousState'), previous, name='name', code='code')
            and state_matches(changed[0].get('currentState'), current, name='name', code='code'),
            'FIELD_EC2_CLOUDTRAIL_TRANSITION')
    event_id, request_id = event.get('eventID'), event.get('requestID')
    require(matches(UUID, event_id) and matches(UUID, request_id) and response.get('requestId') == request_id,
            'FIELD_EC2_CLOUDTRAIL_ACTION_IDS')
    return label, dict(event_id=event_id, request_id=request_id, unix_ns=unix_ns)


def lifecycle_actions(response, account_id, region, targets, *, covered_unix_ns):
    """Verify one unambiguous EC2 stop/start pair within the approved CloudTrail coverage."""
    roles = target_roles(account_id, targets)
    require(matches(REGION, region) and isinstance(covered_unix_ns, (list, tuple)) and len(covered_unix_ns) == 2
            and uint(covered_unix_ns[0], 1) and uint(covered_unix_ns[1], covered_unix_ns[0] + 1),
            'FIELD_EC2_CLOUDTRAIL_COVERAGE')
    require(isinstance(response, dict) and isinstance(response.get('Records'), list), 'FIELD_EC2_CLOUDTRAIL_RECORDS')
    actions = {}
    for event in response['Records']:
        require(isinstance(event, dict), 'FIELD_EC2_CLOUDTRAIL_RECORDS')
        name, source = event.get('eventName'), event.get('eventSource')
        require(isinstance(name, str) and bool(name) and isinstance(source, str) and bool(source),
                'FIELD_EC2_CLOUDTRAIL_EVENT_SCOPE')
        lifecycle = name in {'RunInstances', 'CreateReplaceRootVolumeTask'} or (
            'Instance' in name and name.startswith(('Start', 'Stop', 'Reboot', 'Terminate', 'Recover', 'Restore', 'Hibernate')))
        if source not in ('ec2.amazonaws.com', 'autoscaling.amazonaws.com') or (not lifecycle and event.get('readOnly') is True):
            continue
        unix_ns = event_time(event.get('eventTime'))
        if unix_ns + NS_PER_SECOND <= covered_unix_ns[0] or unix_ns > covered_unix_ns[1]:
            continue
        region_and_account = (event.get('awsRegion'), event.get('recipientAccountId'))
        require(matches(REGION, region_and_account[0]) and matches(r'[0-9]{12}', region_and_account[1]),
                'FIELD_EC2_CLOUDTRAIL_EVENT_SCOPE')
        instances = affected_instances(event)
        if region_and_account == (region, account_id) and lifecycle:
            require(bool(instances), 'FIELD_EC2_CLOUDTRAIL_EVENT_SCOPE')
        if not roles.keys() & instances:
            continue
        require(region_and_account == (region, account_id), 'FIELD_EC2_CLOUDTRAIL_EVENT_SCOPE')
        require(source == 'ec2.amazonaws.com' and name in TRANSITIONS, 'FIELD_EC2_CLOUDTRAIL_EXTRA_ACTION')
        require(unix_ns >= covered_unix_ns[0], 'FIELD_EC2_CLOUDTRAIL_COVERAGE')
        label, action = validate_action(event, name, targets['old'][1], instances, unix_ns)
        require(label not in actions, 'FIELD_EC2_CLOUDTRAIL_EXTRA_ACTION')
        actions[label] = action
    require(set(actions) == {'stop', 'start'} and actions['stop']['unix_ns'] < actions['start']['unix_ns']
            and all(actions['stop'][key] != actions['start'][key] for key in ('event_id', 'request_id')),
            'FIELD_EC2_CLOUDTRAIL_STOP_START')
    return actions
