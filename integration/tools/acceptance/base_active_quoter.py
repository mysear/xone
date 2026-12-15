#!/usr/bin/env python3
"""Audit all four active Base owner views against two block-pinned Slipstream Quoters."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import re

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


def checks(report):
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
        for row in view['rows']:
            request, quote = row['request'], row['quote']
            kind, sell, buy = request['kind'], request['sellToken'], request['buyToken']
            require(kind in SELECTORS and {sell, buy} == {ACTIVE_USDC, ACTIVE_WETH}
                    and (kind, sell) not in cells and request['caller'] == SLIPSTREAM_ORIGIN
                    and quote['executionBinding']['caller'] == SLIPSTREAM_ORIGIN
                    and request['chainKey'] == quote['chainKey'] == block['chain_key']
                    and quote['snapshotRef'] == ref and quote['quoteViewId'] == view['view']
                    and quote['kind'] == kind and quote['quoteId'] and quote['quoteId'] not in ids,
                    'QUOTER_BINDING')
            cells.add((kind, sell))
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
            yield block_hash, QUOTER, data, int(expected)
        require(len(cells) == 4, 'QUOTER_GRID')


def compare(report, report_hash, urls, archive=None):
    operators = list(map(public_operator, urls))
    require(len(urls) == len(set(operators)) == 2, 'QUOTER_SOURCES')
    overlap = sorted(set(operators).intersection(map(public_operator, PARSER_RPC)))
    meta = dict(version=1, report_sha256=report_hash, parser_operator_overlap=overlap,
                sources=[digest(url.encode()) for url in urls])
    calls = list(checks(report))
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

        with ThreadPoolExecutor(max_workers=4) as executor:
            archive = dict(meta, rows=list(executor.map(fetch, tasks)))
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
            require(re.fullmatch('0x[0-9a-fA-F]{256}', result) and int(result[:66], 16) == expected,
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
    checked = compare(report, report_hash, args.rpc_urls, archive)
    if args.output:
        raw = json.dumps(checked, separators=(',', ':')).encode()
        with args.output.open('xb') as out:
            out.write(raw)
        sha = digest(raw)
    print(sha, 'calls', len(checked['rows']), 'parser operator overlap', checked['parser_operator_overlap'])


if __name__ == '__main__':
    main()
