"""Offline verifier for bounded samples of Parser status and an RPC witness."""

import base64
import binascii
import ipaddress
import json
import re


MAX_BODY_BYTES = 1 << 20
MAX_CAPTURE_BODY_BYTES = 32 << 20
MAX_POLICY_BYTES = 32 << 10
MAX_CAPTURE_BYTES = 64 << 20
MAX_U64 = (1 << 64) - 1
MAX_SAMPLES = 1000
MAX_SAMPLE_MS = 30_000
MAX_INTERVAL_MS = 60_000
MAX_WINDOW_MS = 3_600_000
POLICY_FIELDS = set('''version scope chain_key genesis_hash confirmation_tag parser_url_sha256
    witness_url_sha256 config_public_hash config_release assignment_version scope_hash adapter_set_hash
    sample_count interval_ms max_sample_ms max_state_age_ms max_head_age_ms max_block_lag
    max_future_skew_ms clock_uncertainty_ms min_qualified_samples'''.split())
WIRE_FIELDS = {'request', 'started_ms', 'finished_ms', 'started_unix_ms', 'unix_ms', 'status',
               'body_base64', 'failure'}
TLS_PEER_FIELDS = {'tls_peer_sha256', 'tls_peer_ip', 'tls_peer_port'}
ACCEPTED_SOCKET_FIELDS = {'accepted_socket', 'socket_observed_unix_ns'}
BRACKET_FIELDS = {'config', 'source_evidence', 'chain_id', 'genesis'}
SAMPLE_FIELDS = {'status', 'head_slot', 'head', 'anchor', 'status_after', 'head_recheck'}
RESULTS = ('QUALIFIED', 'FALSE_READY', 'NOT_READY', 'INCONCLUSIVE')
SOLANA_BLOCK_OPTIONS = {'commitment': 'finalized', 'transactionDetails': 'none', 'rewards': False,
                        'maxSupportedTransactionVersion': 0}
BASE58 = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'


def require(condition, code):
    if not condition:
        raise ValueError(code)


def fields(value, expected):
    return isinstance(value, dict) and value.keys() == expected


def uint(value, minimum=0, maximum=MAX_U64):
    return type(value) is int and minimum <= value <= maximum


def matches(pattern, value):
    return isinstance(value, str) and re.fullmatch(pattern, value) is not None


def nonempty(value):
    return isinstance(value, str) and bool(value.strip())


def digest(value):
    return matches(r'[0-9a-f]{64}', value)


def canonical_peer_ip(value):
    if not isinstance(value, str) or '%' in value:
        return None
    try:
        address = ipaddress.ip_address(value)
    except ValueError:
        return None
    if isinstance(address, ipaddress.IPv6Address) and address.ipv4_mapped is not None:
        address = address.ipv4_mapped
    return str(address)


def block_hash(value, solana):
    if not solana:
        return matches(r'0x[0-9a-f]{64}', value)
    if not isinstance(value, str) or not 32 <= len(value) <= 44 or any(ch not in BASE58 for ch in value):
        return False
    number = 0
    for ch in value:
        number = number * 58 + BASE58.index(ch)
    return len(value) - len(value.lstrip('1')) + (number.bit_length() + 7) // 8 == 32


def validate_policy(policy):
    field_scope = isinstance(policy, dict) and policy.get('scope') == 'FIELD'
    require(fields(policy, POLICY_FIELDS | {'source_operators'} if field_scope else POLICY_FIELDS),
            'FIELD_POLICY_FIELDS')
    require(uint(policy['version'], 1, 1) and policy['scope'] in ('LOCAL_CONTROLLED', 'FIELD'),
            'FIELD_POLICY_VERSION_SCOPE')
    chain = policy['chain_key']
    evm = matches(r'evm:[1-9][0-9]{0,19}', chain) and uint(int(chain[4:]), 1)
    solana = matches(r'solana:[A-Za-z0-9_-]+', chain)
    require(evm or solana, 'FIELD_POLICY_CHAIN')
    tags = ('finalized',) if solana else ('latest', 'safe', 'finalized')
    require(block_hash(policy['genesis_hash'], solana) and policy['confirmation_tag'] in tags, 'FIELD_POLICY_IDENTITY')
    require(all(digest(policy[key]) for key in ('parser_url_sha256', 'witness_url_sha256', 'config_public_hash',
                                                 'scope_hash', 'adapter_set_hash'))
            and policy['parser_url_sha256'] != policy['witness_url_sha256'], 'FIELD_POLICY_DIGEST')
    require(nonempty(policy['config_release']) and uint(policy['assignment_version'], 1), 'FIELD_POLICY_RELEASE')
    if field_scope:
        approval = policy['source_operators']
        operator = r'[a-z0-9][a-z0-9._-]{0,127}'
        require(fields(approval, {'owner', 'owner_hosts', 'witness'}) and matches(operator, approval['witness'])
                and isinstance(approval['owner'], list) and 1 <= len(approval['owner']) <= 32
                and all(matches(operator, value) for value in approval['owner'])
                and approval['witness'] not in approval['owner']
                and isinstance(approval['owner_hosts'], list) and 1 <= len(approval['owner_hosts']) <= 32
                and all(matches(r'[a-z0-9._:-]{1,253}', host) for host in approval['owner_hosts']),
                'FIELD_SOURCE_OPERATOR_APPROVAL')
    require(all(uint(policy[key], 1) for key in ('sample_count', 'interval_ms', 'max_sample_ms',
                                                  'max_state_age_ms', 'max_head_age_ms', 'min_qualified_samples'))
            and all(uint(policy[key]) for key in ('max_block_lag', 'max_future_skew_ms', 'clock_uncertainty_ms'))
            and policy['min_qualified_samples'] <= policy['sample_count'], 'FIELD_POLICY_BUDGET')
    count, sample_ms, interval_ms = policy['sample_count'], policy['max_sample_ms'], policy['interval_ms']
    require(count <= MAX_SAMPLES and sample_ms <= MAX_SAMPLE_MS and interval_ms <= MAX_INTERVAL_MS
            and count * sample_ms + (count - 1) * interval_ms <= MAX_WINDOW_MS, 'FIELD_POLICY_WINDOW_LIMIT')
    return policy


def json_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, 'FIELD_DUPLICATE_JSON_KEY')
        result[key] = value
    return result


def invalid_json_constant(_value):
    raise ValueError('FIELD_JSON_CONSTANT')


def rpc(method, params):
    return {'method': method, 'params': params}


def rpc_block(identifier, solana):
    if solana:
        return rpc('getBlock', [identifier, SOLANA_BLOCK_OPTIONS])
    return rpc('eth_getBlockByNumber', [identifier, False])


class CaptureReader:
    def __init__(self, clock_uncertainty_ms):
        self.finished_ms = 0
        self.unix_ms = None
        self.clock_uncertainty_ms = clock_uncertainty_ms
        self.clock_discontinuities = 0
        self.body_bytes = 0
        self.owner_fence = None
        self.owner_reference = None

    def observe_ready_reference(self, ref, fence):
        identity = json.dumps(ref, sort_keys=True)
        if self.owner_fence is not None:
            for key, error in (('writer_epoch', 'WRITER_EPOCH_REGRESSION'),
                               ('journal_seq', 'WRITER_JOURNAL_REGRESSION'),
                               ('canonical_epoch', 'CANONICAL_EPOCH_REGRESSION'),
                               ('online_generation', 'ONLINE_GENERATION_REGRESSION')):
                if fence[key] < self.owner_fence[key]:
                    return error
            if fence['journal_seq'] == self.owner_fence['journal_seq'] and identity != self.owner_reference:
                return 'WRITER_JOURNAL_REFERENCE_CONFLICT'
        self.owner_fence = fence
        self.owner_reference = identity
        return None

    def read(self, wire, request):
        peer = fields(request, {'path'}) and isinstance(wire, dict) and not TLS_PEER_FIELDS.isdisjoint(wire)
        expected_fields = WIRE_FIELDS | TLS_PEER_FIELDS if peer else WIRE_FIELDS
        accepted = peer and not ACCEPTED_SOCKET_FIELDS.isdisjoint(wire)
        if accepted:
            expected_fields |= ACCEPTED_SOCKET_FIELDS
        require(fields(wire, expected_fields) and request is not None, 'FIELD_WIRE_FIELDS')
        if peer:
            ip = canonical_peer_ip(wire['tls_peer_ip'])
            require(digest(wire['tls_peer_sha256']) and ip is not None and ip == wire['tls_peer_ip']
                    and uint(wire['tls_peer_port'], 1, 65535), 'FIELD_WIRE_TLS_PEER')
        # Canonical JSON equality distinguishes booleans from integers in RPC requests.
        require(json.dumps(wire['request'], sort_keys=True) == json.dumps(request, sort_keys=True),
                'FIELD_WIRE_REQUEST')
        started, ended = wire['started_ms'], wire['finished_ms']
        wall_start, wall_end = wire['started_unix_ms'], wire['unix_ms']
        require(uint(started, self.finished_ms) and uint(ended, started)
                and uint(wall_start, 1) and uint(wall_end, 1), 'FIELD_WIRE_CLOCK')
        if accepted:
            require(isinstance(wire['accepted_socket'], dict)
                    and uint(wire['socket_observed_unix_ns'], wall_start * 1_000_000, (wall_end + 1) * 1_000_000 - 1),
                    'FIELD_WIRE_ACCEPTED_SOCKET')
        # Wall and monotonic offsets are independently rounded to milliseconds.
        tolerance = self.clock_uncertainty_ms + 2
        wall_delta = wall_end - wall_start
        if wall_delta < 0 or abs(wall_delta - (ended - started)) > tolerance:
            self.clock_discontinuities += 1
        if self.unix_ms is not None:
            wall_gap = wall_start - self.unix_ms
            if wall_gap < 0 or abs(wall_gap - (started - self.finished_ms)) > tolerance:
                self.clock_discontinuities += 1
        self.finished_ms = wire['finished_ms']
        self.unix_ms = wire['unix_ms']
        status, body, failure = wire['status'], wire['body_base64'], wire['failure']
        if failure in ('IO', 'LIMIT'):
            require(body is None and (status is None or (failure == 'LIMIT' or peer) and uint(status, 100, 599)),
                    'FIELD_WIRE_FAILURE')
            return None
        require(failure is None and uint(status, 100, 599) and isinstance(body, str), 'FIELD_WIRE_RESPONSE')
        require(len(body) <= ((MAX_BODY_BYTES + 2) // 3) * 4, 'FIELD_WIRE_BODY_LIMIT')
        try:
            raw = base64.b64decode(body, validate=True)
        except (ValueError, binascii.Error) as error:
            raise ValueError('FIELD_WIRE_BODY_ENCODING') from error
        self.body_bytes += len(raw)
        require(len(raw) <= MAX_BODY_BYTES and self.body_bytes <= MAX_CAPTURE_BODY_BYTES, 'FIELD_WIRE_BODY_LIMIT')
        try:
            return json.loads(raw.decode('utf-8'), object_pairs_hook=json_object, parse_constant=invalid_json_constant)
        except (ValueError, RecursionError):
            return None


def rpc_result(wire, body):
    if (wire['status'] == 200 and isinstance(body, dict) and body.get('jsonrpc') == '2.0'
            and uint(body.get('id'), 1, 1) and 'error' not in body):
        return body.get('result')
    return None


def quantity(value):
    if matches(r'0x(?:0|[1-9a-f][0-9a-f]{0,15})', value):
        return int(value, 16)
    return None


def bracket(reader, section, policy, solana, chain_path):
    require(fields(section, BRACKET_FIELDS), 'FIELD_BRACKET_FIELDS')
    config_wire = section['config']
    config = reader.read(config_wire, {'path': '/internal/config'})
    errors = []
    if (config_wire['status'] != 200 or not isinstance(config, dict)
            or config.get('public_hash') != policy['config_public_hash'] or config.get('release') != policy['config_release']):
        errors.append('CONFIG_BINDING')
    confirmation_policy = None
    if solana:
        require(section['source_evidence'] is None and section['chain_id'] is None, 'FIELD_SOLANA_BRACKET_REQUEST')
    else:
        source_wire = section['source_evidence']
        source = reader.read(source_wire, {'path': chain_path + '/source-evidence'})
        if (source_wire['status'] == 200 and isinstance(source, dict)
                and source.get('confirmation_tag') == policy['confirmation_tag']
                and matches(r'[A-Z][A-Z0-9_]{0,127}', source.get('confirmation_policy'))):
            confirmation_policy = source['confirmation_policy']
        else:
            errors.append('CONFIRMATION_POLICY_BINDING')
        chain_wire = section['chain_id']
        chain = rpc_result(chain_wire, reader.read(chain_wire, rpc('eth_chainId', [])))
        if quantity(chain) != int(policy['chain_key'][4:]):
            errors.append('CHAIN_ID_BINDING')
    genesis_wire = section['genesis']
    request = rpc('getGenesisHash', []) if solana else rpc_block('0x0', False)
    genesis = rpc_result(genesis_wire, reader.read(genesis_wire, request))
    if not solana:
        genesis = genesis.get('hash') if isinstance(genesis, dict) and quantity(genesis.get('number')) == 0 else None
    if genesis != policy['genesis_hash']:
        errors.append('GENESIS_BINDING')
    return confirmation_policy, errors


def observed_block(body, solana, slot=None):
    if not isinstance(body, dict):
        return None
    if solana:
        number, height, parent_slot = slot, body.get('blockHeight'), body.get('parentSlot')
        block_id, parent, seconds = body.get('blockhash'), body.get('previousBlockhash'), body.get('blockTime')
        if not uint(parent_slot) or not uint(number) or (number and parent_slot >= number):
            return None
    else:
        number = height = quantity(body.get('number'))
        parent_slot = number - 1 if number else None
        block_id, parent, seconds = body.get('hash'), body.get('parentHash'), quantity(body.get('timestamp'))
    if (not uint(number) or not uint(height, maximum=number) or not uint(seconds, 1, MAX_U64 // 1000)
            or not block_hash(block_id, solana) or not block_hash(parent, solana) or number and block_id == parent):
        return None
    return {'number': number, 'height': height, 'hash': block_id, 'parent_hash': parent,
            'parent_slot': parent_slot, 'timestamp_ms': seconds * 1000}


def owner_status(wire, body, solana):
    if not isinstance(body, dict):
        return None, None
    if (solana and wire['status'] == 503 and matches(r'[A-Z][A-Z0-9_]{0,127}', body.get('error')) and 'ready' not in body
            and 'snapshot_ref' not in body):
        return False, body['error']
    if wire['status'] == 200 and type(body.get('ready')) is bool and 'error' not in body:
        if body['ready'] or not solana and body.get('readiness_scope') == 'PARSER_STATE_SCOPE':
            return body['ready'], None
    return None, None


def owner_block(ref, solana):
    if not isinstance(ref, dict) or not isinstance(ref.get('block'), dict):
        return None
    block = ref['block']
    if (not uint(block.get('number_or_slot')) or not uint(block.get('timestamp_ms'), 1)
            or not block_hash(block.get('hash'), solana) or not block_hash(block.get('parent_hash'), solana)
            or block['number_or_slot'] and block['hash'] == block['parent_hash']):
        return None
    return block


def owner_bound(policy, status, ref, block, solana):
    return (status.get('readiness_scope') == 'PARSER_STATE_SCOPE' and block.get('chain_key') == policy['chain_key']
            and block['timestamp_ms'] % 1000 == 0
            and ref.get('owner_service') == ('chain-parser-rust' if solana else 'chain-parser-go')
            and uint(ref.get('owner_assignment_version'), policy['assignment_version'], policy['assignment_version'])
            and uint(ref.get('schema_version'), 1, 1) and ref.get('scope_hash') == policy['scope_hash']
            and ref.get('adapter_set_hash') == policy['adapter_set_hash']
            and all(uint(ref.get(key), 1) for key in ('writer_epoch', 'online_generation', 'canonical_epoch', 'journal_seq')))


def owner_fence(policy, status, ref, block, solana):
    if block is not None and owner_bound(policy, status, ref, block, solana):
        return {key: ref[key] for key in ('writer_epoch', 'journal_seq', 'canonical_epoch', 'online_generation')}
    return None


def time_limit(age_min, age_max, max_age, max_future_skew):
    if age_max < -max_future_skew:
        return 'FUTURE_TIMESTAMP'
    if age_min > max_age:
        return 'STALE'
    if age_min < -max_future_skew or age_max > max_age:
        return 'TIME_LIMIT_UNCERTAIN'
    return None


def witness_order(older, newer):
    if (older['number'] > newer['number'] or older['height'] > newer['height']
            or older['timestamp_ms'] > newer['timestamp_ms']):
        return 'WITNESS_ANCHOR_POSITION'
    if older['number'] == newer['number']:
        return None if older == newer else 'WITNESS_HEAD_CONFLICT'
    lag = newer['height'] - older['height']
    parent_distance = newer['parent_slot'] - older['number']
    if (not 0 < lag <= parent_distance + 1
            or lag == 1 and (parent_distance != 0 or newer['parent_hash'] != older['hash'])):
        return 'WITNESS_CHAIN_CONFLICT'
    return None


def same_witness_block(block, witness):
    return all(block[key] == witness[key] for key in ('hash', 'parent_hash', 'timestamp_ms'))


def compare_sample(policy, timing, ref, parser, head, anchor, after_ref, after_block, after_anchor, rechecked_head):
    state_time = time_limit(timing['state_age_min_ms'], timing['state_age_max_ms'], policy['max_state_age_ms'],
                            policy['max_future_skew_ms'])
    after_time = (time_limit(timing['after_state_age_min_ms'], timing['after_state_age_max_ms'],
                             policy['max_state_age_ms'], policy['max_future_skew_ms'])
                  if timing['after_state_age_ms'] is not None else None)
    if state_time in ('STALE', 'FUTURE_TIMESTAMP'):
        return 'FALSE_READY', 'STATE_' + state_time
    if after_time in ('STALE', 'FUTURE_TIMESTAMP'):
        return 'FALSE_READY', 'OWNER_RECHECK_STATE_' + after_time
    if 'TIME_LIMIT_UNCERTAIN' in (state_time, after_time):
        return 'INCONCLUSIVE', 'STATE_TIME_LIMIT_UNCERTAIN'
    if timing['sample_elapsed_ms'] > policy['max_sample_ms']:
        return 'INCONCLUSIVE', 'SAMPLE_TIME_LIMIT'
    if head is None:
        return 'INCONCLUSIVE', 'WITNESS_HEAD_UNAVAILABLE'
    head_time = time_limit(timing['head_age_min_ms'], timing['head_age_max_ms'], policy['max_head_age_ms'],
                           policy['max_future_skew_ms'])
    if head_time:
        return 'INCONCLUSIVE', 'WITNESS_HEAD_' + head_time
    if head['number'] < parser['number_or_slot']:
        return 'INCONCLUSIVE', 'WITNESS_BEHIND'
    if anchor is None:
        return 'INCONCLUSIVE', 'WITNESS_ANCHOR_UNAVAILABLE'
    if anchor['number'] != parser['number_or_slot']:
        return 'INCONCLUSIVE', 'WITNESS_ANCHOR_POSITION'
    if problem := witness_order(anchor, head):
        return 'INCONCLUSIVE', problem
    if policy['confirmation_tag'] in ('latest', 'safe'):
        if rechecked_head is None:
            return 'INCONCLUSIVE', 'WITNESS_HEAD_RECHECK_UNAVAILABLE'
        if rechecked_head != head:
            return 'INCONCLUSIVE', 'WITNESS_HEAD_RECHECK_CONFLICT'
    initial_anchor_conflict = not same_witness_block(parser, anchor)
    # The witness order check binds an exact head or direct parent by hash.
    # A more distant numbered response has no independent ancestry proof here.
    if (initial_anchor_conflict and policy['confirmation_tag'] == 'finalized'
            and (anchor == head or head['height'] == anchor['height'] + 1)):
        return 'FALSE_READY', 'STATE_ANCHOR_CONFLICT'
    if after_ref is None:
        return 'INCONCLUSIVE', 'OWNER_RECHECK_UNAVAILABLE'
    initial_problem = ('STATE_ANCHOR_CONFLICT' if initial_anchor_conflict else
                       'STATE_BLOCK_LAG' if timing['block_lag'] > policy['max_block_lag'] else None)
    if any(after_ref[key] != ref[key] for key in ('writer_epoch', 'canonical_epoch')):
        return 'INCONCLUSIVE', 'OWNER_REFERENCE_CHANGED'
    after_number = after_block['number_or_slot']
    if after_number == anchor['number']:
        witness = anchor
    elif after_number == head['number']:
        witness = head
    else:
        witness = after_anchor
    if witness is None:
        return 'INCONCLUSIVE', 'OWNER_RECHECK_ANCHOR_UNAVAILABLE'
    if witness['number'] != after_number or witness_order(anchor, witness) or witness_order(witness, head):
        return 'INCONCLUSIVE', 'OWNER_RECHECK_WITNESS_CHAIN_CONFLICT'
    if not same_witness_block(after_block, witness):
        if initial_problem and json.dumps(after_ref, sort_keys=True) == json.dumps(ref, sort_keys=True):
            return 'FALSE_READY', initial_problem
        return 'FALSE_READY', 'OWNER_RECHECK_ANCHOR_CONFLICT'
    if head['height'] - witness['height'] > policy['max_block_lag']:
        return 'FALSE_READY', initial_problem or 'OWNER_RECHECK_BLOCK_LAG'
    if initial_problem:
        return 'INCONCLUSIVE', 'OWNER_REFERENCE_CHANGED'
    return 'QUALIFIED', None


def observed_age(wire, block, clock_uncertainty_ms):
    if block is None:
        return None, None, None
    timestamp = block['timestamp_ms']
    age = wire['unix_ms'] - timestamp
    return age, wire['started_unix_ms'] - timestamp - clock_uncertainty_ms, age + clock_uncertainty_ms


def sample_report(reader, sample, policy, chain_path, solana):
    require(fields(sample, SAMPLE_FIELDS) or fields(sample, SAMPLE_FIELDS | {'anchor_after'}), 'FIELD_SAMPLE_FIELDS')
    initial_clock = reader.clock_discontinuities
    status_wire = sample['status']
    status = reader.read(status_wire, {'path': chain_path + '/status'})
    ready, owner_error = owner_status(status_wire, status, solana)
    reference = status.get('snapshot_ref') if ready else None
    parser = owner_block(reference, solana)
    fence = owner_fence(policy, status, reference, parser, solana)
    # Even an otherwise malformed READY reference may have sent a scoped anchor request.
    raw_block = reference.get('block') if isinstance(reference, dict) else None
    number = raw_block.get('number_or_slot') if isinstance(raw_block, dict) else None
    head_slot = None
    if solana and sample['head_slot'] is not None:
        wire = sample['head_slot']
        result = rpc_result(wire, reader.read(wire, rpc('getSlot', [{'commitment': 'finalized'}])))
        if uint(result):
            head_slot = result
    else:
        require(sample['head_slot'] is None, 'FIELD_EVM_HEAD_SLOT')
    head = None
    head_result = None
    if sample['head'] is not None:
        wire = sample['head']
        target = head_slot if solana else policy['confirmation_tag']
        head_result = rpc_result(wire, reader.read(wire, rpc_block(target, solana) if target is not None else None))
        head = observed_block(head_result, solana, head_slot)
    anchor = None
    if sample['anchor'] is not None:
        wire = sample['anchor']
        request = rpc_block(number if solana else hex(number), solana) if uint(number) else None
        anchor = observed_block(rpc_result(wire, reader.read(wire, request)), solana, number)
    after_ref = None
    after_fence = None
    after_block = None
    after_ready = None
    if sample['status_after'] is not None:
        require(sample['anchor'] is not None, 'FIELD_UNEXPECTED_OWNER_RECHECK')
        after_wire = sample['status_after']
        after = reader.read(after_wire, {'path': chain_path + '/status'})
        after_ready, _ = owner_status(after_wire, after, solana)
        if after_ready:
            after_ref = after.get('snapshot_ref')
            after_block = owner_block(after_ref, solana)
            after_fence = owner_fence(policy, after, after_ref, after_block, solana)
    after_anchor = None
    if sample.get('anchor_after') is not None:
        claimed = after_ref.get('block') if isinstance(after_ref, dict) else None
        after_number = claimed.get('number_or_slot') if isinstance(claimed, dict) else None
        head_number = head_slot
        if not solana and isinstance(head_result, dict):
            head_number = quantity(head_result.get('number'))
        require(uint(number, 1) and uint(head_number) and uint(after_number, 1, head_number)
                and after_number not in (number, head_number), 'FIELD_UNEXPECTED_OWNER_RECHECK_ANCHOR')
        wire = sample['anchor_after']
        request = rpc_block(after_number if solana else hex(after_number), solana)
        after_anchor = observed_block(rpc_result(wire, reader.read(wire, request)), solana, after_number)
    rechecked_head = None
    if sample['head_recheck'] is not None:
        require(not solana and policy['confirmation_tag'] in ('latest', 'safe') and sample['anchor'] is not None
                and sample['status_after'] is not None, 'FIELD_UNEXPECTED_HEAD_RECHECK')
        wire = sample['head_recheck']
        head_number = quantity(head_result.get('number')) if isinstance(head_result, dict) else None
        request = rpc_block(hex(head_number), False) if head_number is not None else None
        rechecked_head = observed_block(rpc_result(wire, reader.read(wire, request)), False)
    uncertainty = policy['clock_uncertainty_ms']
    state_age, state_min, state_max = observed_age(status_wire, parser, uncertainty)
    after_age, after_min, after_max = observed_age(sample['status_after'], after_block, uncertainty)
    head_age, head_min, head_max = observed_age(sample['head'], head, uncertainty)
    timing = {'status_elapsed_ms': status_wire['finished_ms'] - status_wire['started_ms'],
              'sample_elapsed_ms': reader.finished_ms - status_wire['started_ms'],
              'state_age_ms': state_age, 'state_age_min_ms': state_min, 'state_age_max_ms': state_max,
              'after_state_age_ms': after_age, 'after_state_age_min_ms': after_min, 'after_state_age_max_ms': after_max,
              'head_age_ms': head_age, 'head_age_min_ms': head_min, 'head_age_max_ms': head_max,
              'slot_lag': head_slot - number if solana and head_slot is not None and uint(number) else None,
              'block_lag': head['height'] - anchor['height'] if head and anchor else None}
    if ready is True and fence is None:
        result, reason = 'FALSE_READY', 'READY_REFERENCE_INVALID' if parser is None else 'READY_REFERENCE_BINDING'
    elif after_ready is True and after_fence is None:
        result, reason = 'FALSE_READY', 'READY_REFERENCE_INVALID' if after_block is None else 'READY_REFERENCE_BINDING'
    elif reader.clock_discontinuities != initial_clock:
        result, reason = 'INCONCLUSIVE', 'WALL_CLOCK_DISCONTINUITY'
    elif ready is True:
        result, reason = compare_sample(policy, timing, reference, parser, head, anchor,
                                        after_ref, after_block, after_anchor, rechecked_head)
    elif timing['sample_elapsed_ms'] > policy['max_sample_ms']:
        result, reason = 'INCONCLUSIVE', 'SAMPLE_TIME_LIMIT'
    elif ready is False:
        result, reason = 'NOT_READY', 'OWNER_NOT_READY'
    else:
        result, reason = 'INCONCLUSIVE', 'STATUS_UNAVAILABLE'
    fence_regression = {}
    for observation, ref, owner in (('status', reference, fence), ('status_after', after_ref, after_fence)):
        if owner is not None and (problem := reader.observe_ready_reference(ref, owner)) and not fence_regression:
            result, reason = 'FALSE_READY', problem
            fence_regression['fence_regression_observation'] = observation
    return {'result': result, 'reason': reason, 'ready': ready, 'ready_after': after_ready, 'owner_error': owner_error,
            'started_ms': status_wire['started_ms'], 'started_unix_ms': status_wire['started_unix_ms'],
            'unix_ms': status_wire['unix_ms'], 'sample_finished_unix_ms': reader.unix_ms,
            'status_http_complete': status_wire['failure'] is None,
            'owner_fence': fence, 'owner_fence_after': after_fence,
            'owner_number_or_slot': parser['number_or_slot'] if parser else None,
            'owner_block_hash': parser['hash'] if parser else None,
            'witness_head_number_or_slot': head['number'] if head else head_slot,
            'witness_head_block_height': head['height'] if head else None,
            'witness_anchor_block_height': anchor['height'] if anchor else None, **timing, **fence_regression}


def sample_distribution(values):
    ordered = sorted(value for value in values if value is not None)
    count = len(ordered)
    percentiles = {name: ordered[(count * percentile + 99) // 100 - 1] if count else None
                   for name, percentile in (('p50', 50), ('p95', 95), ('p99', 99), ('max', 100))}
    return {'count': count, **percentiles}


def sampling_statistics(samples, planned_samples, solana):
    qualified = [row for row in samples if row['result'] == 'QUALIFIED']
    metrics = {'state_age_upper_ms': 'state_age_max_ms', 'witness_head_age_upper_ms': 'head_age_max_ms',
               'block_lag': 'block_lag'}
    if solana:
        metrics['slot_lag'] = 'slot_lag'
    return {
        'quantile_method': 'NEAREST_RANK',
        'verified_readiness': {'qualified_samples': len(qualified), 'planned_samples': planned_samples},
        'qualified': {name: sample_distribution(row[key] for row in qualified) for name, key in metrics.items()},
        # Complete HTTP responses include explicit failures such as 503. The
        # sample span includes all evidence requests and transport failures.
        'status_http_elapsed_ms': sample_distribution(row['status_elapsed_ms'] for row in samples
                                                       if row['status_http_complete']),
        'sample_elapsed_ms': sample_distribution(row['sample_elapsed_ms'] for row in samples),
    }


def report_capture(policy, capture, policy_sha256):
    """Verify transport evidence and report only the sampled Parser serving behavior."""
    validate_policy(policy)
    require(fields(capture, {'version', 'policy_sha256', 'opening', 'samples', 'closing'})
            and uint(capture['version'], 1, 1), 'FIELD_CAPTURE_FIELDS')
    require(digest(policy_sha256) and capture['policy_sha256'] == policy_sha256, 'FIELD_CAPTURE_POLICY_BINDING')
    require(isinstance(capture['samples'], list) and len(capture['samples']) == policy['sample_count'],
            'FIELD_CAPTURE_SAMPLE_COUNT')
    solana = policy['chain_key'].startswith('solana:')
    chain_path = '/internal/chains/' + policy['chain_key']
    reader = CaptureReader(policy['clock_uncertainty_ms'])
    opened, opening_errors = bracket(reader, capture['opening'], policy, solana, chain_path)
    samples = []
    for sample in capture['samples']:
        row = sample_report(reader, sample, policy, chain_path, solana)
        require(not samples or row['started_ms'] - samples[-1]['started_ms'] >= policy['interval_ms'],
                'FIELD_CAPTURE_INTERVAL')
        samples.append(row)
    closed, closing_errors = bracket(reader, capture['closing'], policy, solana, chain_path)
    binding_errors = ({'opening': opening_errors, 'closing': closing_errors} if opening_errors or closing_errors else {})
    if opened != closed:
        binding_errors['confirmation'] = ['CONFIRMATION_POLICY_CHANGED']
    if binding_errors:
        for row in samples:
            row['result'], row['reason'] = 'INCONCLUSIVE', 'CAPTURE_IDENTITY_UNBOUND'
            row.pop('fence_regression_observation', None)
    counts = {result: sum(row['result'] == result for row in samples) for result in RESULTS}
    if counts['FALSE_READY']:
        verdict = 'FAIL'
    elif counts['QUALIFIED'] >= policy['min_qualified_samples']:
        verdict = 'PASS'
    else:
        verdict = 'INCONCLUSIVE'
    return {'version': 1, 'scope': policy['scope'], 'chain_key': policy['chain_key'], 'policy_sha256': policy_sha256,
            'confirmation_tag': policy['confirmation_tag'], 'confirmation_policy': opened if not binding_errors else None,
            'lag_basis': 'FINALIZED_BLOCK_HEIGHT' if solana else 'CONFIGURED_RPC_TAG_BLOCK_NUMBER',
            'native_finality_verified': False,
            'verdict': verdict, 'counts': counts, 'samples': samples, 'binding_errors': binding_errors,
            'sampling_statistics': sampling_statistics(samples, policy['sample_count'], solana),
            'field_release_verified': False, 'physical_fault_domains_verified': False}
