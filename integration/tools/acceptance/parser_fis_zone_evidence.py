"""Verify AWS FIS subnet isolation from retained AWS CLI JSON responses."""

from calendar import timegm
from datetime import datetime
from decimal import Decimal
from ipaddress import ip_address, ip_network
from math import ceil, isfinite, ulp
import re

from parser_ec2_node_evidence import INSTANCE_ID, NS_PER_SECOND, REGION, ROLES
from parser_field_evidence import fields, matches, require, uint


PHASES = ('before', 'isolated', 'held', 'resumed')
NETWORK_ACTION = 'aws:network:disrupt-connectivity'
SUBNET_TYPE = 'aws:ec2:subnet'
HEX_ID = r'(?:[0-9a-f]{8}|[0-9a-f]{17})'
SUBNET_ID = 'subnet-' + HEX_ID
ZONE_ID = r'[a-z0-9-]+-az[0-9]+'
TIMESTAMP = (r'([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(?:\.([0-9]{1,9}))?'
             r'(Z|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9])')
DURATION = r'PT(?:([0-9]{1,5})H)?(?:([0-9]{1,5})M)?(?:([0-9]{1,5})S)?'
RULE_FIELDS = {'RuleNumber', 'Egress', 'Protocol', 'RuleAction', 'CidrBlock', 'Ipv6CidrBlock', 'IcmpTypeCode', 'PortRange'}


def aws_time(value):
    # The API uses seconds since the epoch. AWS CLI can render the same
    # timestamp as ISO 8601. Budget both display precision and JSON float loss.
    if type(value) is int:
        require(uint(value * NS_PER_SECOND, 1), 'FIELD_FIS_ACTION_TIME')
        return value * NS_PER_SECOND, NS_PER_SECOND
    if type(value) is float:
        require(isfinite(value) and 0 < value < 2 ** 64 / NS_PER_SECOND, 'FIELD_FIS_ACTION_TIME')
        decimal = Decimal(str(value))
        rounding = ceil(ulp(value) * NS_PER_SECOND) + 1
        base = int(decimal * NS_PER_SECOND) - rounding
        precision = max(1, 10 ** max(0, 9 + decimal.as_tuple().exponent)) + 2 * rounding
        require(uint(base, 1) and uint(base + precision), 'FIELD_FIS_ACTION_TIME')
        return base, precision
    match = re.fullmatch(TIMESTAMP, value) if isinstance(value, str) else None
    require(match is not None and match[3] != '-00:00', 'FIELD_FIS_ACTION_TIME')
    seconds, fraction, offset = match.groups()
    try:
        date = datetime.fromisoformat(seconds + ('+00:00' if offset == 'Z' else offset))
        fraction = fraction or ''
        unix_ns = timegm(date.utctimetuple()) * NS_PER_SECOND + int(fraction.ljust(9, '0'))
    except (OverflowError, ValueError):
        raise ValueError('FIELD_FIS_ACTION_TIME') from None
    require(uint(unix_ns, 1), 'FIELD_FIS_ACTION_TIME')
    return unix_ns, 10 ** (9 - len(fraction))


def action_duration_ns(value):
    match = re.fullmatch(DURATION, value) if isinstance(value, str) else None
    require(match is not None, 'FIELD_FIS_ACTION_DURATION')
    hours, minutes, seconds = (int(part or 0) for part in match.groups())
    seconds += hours * 3600 + minutes * 60
    require(60 <= seconds <= 43200, 'FIELD_FIS_ACTION_DURATION')
    return seconds * NS_PER_SECOND


def isolated_action(raw, resolved, account_id, region, experiment_arn, action_name, target_subnets):
    arn = re.fullmatch(rf'arn:(aws(?:-[a-z0-9-]+)?):fis:{region}:{account_id}:experiment/(EXP[A-Za-z0-9]{{1,61}})',
                       experiment_arn)
    require(arn is not None and isinstance(raw, dict) and isinstance(raw.get('experiment'), dict),
            'FIELD_FIS_EXPERIMENT')
    experiment = raw['experiment']
    options, state = experiment.get('experimentOptions'), experiment.get('state')
    require(experiment.get('arn') == experiment_arn and experiment.get('id') == arn[2]
            and isinstance(state, dict) and state.get('status') == 'completed' and 'error' not in state
            and isinstance(options, dict) and options.get('actionsMode') == 'run-all'
            and options.get('accountTargeting', 'single-account') == 'single-account', 'FIELD_FIS_EXPERIMENT')
    actions = experiment.get('actions')
    require(fields(actions, {action_name}) and isinstance(actions[action_name], dict), 'FIELD_FIS_ACTION')
    action = actions[action_name]
    state, parameters, targets = action.get('state'), action.get('parameters'), action.get('targets')
    require(action.get('actionId') == NETWORK_ACTION and isinstance(state, dict) and state.get('status') == 'completed'
            and 'error' not in state and action.get('startAfter', []) == [] and fields(parameters, {'scope', 'duration'})
            and parameters['scope'] == 'all' and fields(targets, {'Subnets'})
            and matches(r'[^\s]{1,64}', targets['Subnets']), 'FIELD_FIS_ACTION')
    duration_ns = action_duration_ns(parameters['duration'])
    name = targets['Subnets']
    target_definitions = experiment.get('targets')
    require(fields(target_definitions, {name}) and isinstance(target_definitions[name], dict)
            and target_definitions[name].get('resourceType') == SUBNET_TYPE
            and target_definitions[name].get('selectionMode') == 'ALL', 'FIELD_FIS_TARGET_SET')
    expected = {f'arn:{arn[1]}:ec2:{region}:{account_id}:subnet/{subnet}' for subnet in target_subnets}
    explicit = target_definitions[name].get('resourceArns', [])
    require(isinstance(explicit, list) and all(isinstance(value, str) for value in explicit)
            and (not explicit or len(set(explicit)) == len(explicit) and set(explicit) == expected),
            'FIELD_FIS_TARGET_SET')
    require(isinstance(resolved, dict) and resolved.get('nextToken') is None
            and isinstance(resolved.get('resolvedTargets'), list), 'FIELD_FIS_TARGET_SET')
    found = set()
    for row in resolved['resolvedTargets']:
        require(isinstance(row, dict) and row.get('targetName') == name and row.get('resourceType') == SUBNET_TYPE
                and isinstance(row.get('targetInformation'), dict), 'FIELD_FIS_TARGET_SET')
        # The native API specifies a string map, without pinning its key spelling.
        values = row['targetInformation'].values()
        require(all(isinstance(value, str) for value in values), 'FIELD_FIS_TARGET_SET')
        arns = {value for value in values if value.startswith('arn:')}
        require(len(arns) == 1 and arns <= expected and not arns & found, 'FIELD_FIS_TARGET_SET')
        found.update(arns)
    require(found == expected, 'FIELD_FIS_TARGET_SET')
    start, start_precision = aws_time(action.get('startTime'))
    end, end_precision = aws_time(action.get('endTime'))
    exp_start, _ = aws_time(experiment.get('startTime'))
    exp_end, exp_end_precision = aws_time(experiment.get('endTime'))
    require(exp_start <= start and start + start_precision <= end and end < exp_end + exp_end_precision,
            'FIELD_FIS_ACTION_TIME')
    require(end + end_precision - start >= duration_ns, 'FIELD_FIS_ACTION_DURATION')
    return dict(experiment_arn=experiment_arn, experiment_id=arn[2], action_name=action_name,
                action_start_unix_ns=start, action_end_unix_ns=end,
                action_start_precision_ns=start_precision, action_end_precision_ns=end_precision)


def items(raw, member, code):
    require(isinstance(raw, dict) and raw.get('NextToken') is None and isinstance(raw.get(member), list)
            and all(isinstance(row, dict) for row in raw[member]), code)
    return raw[member]


def parse_network(value, family, code):
    require(isinstance(value, str) and '/' in value, code)
    try:
        network = ip_network(value)
    except ValueError:
        raise ValueError(code) from None
    require(network.version == family and str(network) == value, code)
    return network


def describe_subnets(raw, account_id, region, vpc_id):
    code = 'FIELD_FIS_SUBNET_INVENTORY'
    subnets = {}
    for row in items(raw, 'Subnets', code):
        subnet, zone_id, zone = row.get('SubnetId'), row.get('AvailabilityZoneId'), row.get('AvailabilityZone')
        require(matches(SUBNET_ID, subnet) and subnet not in subnets and matches(ZONE_ID, zone_id)
                and matches(rf'{region}[a-z0-9-]+', zone) and row.get('VpcId') == vpc_id
                and row.get('OwnerId') == account_id and row.get('State') == 'available', code)
        ipv6_only = row.get('Ipv6Native', False)
        require(type(ipv6_only) is bool and type(row.get('AssignIpv6AddressOnCreation', False)) is bool, code)
        cidrs = []
        if ipv6_only:
            require(row.get('CidrBlock') is None, code)
        else:
            cidrs.append(parse_network(row.get('CidrBlock'), 4, code))
        for association in items(row, 'Ipv6CidrBlockAssociationSet', code) if 'Ipv6CidrBlockAssociationSet' in row else []:
            state = association.get('Ipv6CidrBlockState')
            require(isinstance(state, dict) and state.get('State') == 'associated', code)
            cidrs.append(parse_network(association.get('Ipv6CidrBlock'), 6, code))
        require(len(set(cidrs)) == len(cidrs) and bool(cidrs)
                and (not row.get('AssignIpv6AddressOnCreation') or any(cidr.version == 6 for cidr in cidrs)), code)
        subnets[subnet] = (zone_id, zone, frozenset(cidrs))
    require(bool(subnets), code)
    return subnets


def network_address(value, cidrs, family):
    code = 'FIELD_FIS_ENI_ADDRESS'
    require(isinstance(value, str) and '%' not in value, code)
    try:
        address = ip_address(value)
    except ValueError:
        raise ValueError(code) from None
    require(str(address) == value and address.version == family
            and not (address.is_unspecified or address.is_loopback or address.is_link_local or address.is_multicast)
            and any(address in cidr for cidr in cidrs), code)
    return value


def describe_network_interfaces(raw, account_id, vpc_id, zone_ids, instances, parser_ips, subnets):
    code = 'FIELD_FIS_ENI_INVENTORY'
    roles = {instance: role for role, instance in instances.items()}
    addresses = {role: set() for role in ROLES}
    memberships = {}
    for row in items(raw, 'NetworkInterfaces', code):
        eni, subnet, attachment = row.get('NetworkInterfaceId'), row.get('SubnetId'), row.get('Attachment')
        require(matches('eni-' + HEX_ID, eni) and eni not in memberships and matches(SUBNET_ID, subnet)
                and subnet in subnets and row.get('VpcId') == vpc_id and row.get('OwnerId') == account_id
                and row.get('Status') == 'in-use' and isinstance(attachment, dict)
                and matches(INSTANCE_ID, attachment.get('InstanceId')) and attachment['InstanceId'] in roles
                and attachment.get('InstanceOwnerId') == account_id and attachment.get('Status') == 'attached'
                and matches('eni-attach-' + HEX_ID, attachment.get('AttachmentId')), code)
        role = roles[attachment['InstanceId']]
        zone_id, zone, cidrs = subnets[subnet]
        require(zone_id == zone_ids[role] and row.get('AvailabilityZone') == zone, code)
        memberships[eni] = (role, subnet, attachment['AttachmentId'])
        if 'PrivateIpAddress' in row:
            addresses[role].add(network_address(row['PrivateIpAddress'], cidrs, 4))
        for member, key, family in (('PrivateIpAddresses', 'PrivateIpAddress', 4),
                                    ('Ipv6Addresses', 'Ipv6Address', 6)):
            if member in row:
                addresses[role].update(network_address(address.get(key), cidrs, family)
                                       for address in items(row, member, code))
    require(all(parser_ips[role] in addresses[role] for role in ROLES)
            and addresses['old'].isdisjoint(addresses['new'])
            and len(set(binding[2] for binding in memberships.values())) == len(memberships), 'FIELD_FIS_ENI_ADDRESS')
    return memberships, addresses


def acl_tags(row):
    code = 'FIELD_FIS_ACL_INVENTORY'
    tags = {}
    for tag in items(row, 'Tags', code) if 'Tags' in row else []:
        require(isinstance(tag.get('Key'), str) and tag['Key'] not in tags and isinstance(tag.get('Value'), str), code)
        tags[tag['Key']] = tag['Value']
    return tags


def acl_selector(value, keys, minimum, maximum):
    if value is None:
        return ()
    require(fields(value, set(keys)) and all(type(value[key]) is int and minimum <= value[key] <= maximum for key in keys),
            'FIELD_FIS_ACL_RULE')
    return tuple(value[key] for key in keys)


def acl_rules(acl):
    code = 'FIELD_FIS_ACL_RULE'
    rules = {}
    for row in items(acl, 'Entries', code):
        number, egress, protocol, action = (row.get(key) for key in ('RuleNumber', 'Egress', 'Protocol', 'RuleAction'))
        require(row.keys() <= RULE_FIELDS and uint(number, 1, 32768) and type(egress) is bool
                and matches(r'-1|0|[1-9][0-9]{0,2}', protocol) and int(protocol) <= 255
                and action in ('allow', 'deny') and ('CidrBlock' in row) != ('Ipv6CidrBlock' in row), code)
        family = 4 if 'CidrBlock' in row else 6
        cidr = parse_network(row['CidrBlock' if family == 4 else 'Ipv6CidrBlock'], family, code)
        ports = acl_selector(row.get('PortRange'), ('From', 'To'), 0, 65535)
        icmp = acl_selector(row.get('IcmpTypeCode'), ('Type', 'Code'), -1, 255)
        require(not ports or ports[0] <= ports[1], code)
        if number >= 32767:
            # EC2 reports these catch-all rules even when no user rules exist.
            require(number == (32767 if family == 4 else 32768) and cidr.prefixlen == 0 and protocol == '-1'
                    and action == 'deny' and not ports and not icmp, code)
        key = (egress, family, number)
        require(key not in rules, code)
        rules[key] = (cidr, protocol, action, ports, icmp)
    return rules


def describe_network_acls(raw, account_id, vpc_id, subnets):
    code = 'FIELD_FIS_ACL_INVENTORY'
    bindings, ids, associations = {}, set(), set()
    for row in items(raw, 'NetworkAcls', code):
        acl = row.get('NetworkAclId')
        require(matches('acl-' + HEX_ID, acl) and acl not in ids and row.get('VpcId') == vpc_id
                and row.get('OwnerId') == account_id, code)
        ids.add(acl)
        tags, rules = acl_tags(row), acl_rules(row)
        for binding in items(row, 'Associations', code):
            subnet, association = binding.get('SubnetId'), binding.get('NetworkAclAssociationId')
            require(matches(SUBNET_ID, subnet) and subnet in subnets and subnet not in bindings
                    and binding.get('NetworkAclId') == acl and matches('aclassoc-' + HEX_ID, association)
                    and association not in associations, code)
            associations.add(association)
            bindings[subnet] = (acl, association, tags.get('managedbyFIS') == 'true', rules)
    require(bindings.keys() == subnets.keys(), code)
    return bindings


def exclude_network(uncovered, denied):
    remainder = []
    for scope in uncovered:
        if not scope.overlaps(denied):
            remainder.append(scope)
        elif not scope.subnet_of(denied):
            remainder.extend(scope.address_exclude(denied))
    return remainder


def verify_acl_isolation(rules, own_networks):
    for family in {network.version for network in own_networks}:
        for egress in (False, True):
            uncovered = [ip_network('0.0.0.0/0' if family == 4 else '::/0')]
            for own in (network for network in own_networks if network.version == family):
                uncovered = exclude_network(uncovered, own)
            for (direction, rule_family, number), (cidr, protocol, action, ports, icmp) in sorted(rules.items()):
                if (direction, rule_family) != (egress, family) or not uncovered:
                    continue
                # First effective allow outside the local subnet defeats isolation.
                require(action != 'allow' or not any(cidr.overlaps(scope) for scope in uncovered),
                        'FIELD_FIS_ACL_ROUTED_ALLOW')
                # Only unconditional, explicit deny rules can cover the proof.
                if action == 'deny' and protocol == '-1' and not ports and not icmp and number < 32767:
                    uncovered = exclude_network(uncovered, cidr)
            require(not uncovered, 'FIELD_FIS_ACL_ROUTED_DENY')


def verify_zone_evidence(phases, experiment, resolved_targets, *, account_id, region, vpc_id, zone_ids, instances,
                         parser_ips, experiment_arn, action_name):
    """Bind a completed single-account experiment to independently retained VPC observations."""
    require(fields(phases, set(PHASES)) and all(fields(row, {'subnets', 'network_interfaces', 'network_acls'})
                                               for row in phases.values())
            and matches(r'[0-9]{12}', account_id) and matches(REGION, region) and matches('vpc-' + HEX_ID, vpc_id)
            and fields(zone_ids, set(ROLES)) and all(matches(ZONE_ID, zone_ids[role]) for role in ROLES)
            and zone_ids['old'] != zone_ids['new'] and fields(instances, set(ROLES))
            and all(matches(INSTANCE_ID, instances[role]) for role in ROLES) and instances['old'] != instances['new']
            and fields(parser_ips, set(ROLES)) and all(isinstance(parser_ips[role], str) for role in ROLES)
            and isinstance(experiment_arn, str) and matches(r'[^\s]{1,64}', action_name), 'FIELD_FIS_ZONE_TARGETS')
    geometry, memberships, addresses, acls = {}, {}, {}, {}
    for phase in PHASES:
        raw = phases[phase]
        geometry[phase] = describe_subnets(raw['subnets'], account_id, region, vpc_id)
        require(geometry[phase] == geometry['before'], 'FIELD_FIS_SUBNET_CHANGED')
        memberships[phase], addresses[phase] = describe_network_interfaces(
            raw['network_interfaces'], account_id, vpc_id, zone_ids, instances, parser_ips, geometry[phase])
        require(memberships[phase] == memberships['before'], 'FIELD_FIS_ENI_CHANGED')
        acls[phase] = describe_network_acls(raw['network_acls'], account_id, vpc_id, geometry[phase])
    subnets = geometry['before']
    target_subnets = {subnet for subnet, (zone_id, _, _) in subnets.items() if zone_id == zone_ids['old']}
    survivor_subnets = {subnet for role, subnet, _ in memberships['before'].values() if role == 'new'}
    require(bool(target_subnets) and bool(survivor_subnets) and target_subnets.isdisjoint(survivor_subnets),
            'FIELD_FIS_ZONE_TARGETS')
    action = isolated_action(experiment, resolved_targets, account_id, region, experiment_arn, action_name, target_subnets)
    original_ids = {entry[0] for entry in acls['before'].values()}
    for subnet, (original, _, old_managed, original_rules) in acls['before'].items():
        if subnet not in target_subnets:
            require(all(row[subnet] == acls['before'][subnet] for row in acls.values()), 'FIELD_FIS_ACL_SURVIVOR_CHANGED')
            continue
        restored, _, restored_managed, restored_rules = acls['resumed'][subnet]
        require(restored == original and restored_rules == original_rules and not old_managed and not restored_managed,
                'FIELD_FIS_ACL_NOT_RESTORED')
        isolated, _, managed, isolated_rules = acls['isolated'][subnet]
        require(managed and isolated not in original_ids and acls['held'][subnet] == acls['isolated'][subnet],
                'FIELD_FIS_ACL_NOT_HELD')
        verify_acl_isolation(isolated_rules, subnets[subnet][2])
    return dict(action, addresses=addresses, target_subnets=sorted(target_subnets), survivor_subnets=sorted(survivor_subnets))
