#!/usr/bin/env python3
"""Audit all four active Base owner views against two block-pinned Slipstream Quoters."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from math import floor, log
from pathlib import Path
import re

from base_active_quotes import _fee, _requests
from base_active_ticks import Q96, _sqrt, compute
from grid_parity import digest, read, require
from r02_public_factory_process import SLIPSTREAM_FACTORY, SLIPSTREAM_ORIGIN, capture_rpc_reply
from slipstream_history_window import (
    ACTIVE, ACTIVE_HEIGHT, ACTIVE_NEW_POOL, ACTIVE_USDC, ACTIVE_WETH, SLIPSTREAM_PROTOCOL, public_operator,
)


DEFAULT_RPC = ('https://docs-demo.base-mainnet.quiknode.pro/', 'https://base-rpc.publicnode.com')
PARSER_RPC = ('https://mainnet.base.org', 'https://base.gateway.tenderly.co', 'https://base-mainnet.g.alchemy.com/public')
QUOTER = '0x254cf9e1e6e233aa1ac962cb9b05b2cfeaae15b0'
SELECTORS = {'EXACT_IN': '0x9e7defe6', 'EXACT_OUT': '0xfa6af908'}


def word(address):
    return address[2:].zfill(64)


def tick_after(result, zero):
    price = result['sqrt_after']
    # Even if the last input atom was entirely taken as a fee, the preceding
    # crossing has already set the pool's tick on the new side of the boundary.
    for step in reversed(result['steps']):
        if step.get('reached', step['crossed']) and step['sqrt_after'] == price:
            return step['target_tick'] - int(zero)
    # Estimate only. The exact Q96 comparisons decide the tick.
    tick = floor(2 * log(price / Q96) / log(1.0001))
    for candidate in (tick, tick - 1, tick + 1):
        if _sqrt(candidate) <= price < _sqrt(candidate + 1):
            return candidate
    raise ValueError('QUOTER_TICK_PRICE')


def quoter_count(core, after):
    # Slipstream PoolTicksCounter counts inclusive compressed bitmap positions.
    # Its signed division truncates toward zero, unlike a liquidity crossing.
    spacing, before = core['tick_spacing'], core['tick']

    def compressed(tick):
        return (1 if tick >= 0 else -1) * (abs(tick) // spacing)

    ticks = {t['tick'] for t in core['ticks']}
    lo, hi = sorted((compressed(before), compressed(after)))
    count = sum(lo <= compressed(t) <= hi for t in ticks)
    return count - int(before != after and min(before, after) in ticks)


def tick_checks(view, pool, *, cross_words=False):
    core = pool['slipstream_context']['core']
    fee = _fee(pool['slipstream_context'])
    expected = list(_requests(pool, fee, cross_words=cross_words))
    require(len(view['rows']) == len(expected) == 16, 'QUOTER_SCENARIOS')
    results = []
    for row, (name, _, req) in zip(view['rows'], expected, strict=True):
        require(row['scenario'] == name and row['request'] == req, 'QUOTER_SCENARIO')
        zero, exact_in = req['sellToken'] == ACTIVE_WETH, req['kind'] == 'EXACT_IN'
        result = compute(pool, fee, zero, exact_in, int(req['sellAmount' if exact_in else 'buyAmount']))
        require(row['tick_math'] == result and row['swap_fee'] == fee
                and row['fee_amount'] == str(result['fee_amount'])
                and row['quote']['consumedIn'] == str(result['paid'])
                and row['quote']['grossBuyAmount'] == str(result['delivered']), 'QUOTER_TICK_MATH')
        if cross_words:
            edge = -204800 if zero else -179300
            passed = [s for s in result['steps'] if s['target_tick'] == edge and s['reached']]
            entered = result['steps'][-1]['target_tick'] // core['tick_spacing'] // 256
            require(bool(passed) == (name != 'before') and
                    entered == ((-9 if zero else -7) if name in ('after', 'multi') else -8),
                    'QUOTER_WORD_BOUNDARY')
        results.append((result['sqrt_after'], quoter_count(core, tick_after(result, zero))))
    return results


def checks(report):
    cross_words = report.get('case') == 'base-active-static-cross-words'
    crossing = cross_words or report.get('case') == 'base-active-static-cross-ticks'
    views = report['views']
    require(len(views) == 4 and len({v['view'] for v in views}) == 4, 'QUOTER_VIEWS')
    ids = set()
    for index, view in enumerate(views):
        ref = view['reference']
        block = ref['block']
        height = ACTIVE_HEIGHT + min(index, 2)
        block_hash = ACTIVE.current_hashes[min(index, 2)]
        pool, = view['pools']
        state = pool['slipstream_context']
        require(block['chain_key'] == 'evm:8453' and block['number_or_slot'] == state['block_number'] == height
                and block['hash'] == state['block_hash'] == block_hash and view['view']
                and state['core']['factory'] == SLIPSTREAM_FACTORY and state['core']['tick_spacing'] == ACTIVE.spacing
                and pool['pool_id'] == ACTIVE_NEW_POOL and pool['protocol'] == SLIPSTREAM_PROTOCOL
                and (pool['token0'], pool['token1']) == (ACTIVE_WETH, ACTIVE_USDC), 'QUOTER_POOL')
        if index == 3:
            prior = views[2]['reference']
            require(ref['online_generation'] > prior['online_generation'] and ref['journal_seq'] > prior['journal_seq']
                    and ref['block'] == prior['block'], 'QUOTER_RESTART')
        yield block_hash, QUOTER, '0xc45a0155', SLIPSTREAM_FACTORY
        pair = word(ACTIVE_WETH) + word(ACTIVE_USDC) + f'{ACTIVE.spacing:064x}'
        yield block_hash, SLIPSTREAM_FACTORY, '0x28af8d0b' + pair, ACTIVE_NEW_POOL
        cells = set()
        ticks = tick_checks(view, pool, cross_words=cross_words) if crossing else None
        for index_in_view, row in enumerate(view['rows']):
            request, quote = row['request'], row['quote']
            kind, sell, buy = request['kind'], request['sellToken'], request['buyToken']
            cell = kind, sell, row['scenario'] if crossing else None
            require(kind in SELECTORS and {sell, buy} == {ACTIVE_USDC, ACTIVE_WETH}
                    and cell not in cells and request['caller'] == SLIPSTREAM_ORIGIN
                    and quote['executionBinding']['caller'] == SLIPSTREAM_ORIGIN
                    and request['chainKey'] == quote['chainKey'] == block['chain_key']
                    and quote['snapshotRef'] == ref and quote['quoteViewId'] == view['view']
                    and quote['kind'] == kind and quote['quoteId'] and quote['quoteId'] not in ids,
                    'QUOTER_BINDING')
            cells.add(cell)
            ids.add(quote['quoteId'])
            route, = quote['routes']
            exact_in = kind == 'EXACT_IN'
            path = route['path'] if exact_in else route
            edge, = path['edges']
            require(path['tokens'] == [sell, buy] and edge['pool_id'] == ACTIVE_NEW_POOL
                    and edge['protocol'] == SLIPSTREAM_PROTOCOL and edge['zero_for_one'] is (sell == ACTIVE_WETH),
                    'QUOTER_PATH')
            amount = request['sellAmount' if exact_in else 'buyAmount']
            if exact_in:
                require(quote['consumedIn'] == amount, 'QUOTER_SELL')
                expected = quote['grossBuyAmount']
            else:
                require(quote['buyAmount'] == amount and quote['requiredSellAmount'] == quote['consumedIn'],
                        'QUOTER_BUY')
                expected = quote['requiredSellAmount']
            require(0 < int(amount) < 2**256 and amount == str(int(amount)) and int(expected) > 0,
                    'QUOTER_AMOUNT')
            data = SELECTORS[kind] + word(sell) + word(buy) + f'{int(amount):064x}{ACTIVE.spacing:064x}{0:064x}'
            yield block_hash, QUOTER, data, (int(expected), *ticks[index_in_view]) if crossing else int(expected)
        require(len(cells) == (16 if crossing else 4), 'QUOTER_GRID')


def compare(report, report_hash, urls, archive=None, *, unverified=None):
    operators = list(map(public_operator, urls))
    require(len(urls) == len(set(operators)) == 2, 'QUOTER_SOURCES')
    overlap = sorted(set(operators).intersection(map(public_operator, PARSER_RPC)))
    meta = dict(version=1, report_sha256=report_hash, parser_operator_overlap=overlap,
                sources=[digest(url.encode()) for url in urls])
    calls = list(checks(report))
    if report.get('case') in ('base-active-static-cross-ticks', 'base-active-static-cross-words'):
        meta.update(version=3 if report['case'] == 'base-active-static-cross-words' else 2)
        # The final view after restart has the same block and calldata.
        unique = {}
        for block, to, data, expected in calls:
            key = block, to, data
            require(unique.setdefault(key, expected) == expected, 'QUOTER_RESTART_RESULT')
        require(len(unique) == 54, 'QUOTER_DISTINCT_CALLS')
        calls = [(*key, expected) for key, expected in unique.items()]
    tasks = []
    for source, url in enumerate(urls):
        for block, to, data, expected in calls:
            params = [{'from': SLIPSTREAM_ORIGIN, 'to': to, 'data': data}, dict(blockHash=block, requireCanonical=True)]
            request = dict(jsonrpc='2.0', method='eth_call', params=params, id=len(tasks) + 1)
            tasks.append((url, dict(source=source, request=request), expected))
    if archive is None:
        def fetch(task):
            url, row, _ = task
            return dict(row, response=capture_rpc_reply(url, row['request'], 'eth_call'))

        with ThreadPoolExecutor(max_workers=2) as executor:
            archive = dict(meta, rows=list(executor.map(fetch, tasks)))
        if unverified:
            with unverified.open('xb') as stream:
                stream.write(json.dumps(archive, separators=(',', ':')).encode())
    rows = archive['rows']
    require(archive == dict(meta, rows=rows) and isinstance(rows, list) and len(rows) == len(tasks),
            'QUOTER_ARCHIVE')
    for row, (_, wanted, expected) in zip(rows, tasks, strict=True):
        reply = row['response']
        require(row == dict(wanted, response=reply) and type(row['source']) is int
                and type(row['request']['id']) is int and row['request']['params'][1]['requireCanonical'] is True
                and reply.get('jsonrpc') == '2.0' and 'error' not in reply and type(reply.get('id')) is int
                and reply['id'] == wanted['request']['id'], 'QUOTER_RPC')
        result = reply['result']
        if isinstance(expected, str):
            require(result == '0x' + word(expected), 'QUOTER_IDENTITY')
        else:
            expected_words = expected if isinstance(expected, tuple) else (expected,)
            require(re.fullmatch('0x[0-9a-fA-F]{256}', result)
                    and all(int(result[2+64*i:66+64*i], 16) == value for i, value in enumerate(expected_words)),
                    f'QUOTER_MISMATCH:{reply["id"]}')
    return archive


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--report', type=Path, required=True)
    cli.add_argument('--rpc-urls', nargs=2, default=DEFAULT_RPC)
    mode = cli.add_mutually_exclusive_group(required=True)
    mode.add_argument('--output', type=Path)
    mode.add_argument('--replay', type=Path)
    cli.add_argument('--expected-sha256')
    args = cli.parse_args()
    if bool(args.expected_sha256) != bool(args.replay):
        cli.error('--expected-sha256 is required only with --replay')
    report, report_hash = read(args.report)
    archive = None
    if args.replay:
        archive, sha = read(args.replay)
        require(sha == args.expected_sha256 and isinstance(archive, dict), 'QUOTER_DIGEST')
    pending = args.output.with_name(args.output.name + '.unverified') if args.output else None
    if args.output and args.output.exists():
        cli.error('--output must be a new file')
    checked = compare(report, report_hash, args.rpc_urls, archive, unverified=pending)
    if args.output:
        raw = json.dumps(checked, separators=(',', ':')).encode()
        with args.output.open('xb') as out:
            out.write(raw)
        pending.unlink()
        sha = digest(raw)
    print(sha, 'calls', len(checked['rows']), 'parser operator overlap', checked['parser_operator_overlap'])


if __name__ == '__main__':
    main()
