#!/usr/bin/env python3
"""Check recent BSC Pancake V2 owner quotes against two block-hash-pinned Router reads."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import re
import time

from avalanche_follow_quotes import verify_fills
from current_v2_evidence import canonical, provider_id
from grid_parity import digest, read, require
from parser_pool_witness import WitnessRPC
from public_rpc_smoke import rpc
from r01_public_catalog_evm_process import read_http
from r02_public_factory_process import CASES


CASE = CASES['bsc-single-source']
PAIR = CASE.static_pool
ROUTER = '0x10ed43c718714eb63d5aa57b78b54704e256024e'
SOURCES = ('https://bsc-rpc.publicnode.com', 'https://bnb-mainnet.g.alchemy.com/public')


def _pool(snapshot):
    pool, = snapshot['pools']
    block = snapshot['reference']['block']
    state = pool['v2']['swap']
    require(block['chain_key'] == pool['chain_key'] == CASE.chain and pool['pool_id'] == PAIR['id']
            and all(pool[k] == PAIR[k] for k in ('protocol', 'token0', 'token1', 'fee_numerator', 'fee_denominator'))
            and pool['v2']['factory'] == CASE.factory['address']
            and pool['v2']['code_sha256'] == CASE.factory['pool_code_sha256']
            and state['factory_code_sha256'] == CASE.factory['factory_code_sha256']
            and state['unlocked'] is True and state['bank_block_number'] == block['number_or_slot']
            and state['bank_block_hash'] == block['hash'] and re.fullmatch('0x[0-9a-f]{64}', block['hash'])
            and state['bank_unix_timestamp'] * 1000 == block['timestamp_ms'], 'BSC_RECENT_POOL')
    return pool


def _requests():
    for zero in (True, False):
        common = dict(chainKey=CASE.chain, caller='0x' + '11' * 20, recipient='0x' + '22' * 20,
                      sellToken=PAIR['token0' if zero else 'token1'], buyToken=PAIR['token1' if zero else 'token0'],
                      constraints=dict(maxHops=1), verification='FAST')
        yield '/v1/quote', dict(common, kind='EXACT_IN', sellAmount=str(10**18 if zero else 10**15), slippageBps=50)
        yield '/v1/quote-exact-out', dict(common, kind='EXACT_OUT', buyAmount=str(10**15 if zero else 10**18),
                                          maxSellAmount=str(10**22), slippageBps=0)


def _fill(pool, request):
    zero = request['sellToken'] == pool['token0']
    keys = ('0', '1') if zero else ('1', '0')
    x, y = (int(pool['reserve' + key]) for key in keys)
    a, b = (int(pool['v2']['swap']['raw_balance' + key]) for key in keys)
    require(x > 0 and y > 0 and a >= x and b >= y, 'BSC_RECENT_BALANCES')
    if request['kind'] == 'EXACT_IN':
        paid = int(request['sellAmount'])
        received = paid * 9975 * y // (x * 10000 + paid * 9975)
    else:
        received = int(request['buyAmount'])
        require(0 < received < y, 'BSC_RECENT_LIQUIDITY')
        # Pancake Router rounds up with an unconditional +1, even for exact division.
        paid = x * received * 10000 // ((y - received) * 9975) + 1
    require(paid > 0 and 0 < received < y and max(a + paid, b - received) < 2**112
            and ((a + paid) * 10000 - (a + paid - x) * 25) * ((b - received) * 10000 - (b - y) * 25)
            >= x * y * 10000**2, 'BSC_RECENT_INVARIANT')
    return paid, received


def _verify(snapshot, pool, request, quote):
    zero = request['sellToken'] == pool['token0']
    verify_fills(snapshot['reference'], [(pool, zero)], request, quote, [_fill(pool, request)])
    return dict(request=request, quote=quote)


def check(snapshot, router, token):
    pool = _pool(snapshot)
    rows = []
    for endpoint, request in _requests():
        reply = read_http(router + endpoint, token, request)
        require(reply['status'] == 200, f'BSC_RECENT_QUOTE: {str(reply)[:180]}')
        rows.append(_verify(snapshot, pool, request, reply['body']))
    return rows


def _word(value):
    return f'{int(value, 16) if isinstance(value, str) and value.startswith("0x") else int(value):064x}'


def _calls(pool):
    pair, factory = pool['pool_id'], pool['v2']['factory']
    state = pool['v2']['swap']
    yield ROUTER, '0xc45a0155', _word(factory)
    yield pair, '0xc45a0155', _word(factory)
    yield pair, '0x0902f1ac', _word(pool['reserve0']) + _word(pool['reserve1']) + _word(state['block_timestamp_last'])
    for i, (token_selector, price_selector) in enumerate((('0x0dfe1681', '0x5909c0d5'), ('0xd21220a7', '0x5a3d5493'))):
        token = pool[f'token{i}']
        yield pair, token_selector, _word(token)
        yield pair, price_selector, _word(state[f'price{i}_cumulative_last'])
        yield token, '0x70a08231' + _word(pair), _word(state[f'raw_balance{i}'])
        yield factory, '0xe6a43905' + _word(token) + _word(pool[f'token{1-i}']), _word(pair)
    for _, request in _requests():
        paid, received = _fill(pool, request)
        exact_in = request['kind'] == 'EXACT_IN'
        selector = '0xd06ca61f' if exact_in else '0x1f00ca74'
        args = (paid if exact_in else received, 64, 2, request['sellToken'], request['buyToken'])
        yield ROUTER, selector + ''.join(map(_word, args)), ''.join(map(_word, (32, 2, paid, received)))


def _read(witness, method, params):
    # HTTP 429 is raised by curl before a response is recorded. Never retry a retained reply.
    for delay in (1, 2, 4, None):
        offset = witness.offset
        try:
            return rpc(witness.endpoint, method, params, exchange=witness.exchange)
        except ValueError as exc:
            if (witness.retained is not None or delay is None or witness.offset != offset
                    or 'URL returned error: 429' not in str(exc)):
                raise ValueError(f'BSC_RECENT_RPC:{witness.endpoint}:{method}:{offset + 1}: {exc}') from exc
            time.sleep(delay)


def _source(url, block, pool, records):
    witness = WitnessRPC(url, 17, records)
    require(_read(witness, 'eth_chainId', []) == '0x38', f'BSC_RECENT_CHAIN:{url}')
    height = hex(block['number_or_slot'])
    header = _read(witness, 'eth_getBlockByNumber', [height, False])
    require(header['number'] == height and header['hash'] == block['hash'] and header['parentHash'] == block['parent_hash']
            and int(header['timestamp'], 16) * 1000 == block['timestamp_ms'], f'BSC_RECENT_HEADER:{url}')
    anchor = dict(blockHash=block['hash'], requireCanonical=True)
    for to, data, result in _calls(pool):
        actual = _read(witness, 'eth_call', [dict(to=to, data=data), anchor])
        require(actual == '0x' + result, f'BSC_RECENT_CALL:{url}:{data[:10]}')
    require(witness.offset == 17, 'BSC_RECENT_COVERAGE')
    return witness.records if records is None else records


def compare(report, report_hash, archive=None):
    from bsc_recent_follow import validate_restart, validate_snapshot
    require(report['case'] == 'bsc-recent-pancake-v2' and report['passed'] is True
            and re.fullmatch('[0-9a-f]{64}', report['archive_sha256']), 'BSC_RECENT_REPORT')
    first, second = report['views']
    validate_restart(first, second)
    before = first['snapshot']['reference']
    pool = _pool(first['snapshot'])
    require(canonical(pool) == canonical(_pool(second['snapshot'])), 'BSC_RECENT_RESTART')
    for view in (first, second):
        validate_snapshot(view['snapshot'], before['block'])
        rows = view['rows']
        require(len(rows) == 4 and all(row['quote']['quoteViewId'] == view['view'] for row in rows), 'BSC_RECENT_VIEW')
        for (_, request), row in zip(_requests(), rows, strict=True):
            require(canonical(row['request']) == canonical(request), 'BSC_RECENT_REQUEST')
            _verify(view['snapshot'], pool, request, row['quote'])
    meta = dict(version=1, report_sha256=report_hash, sources=list(map(provider_id, SOURCES)))
    retained = [None, None]
    if archive is not None:
        retained = archive['records']
        require(canonical(archive) == canonical(dict(meta, records=retained)) and isinstance(retained, list)
                and len(retained) == 2 and all(isinstance(r, list) and len(r) == 17 for r in retained),
                'BSC_RECENT_ARCHIVE')
    with ThreadPoolExecutor(max_workers=2) as executor:
        records = list(executor.map(_source, SOURCES, [before['block']] * 2, [pool] * 2, retained))
    return dict(meta, records=records)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--report', type=Path, required=True)
    mode = cli.add_mutually_exclusive_group(required=True)
    mode.add_argument('--output', type=Path)
    mode.add_argument('--replay', type=Path)
    cli.add_argument('--expected-sha256')
    args = cli.parse_args()
    if bool(args.replay) != (args.expected_sha256 is not None):
        cli.error('--expected-sha256 is required only with --replay')
    if args.output and args.output.exists():
        cli.error('output already exists')
    report, report_hash = read(args.report)
    archive = None
    if args.replay:
        archive, sha = read(args.replay)
        require(sha == args.expected_sha256 and isinstance(archive, dict), 'BSC_RECENT_DIGEST')
    result = compare(report, report_hash, archive)
    if args.output:
        raw = canonical(result).encode()
        with args.output.open('xb') as stream:
            stream.write(raw)
        sha = digest(raw)
    print(sha, 'calls', sum(map(len, result['records'])))


if __name__ == '__main__':
    main()
