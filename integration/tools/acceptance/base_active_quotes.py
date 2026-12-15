"""Check the active Base Slipstream window against its oracle and Q96 liquidity intervals."""
from avalanche_follow_quotes import verify_fills
from base_active_ticks import compute, scenarios
from grid_avalanche_paths import ceil, v3_step
from grid_parity import require
from r01_public_catalog_evm_process import read_http


CALLER = '0x' + '11' * 20
RECIPIENT = '0x' + '22' * 20


def _requests(pool, crossing_fee=None, *, cross_words=False):
    for zero, payment, target in ((True, 10**15, 10**6), (False, 10**6, 10**15)):
        common = dict(chainKey='evm:8453', caller=CALLER, recipient=RECIPIENT, verification='FAST',
                      sellToken=pool['token0' if zero else 'token1'], buyToken=pool['token1' if zero else 'token0'],
                      constraints=dict(maxHops=1))
        for exact_in in (True, False):
            if crossing_fee is None:
                amounts = {None: payment if exact_in else target}
            else:
                amounts = scenarios(pool, crossing_fee, zero, exact_in, cross_words=cross_words)
                require(set(amounts) == {'before', 'boundary', 'after', 'multi'}
                        and len(set(amounts.values())) == 4, 'BASE_ACTIVE_SCENARIOS')
            for name, amount in amounts.items():
                if exact_in:
                    yield name, '/v1/quote', dict(common, kind='EXACT_IN', sellAmount=str(amount), slippageBps=50)
                else:
                    budget = 10**18 if crossing_fee is None else 10**24
                    yield name, '/v1/quote-exact-out', dict(common, kind='EXACT_OUT', buyAmount=str(amount),
                                                           maxSellAmount=str(budget), slippageBps=0)


def _fee(state):
    """The captured window has a full oracle ring and an exact 480-second sample."""
    origin, = state['origins']
    module = state['swap_fee_module']
    require(module['kind'] == 'dynamic' and not state['voter_gauge_alive']
            and origin['origin'] == state['view_origin'] == CALLER
            and origin['view_unstaked_fee'] == state['view_unstaked_fee'] == 0, 'BASE_ACTIVE_ORIGIN')
    d = module['dynamic']
    ago = d['seconds_ago']
    observations = state['observations']
    require(ago == 480 and not d['initial_fee_enabled'] and d['scaling_factor'] > 0
            and d['base_fee'] not in (0, 420) and 0 <= origin['discount'] <= 500000
            and len(observations) == state['observation_cardinality'] >= ago // 2
            and all(o['initialized'] for o in observations), 'BASE_ACTIVE_DYNAMIC_SCOPE')
    now = state['timestamp']
    latest = observations[state['observation_index']]
    sample, = (o for o in observations if o['block_timestamp'] == now - ago)
    require(now - ago < latest['block_timestamp'] == max(o['block_timestamp'] for o in observations) <= now,
            'BASE_ACTIVE_ORACLE')
    tick = state['core']['tick']
    current = int(latest['tick_cumulative']) + (now - latest['block_timestamp']) * tick
    diff = current - int(sample['tick_cumulative'])
    # Solidity signed division truncates toward zero, including negative ticks.
    mean = (1 if diff >= 0 else -1) * (abs(diff) // ago)
    fee = min(d['fee_cap'], d['base_fee'] + abs(tick - mean) * d['scaling_factor'] // 10**6)
    fee -= ceil(fee * origin['discount'], 10**6)
    require(fee == origin['view_swap_fee'] == state['view_swap_fee'], 'BASE_ACTIVE_FEE')
    return fee


def check_snapshot(snapshot, router_url, token, *, cross_ticks=False, cross_words=False):
    pool, = snapshot['pools']
    ref = snapshot['reference']
    block = ref['block']
    state = pool['slipstream_context']
    require(pool['chain_key'] == block['chain_key'] == 'evm:8453'
            and pool['protocol'] == 'aerodrome-slipstream-context'
            and state['block_number'] == block['number_or_slot'] and state['block_hash'] == block['hash']
            and state['timestamp'] * 1000 == block['timestamp_ms'] and not state['derived'],
            'BASE_ACTIVE_ANCHOR')
    fee = _fee(state)
    curve = dict(v3=state['core'], fee_numerator=fee, fee_denominator=10**6)
    rows = []
    for name, endpoint, request in _requests(pool, fee if cross_ticks or cross_words else None, cross_words=cross_words):
        zero = request['sellToken'] == pool['token0']
        exact_in = request['kind'] == 'EXACT_IN'
        specified = int(request['sellAmount' if exact_in else 'buyAmount'])
        if cross_ticks or cross_words:
            result = compute(pool, fee, zero, exact_in, specified)
            paid, delivered, cost = result['paid'], result['delivered'], result['fee_amount']
        else:
            paid, delivered, cost = v3_step(curve, zero, specified, exact_in=exact_in)
        response = read_http(router_url + endpoint, token, request)
        require(response['status'] == 200,
                f'BASE_ACTIVE_QUOTE: {name} {zero=} {exact_in=} {specified=} {str(response)[:280]}')
        row = verify_fills(ref, [(pool, zero)], request, response['body'], [(paid, delivered)])
        if cross_ticks or cross_words:
            row.update(scenario=name, tick_math=result)
        rows.append(dict(row, swap_fee=fee, fee_amount=str(cost)))
    view, = {row['quote']['quoteViewId'] for row in rows}
    return dict(reference=ref, view=view, rows=rows)


def check_unavailable(snapshot, router_url, token, *, cross_ticks=False, cross_words=False):
    pool, = snapshot['pools']
    rejected = []
    fee = _fee(pool['slipstream_context']) if cross_ticks or cross_words else None
    for _, endpoint, request in _requests(pool, fee, cross_words=cross_words):
        reply = read_http(router_url + endpoint, token, request)
        require(reply['status'] == 503 and reply['body']['error'] == 'CHAIN_NOT_READY', 'BASE_ACTIVE_STALE_QUOTE')
        rejected.append(dict(request=request, reply=reply))
    return rejected


def check_uncovered(snapshot, router_url, token):
    """Ask the one-word Router to price the same beyond-edge amounts."""
    pool, = snapshot['pools']
    rejected = []
    for name, endpoint, request in _requests(pool, _fee(pool['slipstream_context']), cross_words=True):
        if name in ('after', 'multi'):
            reply = read_http(router_url + endpoint, token, request)
            status, error = {
                'EXACT_IN': (400, 'NO_EXECUTABLE_ALLOCATION'),
                'EXACT_OUT': (404, 'NO_ROUTE'),
            }[request['kind']]
            require(reply['status'] == status and reply['body'] == dict(error=error),
                    f'BASE_WORD_TRUNCATED_QUOTE: {name} {request["kind"]} {str(reply)[:180]}')
            rejected.append(dict(request=request, reply=reply, scenario=name))
    require(len(rejected) == 8, 'BASE_WORD_REJECTION_COVERAGE')
    return rejected
