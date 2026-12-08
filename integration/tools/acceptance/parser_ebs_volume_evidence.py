"""Verify retained AWS EBS device inventory and CloudTrail lifecycle evidence."""

from calendar import timegm
from datetime import datetime
import re

from parser_ec2_node_evidence import (
    INSTANCE_ID, NS_PER_SECOND, REGION, ROLES, UUID, affected_instances, event_time, target_roles,
)
from parser_field_evidence import fields, matches, require, uint


VOLUME_ID = r'vol-(?:[a-f0-9]{8}|[a-f0-9]{17})'
DEVICE = r'/dev/[A-Za-z0-9][A-Za-z0-9._-]{0,63}'
ATTACH_TIME = (r'([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(?:\.([0-9]{1,9}))?'
               r'(Z|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9])')
SINGLE_ATTACH_TYPES = {'standard', 'gp2', 'gp3', 'st1', 'sc1'}
VOLUME_ACTIONS = {
    'attachvolume', 'detachvolume', 'reattachvolume', 'createvolume', 'deletevolume', 'modifyvolume', 'enablevolumeio',
}
TRANSITIONS = {
    'DetachVolume': ('detach', {'detaching', 'detached'}),
    'AttachVolume': ('attach', {'attaching', 'attached'}),
}


def volume_roles(volume_ids):
    require(fields(volume_ids, set(ROLES)) and all(matches(VOLUME_ID, volume_ids[role]) for role in ROLES)
            and volume_ids['old'] != volume_ids['new'], 'FIELD_EBS_VOLUME_TARGETS')
    return {volume_ids[role]: role for role in ROLES}


def attach_time_unix_ns(value):
    parts = re.fullmatch(ATTACH_TIME, value) if isinstance(value, str) else None
    require(parts is not None and parts[3] != '-00:00', 'FIELD_EBS_DESCRIBE_ATTACH_TIME')
    seconds, fraction, offset = parts.groups()
    try:
        date = datetime.fromisoformat(seconds + ('+00:00' if offset == 'Z' else offset))
        unix_ns = timegm(date.utctimetuple()) * NS_PER_SECOND + int((fraction or '').ljust(9, '0'))
    except (ValueError, OverflowError):
        raise ValueError('FIELD_EBS_DESCRIBE_ATTACH_TIME') from None
    require(uint(unix_ns, 1), 'FIELD_EBS_DESCRIBE_ATTACH_TIME')
    return unix_ns


def describe_volumes(raw, targets, volume_ids, *, old_detached):
    """Return EC2 device names and attachment Unix nanoseconds, with None for the detached old volume."""
    roles = volume_roles(volume_ids)
    require(type(old_detached) is bool and isinstance(raw, dict) and raw.get('NextToken') is None
            and isinstance(raw.get('Volumes'), list) and len(raw['Volumes']) == len(roles), 'FIELD_EBS_DESCRIBE_VOLUMES')
    devices, attach_times = {}, {}
    for volume in raw['Volumes']:
        require(isinstance(volume, dict) and matches(VOLUME_ID, volume.get('VolumeId')), 'FIELD_EBS_DESCRIBE_VOLUME')
        role = roles.get(volume['VolumeId'])
        require(role is not None and role not in devices, 'FIELD_EBS_DESCRIBE_VOLUME')
        zone, instance_id = targets[role]
        require(volume.get('AvailabilityZone') == zone, 'FIELD_EBS_DESCRIBE_ZONE')
        volume_type = volume.get('VolumeType')
        require(volume.get('MultiAttachEnabled') is False or (
            'MultiAttachEnabled' not in volume and isinstance(volume_type, str) and volume_type in SINGLE_ATTACH_TYPES),
            'FIELD_EBS_DESCRIBE_MULTI_ATTACH')
        attachments = volume.get('Attachments')
        if role == 'old' and old_detached:
            require(volume.get('State') == 'available' and attachments == [], 'FIELD_EBS_DESCRIBE_DETACHED')
            devices[role] = None
            attach_times[role] = None
            continue
        require(volume.get('State') == 'in-use' and isinstance(attachments, list) and len(attachments) == 1,
                'FIELD_EBS_DESCRIBE_ATTACHED')
        attachment = attachments[0]
        require(isinstance(attachment, dict) and attachment.get('VolumeId') == volume['VolumeId']
                and attachment.get('InstanceId') == instance_id and attachment.get('State') == 'attached'
                and matches(DEVICE, attachment.get('Device')), 'FIELD_EBS_DESCRIBE_ATTACHMENT')
        devices[role] = attachment['Device']
        attach_times[role] = attach_time_unix_ns(attachment.get('AttachTime'))
    return devices, attach_times


def verify_data_devices(raw_instances, targets, volume_ids, devices):
    """Cross-check explicit EC2 instance mappings and exclude boot volumes."""
    volume_roles(volume_ids)
    require(fields(devices, set(ROLES)) and matches(DEVICE, devices['new'])
            and (devices['old'] is None or matches(DEVICE, devices['old'])), 'FIELD_EBS_DATA_DEVICES')
    require(isinstance(raw_instances, dict) and isinstance(raw_instances.get('Reservations'), list),
            'FIELD_EBS_DATA_INSTANCES')
    roles = {targets[role][1]: role for role in ROLES}
    instances = {}
    for reservation in raw_instances['Reservations']:
        require(isinstance(reservation, dict) and isinstance(reservation.get('Instances'), list),
                'FIELD_EBS_DATA_INSTANCES')
        for instance in reservation['Instances']:
            require(isinstance(instance, dict) and matches(INSTANCE_ID, instance.get('InstanceId')),
                    'FIELD_EBS_DATA_INSTANCES')
            role = roles.get(instance['InstanceId'])
            require(role is not None and role not in instances, 'FIELD_EBS_DATA_INSTANCES')
            instances[role] = instance
    require(fields(instances, set(ROLES)), 'FIELD_EBS_DATA_INSTANCES')
    for role, instance in instances.items():
        root, mappings = instance.get('RootDeviceName'), instance.get('BlockDeviceMappings')
        require(matches(DEVICE, root) and isinstance(mappings, list)
                and instance.get('RootDeviceType', 'ebs') == 'ebs', 'FIELD_EBS_ROOT_MAPPING')
        seen_devices = set()
        root_present = False
        found = 0
        for mapping in mappings:
            require(isinstance(mapping, dict) and matches(DEVICE, mapping.get('DeviceName'))
                    and mapping['DeviceName'] not in seen_devices,
                    'FIELD_EBS_DATA_MAPPINGS')
            seen_devices.add(mapping['DeviceName'])
            ebs = mapping.get('Ebs')
            if mapping['DeviceName'] == root:
                require(isinstance(ebs, dict) and matches(VOLUME_ID, ebs.get('VolumeId'))
                        and ebs['VolumeId'] not in volume_ids.values() and ebs.get('Status') == 'attached',
                        'FIELD_EBS_ROOT_MAPPING')
                root_present = True
            if ebs is None:
                continue
            require(isinstance(ebs, dict) and matches(VOLUME_ID, ebs.get('VolumeId')), 'FIELD_EBS_DATA_MAPPINGS')
            if ebs['VolumeId'] in volume_ids.values():
                require(ebs['VolumeId'] == volume_ids[role] and mapping['DeviceName'] == devices[role]
                        and mapping['DeviceName'] != root and ebs.get('Status') == 'attached',
                        'FIELD_EBS_DATA_MAPPINGS')
                found += 1
        require(root_present, 'FIELD_EBS_ROOT_MAPPING')
        require(found == (0 if devices[role] is None else 1), 'FIELD_EBS_DATA_MAPPINGS')


def affected_volumes(event):
    result = set()
    for field in ('requestParameters', 'responseElements', 'serviceEventDetails'):
        document = event.get(field)
        if not isinstance(document, dict):
            continue
        for item in (document, document.get('volumeModification')):
            if isinstance(item, dict) and 'volumeId' in item:
                require(matches(VOLUME_ID, item['volumeId']), 'FIELD_EBS_CLOUDTRAIL_VOLUME')
                result.add(item['volumeId'])
    resources = event.get('resources', [])
    require(isinstance(resources, list) and all(isinstance(resource, dict) for resource in resources),
            'FIELD_EBS_CLOUDTRAIL_VOLUME')
    for resource in resources:
        arn = resource.get('ARN')
        pattern = rf'arn:[a-z0-9-]+:ec2:({REGION}):([0-9]{{12}}):volume/({VOLUME_ID})'
        match = re.fullmatch(pattern, arn) if isinstance(arn, str) else None
        if resource.get('type') == 'AWS::EC2::Volume':
            require(match is not None, 'FIELD_EBS_CLOUDTRAIL_VOLUME')
        if match is not None:
            require(event.get('awsRegion') == match[1] and event.get('recipientAccountId') == match[2]
                    and resource.get('accountId', match[2]) == match[2], 'FIELD_EBS_CLOUDTRAIL_VOLUME')
            result.add(match[3])
    return result


def validate_action(event, name, volume_id, instance_id, device, unix_ns):
    label, states = TRANSITIONS[name]
    request, response = event.get('requestParameters'), event.get('responseElements')
    require(isinstance(request, dict) and isinstance(response, dict) and request.get('volumeId') == volume_id
            and response.get('volumeId') == volume_id and response.get('instanceId') == instance_id
            and response.get('device') == device, 'FIELD_EBS_CLOUDTRAIL_ACTION_TARGET')
    if label == 'attach':
        require(request.get('instanceId') == instance_id and request.get('device') == device,
                'FIELD_EBS_CLOUDTRAIL_ACTION_TARGET')
    else:
        require(request.get('instanceId', instance_id) == instance_id and request.get('device', device) == device
                and type(request.get('force', False)) is bool, 'FIELD_EBS_CLOUDTRAIL_ACTION_TARGET')
    status = response.get('status')
    require(event.get('eventType') == 'AwsApiCall' and event.get('managementEvent') is True
            and event.get('eventCategory', 'Management') == 'Management' and event.get('readOnly') is False
            and 'errorCode' not in event and 'errorMessage' not in event and request.get('dryRun', False) is False
            and isinstance(status, str) and status in states, 'FIELD_EBS_CLOUDTRAIL_ACTION_STATUS')
    event_id, request_id = event.get('eventID'), event.get('requestID')
    require(matches(UUID, event_id) and matches(UUID, request_id) and response.get('requestId') == request_id,
            'FIELD_EBS_CLOUDTRAIL_ACTION_IDS')
    return label, dict(event_id=event_id, request_id=request_id, unix_ns=unix_ns)


def volume_lifecycle_actions(raw, account_id, region, targets, volume_ids, devices, *, covered_unix_ns):
    """Check one old-volume detach/attach pair with no competing target lifecycle actions."""
    nodes = target_roles(account_id, targets)
    volumes = volume_roles(volume_ids)
    require(fields(devices, set(ROLES)) and all(matches(DEVICE, devices[role]) for role in ROLES),
            'FIELD_EBS_DATA_DEVICES')
    require(matches(REGION, region) and isinstance(covered_unix_ns, (list, tuple)) and len(covered_unix_ns) == 2
            and uint(covered_unix_ns[0], 1) and uint(covered_unix_ns[1], covered_unix_ns[0] + 1),
            'FIELD_EBS_CLOUDTRAIL_COVERAGE')
    require(isinstance(raw, dict) and isinstance(raw.get('Records'), list) and raw.get('NextToken') is None,
            'FIELD_EBS_CLOUDTRAIL_RECORDS')
    actions = {}
    for event in raw['Records']:
        require(isinstance(event, dict), 'FIELD_EBS_CLOUDTRAIL_RECORDS')
        name, source = event.get('eventName'), event.get('eventSource')
        require(isinstance(name, str) and bool(name) and isinstance(source, str) and bool(source),
                'FIELD_EBS_CLOUDTRAIL_EVENT_SCOPE')
        volume_action = source in ('ec2.amazonaws.com', 'ebs.amazonaws.com') and name.lower() in VOLUME_ACTIONS
        node_action = source in ('ec2.amazonaws.com', 'autoscaling.amazonaws.com') and (
            name in {'RunInstances', 'CreateReplaceRootVolumeTask'} or (
                'Instance' in name and name.startswith(('Start', 'Stop', 'Reboot', 'Terminate', 'Recover',
                                                       'Restore', 'Hibernate'))))
        if not (volume_action or node_action):
            continue
        unix_ns = event_time(event.get('eventTime'))
        if unix_ns + NS_PER_SECOND <= covered_unix_ns[0] or unix_ns > covered_unix_ns[1]:
            continue
        scope = (event.get('awsRegion'), event.get('recipientAccountId'))
        require(matches(REGION, scope[0]) and matches(r'[0-9]{12}', scope[1]), 'FIELD_EBS_CLOUDTRAIL_EVENT_SCOPE')
        affected = affected_volumes(event) if volume_action else affected_instances(event)
        if scope == (region, account_id):
            require(bool(affected), 'FIELD_EBS_CLOUDTRAIL_EVENT_SCOPE')
        if not (volumes if volume_action else nodes).keys() & affected:
            continue
        require(scope == (region, account_id), 'FIELD_EBS_CLOUDTRAIL_EVENT_SCOPE')
        require(volume_action and source == 'ec2.amazonaws.com' and name in TRANSITIONS
                and affected == {volume_ids['old']}, 'FIELD_EBS_CLOUDTRAIL_EXTRA_ACTION')
        require(affected_instances(event) == {targets['old'][1]}, 'FIELD_EBS_CLOUDTRAIL_ACTION_TARGET')
        require(unix_ns >= covered_unix_ns[0], 'FIELD_EBS_CLOUDTRAIL_COVERAGE')
        label, action = validate_action(event, name, volume_ids['old'], targets['old'][1], devices['old'], unix_ns)
        require(label not in actions, 'FIELD_EBS_CLOUDTRAIL_EXTRA_ACTION')
        actions[label] = action
    require(set(actions) == {'attach', 'detach'} and actions['detach']['unix_ns'] < actions['attach']['unix_ns']
            and all(actions['detach'][key] != actions['attach'][key] for key in ('event_id', 'request_id')),
            'FIELD_EBS_CLOUDTRAIL_DETACH_ATTACH')
    return actions
