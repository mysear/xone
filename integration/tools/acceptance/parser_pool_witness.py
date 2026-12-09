#!/usr/bin/env python3
"""Capture and replay two independent RPC views of a fixed Parser pool state."""
import argparse
from functools import partial
import json
from pathlib import Path
import re
import subprocess
from urllib.parse import urlsplit

from configuration import known_rpc_operator, rpc_operator_digest
from current_v2_evidence import canonical, pairs, provider_id, require, sha
from lfj_parser_pool_witness import MAX_LFJ_BINS, read_lfj_detail
from public_evm_window import MAX_POOL_WITNESS_BYTES, MAX_POOL_WITNESS_CALLS
from public_rpc_smoke import abi_words, block_from_provider, decode_abi_words, rpc, rpc_wire, v3_tick_state
from r02_public_factory_process import CASES, archived_factory_sources, rpc_host_digest
from slipstream_parser_pool_witness import read_slipstream_detail


SCOPE = 'EVM_PARSER_DUAL_SOURCE_STATE'
MAX_WITNESS_BUNDLE_BYTES = 48 << 20
V2 = {'uniswap-v2', 'uniswap-v2-complete', 'pancake-v2', 'sushiswap-v2'}
OP_STACK = {
    'aerodrome-v2-stable': 'evm:8453', 'aerodrome-v2-volatile': 'evm:8453',
    'velodrome-v2-stable': 'evm:10', 'velodrome-v2-volatile': 'evm:10',
}
V3 = {'uniswap-v3', 'pancake-v3'}
SLIPSTREAM = {'aerodrome-slipstream', 'aerodrome-slipstream-context'}
LFJ = 'lfj-lb-v21'


def endpoint_ids(case, endpoints, report):
    urls = [urlsplit(url) for url in endpoints]
    hosts = {url.hostname.rstrip('.').lower() for url in urls if url.hostname}
    owner_sources = archived_factory_sources(case, report.get('rpc_source_hosts_sha256'))
    owner_hosts = {urlsplit(url).hostname.rstrip('.').lower() for url in owner_sources}
    require(len(urls) == len(hosts) == 2 and hosts.isdisjoint(owner_hosts)
            and all(url.scheme == 'https' and not (url.username or url.password or url.fragment) for url in urls),
            'PARSER_POOL_WITNESS_ENDPOINTS')
    operators = {known_rpc_operator(host) for host in hosts}
    require(len(operators) == 2 and operators.isdisjoint(map(known_rpc_operator, owner_hosts)),
            'PARSER_POOL_WITNESS_OPERATORS')
    proof_hosts = {report.get('dedicated_proof_rpc_host_sha256'), report.get('fixed_proof_archive_source_host_sha256')}
    proof_operators = {report.get('dedicated_proof_rpc_operator_sha256'),
                       report.get('fixed_proof_archive_source_operator_sha256')}
    require(proof_hosts.isdisjoint(rpc_host_digest(url) for url in endpoints)
            and proof_operators.isdisjoint(rpc_operator_digest(host) for host in hosts),
            'PARSER_POOL_WITNESS_PROOF_ENDPOINT')
    return [provider_id(url) for url in endpoints]


def terminal_scope(case_name, report, *, replay):
    case = CASES[case_name]
    terminal = report['successors'][-1]
    reference = terminal['reference']
    block = reference['block']
    require(report['mode'] == 'parser-only' and report.get('case', case_name) == case_name
            and (not replay or report['replayed_rpc_evidence'] is True)
            and block['chain_key'] == case.chain and reference['owner_service'] == 'chain-parser-go'
            and len(case.quote_successors) >= 2 and block['hash'] == case.quote_successors[-1]
            and block['number_or_slot'] == case.quote_height + len(case.quote_successors),
            'PARSER_POOL_WITNESS_REFERENCE')
    pools = sorted(terminal['pools'], key=lambda pool: pool['pool_id'])
    identities = {pool['pool_id']: pool['protocol'] for pool in report['verified_pools']}
    require(len(pools) == len(identities) == len(report['verified_pools']) == 2
            and {pool['pool_id']: pool['protocol'] for pool in pools} == identities
            and set(identities) == {case.static_pool['id'], case.new_pool}
            and all(pool['chain_key'] == case.chain for pool in pools), 'PARSER_POOL_WITNESS_SCOPE')
    return case, reference, pools


class WitnessRPC:
    def __init__(self, endpoint, call_limit, retained=None):
        require(retained is None or isinstance(retained, list) and 0 < len(retained) <= call_limit,
                'PARSER_POOL_WITNESS_RECORDS')
        self.endpoint = endpoint
        self.call_limit = call_limit
        self.retained = retained
        self.records = []
        self.offset = 0
        self.bytes = 0

    def exchange(self, url, request, method):
        if url != self.endpoint or self.offset >= self.call_limit:
            raise RuntimeError('PARSER_POOL_WITNESS_REQUEST')
        genesis = method == 'eth_getBlockByNumber' and request['params'] == ['0x0', False]
        if self.retained is None:
            try:
                response = rpc_wire(url, request, method).decode()
            except (ValueError, subprocess.TimeoutExpired):
                if not genesis:
                    raise
                response = None
        else:
            if self.offset >= len(self.retained):
                raise RuntimeError('PARSER_POOL_WITNESS_REQUEST')
            entry = self.retained[self.offset]
            if (not isinstance(entry, dict) or set(entry) != {'request', 'response', 'response_sha256'}
                    or entry['request'] != request):
                raise RuntimeError('PARSER_POOL_WITNESS_REQUEST')
            response = entry['response']
            if (response is None and (not genesis or entry['response_sha256'] is not None)
                    or response is not None and (not isinstance(response, str)
                                                 or sha(response.encode()) != entry['response_sha256'])):
                raise RuntimeError('PARSER_POOL_WITNESS_RESPONSE')
        self.offset += 1
        self.bytes += len(canonical(request).encode()) + (len(response.encode()) if response is not None else 0)
        if self.bytes > MAX_POOL_WITNESS_BYTES:
            raise RuntimeError('PARSER_POOL_WITNESS_BUDGET')
        if self.retained is None:
            self.records.append(dict(request=request, response=response,
                                     response_sha256=sha(response.encode()) if response is not None else None))
        if response is None:
            raise ValueError('PARSER_POOL_WITNESS_GENESIS_BY_HASH')
        try:
            return json.loads(response, object_pairs_hook=pairs)
        except ValueError as error:
            raise RuntimeError('PARSER_POOL_WITNESS_RESPONSE') from error


def trusted_pool_config(case, pool):
    address, protocol = pool['pool_id'], pool['protocol']
    if address == case.static_pool['id']:
        config = case.static_pool
        expected = {config['protocol']}
        if config['protocol'] == 'uniswap-v2':
            expected.add('uniswap-v2-complete')
        require(protocol in expected and [pool['token0'], pool['token1']] == [config['token0'], config['token1']],
                'PARSER_POOL_WITNESS_EXISTING_POOL')
        branch = 'v2' if protocol in V2 else 'stable' if protocol in OP_STACK else 'v3'
        return config[branch], config['fee_numerator']
    factory = case.factory
    expected = SLIPSTREAM if factory['version'] == 'aerodrome-slipstream' else {factory['version']}
    tokens = [case.new_token, case.base_token] if protocol == LFJ else sorted((case.new_token, case.base_token))
    require(address == case.new_pool and protocol in expected and [pool['token0'], pool['token1']] == tokens,
            'PARSER_POOL_WITNESS_DISCOVERED_POOL')
    return dict(
        expected_factory=factory['address'], expected_factory_code_sha256=factory['factory_code_sha256'],
        expected_code_sha256=factory.get('pool_code_sha256'), expected_implementation=factory.get('pool_implementation'),
        expected_implementation_code_sha256=factory.get('pool_implementation_code_sha256'),
        tick_word_radius=factory.get('tick_word_radius', 0), max_initialized_ticks=factory.get('max_initialized_ticks'),
    ), None


def v3_uint(value, bits):
    require(0 <= value < 1 << bits, 'PARSER_POOL_WITNESS_V3_WORD_WIDTH')
    return value


def v3_int(value, bits):
    if value >= 1 << 255:
        value -= 1 << 256
    require(-(1 << (bits - 1)) <= value < 1 << (bits - 1), 'PARSER_POOL_WITNESS_V3_WORD_WIDTH')
    return value


def v3_fee_witness(words, ticks):
    global0, = words('0xf3058399', 1)
    global1, = words('0x46141319', 1)
    protocol0, protocol1 = words('0x1ad8b03b', 2)
    return dict(fee_growth_global0_x128=str(global0), fee_growth_global1_x128=str(global1),
                protocol_fees0=str(v3_uint(protocol0, 128)), protocol_fees1=str(v3_uint(protocol1, 128)),
                ticks=[dict(tick=index, fee_growth_outside0_x128=str(row[2]), fee_growth_outside1_x128=str(row[3]))
                       for index, row in ticks])


def v3_oracle_witness(words, block, slot, ticks):
    require(block['timestamp_ms'] % 1000 == 0, 'PARSER_POOL_WITNESS_V3_ORACLE_CLOCK')
    bank_timestamp = block['timestamp_ms'] // 1000
    index, cardinality, following_cardinality = [v3_uint(value, 16) for value in slot[2:5]]
    require(index < cardinality <= following_cardinality, 'PARSER_POOL_WITNESS_V3_ORACLE_CARDINALITY')
    timestamp, cumulative, seconds_per_liquidity, initialized = words(f'0x252c09d7{index:064x}', 4)
    require(initialized == 1 and v3_uint(timestamp, 32) <= bank_timestamp, 'PARSER_POOL_WITNESS_V3_ORACLE_HEAD')
    latest = dict(block_timestamp=timestamp, tick_cumulative=str(v3_int(cumulative, 56)),
                  seconds_per_liquidity_cumulative_x128=str(v3_uint(seconds_per_liquidity, 160)))
    return dict(bank_unix_timestamp=bank_timestamp, observation_index=index, observation_cardinality=cardinality,
                observation_cardinality_next=following_cardinality, latest_observation=latest,
                ticks=[dict(tick=tick, tick_cumulative_outside=str(v3_int(row[4], 56)),
                            seconds_per_liquidity_outside_x128=str(v3_uint(row[5], 160)),
                            seconds_outside=v3_uint(row[6], 32)) for tick, row in ticks])


def contract_state(endpoint, read, block, case, pool, *, exchange=None):
    address, protocol = pool['pool_id'], pool['protocol']
    token0, token1 = pool['token0'], pool['token1']
    config, pinned_fee = trusted_pool_config(case, pool)
    factory = config['expected_factory']
    anchor = dict(blockHash=block['hash'], requireCanonical=True)

    def words(selector, size, to=address):
        return abi_words(endpoint, to, selector, anchor, size, read=read)

    def one(selector, to=address):
        return words(selector, 1, to)[0]

    def runtime(to, expected=None):
        value = read(endpoint, 'eth_getCode', [to, anchor])
        require(isinstance(value, str) and re.fullmatch(r'0x(?:[0-9a-fA-F]{2})+', value),
                'PARSER_POOL_WITNESS_RUNTIME')
        digest = sha(bytes.fromhex(value[2:]))
        require(expected is None or digest == expected, 'PARSER_POOL_WITNESS_RUNTIME')
        return digest

    token_selectors = ('0x05e8746d', '0xda10610c', '0x88cc58e4') if protocol == LFJ else (
        '0x0dfe1681', '0xd21220a7', '0xc45a0155')
    for selector, expected in zip(token_selectors, (token0, token1, factory), strict=True):
        require(re.fullmatch('0x[0-9a-f]{40}', expected) and one(selector) == int(expected, 16),
                'PARSER_POOL_WITNESS_GETTER_IDENTITY')
    expected_code = config.get('expected_code_sha256')
    if protocol in V3:
        expected_code = expected_code or pool['v3']['code_sha256']
    state = dict(factory=factory, token0=token0, token1=token1, runtime_sha256=runtime(address, expected_code))
    if config.get('expected_factory_code_sha256'):
        state['factory_runtime_sha256'] = runtime(factory, config['expected_factory_code_sha256'])
    if config.get('expected_implementation'):
        implementation = config['expected_implementation']
        state['implementation_runtime_sha256'] = runtime(implementation, config['expected_implementation_code_sha256'])
        if protocol == LFJ:
            require(pool['lfj']['implementation'] == implementation and state['runtime_sha256'] == pool['lfj']['code_sha256'],
                    'PARSER_POOL_WITNESS_LFJ_DEPLOYMENT')
    address_words = f'{int(token0, 16):064x}{int(token1, 16):064x}'
    if protocol in V2:
        require(one('0xe6a43905' + address_words, factory) == int(address, 16), 'PARSER_POOL_WITNESS_FACTORY_MEMBERSHIP')
        reserve0, reserve1, stamp = words('0x0902f1ac', 3)
        require(max(reserve0, reserve1) < 1 << 112 and stamp < 1 << 32, 'PARSER_POOL_WITNESS_RESERVES')
        observed = dict(reserve0=str(reserve0), reserve1=str(reserve1))
        expected = pool
    elif protocol in OP_STACK:
        require(OP_STACK[protocol] == case.chain, 'PARSER_POOL_WITNESS_OP_STACK')
        stable = int(protocol.endswith('-stable'))
        require(one(f'0x79bc57d5{address_words}{stable:064x}', factory) == int(address, 16),
                'PARSER_POOL_WITNESS_FACTORY_MEMBERSHIP')
        rate0, rate1, reserve0, reserve1, is_stable, got0, got1 = words('0x392f37e9', 7)
        require(is_stable == stable and (got0, got1) == (int(token0, 16), int(token1, 16))
                and min(rate0, rate1) > 0 and one('0xb187bd26', factory) == 0, 'PARSER_POOL_WITNESS_OP_STACK')
        fee = one(f'0xcc56b2c5{int(address, 16):064x}{stable:064x}', factory)
        require(fee <= 300, 'PARSER_POOL_WITNESS_OP_STACK_FEE')
        observed = dict(reserve0=str(reserve0), reserve1=str(reserve1), fee_numerator=fee,
                        rate0=str(rate0), rate1=str(rate1))
        expected = dict(pool, **pool['stable'])
        for field, token in (('raw_balance0', token0), ('raw_balance1', token1)):
            if field in expected:
                selector = f'0x70a08231{int(address, 16):064x}'
                raw = read(endpoint, 'eth_call', [dict(to=token, data=selector, **{'from': address}), anchor])
                balance, = decode_abi_words(raw, selector, 1)
                observed[field] = str(balance)
    elif protocol in V3 | SLIPSTREAM:
        slipstream = protocol in SLIPSTREAM
        context = pool['slipstream_context'] if slipstream else None
        expected = context['core'] if slipstream else pool['v3']
        slot = words('0x3850c7bd', 6 if slipstream else 7)
        spacing = one('0xd0c93a7c')
        price, tick = slot[0], slot[1] - ((1 << 256) if slot[1] >= 1 << 255 else 0)
        liquidity = one('0x1a686502')
        require(0 < price < 1 << 160 and -887272 <= tick <= 887272 and liquidity < 1 << 128
                and 0 < spacing <= 32767 and slot[-1] == 1, 'PARSER_POOL_WITNESS_V3_STATE')
        observed = dict(sqrt_price_x96=str(price), tick=tick, liquidity=str(liquidity), tick_spacing=spacing)
        if slipstream:
            require(one(f'0x28af8d0b{address_words}{spacing:064x}', factory) == int(address, 16),
                    'PARSER_POOL_WITNESS_FACTORY_MEMBERSHIP')
            observed.update(observation_index=slot[2], observation_cardinality=slot[3],
                            observation_cardinality_next=slot[4], unlocked=True)
            expected = dict(context, **expected)
            state.update(read_slipstream_detail(endpoint, read, runtime, block, pool, case.factory, slot))
        else:
            fee = one('0xddca3f43')
            require(fee == pool['fee_numerator'] and (pinned_fee is None or fee == pinned_fee)
                    and one(f'0x1698ee82{address_words}{fee:064x}', factory) == int(address, 16),
                    'PARSER_POOL_WITNESS_FACTORY_MEMBERSHIP')
            with_fees = 'swap_fees' in expected
            with_oracle = 'oracle' in expected
            extended = with_fees or with_oracle
            raw_ticks = []

            def observe_tick(index, raw):
                raw_ticks.append((index, raw))

            observed.update(v3_tick_state(endpoint, address, anchor, tick, config, read=read, exchange=exchange,
                                          observe_tick=observe_tick if extended else None))
            state['fee_numerator'] = fee
            if protocol == 'pancake-v3':
                require(one('0x540d4918') == 0 and slot[5] >> 16 <= 10000 and slot[5] & 65535 <= 10000,
                        'PARSER_POOL_WITNESS_PANCAKE_PROFILE')
                if extended:
                    require(case.chain == 'evm:56' and config.get('expected_factory_code_sha256')
                            and not config.get('expected_implementation')
                            and all(rate == 0 or 1000 <= rate <= 4000 for rate in (slot[5] & 65535, slot[5] >> 16)),
                            'PARSER_POOL_WITNESS_PANCAKE_SWAP_SCOPE')
            else:
                fee_protocol = v3_uint(slot[5], 8)
                if with_fees:
                    require(all(rate == 0 or 4 <= rate <= 10 for rate in (fee_protocol & 15, fee_protocol >> 4)),
                            'PARSER_POOL_WITNESS_UNISWAP_SWAP_SCOPE')
            if protocol == 'pancake-v3' or extended or 'fee_protocol' in expected or slot[5] != 0:
                observed['fee_protocol'] = slot[5]
                expected = dict(expected, fee_protocol=expected.get('fee_protocol', 0))
            if with_fees:
                observed['swap_fees'] = v3_fee_witness(words, raw_ticks)
            if with_oracle:
                observed['oracle'] = v3_oracle_witness(words, block, slot, raw_ticks)
    elif protocol == LFJ:
        expected = pool['lfj']
        step = one('0x17f11ecc')
        member = words(f'0x704037bd{address_words}{step:064x}', 4, factory)
        require(0 < step < 1 << 16 and member[:2] == [step, int(address, 16)] and member[2] in (0, 1)
                and member[3] == 0, 'PARSER_POOL_WITNESS_FACTORY_MEMBERSHIP')
        implementation = config['expected_implementation']
        clone = bytes.fromhex('363d3d373d3d3d3d61002c806035363936013d73' + implementation[2:]
                              + '5af43d3d93803e603357fd5bf3' + token0[2:] + token1[2:] + f'{step:04x}002c')
        require(state['runtime_sha256'] == sha(clone), 'PARSER_POOL_WITNESS_LFJ_DEPLOYMENT')
        reserve0, reserve1 = words('0x0902f1ac', 2)
        fees0, fees1 = words('0xd8dfcea0', 2)
        active = one('0xdbe65edc')
        require(max(reserve0 + fees0, reserve1 + fees1) < 1 << 128
                and active < 1 << 24 and active == int(expected['parameters']) >> 232, 'PARSER_POOL_WITNESS_LFJ_STATE')
        observed = dict(bin_step=step, raw_reserve0=str(reserve0 + fees0), raw_reserve1=str(reserve1 + fees1),
                        protocol_fees0=str(fees0), protocol_fees1=str(fees1))
        token_code = case.factory['lfj']['token_code_sha256']
        for index, token in enumerate((token0, token1)):
            observed[f'token{index}_code_sha256'] = runtime(token, token_code[token])
        state.update(read_lfj_detail(endpoint, read, block, address, expected))
    else:
        raise ValueError(f'PARSER_POOL_WITNESS_PROFILE {protocol}')
    require(all(expected[key] == value for key, value in observed.items()),
            f'PARSER_POOL_WITNESS_STATE {address}')
    return dict(state, **observed)


def read_endpoint(case, reference, pools, witness):
    endpoint = witness.endpoint
    read = partial(rpc, exchange=witness.exchange)
    block = reference['block']
    target = dict(family='evm', chain_id=int(case.chain.split(':')[1]), chain_key=case.chain, genesis_hash=case.genesis)
    require(block_from_provider(target, endpoint, block['number_or_slot'], genesis_by_hash_fallback=True, read=read) == block,
            'PARSER_POOL_WITNESS_BLOCK')
    states = [contract_state(endpoint, read, block, case, pool, exchange=witness.exchange) for pool in pools]
    height = hex(block['number_or_slot'])
    closing = read(endpoint, 'eth_getBlockByNumber', [height, False])
    require((closing['number'], closing['hash'], closing['parentHash'], int(closing['timestamp'], 16) * 1000)
            == (height, block['hash'], block['parent_hash'], block['timestamp_ms']), 'PARSER_POOL_WITNESS_BLOCK_CHANGED')
    require(witness.retained is None or witness.offset == len(witness.retained), 'PARSER_POOL_WITNESS_UNCONSUMED')
    return states


def witness_call_limit(case):
    if case.factory['version'] == LFJ:
        return 4 * MAX_LFJ_BINS + MAX_POOL_WITNESS_CALLS
    return MAX_POOL_WITNESS_CALLS


def verify_parser_pool_witness(case_name, fresh_r02_report, evidence, witness_urls):
    case, reference, pools = terminal_scope(case_name, fresh_r02_report, replay=True)
    ids = endpoint_ids(case, witness_urls, fresh_r02_report)
    require(isinstance(evidence, dict) and set(evidence) == {'version', 'scope', 'case', 'reference', 'sources'}
            and type(evidence['version']) is int and evidence['version'] == 1
            and evidence['scope'] == SCOPE and evidence['case'] == case_name and evidence['reference'] == reference
            and isinstance(evidence['sources'], list) and len(evidence['sources']) == 2
            and [source['source_id'] for source in evidence['sources']] == ids, 'PARSER_POOL_WITNESS_BINDING')
    state = []
    for url, source in zip(witness_urls, evidence['sources'], strict=True):
        require(set(source) == {'source_id', 'records'} and isinstance(source['records'], list),
                'PARSER_POOL_WITNESS_RECORDS')
        state.append(read_endpoint(case, reference, pools, WitnessRPC(url, witness_call_limit(case), source['records'])))
    require(state[0] == state[1], 'PARSER_POOL_WITNESS_SOURCE_DISAGREEMENT')
    proof_source_known = (fresh_r02_report.get('dedicated_proof_rpc') is False
                          or isinstance(fresh_r02_report.get('dedicated_proof_rpc_host_sha256'), str))
    return dict(scope=SCOPE, chain_key=case.chain, reference=reference, witness_source_ids=ids,
                owner_endpoint_hosts_checked=proof_source_known,
                pools=[dict(pool_id=pool['pool_id'], protocol=pool['protocol'], fields=sorted(values),
                            observed_counts={field: len(value) for field, value in values.items()
                                             if isinstance(value, list)})
                       for pool, values in zip(pools, state[0], strict=True)])


def capture_parser_pool_witness(case_name, report, witness_urls):
    case, reference, pools = terminal_scope(case_name, report, replay=False)
    ids = endpoint_ids(case, witness_urls, report)
    witnesses = [WitnessRPC(url, witness_call_limit(case)) for url in witness_urls]
    first, second = [read_endpoint(case, reference, pools, witness) for witness in witnesses]
    require(first == second, 'PARSER_POOL_WITNESS_SOURCE_DISAGREEMENT')
    return dict(version=1, scope=SCOPE, case=case_name, reference=reference,
                sources=[dict(source_id=source, records=witness.records)
                         for source, witness in zip(ids, witnesses, strict=True)])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--case', choices=sorted(CASES), required=True)
    parser.add_argument('--parser-report', type=Path, required=True)
    parser.add_argument('--witness-url', action='append', required=True, help='two independent HTTPS endpoints')
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    require(not args.output.exists() and not args.parser_report.is_symlink() and args.parser_report.is_file(),
            'PARSER_POOL_WITNESS_FILE')
    with args.parser_report.open('rb') as handle:
        raw = handle.read((16 << 20) + 1)
    require(0 < len(raw) <= 16 << 20, 'PARSER_POOL_WITNESS_REPORT_SIZE')
    evidence = capture_parser_pool_witness(args.case, json.loads(raw, object_pairs_hook=pairs), args.witness_url)
    output = canonical(evidence).encode() + b'\n'
    require(len(output) <= MAX_WITNESS_BUNDLE_BYTES, 'PARSER_POOL_WITNESS_BUNDLE_SIZE')
    with args.output.open('xb') as handle:
        handle.write(output)


if __name__ == '__main__':
    main()
