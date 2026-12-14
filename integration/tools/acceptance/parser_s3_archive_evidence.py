"""Reconcile exact archive reads with independently pinned AWS S3 provider records."""

from base64 import b64encode
from hashlib import sha256
from urllib.parse import urlsplit

from parser_ec2_node_evidence import REGION
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_router import approved_input
from parser_field_sampler import pinned_json
from parser_fis_zone_evidence import aws_time, items


PROVIDER_SCOPE = 'AWS_S3_REGIONAL_VERSIONED_OBJECTS'
HEAD_SCOPE = 'AWS_S3_HEAD_OBJECT'
SHARD_BYTES = 1 << 20
PROVIDER_FIELDS = {'scope', 'region', 'account_id', 'bucket', 'prefix', 'gateway_base_url', 'principal_arn',
                   'cloudtrail', 'objects', 'clock_uncertainty_ms'}
OBSERVATION_FIELDS = {'url_sha256', 'request_id', 'host_id_sha256', 'version_id', 'storage_class', 'size', 'read_unix_ns'}
HEAD_FIELDS = {'version', 'scope', 'region', 'expected_bucket_owner', 'bucket', 'key', 'version_id', 'response'}
REQUEST_ID = r'[a-zA-Z0-9-]{8,128}'
VERSION_ID = r'[!-~]{1,1024}'
EVENT_ID = r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}'
STORAGE_CLASSES = {'STANDARD', 'STANDARD_IA'}
MAX_CLOUDTRAIL_BYTES = 8 << 20
MAX_HEAD_BYTES = 64 << 10
MAX_PROVIDER_EVENTS = 8192
MAX_OBJECT_BYTES = 64 << 20


def gateway_directory(raw, payload_sha256):
    code = 'FIELD_ARCHIVE_PROVIDER_ENDPOINT'
    require(isinstance(raw, str) and len(raw) <= 2048, code)
    try:
        parsed = urlsplit(raw)
        host, port = parsed.hostname, parsed.port
    except ValueError:
        raise ValueError(code) from None
    require(parsed.scheme == 'https' and host is not None
            and all(matches(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?', label) for label in host.split('.'))
            and parsed.netloc == (host if port is None else f'{host}:{port}')
            and (port is None or port > 0) and not parsed.query and not parsed.fragment
            and (not parsed.path or matches(r'(?:/[A-Za-z0-9._-]+)+', parsed.path))
            and all(part not in ('.', '..') for part in parsed.path.split('/'))
            and raw == f'https://{parsed.netloc}{parsed.path}', code)
    # The URL in the network response canonicalizes an explicit HTTPS default port.
    authority = host if port in (None, 443) else f'{host}:{port}'
    return f'https://{authority}{parsed.path}/public-v2/{payload_sha256}'


def archive_objects(manifest, pin, manifest_size):
    """Derive ordered (object key suffix, size, digest) from the pinned public-v2 manifest."""
    objects = {'manifest': ('manifest.json', manifest_size, pin)}
    size = manifest['size']
    if 'shard_sha256' not in manifest:
        objects['payload'] = ('bootstrap.pb', size, manifest['sha256'])
        return objects
    hashes = manifest['shard_sha256']
    require(isinstance(hashes, str) and SHARD_BYTES < size <= MAX_OBJECT_BYTES,
            'FIELD_ARCHIVE_CHECKPOINT_MANIFEST')
    pins = hashes.split(',')
    require(len(pins) == (size + SHARD_BYTES - 1) // SHARD_BYTES
            and all(digest(checksum) and checksum != '0' * 64 for checksum in pins),
            'FIELD_ARCHIVE_CHECKPOINT_MANIFEST')
    for i, checksum in enumerate(pins):
        count = min(SHARD_BYTES, size - i * SHARD_BYTES)
        objects[f'shard_{i:04d}'] = (f'bootstrap-{i:04d}.pb', count, checksum)
    return objects


def object_times(receipt, expected, objects, recovery, zone, clock_ms):
    data = receipt['object_reads']
    require(fields(data, objects.keys()), 'FIELD_ARCHIVE_PROVIDER_OBJECT_READS')
    last_end = receipt['recovery_unix_ns'][0]
    clock = clock_ms * NS_PER_MS
    request_ids = set()
    for role, (leaf, size, _) in objects.items():
        entry = data[role]
        require(fields(entry, OBSERVATION_FIELDS) and matches(REQUEST_ID, entry['request_id'])
                and entry['request_id'] not in request_ids
                and digest(entry['host_id_sha256']) and entry['host_id_sha256'] != '0' * 64
                and matches(VERSION_ID, entry['version_id']) and entry['version_id'] != 'null'
                and ',' not in entry['version_id']
                and (entry['storage_class'] is None or matches(r'[A-Z0-9_]{1,64}', entry['storage_class']))
                and uint(entry['size'], size, size)
                and entry['url_sha256'] == sha256(f'{expected}/{leaf}'.encode()).hexdigest(),
                'FIELD_ARCHIVE_PROVIDER_OBJECT_READS')
        request_ids.add(entry['request_id'])
        times = entry['read_unix_ns']
        require(isinstance(times, list) and len(times) == 2 and uint(times[0], last_end)
                and uint(times[1], times[0] + 1, receipt['recovery_unix_ns'][1])
                and zone[0] <= recovery[0] <= times[0] - clock < times[1] + clock <= recovery[1] <= zone[1],
                'FIELD_ARCHIVE_PROVIDER_OBJECT_TIME')
        last_end = times[1]
    return data


def versioned_head(raw, policy, key, object_read, expected_sha256):
    code = 'FIELD_ARCHIVE_PROVIDER_HEAD'
    require(fields(raw, HEAD_FIELDS) and uint(raw['version'], 1, 1) and raw['scope'] == HEAD_SCOPE
            and raw['bucket'] == policy['bucket'] and raw['region'] == policy['region']
            and raw['expected_bucket_owner'] == policy['account_id'] and raw['key'] == key
            and raw['version_id'] == object_read['version_id'] and isinstance(raw['response'], dict), code)
    head = raw['response']
    require(head.get('VersionId') == object_read['version_id'] and head.get('DeleteMarker', False) is False
            and uint(head.get('ContentLength'), object_read['size'], object_read['size']), code)
    # Native HeadObject omits the storage class for the STANDARD class.
    storage = head.get('StorageClass', 'STANDARD')
    require(storage == (object_read['storage_class'] or 'STANDARD') and storage in STORAGE_CLASSES,
            'FIELD_ARCHIVE_PROVIDER_STORAGE_CLASS')
    if head.get('ChecksumType') != 'FULL_OBJECT' or head.get('ChecksumSHA256') is None:
        return None
    checksum = b64encode(bytes.fromhex(expected_sha256)).decode('ascii')
    require(head['ChecksumSHA256'] == checksum, 'FIELD_ARCHIVE_PROVIDER_HEAD_CHECKSUM')
    return storage


def trail_access(record, policy, object_read, key, zone, recovery_clock_ms):
    code = 'FIELD_ARCHIVE_PROVIDER_CLOUDTRAIL'
    bucket, account, region = (policy[name] for name in ('bucket', 'account_id', 'region'))
    require(record.get('eventSource') == 's3.amazonaws.com' and record.get('eventName') == 'GetObject'
            and record.get('eventType') == 'AwsApiCall' and record.get('eventCategory') == 'Data'
            and record.get('managementEvent') is False and record.get('readOnly') is True
            and record.get('errorCode') is None and record.get('errorMessage') is None
            and record.get('recipientAccountId') == account and record.get('awsRegion') == region
            and matches(EVENT_ID, record.get('eventID')), code)
    request, identity, native = (record.get(name) for name in ('requestParameters', 'userIdentity', 'additionalEventData'))
    require(isinstance(request, dict) and request.get('bucketName') == bucket and request.get('key') == key
            and isinstance(request.get('Host'), str)
            and request.get('Host') in {f'{bucket}.s3.{region}.amazonaws.com', f's3.{region}.amazonaws.com',
                                        f'{bucket}.s3.amazonaws.com'}
            and isinstance(identity, dict) and identity.get('type') == 'AssumedRole'
            and isinstance(native, dict) and native.get('SignatureVersion') == 'SigV4'
            and matches(r'[A-Za-z0-9+/=_-]{8,512}', native.get('x-amz-id-2'))
            and sha256(native['x-amz-id-2'].encode()).hexdigest() == object_read['host_id_sha256'], code)
    session = identity.get('sessionContext')
    issuer = session.get('sessionIssuer') if isinstance(session, dict) else None
    require(isinstance(issuer, dict) and issuer.get('type') == 'Role'
            and issuer.get('arn') == policy['principal_arn']
            and issuer.get('accountId') == identity.get('accountId') == policy['principal_arn'].split(':')[4], code)
    resources = items(record, 'resources', code)
    require(len(resources) == 2
            and any(row.get('type') == 'AWS::S3::Bucket' and row.get('ARN') == f'arn:aws:s3:::{bucket}'
                    and row.get('accountId') == account for row in resources)
            and any(row.get('type') == 'AWS::S3::Object' and row.get('ARN') == f'arn:aws:s3:::{bucket}/{key}'
                    and row.get('accountId', account) == account for row in resources), code)
    time = record.get('eventTime')
    require(matches(r'\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?Z', time), code)
    start, precision = aws_time(time)
    provider_clock = policy['clock_uncertainty_ms'] * NS_PER_MS
    router_clock = recovery_clock_ms * NS_PER_MS
    lower, upper = start - provider_clock, start + precision + provider_clock
    fetch_start, fetch_end = object_read['read_unix_ns']
    require(zone[0] <= lower < upper <= zone[1] and lower <= fetch_end + router_clock
            and fetch_start - router_clock <= upper, 'FIELD_ARCHIVE_PROVIDER_CLOUDTRAIL_TIME')
    if request.get('versionId') is None or native.get('bytesTransferredOut') is None:
        return None
    require(request['versionId'] == object_read['version_id']
            and uint(native['bytesTransferredOut'], object_read['size'], object_read['size']), code)
    return record['eventID']


def verify_provider_archive(root, provider, receipt, objects, recovery, zone, recovery_clock_ms):
    """Return the corroborated placement report or an explicit missing-evidence reason."""
    require(fields(provider, PROVIDER_FIELDS) and provider['scope'] == PROVIDER_SCOPE
            and matches(REGION, provider['region']) and matches(r'[0-9]{12}', provider['account_id'])
            and matches(r'[a-z0-9][a-z0-9-]{1,61}[a-z0-9]', provider['bucket'])
            and matches(r'(?:[A-Za-z0-9_-]+/)*', provider['prefix'])
            and matches(r'arn:aws:iam::[0-9]{12}:role/[A-Za-z0-9+=,.@_/-]{1,512}', provider['principal_arn'])
            and uint(provider['clock_uncertainty_ms'], 0, 60_000) and fields(provider['objects'], objects.keys()),
            'FIELD_ARCHIVE_PROVIDER_APPROVAL')
    expected = gateway_directory(provider['gateway_base_url'], receipt['payload_sha256'])
    if 'object_reads' not in receipt:
        return None, 'FIELD_ARCHIVE_PROVIDER_RESPONSE_IDS_MISSING'
    reads = object_times(receipt, expected, objects, recovery, zone, recovery_clock_ms)
    trail_path, trail_pin = approved_input(root, provider['cloudtrail'])
    trail = items(pinned_json(trail_path, trail_pin, MAX_CLOUDTRAIL_BYTES), 'Records', 'FIELD_ARCHIVE_PROVIDER_CLOUDTRAIL')
    require(len(trail) <= MAX_PROVIDER_EVENTS, 'FIELD_ARCHIVE_PROVIDER_CLOUDTRAIL')
    storage_classes, head_pins, event_ids = {}, {}, set()
    for role, (leaf, _, expected_sha256) in objects.items():
        read = reads[role]
        key = f'{provider["prefix"]}public-v2/{receipt["payload_sha256"]}/{leaf}'
        events = [record for record in trail if record.get('requestID') == read['request_id']]
        if not events:
            return None, 'FIELD_ARCHIVE_PROVIDER_GET_OBJECT_MISSING'
        require(len(events) == 1, 'FIELD_ARCHIVE_PROVIDER_CLOUDTRAIL')
        event = trail_access(events[0], provider, read, key, zone, recovery_clock_ms)
        if event is None:
            return None, 'FIELD_ARCHIVE_PROVIDER_VERSION_OR_SIZE_MISSING'
        require(event not in event_ids, 'FIELD_ARCHIVE_PROVIDER_CLOUDTRAIL')
        event_ids.add(event)
        head_path, head_pins[role] = approved_input(root, provider['objects'][role])
        storage_classes[role] = versioned_head(pinned_json(head_path, head_pins[role], MAX_HEAD_BYTES),
                                               provider, key, read, expected_sha256)
        if storage_classes[role] is None:
            return None, 'FIELD_ARCHIVE_PROVIDER_FULL_CHECKSUM_MISSING'
    require(len({trail_pin, *head_pins.values()}) == 1 + len(objects), 'FIELD_ARCHIVE_PROVIDER_REUSED_INPUT')
    return dict(scope=PROVIDER_SCOPE, region=provider['region'], storage_classes=storage_classes,
                cloudtrail_sha256=trail_pin, object_head_sha256=head_pins,
                request_ids={role: read['request_id'] for role, read in reads.items()}), None
