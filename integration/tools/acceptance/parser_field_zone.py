"""Verify a Parser takeover during independently observed AWS subnet isolation."""

from hashlib import sha256
from pathlib import Path

from parser_field_ec2_node import (
    APPROVAL_FIELDS, MAX_DESCRIBE_BYTES, RAW_FIELDS, bind_old_return, read_provider_input, target_instances,
)
from parser_field_evidence import TLS_PEER_FIELDS, digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS, sampler_origin
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_fis_zone_evidence import PHASES, verify_zone_evidence


SCOPE = 'FIELD_AWS_FIS_AZ_NETWORK_ISOLATION'
OUTAGE_SCOPE = 'FIELD_AWS_OBSERVED_AZ_OUTAGE'
LABEL = 'FIELD_FIS_AZ'
NETWORK_SCOPES = {
    'subnets': 'AWS_EC2_DESCRIBE_SUBNETS',
    'network_interfaces': 'AWS_EC2_DESCRIBE_NETWORK_INTERFACES',
    'network_acls': 'AWS_EC2_DESCRIBE_NETWORK_ACLS',
}
FIS_SCOPES = {
    'experiment': 'AWS_FIS_GET_EXPERIMENT',
    'resolved_targets': 'AWS_FIS_LIST_EXPERIMENT_RESOLVED_TARGETS',
}
ZONE_APPROVAL_FIELDS = (APPROVAL_FIELDS - {'audit'}) | {'vpc_id', 'experiment_arn', 'action_name', *FIS_SCOPES}


def read_request_bound(root, pin, approval, scope, request_field, expected_request, failure, *, label=LABEL):
    require(fields(pin, {'path', 'sha256'}) and isinstance(pin['path'], str) and bool(pin['path'])
            and digest(pin['sha256']), label + '_INPUT')
    raw = pinned_json(root / pin['path'], pin['sha256'], MAX_DESCRIBE_BYTES)
    require(fields(raw, RAW_FIELDS | {'observation_unix_ns', request_field})
            and uint(raw['version'], 1, 1) and raw['scope'] == scope
            and raw['event_id'] == approval['event_id'] and raw['nonce'] == approval['nonce'], label + '_INPUT_IDENTITY')
    require(raw[request_field] == expected_request, failure)
    window = raw['observation_unix_ns']
    require(isinstance(window, list) and len(window) == 2 and uint(window[0], 1)
            and uint(window[1], window[0]), label + '_CLOCK')
    return raw['response'], window


def read_group(root, inputs, approval, scopes):
    require(fields(inputs, scopes.keys()), LABEL + '_INPUT_GROUP')
    raw, times, hashes = {}, {}, {}
    for name, scope in scopes.items():
        pin = inputs[name]
        if name == 'subnets':
            request = {'Filters': [{'Name': 'vpc-id', 'Values': [approval['vpc_id']]}]}
            raw[name], times[name] = read_request_bound(root, pin, approval, scope, 'request', request,
                                                         LABEL + '_SUBNET_INVENTORY_REQUEST')
        elif name == 'resolved_targets':
            experiment_id = approval['experiment_arn'].rsplit('/', 1)[-1]
            raw[name], times[name] = read_request_bound(root, pin, approval, scope, 'requested_experiment_id',
                                                         experiment_id, LABEL + '_RESOLVED_TARGETS_EXPERIMENT')
        else:
            raw[name], times[name] = read_provider_input(root, pin, approval, scope, 'observation_unix_ns',
                                                        MAX_DESCRIBE_BYTES, label=LABEL)
        hashes[name] = pin['sha256']
    return raw, [min(row[0] for row in times.values()), max(row[1] for row in times.values())], hashes


def verify_timeline(capture, report, sides, times, provider_time, native, uncertainty, *, label=LABEL):
    event = capture['event']
    ack = event['acknowledged_ms']
    first = next(((index, row) for index, row in enumerate(report['observations']['new']['samples'])
                  if row['result'] == 'QUALIFIED'), None)
    require(uint(ack) and first is not None and first[0] > 0 and first[1]['started_ms'] >= ack,
            label + '_NEW_OWNER_UNWITNESSED')
    index, qualified = first
    qualified_end = qualified['started_ms'] + qualified['sample_elapsed_ms']
    lower, upper = sampler_origin(capture, sides)
    before, isolated, held, resumed = (times[phase] for phase in PHASES)
    start = native['action_start_unix_ns']
    end = native['action_end_unix_ns']
    start_latest = start + native['action_start_precision_ns']
    end_latest = end + native['action_end_precision_ns']
    require(before[0] - uncertainty >= upper + (event['armed_ms'] + 1) * NS_PER_MS
            and before[1] + uncertainty <= start - uncertainty
            and start_latest + uncertainty <= isolated[0] - uncertainty
            and isolated[1] + uncertainty <= lower + ack * NS_PER_MS
            and held[0] - uncertainty >= upper + (qualified_end + 1) * NS_PER_MS
            and held[1] + uncertainty <= end - uncertainty
            and end_latest + uncertainty <= resumed[0] - uncertainty
            and resumed[1] + uncertainty <= lower + report['old_return']['started_ms'] * NS_PER_MS,
            label + '_TAKEOVER_CLOCK')
    require(provider_time[0] - uncertainty >= end_latest + uncertainty, label + '_PROVIDER_OBSERVATION_CLOCK')

    outage_start, outage_end = isolated[1] + uncertainty, held[0] - uncertainty
    unavailable = 0
    for sample in capture['old']['samples']:
        for key in ('status', 'status_after'):
            wire = sample[key]
            if wire is None or not (outage_start <= lower + wire['started_ms'] * NS_PER_MS
                                    and upper + (wire['finished_ms'] + 1) * NS_PER_MS <= outage_end):
                continue
            require(wire['status'] is None and TLS_PEER_FIELDS.isdisjoint(wire),
                    label + '_OLD_RESPONDED_WHILE_ISOLATED')
            if wire['failure'] == 'IO':
                unavailable += 1
    require(unavailable > 0, label + '_OLD_ISOLATION_UNWITNESSED')
    return index, unavailable


def verify_zone_fault(approval_path, approval_sha256, capture, report, manifest_sha256, capture_sha256, sides,
                      placement, writer_journal, old_periods, runtime_receipts):
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True,
            LABEL + '_REQUIRES_BOUND_TAKEOVER')
    require(placement['version'] == 2 and placement['parser_placement_verified'] is True
            and placement['parser_kv_mount_verified'] is True
            and writer_journal['version'] == 2 and writer_journal.get('writer_journal_verified') is True
            and uint(writer_journal.get('post_return_units'), 1), LABEL + '_REQUIRES_PLACEMENT_AND_JOURNAL')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    if isinstance(approval, dict) and approval.get('scope') == OUTAGE_SCOPE:
        from parser_field_zone_outage import verify_observed_zone_outage

        return verify_observed_zone_outage(
            approval_path.parent, approval, approval_sha256, capture, report, manifest_sha256, capture_sha256,
            sides, placement, writer_journal, old_periods, runtime_receipts)
    event = capture['event']
    require(fields(approval, ZONE_APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == manifest_sha256 and approval['capture_sha256'] == capture_sha256
            and approval['placement_approval_sha256'] == placement['approval_sha256']
            and approval['writer_journal_approval_sha256'] == writer_journal['approval_sha256']
            and approval['event_id'] == report['event_id'] and approval['nonce'] == event['nonce']
            and approval['chain_key'] == report['chain_key'] and approval['cluster_id'] == placement['cluster_id']
            and matches(r'[0-9]{12}', approval['account_id'])
            and matches(r'vpc-(?:[0-9a-f]{8}|[0-9a-f]{17})', approval['vpc_id'])
            and matches(r'arn:[a-z0-9-]+:fis:[a-z0-9-]+:[0-9]{12}:experiment/[A-Za-z0-9_-]{1,64}',
                        approval['experiment_arn'])
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and fields(approval['phases'], set(PHASES)), LABEL + '_APPROVAL')
    region, targets = target_instances(placement)
    zone_ids = {role: placement['domains'][role]['zone_id'] for role in targets}
    instances = {role: target[1] for role, target in targets.items()}
    root = approval_path.parent

    phases, times, hashes = {}, {}, {}
    for phase in PHASES:
        phases[phase], times[phase], hashes[phase] = read_group(root, approval['phases'][phase], approval, NETWORK_SCOPES)
    require(event['receipt'] is not None and hashes['isolated']['network_acls'] == event['receipt']['fault_evidence_sha256'],
            LABEL + '_ACK_BINDING')
    fis, fis_time, fis_hashes = read_group(root, {key: approval[key] for key in FIS_SCOPES}, approval, FIS_SCOPES)
    require(len({value for row in (*hashes.values(), fis_hashes) for value in row.values()})
            == len(PHASES) * len(NETWORK_SCOPES) + len(FIS_SCOPES), LABEL + '_REUSED_RECEIPT')
    native = verify_zone_evidence(phases, fis['experiment'], fis['resolved_targets'], account_id=approval['account_id'],
                                  region=region, vpc_id=approval['vpc_id'], zone_ids=zone_ids, instances=instances,
                                  parser_ips=placement['pod_ips'], experiment_arn=approval['experiment_arn'],
                                  action_name=approval['action_name'])
    observer_clock_uncertainty_ns = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    qualified, unavailable = verify_timeline(capture, report, sides, times, fis_time, native,
                                             observer_clock_uncertainty_ns)
    sample = capture['new']['samples'][qualified]
    survivor_ip = placement['pod_ips']['new']
    require(survivor_ip in native['addresses']['held']['new']
            and all(sample[key] is not None and sample[key].get('tls_peer_ip') == survivor_ip
                    for key in ('status', 'status_after')), LABEL + '_SURVIVOR_ADDRESS')
    returned = bind_old_return(capture, sides, placement, old_periods, runtime_receipts,
                               {placement['pod_ips']['old']} & native['addresses']['resumed']['old'],
                               same_boot=True, label=LABEL)
    require(returned == placement['runtime_receipt_sha256']['old'], LABEL + '_RETURNED_OLD_RUNTIME_CHANGED')

    experiment = native['experiment_arn']
    return dict(version=1, scope=SCOPE, approval_sha256=approval_sha256, zone_fault_execution_verified=True,
                native_event_id=sha256(experiment.encode('utf-8')).hexdigest(), experiment_arn=experiment,
                action_name=native['action_name'], region=region, account_id=approval['account_id'],
                vpc_id=approval['vpc_id'], zone_ids=zone_ids,
                target_subnets=native['target_subnets'], survivor_subnets=native['survivor_subnets'],
                observation_unix_ns=times, observer_clock_uncertainty_ns=observer_clock_uncertainty_ns,
                receipt_sha256=hashes, fis_receipt_sha256=fis_hashes,
                action_unix_ns=[native['action_start_unix_ns'], native['action_end_unix_ns']],
                action_precision_ns=[native['action_start_precision_ns'], native['action_end_precision_ns']],
                old_unavailable_requests=unavailable, returned_runtime_receipt_sha256=returned)
