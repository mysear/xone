"""Replay pinned Slipstream getters from raw direct and Multicall responses."""

import gzip
import json
import re

from current_v2_evidence import pairs, provider_id, require, sha
from parser_pool_witness import WitnessRPC, witness_call_limit
from public_evm_window import MAX_POOL_WITNESS_BYTES
from public_rpc_smoke import V3_MULTICALL, decode_abi_words, v3_tick_window
from slipstream_parser_pool_witness import abi_value, word


ARCHIVE_LABELS = {
    'https://rpc.sentio.xyz/base': 'Sentio',
    'https://docs-demo.base-mainnet.quiknode.pro/': 'QuickNode',
}
OBSERVATION = '0x252c09d7'
TICK = '0xf30dba93'
MAX_GETTERS_PER_BATCH = 128


def _load(path, *, compressed=False):
    require(path.stat().st_size <= MAX_POOL_WITNESS_BYTES, 'SLIPSTREAM_BATCH_WITNESS_SIZE')
    opener = gzip.open if compressed else open
    with opener(path, 'rb') as source:
        raw = source.read(MAX_POOL_WITNESS_BYTES + 1)
    require(len(raw) <= MAX_POOL_WITNESS_BYTES, 'SLIPSTREAM_BATCH_WITNESS_SIZE')
    value = json.loads(raw, object_pairs_hook=pairs)
    require(isinstance(value, dict), 'SLIPSTREAM_BATCH_WITNESS_ARCHIVE')
    return value


def load_active_witness_sources(directory, endpoints, block):
    entries = []
    for endpoint in endpoints:
        label = ARCHIVE_LABELS.get(endpoint)
        require(label is not None, 'SLIPSTREAM_BATCH_WITNESS_PROVIDER')
        direct = _load(directory / f'active-witness-{label}.json')
        summary = direct['summary']
        require(summary['provider'] == endpoint and summary['reference']['block'] == block,
                'SLIPSTREAM_BATCH_WITNESS_BLOCK')
        entry = dict(source_id=provider_id(endpoint), records=direct['records'], oracle_multicall=_load(
            directory / f'oracle-witness-{label}.json.gz', compressed=True))
        ticks = directory / f'ticks-witness-{label}.json.gz'
        if ticks.is_file():
            entry['tick_multicall'] = _load(ticks, compressed=True)
        entries.append(entry)
    return entries


def _request(method, params):
    return dict(jsonrpc='2.0', id=1, method=method, params=params)


def _result(record, request):
    require(isinstance(record, dict) and set(record) == {'request', 'response', 'response_sha256'}
            and record['request'] == request
            and isinstance(record['response'], str) and sha(record['response'].encode()) == record['response_sha256'],
            'SLIPSTREAM_BATCH_WITNESS_REQUEST')
    reply = json.loads(record['response'], object_pairs_hook=pairs)
    require(isinstance(reply, dict) and reply.get('jsonrpc') == '2.0' and type(reply.get('id')) is int
            and reply['id'] == request['id'] and 'error' not in reply and reply.get('result') is not None,
            'SLIPSTREAM_BATCH_WITNESS_RESPONSE')
    return reply['result']


def _aggregate(address, pool, anchor, selectors):
    count = len(selectors)
    offsets = ''.join(word(32 * (count + 5 * index)) for index in range(count))
    calls = ''.join(f'{int(pool, 16):064x}{64:064x}{36:064x}{selector[2:]:0<128}' for selector in selectors)
    data = f'0x252dba42{32:064x}{count:064x}{offsets}{calls}'
    return _request('eth_call', [dict(to=address, data=data), anchor])


def _decode_groups(bundle, endpoint, block, pool, selectors, width):
    anchor = dict(blockHash=block['hash'], requireCanonical=True)
    address, runtime_hash = V3_MULTICALL[block['chain_key']]
    require(bundle['endpoint'] == endpoint and isinstance(bundle['groups'], list)
            and len(bundle['groups']) <= len(selectors), 'SLIPSTREAM_BATCH_WITNESS_PROVIDER')
    code = _result(bundle['code'], _request('eth_getCode', [address, anchor]))
    require(isinstance(code, str) and re.fullmatch(r'0x(?:[0-9a-fA-F]{2})+', code)
            and sha(bytes.fromhex(code[2:])) == runtime_hash, 'SLIPSTREAM_BATCH_WITNESS_RUNTIME')
    results = {}
    offset = 0
    for group in bundle['groups']:
        data = group['request']['params'][0]['data']
        require(isinstance(data, str) and re.fullmatch(r'[0-9a-f]{64}', data[74:138]),
                'SLIPSTREAM_BATCH_WITNESS_COUNT')
        count = int(data[74:138], 16)
        require(0 < count <= MAX_GETTERS_PER_BATCH and offset + count <= len(selectors),
                'SLIPSTREAM_BATCH_WITNESS_COUNT')
        batch = selectors[offset:offset + count]
        raw = _result(group, _aggregate(address, pool, anchor, batch))
        words = decode_abi_words(raw, 'Slipstream pinned Multicall', 3 + (width + 2) * count)
        require(words[:3] == [block['number_or_slot'], 64, count], 'SLIPSTREAM_BATCH_WITNESS_HEIGHT')
        for index, selector in enumerate(batch):
            relative = count + (width + 1) * index
            start = 3 + relative
            require(words[3 + index] == 32 * relative and words[start] == width * 32,
                    'SLIPSTREAM_BATCH_WITNESS_RESULT_LAYOUT')
            results[selector] = '0x' + ''.join(word(value) for value in words[start + 1:start + 1 + width])
        offset += count
    return results


def _tick_selectors(bundle, endpoint, anchor, case):
    setup = iter(bundle['setup'])
    end = object()

    def read(url, method, params):
        record = next(setup, end)
        require(url == endpoint and record is not end, 'SLIPSTREAM_BATCH_WITNESS_TICK_SETUP')
        return _result(record, _request(method, params))

    slot = decode_abi_words(read(endpoint, 'eth_call', [dict(to=case.new_pool, data='0x3850c7bd'), anchor]),
                            'Slipstream slot0', 6)
    scope = dict(case.factory, tick_word_radius=case.factory.get('tick_word_radius', 0))
    _, _, indices = v3_tick_window(endpoint, case.new_pool, anchor, abi_value(slot[1], -24), scope, read=read)
    require(next(setup, end) is end, 'SLIPSTREAM_BATCH_WITNESS_TICK_SETUP')
    return [TICK + word(tick) for tick in indices]


class _ActiveWitness(WitnessRPC):
    """Consume raw batch results only through the pinned pool's pure getters."""

    def __init__(self, endpoint, case, anchor, records, results, tick_batch):
        super().__init__(endpoint, witness_call_limit(case), records)
        require(len(records) + len(results) <= self.call_limit, 'SLIPSTREAM_BATCH_WITNESS_BUDGET')
        self.anchor = anchor
        self.pool = case.new_pool
        self.origin = case.factory['slipstream']['origins'][0]
        self.results = results
        self.tick_batch = tick_batch

    def exchange(self, url, request, method):
        params = request['params']
        if method == 'eth_call' and len(params) == 2 and isinstance(params[0], dict):
            call, anchor = params
            data = call.get('data', '')
            selectors = (OBSERVATION, TICK) if self.tick_batch else (OBSERVATION,)
            if call.get('to') == self.pool and data.startswith(selectors):
                require(url == self.endpoint and anchor == self.anchor and set(call) == {'to', 'data', 'from'}
                        and call['from'] == self.origin and data in self.results,
                        'SLIPSTREAM_BATCH_WITNESS_GETTER')
                return dict(jsonrpc='2.0', id=request['id'], result=self.results.pop(data))
        return super().exchange(url, request, method)

    def require_consumed(self):
        require(not self.results and self.offset == len(self.retained), 'SLIPSTREAM_BATCH_WITNESS_UNCONSUMED')


def verify_active_witness_source(endpoint, item, block, case):
    required = {'source_id', 'records', 'oracle_multicall'}
    require(set(item) in (required, required | {'tick_multicall'}) and item['source_id'] == provider_id(endpoint)
            and block['chain_key'] == case.chain == 'evm:8453' and re.fullmatch(r'0x[0-9a-f]{64}', block['hash'])
            and isinstance(item['records'], list),
            'SLIPSTREAM_BATCH_WITNESS_BINDING')
    anchor = dict(blockHash=block['hash'], requireCanonical=True)
    oracle = item['oracle_multicall']
    require(set(oracle) == {'endpoint', 'code', 'groups'}, 'SLIPSTREAM_BATCH_WITNESS_ARCHIVE')
    max_observations = case.factory['slipstream']['max_observations']
    results = _decode_groups(oracle, endpoint, block, case.new_pool,
                             [OBSERVATION + word(index) for index in range(max_observations)], 4)
    require(results, 'SLIPSTREAM_BATCH_WITNESS_OBSERVATIONS')
    ticks = item.get('tick_multicall')
    if 'tick_multicall' in item:
        require(isinstance(ticks, dict) and set(ticks) == {'endpoint', 'code', 'setup', 'groups'},
                'SLIPSTREAM_BATCH_WITNESS_ARCHIVE')
        selectors = _tick_selectors(ticks, endpoint, anchor, case)
        values = _decode_groups(ticks, endpoint, block, case.new_pool, selectors, 10)
        require(len(values) == len(selectors), 'SLIPSTREAM_BATCH_WITNESS_TICKS')
        results.update(values)
    return _ActiveWitness(endpoint, case, anchor, item['records'], results, ticks is not None)
