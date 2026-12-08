"""Bind a provider-reported AWS impairment to a normal Parser takeover."""

from hashlib import sha256

from parser_aws_zone_outage_evidence import verify_aws_zone_outage
from parser_field_ec2_node import (
    APPROVAL_FIELDS, MAX_DESCRIBE_BYTES, bind_old_return, read_provider_input, target_instances,
)
from parser_field_evidence import fields, matches, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_zone import OUTAGE_SCOPE as SCOPE, read_request_bound, verify_timeline


LABEL = 'FIELD_ZONE_OUTAGE'
PROVIDER_SCOPES = {
    'health': 'AWS_HEALTH_DESCRIBE_EVENTS',
    'affected': 'AWS_HEALTH_DESCRIBE_AFFECTED_ENTITIES',
}
STATUS_SCOPES = {
    'subnets': 'AWS_EC2_DESCRIBE_SUBNETS',
    'instances': 'AWS_EC2_DESCRIBE_INSTANCES',
    'status': 'AWS_EC2_DESCRIBE_INSTANCE_STATUS',
}
PHASE_NAMES = {'before': 'before', 'impaired': 'isolated', 'held': 'held', 'resumed': 'resumed'}
OUTAGE_FIELDS = (APPROVAL_FIELDS - {'audit'}) | {'event_arn', 'vpc_id', *PROVIDER_SCOPES}


def read_group(root, approval, entries, scopes, used):
    require(fields(entries, set(scopes)), LABEL + '_RECEIPT_SET')
    responses, windows, pins = {}, {}, {}
    for name, scope in scopes.items():
        pin = entries[name]
        if name == 'subnets':
            request = {'Filters': [{'Name': 'vpc-id', 'Values': [approval['vpc_id']]}]}
            responses[name], windows[name] = read_request_bound(
                root, pin, approval, scope, 'request', request, LABEL + '_SUBNET_REQUEST', label=LABEL)
        else:
            responses[name], windows[name] = read_provider_input(
                root, pin, approval, scope, 'observation_unix_ns', MAX_DESCRIBE_BYTES, label=LABEL)
        require(pin['sha256'] not in used, LABEL + '_REUSED_RECEIPT')
        used.add(pin['sha256'])
        pins[name] = pin['sha256']
    return responses, windows, pins


def verify_observed_zone_outage(root, approval, approval_sha256, capture, report, manifest_sha256, capture_sha256,
                               sides, placement, writer, old_periods, runtime_receipts):
    event = capture['event']
    require(fields(approval, OUTAGE_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == manifest_sha256 and approval['capture_sha256'] == capture_sha256
            and approval['event_id'] == report['event_id'] and approval['nonce'] == event['nonce']
            and approval['chain_key'] == report['chain_key'] and approval['cluster_id'] == placement['cluster_id']
            and approval['placement_approval_sha256'] == placement['approval_sha256']
            and approval['writer_journal_approval_sha256'] == writer['approval_sha256']
            and matches(r'[0-9]{12}', approval['account_id'])
            and matches(r'vpc-(?:[0-9a-f]{8}|[0-9a-f]{17})', approval['vpc_id'])
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and fields(approval['phases'], set(PHASE_NAMES)), LABEL + '_APPROVAL')
    region, targets = target_instances(placement)
    zone_ids = {role: placement['domains'][role]['zone_id'] for role in targets}
    used = set()
    provider, provider_times, provider_pins = read_group(
        root, approval, {name: approval[name] for name in PROVIDER_SCOPES}, PROVIDER_SCOPES, used)
    phases, times, hashes, status_times = {}, {}, {}, {}
    for name, phase in PHASE_NAMES.items():
        phases[name], observed, hashes[name] = read_group(root, approval, approval['phases'][name], STATUS_SCOPES, used)
        times[phase] = [min(row[0] for row in observed.values()), max(row[1] for row in observed.values())]
        status_times[name] = observed['status']
    require(event['receipt'] is not None
            and event['receipt']['fault_evidence_sha256'] == hashes['impaired']['status'], LABEL + '_ACK_BINDING')
    native = verify_aws_zone_outage(
        provider['health'], provider['affected'], phases, account_id=approval['account_id'], region=region,
        vpc_id=approval['vpc_id'], zone_ids=zone_ids, instances={role: target[1] for role, target in targets.items()},
        event_arn=approval['event_arn'])
    uncertainty = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    start, end = native['outage_unix_ns']
    start_precision, end_precision = native['outage_precision_ns']
    affected_time = provider_times['affected']
    affected_update, update_precision = native['affected_entity_update_unix_ns']
    require(start + start_precision + uncertainty <= affected_time[0] - uncertainty
            and affected_update + update_precision + uncertainty <= affected_time[0] - uncertainty
            and affected_time[1] + uncertainty <= end - uncertainty, LABEL + '_AFFECTED_CLOCK')
    for name in ('impaired', 'held'):
        recorded_since = native['impaired_since_unix_ns'][name] + native['impaired_since_precision_ns'][name]
        require(recorded_since + uncertainty <= status_times[name][0] - uncertainty, LABEL + '_IMPAIRED_CLOCK')
    # Capacity and dependency verifiers consume the same conservative bracket
    # for either failure source. The evidence scope still identifies the source.
    timeline = dict(action_start_unix_ns=start, action_start_precision_ns=start_precision,
                    action_end_unix_ns=end, action_end_precision_ns=end_precision)
    qualified, unavailable = verify_timeline(capture, report, sides, times, provider_times['health'],
                                             timeline, uncertainty, label=LABEL)
    sample = capture['new']['samples'][qualified]
    survivor = placement['pod_ips']['new']
    require(survivor in native['addresses']['held']['new']
            and all(sample[key] is not None and sample[key].get('tls_peer_ip') == survivor
                    for key in ('status', 'status_after')), LABEL + '_SURVIVOR_ADDRESS')
    old_address = placement['pod_ips']['old']
    require(old_address in native['addresses']['before']['old']
            and survivor in native['addresses']['before']['new'], LABEL + '_OPENING_ADDRESSES')
    returned = bind_old_return(capture, sides, placement, old_periods, runtime_receipts,
                               {old_address} & native['addresses']['resumed']['old'], same_boot=None, label=LABEL)
    arn = native['event_arn']
    return dict(version=1, scope=SCOPE, approval_sha256=approval_sha256, zone_fault_execution_verified=True,
                capture_sha256=capture_sha256, manifest_sha256=manifest_sha256, event_id=approval['event_id'],
                chain_key=approval['chain_key'], evidence_interval_sha256=writer['evidence_sha256'],
                native_event_id=sha256(arn.encode('utf-8')).hexdigest(), account_id=approval['account_id'],
                region=region, vpc_id=approval['vpc_id'], zone_ids=zone_ids,
                target_subnets=native['target_subnets'], survivor_subnets=native['survivor_subnets'],
                observation_unix_ns=times, observer_clock_uncertainty_ns=uncertainty, receipt_sha256=hashes,
                provider_receipt_sha256=provider_pins, action_unix_ns=[start, end],
                action_precision_ns=[start_precision, end_precision], old_unavailable_requests=unavailable,
                returned_runtime_receipt_sha256=returned)
