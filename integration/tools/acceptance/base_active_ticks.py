"""Independent Slipstream amount checks inside the active Base pool's negative tick word."""
from functools import lru_cache
from math import isqrt

from grid_avalanche_paths import _tick_price, ceil
from grid_parity import require


Q96 = 1 << 96
DEN = 10**6


@lru_cache(maxsize=32)
def _sqrt(tick):
    # Round the exact rational square root up to the next Q96 unit.
    numerator, denominator = _tick_price(tick)
    return isqrt((numerator - 1) // denominator) + 1


def _boundaries(pool, zero):
    state = pool['slipstream_context']
    core = state['core']
    word, = core['tick_words']
    current, spacing = core['tick'], core['tick_spacing']
    price, liquidity = int(core['sqrt_price_x96']), int(core['liquidity'])
    require(spacing == 100 and current // spacing // 256 == word['word_pos'] == -8
            and _sqrt(current) < price < _sqrt(current + 1), 'BASE_TICK_SCOPE')
    bitmap = int(word['bitmap'])
    expected = [(word['word_pos'] * 256 + i) * spacing for i in range(256) if bitmap & (1 << i)]
    ticks = core['ticks']
    require(0 < bitmap < 1 << 256 and [t['tick'] for t in ticks] == expected
            and len(ticks) == len(state['ticks']), 'BASE_TICK_BITMAP')
    for tick, detailed in zip(ticks, state['ticks'], strict=True):
        require(detailed['initialized'] is True and
                all(tick[k] == detailed[k] for k in ('tick', 'liquidity_net', 'liquidity_gross'))
                and 0 < int(tick['liquidity_gross']) < 1 << 128
                and abs(int(tick['liquidity_net'])) <= int(tick['liquidity_gross']), 'BASE_TICK_STATE')
    for tick in (reversed(ticks) if zero else ticks):
        if (tick['tick'] <= current) != zero:
            continue
        target = _sqrt(tick['tick'])
        net = int(tick['liquidity_net'])
        after = liquidity - net if zero else liquidity + net
        require(0 < liquidity < 1 << 128 and 0 <= after < 1 << 128, 'BASE_TICK_LIQUIDITY')
        yield tick['tick'], price, target, liquidity, after
        price, liquidity = target, after


def _delta(price, end, liquidity, zero):
    distance = abs(price - end)
    x, y = liquidity * distance * Q96, liquidity * distance
    if zero:
        return ceil(x, price * end), y // Q96
    return ceil(y, Q96), x // (price * end)


def _partial(price, liquidity, amount, zero, exact_in, rate):
    scale = liquidity * Q96
    if exact_in:
        net = amount * rate // DEN
        return ceil(scale * price, scale + net * price) if zero else price + net * Q96 // liquidity
    return price - ceil(amount * Q96, liquidity) if zero else ceil(scale * price, scale - amount * price)


def compute(pool, fee, zero, exact_in, amount):
    require(type(amount) is int and 0 < amount < 1 << 255 and 0 <= fee < DEN, 'BASE_TICK_INPUT')
    rate, remaining = DEN - fee, amount
    steps = []
    for tick, price, target, liquidity, after in _boundaries(pool, zero):
        require(len(steps) < pool['slipstream_context']['core']['max_steps'], 'BASE_TICK_STEPS')
        net, output = _delta(price, target, liquidity, zero)
        gross = ceil(net * DEN, rate)
        crossing = remaining >= (gross if exact_in else output)
        if crossing:
            end = target
        else:
            end = _partial(price, liquidity, remaining, zero, exact_in, rate)
            require(target < end <= price if zero else price <= end < target, 'BASE_TICK_PRICE')
            net, output = _delta(price, end, liquidity, zero)
            # A residual ExactIn atom can be entirely consumed as fee.
            gross = remaining if exact_in else ceil(net * DEN, rate)
            if not exact_in:
                require(output >= remaining, 'BASE_TICK_UNDERFILL')
                output = remaining
        remaining -= gross if exact_in else output
        steps.append(dict(target_tick=tick, sqrt_before=price, sqrt_after=end, liquidity=liquidity,
                          liquidity_after=after if crossing else liquidity, paid=gross, delivered=output,
                          fee_amount=gross - net, crossed=crossing))
        if not remaining:
            break
    require(not remaining, 'BASE_TICK_COVERAGE')
    totals = {key: sum(step[key] for step in steps) for key in ('paid', 'delivered', 'fee_amount')}
    require(totals['delivered'] > 0 and totals['paid'] > totals['fee_amount'] >= 0, 'BASE_TICK_EMPTY')
    return dict(**totals, sqrt_after=steps[-1]['sqrt_after'], crossed=sum(s['crossed'] for s in steps),
                steps=steps)


def scenarios(pool, fee, zero, exact_in):
    require(0 <= fee < DEN, 'BASE_TICK_FEE')
    sizes = []
    for _, price, target, liquidity, _ in _boundaries(pool, zero):
        net, output = _delta(price, target, liquidity, zero)
        sizes.append(ceil(net * DEN, DEN - fee) if exact_in else output)
        if len(sizes) == 4:
            break
    require(len(sizes) == 4 and min(sizes) > 1, 'BASE_TICK_SCENARIOS')
    first = sizes[0]
    return dict(before=first - 1, boundary=first, after=first + 1, multi=sum(sizes[:3]) + sizes[3] // 2)
