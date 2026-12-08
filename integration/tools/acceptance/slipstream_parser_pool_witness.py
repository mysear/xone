"""Independent fixed-block witness for the launch Slipstream context."""

from current_v2_evidence import require
from public_rpc_smoke import decode_abi_words, v3_tick_window


VOTER_RUNTIME_SHA256 = '621bb8e29a36ec7d8319e019a2ec47de06fee83e332465a893bd0b34955dff74'

# Selectors for the original pool, factory, voter and fee-module interfaces
# used by r01_public_catalog_slipstream_getters.cjs.
POOL_AMOUNTS = (
    ('fee_growth_global0', '0xf3058399', 256), ('fee_growth_global1', '0x46141319', 256),
    ('reward_growth_global', '0x57806ada', 256), ('reward_rate', '0x7b0a47ee', 256),
    ('reward_reserve', '0xcab64bcd', 256), ('period_finish', '0xebe2b12b', 256), ('rollover', '0xb056b49a', 256),
    ('staked_liquidity', '0x3ab04b20', 128), ('max_liquidity_per_tick', '0x70cf754a', 128),
)
TICK_FIELDS = (
    ('liquidity_gross', 128), ('liquidity_net', -128), ('staked_liquidity_net', -128),
    ('fee_growth_outside0', 256), ('fee_growth_outside1', 256), ('reward_growth_outside', 256),
    ('tick_cumulative_outside', -56), ('seconds_per_liquidity_outside_x128', 160),
    ('seconds_outside', 32), ('initialized', 1),
)
OBSERVATION_FIELDS = (
    ('block_timestamp', 32), ('tick_cumulative', -56), ('seconds_per_liquidity_cumulative_x128', 160),
    ('initialized', 1),
)
DYNAMIC_FIELDS = (
    ('base_fee', 24), ('fee_cap', 24), ('scaling_factor', 64), ('initial_fee_enabled', 1), ('initial_fee', 24),
)


def abi_value(raw, width):
    if width < 0:
        width = -width
        value = raw - (1 << 256) if raw >= 1 << 255 else raw
        require(-(1 << (width - 1)) <= value < 1 << (width - 1), 'SLIPSTREAM_WITNESS_ABI_INT')
        return value
    require(0 <= raw < 1 << width, 'SLIPSTREAM_WITNESS_ABI_UINT')
    return raw


def numeric_struct(words, fields):
    result = {}
    for raw, (field, width) in zip(words, fields, strict=True):
        value = abi_value(raw, width)
        if width == 1:
            value = bool(value)
        elif width < 0 or width >= 128:
            value = str(value)
        result[field] = value
    return result


def word(value):
    return f'{value % (1 << 256):064x}'


def read_slipstream_detail(endpoint, read, runtime, block, pool, factory, slot):
    scope = factory['slipstream']
    context = pool['slipstream_context']
    core = context['core']
    address, factory_address = pool['pool_id'], factory['address']
    origin = scope['origins'][0]
    anchor = dict(blockHash=block['hash'], requireCanonical=True)

    def call(to, data, count, caller=origin):
        result = read(endpoint, 'eth_call', [dict(to=to, data=data, **{'from': caller}), anchor])
        return decode_abi_words(result, data, count)

    def uint(to, data, width, caller=origin):
        return abi_value(call(to, data, 1, caller)[0], width)

    def addr(to, data):
        return f'0x{uint(to, data, 160):040x}'

    pool_word = word(int(address, 16))
    index, cardinality, cardinality_next = (abi_value(value, 16) for value in slot[2:5])
    require(index < cardinality <= cardinality_next <= scope['max_observations'] == context['max_observations'],
            'SLIPSTREAM_WITNESS_OBSERVATION_SCOPE')
    tick_scope = dict(factory, tick_word_radius=factory.get('tick_word_radius', 0))
    spacing, bitmap_words, indices = v3_tick_window(endpoint, address, anchor, abi_value(slot[1], -24), tick_scope,
                                                   read=read)
    ticks = []
    for tick in indices:
        row = numeric_struct(call(address, '0xf30dba93' + word(tick), 10), TICK_FIELDS)
        require(row['initialized'] and int(row['liquidity_gross']) > 0, 'SLIPSTREAM_WITNESS_TICK')
        ticks.append(dict(tick=tick, **row))
    thin_ticks = [{field: row[field] for field in ('tick', 'liquidity_gross', 'liquidity_net')} for row in ticks]
    require(spacing == core['tick_spacing'] and bitmap_words == core['tick_words'] and thin_ticks == core['ticks'],
            'SLIPSTREAM_WITNESS_TICK_SCOPE')
    observations = [numeric_struct(call(address, '0x252c09d7' + word(i), 4), OBSERVATION_FIELDS)
                    for i in range(cardinality_next)]
    require(observations[index]['initialized'], 'SLIPSTREAM_WITNESS_OBSERVATION_HEAD')

    voter = addr(factory_address, '0x46c96aac')
    require(voter == scope['voter'], 'SLIPSTREAM_WITNESS_VOTER')
    voter_gauge = addr(voter, '0xb9a09fd5' + pool_word)
    registry = addr(factory_address, '0x3bf0c9fb')
    require(registry == addr(address, '0x3bf0c9fb')
            and addr(factory_address, '0xcefa7799') == factory['pool_implementation'] == core['implementation'],
            'SLIPSTREAM_WITNESS_FACTORY')

    def module(role, selector):
        configured = scope[role]
        target = addr(factory_address, selector)
        require(target == configured['address'], 'SLIPSTREAM_WITNESS_MODULE_POINTER')
        module_factory = addr(target, '0xc45a0155')
        require(module_factory == factory_address, 'SLIPSTREAM_WITNESS_MODULE_FACTORY')
        values = dict(kind=configured['kind'], address=target, factory=module_factory,
                      code_sha256=runtime(target, configured['expected_code_sha256']), custom_fee=0)
        if configured['kind'] == 'custom':
            values['custom_fee'] = uint(target, '0x4d419abc' + pool_word, 24)
        elif configured['kind'] == 'dynamic':
            dynamic = numeric_struct(call(target, '0x5bb525ff' + pool_word, 5), DYNAMIC_FIELDS)
            values['dynamic'] = dict(dynamic, default_scaling_factor=uint(target, '0xba743e38', 64),
                                     default_fee_cap=uint(target, '0xdcf4eb27', 24),
                                     seconds_ago=uint(target, '0x633dd145', 32))
        else:
            raise ValueError('SLIPSTREAM_WITNESS_MODULE_KIND')
        expected = {key: value for key, value in context[role].items() if key != 'template_sha256'}
        require(values == expected, 'SLIPSTREAM_WITNESS_MODULE_STATE')
        return values

    swap_module = module('swap_fee_module', '0x23c43a51')
    unstaked_module = module('unstaked_fee_module', '0x7693bc11')
    origins = []
    for caller in scope['origins']:
        require(read(endpoint, 'eth_getCode', [caller, anchor]) == '0x', 'SLIPSTREAM_WITNESS_ORIGIN_CODE')
        discount = (uint(swap_module['address'], '0xf6c013ef' + word(int(caller, 16)), 24)
                    if swap_module['kind'] == 'dynamic' else 0)
        origins.append(dict(origin=caller, discount=discount, view_swap_fee=uint(address, '0xddca3f43', 24, caller),
                            view_unstaked_fee=uint(address, '0xb64cc67b', 24, caller)))
    gauge0, gauge1 = (str(abi_value(value, 128)) for value in call(address, '0x293833ba', 2))
    observed = dict(
        ticks=ticks, observations=observations, origins=origins, view_origin=origin,
        view_swap_fee=origins[0]['view_swap_fee'], view_unstaked_fee=origins[0]['view_unstaked_fee'],
        factory_voter=voter, voter_gauge=voter_gauge,
        voter_gauge_alive=bool(uint(voter, '0x1703e5f9' + word(int(voter_gauge, 16)), 1)),
        voter_code_sha256=runtime(voter, VOTER_RUNTIME_SHA256), factory_registry=registry,
        factory_registered=bool(uint(factory_address, '0x5b16ebb7' + pool_word, 1)),
        factory_default_fee=uint(factory_address, '0x380dc1c2' + word(spacing), 24),
        factory_default_unstaked_fee=uint(factory_address, '0xe2824832', 24),
        gauge=addr(address, '0xa6f19c84'), nft=addr(address, '0x47ccca02'),
        last_updated=uint(address, '0xd0b06f5d', 32), gauge_fees0=gauge0, gauge_fees1=gauge1,
        block_number=block['number_or_slot'], block_hash=block['hash'], timestamp=block['timestamp_ms'] // 1000,
    )
    require(observed['factory_registered'], 'SLIPSTREAM_WITNESS_FACTORY_MEMBERSHIP')
    for side in (0, 1):
        token = pool[f'token{side}']
        observed[f'token{side}_code_sha256'] = runtime(token, scope['token_code_sha256'][token])
        observed[f'raw_balance{side}'] = str(uint(token, '0x70a08231' + pool_word, 256))
    for field, selector, width in POOL_AMOUNTS:
        observed[field] = str(uint(address, selector, width))
    require(all(context[field] == value for field, value in observed.items()), 'SLIPSTREAM_WITNESS_CONTEXT_STATE')
    return dict(observed, tick_words=bitmap_words, swap_fee_module=swap_module, unstaked_fee_module=unstaked_module)
