"""Rebuild the active Slipstream tick window from independent fixed-hash getters."""

from current_v2_evidence import canonical, require
from public_rpc_smoke import V3_MULTICALL, abi_words, decode_abi_words, v3_tick_window
from slipstream_history_window import ACTIVE, ACTIVE_HEIGHT, ACTIVE_NEW_POOL, slipstream_pool
from slipstream_history_witness import (
    MAX_GETTERS_PER_BATCH, TICK, _aggregate, _decode_groups, _request, _result,
)
from slipstream_parser_pool_witness import TICK_FIELDS, abi_value, numeric_struct, word


def _read_ticks(endpoint, block, anchor, indices, exchange):
    address, _ = V3_MULTICALL[block['chain_key']]
    selectors = [TICK + word(tick) for tick in indices]
    code = exchange(_request('eth_getCode', [address, anchor]))
    groups = []
    for offset in range(0, len(selectors), MAX_GETTERS_PER_BATCH):
        batch = selectors[offset:offset + MAX_GETTERS_PER_BATCH]
        groups.append(exchange(_aggregate(address, ACTIVE_NEW_POOL, anchor, batch)))
    bundle = dict(endpoint=endpoint, code=code, groups=groups)
    results = _decode_groups(bundle, endpoint, block, ACTIVE_NEW_POOL, selectors, len(TICK_FIELDS))
    require(list(results) == selectors, 'BASE_WORD_STATE_COVERAGE')
    ticks = []
    for tick, selector in zip(indices, selectors, strict=True):
        words = decode_abi_words(results[selector], selector, len(TICK_FIELDS))
        row = numeric_struct(words, TICK_FIELDS)
        require(row['initialized'] and int(row['liquidity_gross']) > 0, 'BASE_WORD_STATE_INITIALIZED')
        ticks.append(dict(tick=tick, **row))
    return ticks


def verify_state(endpoint, block, pool, exchange):
    """Verify one owner projection and its full ticks against one archived or live source."""
    height = block['number_or_slot']
    require(block['chain_key'] == pool['chain_key'] == 'evm:8453' and pool['pool_id'] == ACTIVE_NEW_POOL
            and type(height) is int and 0 <= height - ACTIVE_HEIGHT < len(ACTIVE.current_hashes)
            and block['hash'] == ACTIVE.current_hashes[height - ACTIVE_HEIGHT], 'BASE_WORD_STATE_ANCHOR')
    state = slipstream_pool(dict(reference=dict(block=block), pools=[pool]), ACTIVE)
    core = state['core']
    anchor = dict(blockHash=block['hash'], requireCanonical=True)

    def read(url, method, params):
        require(url == endpoint, 'BASE_WORD_STATE_SOURCE')
        request = _request(method, params)
        return _result(exchange(request), request)

    slot = abi_words(endpoint, ACTIVE_NEW_POOL, '0x3850c7bd', anchor, 6, read=read)
    liquidity, = abi_words(endpoint, ACTIVE_NEW_POOL, '0x1a686502', anchor, 1, read=read)
    price, tick = abi_value(slot[0], 160), abi_value(slot[1], -24)
    index, cardinality, following = (abi_value(n, 16) for n in slot[2:5])
    require(price > 0 and -887272 <= tick <= 887272 and slot[5] == 1
            and index < cardinality <= following <= ACTIVE.case.factory['slipstream']['max_observations']
            and (str(price), tick, str(abi_value(liquidity, 128))) ==
            (core['sqrt_price_x96'], core['tick'], core['liquidity'])
            and (index, cardinality, following) == (state['observation_index'], state['observation_cardinality'],
                                                   state['observation_cardinality_next']), 'BASE_WORD_STATE_SLOT')
    scope = dict(tick_word_radius=1, max_initialized_ticks=768)
    spacing, words, indices = v3_tick_window(endpoint, ACTIVE_NEW_POOL, anchor, tick, scope, read=read)
    require(spacing == core['tick_spacing'] and [w['word_pos'] for w in words] == [-9, -8, -7]
            and words == core['tick_words'] and indices, 'BASE_WORD_STATE_BITMAP')
    ticks = _read_ticks(endpoint, block, anchor, indices, exchange)
    projection = [{k: t[k] for k in ('tick', 'liquidity_gross', 'liquidity_net')} for t in ticks]
    require(canonical(ticks) == canonical(state['ticks']) and projection == core['ticks'], 'BASE_WORD_STATE_TICKS')
    return len(ticks)
