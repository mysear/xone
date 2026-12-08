"""Read published LFJ V2.1 state directly from its fixed-block contract."""

import re

from current_v2_evidence import require
from public_rpc_smoke import abi_words


MAX_LFJ_BINS = 4096
LAST_BIN_ID = (1 << 24) - 1
STATIC_FEES = (
    ('base_factor', 0, 16),
    ('filter_period', 16, 12),
    ('decay_period', 28, 12),
    ('reduction_factor', 40, 14),
    ('variable_fee_control', 54, 24),
    ('protocol_share', 78, 14),
    ('max_volatility_accumulator', 92, 20),
)
VARIABLE_FEES = (
    ('volatility_accumulator', 112, 20),
    ('volatility_reference', 132, 20),
    ('id_reference', 152, 24),
    ('time_of_last_update', 176, 40),
)


def field(word, offset, width):
    return (word >> offset) & ((1 << width) - 1)


def read_lfj_detail(endpoint, read, block, address, expected):
    """Verify ordered bins and published Oracle samples against fresh RPC words.

    The caller has already checked the LFJ deployment identity and binds the
    returned values to both sources. `expected` is the published LFJ state.
    """
    height, timestamp = block['number_or_slot'], block['timestamp_ms'] // 1000
    require(expected['block_hash'] == block['hash'] and expected['block_number'] == height
            and expected['timestamp'] == timestamp, 'PARSER_LFJ_STATE_ANCHOR')
    limit = expected['max_bins']
    require(type(limit) is int and 0 < limit <= MAX_LFJ_BINS, 'PARSER_LFJ_BIN_LIMIT')
    anchor = dict(blockHash=block['hash'], requireCanonical=True)

    def words(selector, count):
        return abi_words(endpoint, address, selector, anchor, count, read=read)

    def storage(index):
        raw = read(endpoint, 'eth_getStorageAt', [address, hex(index), anchor])
        require(isinstance(raw, str) and re.fullmatch(r'0x[0-9a-fA-F]{64}', raw), 'PARSER_LFJ_STORAGE_WORD')
        return int(raw, 16)

    def link(descending, bin_id):
        value, = words(f'0xa41a01fb{descending:064x}{bin_id:064x}', 1)
        require(value <= LAST_BIN_ID, 'PARSER_LFJ_BIN_LINK_WIDTH')
        return value

    def fee_parameters(selector, layout, parameters):
        values = words(selector, len(layout))
        require(all(value == field(parameters, offset, width)
                    for value, (_, offset, width) in zip(values, layout, strict=True)),
                'PARSER_LFJ_FEE_PARAMETERS')
        return {name: value for (name, _, _), value in zip(layout, values, strict=True)}

    guard, parameters = storage(3), storage(4)
    require(guard == 1 and str(parameters) == expected['parameters'], 'PARSER_LFJ_PACKED_PARAMETERS')
    static = fee_parameters('0x7ca0de30', STATIC_FEES, parameters)
    variable = fee_parameters('0x8d7024e5', VARIABLE_FEES, parameters)
    active, = words('0xdbe65edc', 1)
    require(active == field(parameters, 232, 24), 'PARSER_LFJ_ACTIVE_BIN')

    first, last = link(0, 0), link(1, LAST_BIN_ID)
    bins = []
    preceding, current = 0, first
    reverse_before_first = None
    while current:
        require(preceding < current < LAST_BIN_ID and len(bins) < limit, 'PARSER_LFJ_BIN_ORDER_OR_LIMIT')
        reverse = link(1, current)
        if preceding:
            require(reverse == preceding, 'PARSER_LFJ_BIN_REVERSE_LINK')
        else:
            require(reverse in (0, LAST_BIN_ID), 'PARSER_LFJ_BIN_LOWER_BOUND')
            reverse_before_first = reverse
        reserve0, reserve1 = words(f'0x0abe9688{current:064x}', 2)
        shares, = words(f'0xbd85b039{current:064x}', 1)
        require(reserve0 < 1 << 128 and reserve1 < 1 << 128 and shares > 0, 'PARSER_LFJ_BIN_AMOUNTS')
        bins.append(dict(id=current, reserve0=str(reserve0), reserve1=str(reserve1), total_shares=str(shares)))
        preceding, current = current, link(0, current)
    require(last == preceding if bins else last in (0, LAST_BIN_ID), 'PARSER_LFJ_BIN_UPPER_BOUND')
    require(bins == expected['bins'], 'PARSER_LFJ_PUBLISHED_BIN_COVERAGE')
    reserves = words('0x0902f1ac', 2)
    require(all(reserve < 1 << 128 and reserve == sum(int(row[f'reserve{token}']) for row in bins)
                for token, reserve in enumerate(reserves)), 'PARSER_LFJ_BIN_RESERVE_SUM')

    oracle_index = field(parameters, 216, 16)
    samples = []
    if oracle_index:
        sample = storage(11 + oracle_index - 1)
        length = field(sample, 0, 16)
        created, lifetime = field(sample, 216, 40), field(sample, 208, 8)
        require(0 < oracle_index <= length and created + lifetime <= timestamp, 'PARSER_LFJ_ORACLE_HEADER')
        samples.append(dict(index=oracle_index, data=str(sample)))
        following = oracle_index % length + 1
        if following != oracle_index:
            samples.append(dict(index=following, data=str(storage(11 + following - 1))))
    require(samples == expected['oracle_samples'], 'PARSER_LFJ_PUBLISHED_ORACLE_SAMPLES')

    return dict(parameters=str(parameters), static_fee_parameters=static, variable_fee_parameters=variable,
                active_id=active, bins=bins, bin_boundaries=dict(first_forward=first, last_reverse=last,
                                                              after_last=current, before_first=reverse_before_first),
                oracle_samples=samples)
