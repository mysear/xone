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
from public_evm_window import V2_SWAP_TOPIC
from public_rpc_smoke import rpc
from r01_public_catalog_evm_process import read_http
from r02_public_factory_process import CASES


CASE = CASES['bsc-single-source']
PAIR = CASE.static_pool
ROUTER = '0x10ed43c718714eb63d5aa57b78b54704e256024e'
SOURCES = ('https://bsc-rpc.publicnode.com', 'https://bnb-mainnet.g.alchemy.com/public')
SYNC = '0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e062b03a9fffbbad1'
AMOUNTS = ('amount0_in', 'amount1_in', 'amount0_out', 'amount1_out')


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


def _swaps(receipts, block):
    result = []
    index = 0
    require(isinstance(receipts, list) and receipts, 'BSC_RECENT_RECEIPTS')
    for tx, receipt in enumerate(receipts):
        tx_hash = receipt['transactionHash']
        require(receipt['blockHash'] == block['hash'] and receipt['blockNumber'] == hex(block['number_or_slot'])
                and receipt['transactionIndex'] == hex(tx) and re.fullmatch('0x[0-9a-f]{64}', tx_hash),
                'BSC_RECENT_RECEIPT')
        sync = None
        for log in receipt['logs']:
            require(log['logIndex'] == hex(index), 'BSC_RECENT_LOG_ORDER')
            index += 1
            if log['address'] != PAIR['id']:
                continue
            topics = log['topics']
            if not topics or topics[0] not in (SYNC, V2_SWAP_TOPIC):
                continue
            require(receipt['status'] == '0x1' and log['removed'] is False and all(
                log[k] == receipt[k] for k in ('blockHash', 'blockNumber', 'transactionHash', 'transactionIndex')),
                'BSC_RECENT_LOG')
            if topics[0] == SYNC:
                require(sync is None and len(topics) == 1 and re.fullmatch('0x[0-9a-f]{128}', log['data']),
                        'BSC_RECENT_SYNC')
                sync = (index, int(log['data'][2:66], 16), int(log['data'][66:], 16))
                continue
            require(sync is not None and sync[0] == index - 1 and len(topics) == 3
                    and all(re.fullmatch('0x0{24}[0-9a-f]{40}', t) for t in topics[1:])
                    and re.fullmatch('0x[0-9a-f]{256}', log['data']), 'BSC_RECENT_SWAP')
            amounts = [str(int(log['data'][i:i+64], 16)) for i in range(2, 258, 64)]
            result.append(dict(tx_hash=tx_hash, tx_index=tx, log_index=index - 1,
                               sender='0x' + topics[1][-40:], recipient='0x' + topics[2][-40:],
                               reserve0=str(sync[1]), reserve1=str(sync[2]), **dict(zip(AMOUNTS, amounts, strict=True))))
            sync = None
        # The test requires a swap-only window. A liquidity change needs separate accounting.
        require(sync is None, 'BSC_RECENT_UNPAIRED_SYNC')
    return result


def _transition(previous, current, swaps):
    prior, pool = (_pool(view['snapshot']) for view in (previous, current))
    before, after = (p['v2']['swap'] for p in (prior, pool))
    x, y = int(prior['reserve0']), int(prior['reserve1'])
    stamp = before['block_timestamp_last']
    prices = [int(before[f'price{i}_cumulative_last']) for i in range(2)]
    if swaps:
        stamp = after['bank_unix_timestamp'] % 2**32
        elapsed = (stamp - before['block_timestamp_last']) % 2**32
        # Only the first Sync in a block advances the time-weighted accumulators.
        for i, rate in enumerate(((y << 112) // x, (x << 112) // y)):
            prices[i] = (prices[i] + rate * elapsed) % 2**256
    for event in swaps:
        a, b, c, d = (int(event[k]) for k in AMOUNTS)
        require(min(a, b, c, d) >= 0 and a + b > 0 and c + d > 0 and c < x and d < y, 'BSC_RECENT_SWAP_AMOUNTS')
        u, v = x + a - c, y + b - d
        require(max(u, v) < 2**112 and (str(u), str(v)) == (event['reserve0'], event['reserve1'])
                and (10000 * u - 25 * a) * (10000 * v - 25 * b) >= 10000**2 * x * y, 'BSC_RECENT_SWAP_SYNC')
        x, y = u, v
    require((str(x), str(y)) == (pool['reserve0'], pool['reserve1']) and stamp == after['block_timestamp_last']
            and all(str(prices[i]) == after[f'price{i}_cumulative_last'] for i in range(2)), 'BSC_RECENT_SWAP_STATE')
    def amounts(view):
        return [(r['quote']['consumedIn'], r['quote']['grossBuyAmount']) for r in view['rows']]

    return dict(swaps=swaps, changed=amounts(previous) != amounts(current))


def transition(previous, current, receipts):
    block = current['snapshot']['reference']['block']
    first, second = (_swaps(rows, block) for rows in receipts)
    require(first == second, 'BSC_RECENT_SWAP_SOURCES')
    return _transition(previous, current, first)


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


def _series(url, views, retained):
    records = []
    for i, view in enumerate(views):
        snapshot = view['snapshot']
        part = None if retained is None else retained[i * 17:(i + 1) * 17]
        records.extend(_source(url, snapshot['reference']['block'], _pool(snapshot), part))
    return records


def _validate_report(report):
    from bsc_recent_follow import validate_restart, validate_snapshot
    window = report['case'] == 'bsc-recent-pancake-v2-window'
    require((window or report['case'] == 'bsc-recent-pancake-v2') and report['passed'] is True
            and re.fullmatch('[0-9a-f]{64}', report['archive_sha256']), 'BSC_RECENT_REPORT')
    views = report['views']
    require(len(views) == (4 if window else 2), 'BSC_RECENT_VIEWS')
    if window:
        from bsc_recent_follow import validate_window
        validate_window(views, report['transitions'], report['units'])
        for a, b, evidence in zip(views[:2], views[1:3], report['transitions'], strict=True):
            require(canonical(evidence) == canonical(_transition(a, b, evidence['swaps'])), 'BSC_RECENT_TRANSITION')
    else:
        validate_restart(*views)
    require(canonical(views[-2]['snapshot']['pools']) == canonical(views[-1]['snapshot']['pools']), 'BSC_RECENT_RESTART')
    for view in views:
        pool = _pool(view['snapshot'])
        validate_snapshot(view['snapshot'], view['snapshot']['reference']['block'])
        rows = view['rows']
        require(len(rows) == 4 and all(row['quote']['quoteViewId'] == view['view'] for row in rows), 'BSC_RECENT_VIEW')
        for (_, request), row in zip(_requests(), rows, strict=True):
            require(canonical(row['request']) == canonical(request), 'BSC_RECENT_REQUEST')
            _verify(view['snapshot'], pool, request, row['quote'])
    return window


def compare(report, report_hash, archive=None):
    window = _validate_report(report)
    views = report['views']
    meta = dict(version=2 if window else 1, report_sha256=report_hash, sources=list(map(provider_id, SOURCES)))
    retained = [None, None]
    if archive is not None:
        retained = archive['records']
        require(canonical(archive) == canonical(dict(meta, records=retained)) and isinstance(retained, list)
                and len(retained) == 2 and all(isinstance(r, list) and len(r) == 17 * (len(views) - 1) for r in retained),
                'BSC_RECENT_ARCHIVE')
    with ThreadPoolExecutor(max_workers=2) as executor:
        records = list(executor.map(_series, SOURCES, [views[:-1]] * 2, retained))
    return dict(meta, records=records)


def _binding(request, q, snapshot):
    from joint_quote_window import digest as commitment
    from ordered_split_http import audit_execution_binding
    ref = snapshot['reference']
    deadline = q['validity']['expiresAtMs']
    require(type(deadline) is int and ref['block']['timestamp_ms'] < deadline < 1 << 64
            and q['validity']['canonicalEpoch'] == ref['canonical_epoch'] and q['validity']['maxBlock'] is None,
            'BSC_RECENT_DEADLINE')
    # All requests here explicitly set maxHops and omit statePolicy.
    request_hash = commitment(dict(request=request, view_id=q['quoteViewId'], policy=q['economicPolicyHash'],
                                   engine=q['engineVersion'], candidate_search=q['quality']['candidateSearch']['strategy'],
                                   search_policy_hash=q['searchPolicyHash']))
    require(q['requestHash'] == request_hash, 'BSC_RECENT_REQUEST_HASH')
    context = dict(chain_key=request['chainKey'], caller=request['caller'], recipient=request['recipient'],
                   sell_token=request['sellToken'], buy_token=request['buyToken'], deadline_ms=deadline,
                   slippage_bps=request['slippageBps'])
    plan = dict(context=context, snapshot=ref, economic_policy_hash=q['economicPolicyHash'],
                min_buy_amount=q['minBuyAmount'])
    if request['kind'] == 'EXACT_OUT':
        plan.update(engine=q['engineVersion'], max_sell_amount=q['maxSellAmount'], allocation=dict(
            routes=q['routes'], input_budget=request['maxSellAmount'], required_input=q['consumedIn'],
            unused_input_budget=q['unusedInputBudget'], target_output=request['buyAmount']))
    else:
        plan['allocation'] = dict(routes=q['routes'], sell_amount=request['sellAmount'],
                                  gross_buy_amount=q['grossBuyAmount'], net_buy_amount=q['grossBuyAmount'], refund='0')
    require(q['planHash'] == commitment(plan), 'BSC_RECENT_PLAN')
    return audit_execution_binding(request, q, snapshot['pools'])


def _check_process(report):
    from joint_quote_window import audit_search_policy, digest as commitment
    pids = [*report['parser_pids'], report['router_pid']]
    require(len(pids) == len(set(pids)) == 3 and all(type(pid) is int and pid > 0 for pid in pids)
            and all(re.fullmatch('[0-9a-f]{64}', report[k]) for k in ('parser_sha256', 'router_sha256')),
            'BSC_RECENT_PROCESSES')
    withdrawn = report['withdrawn']
    ref = report['views'][-2]['snapshot']['reference']
    block = ref['block']
    watermark = dict(blockHash=block['hash'], numberOrSlot=str(block['number_or_slot']),
                     timestampMs=str(block['timestamp_ms']), canonicalEpoch=str(ref['canonical_epoch']),
                     journalSeq=str(ref['journal_seq']), onlineGeneration=str(ref['online_generation']))
    expected = dict(status=503, body=dict(chainKey=CASE.chain, error='CHAIN_NOT_READY', stateWatermark=watermark))
    require(withdrawn['ready'] is False and len(withdrawn['rejected']) == 4, 'BSC_RECENT_WITHDRAWN')
    for (_, request), row in zip(_requests(), withdrawn['rejected'], strict=True):
        require(row['sell_token'] == request['sellToken'] and row['kind'] == request['kind']
                and canonical(row['reply']) == canonical(expected), 'BSC_RECENT_WITHDRAWN')
    policies = set()
    for view in report['views']:
        require(view['view'] == commitment(view['snapshot']['reference']), 'BSC_RECENT_VIEW')
        for row in view['rows']:
            q = row['quote']
            audit_search_policy(q)
            policies.add(q['searchPolicyHash'])
            identity = dict(request_hash=q['requestHash'], plan_hash=q['planHash'],
                            execution_binding_hash=_binding(row['request'], q, view['snapshot']),
                            expires=q['validity']['expiresAtMs'])
            if 'routeSettlementHash' in q:
                identity['route_settlement_hash'] = q['routeSettlementHash']
            prefix = 'xo-' if q['kind'] == 'EXACT_OUT' else ''
            require(q['quoteId'] == prefix + commitment(identity), 'BSC_RECENT_QUOTE_ID')
    require(len(policies) == 1, 'BSC_RECENT_MIXED_POLICIES')


def recheck(baseline, baseline_hash, report, report_hash, archive):
    # The archive must authenticate the original report, never a rewritten
    # report digest. Only the original read results are reusable across runs.
    require(archive is not None and report_hash != baseline_hash, 'BSC_RECENT_BASELINE_REQUIRED')
    evidence = compare(baseline, baseline_hash, archive)
    _check_process(baseline)
    _validate_report(report)
    _check_process(report)
    for key in ('case', 'archive_sha256', 'units', 'transitions'):
        require(canonical(report.get(key)) == canonical(baseline.get(key)), 'BSC_RECENT_BASELINE_' + key.upper())
    for old, new in zip(baseline['views'], report['views'], strict=True):
        require(canonical(old['snapshot']) == canonical(new['snapshot']), 'BSC_RECENT_BASELINE_SNAPSHOT')
        for a, b in zip(old['rows'], new['rows'], strict=True):
            require(a['quote']['quoteId'] != b['quote']['quoteId']
                    and all(a['quote'][k] == b['quote'][k] for k in ('kind', 'consumedIn', 'grossBuyAmount')),
                    'BSC_RECENT_BASELINE_QUOTE')
    for url, retained in zip(SOURCES, evidence['records'], strict=True):
        _series(url, report['views'][:-1], retained)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--report', type=Path, required=True)
    mode = cli.add_mutually_exclusive_group(required=True)
    mode.add_argument('--output', type=Path)
    mode.add_argument('--replay', type=Path)
    cli.add_argument('--expected-sha256')
    cli.add_argument('--baseline-report', type=Path, help='original report bound by --replay, for offline comparison')
    args = cli.parse_args()
    if bool(args.replay) != (args.expected_sha256 is not None):
        cli.error('--expected-sha256 is required only with --replay')
    if args.baseline_report and not args.replay:
        cli.error('--baseline-report requires --replay')
    if args.output and args.output.exists():
        cli.error('output already exists')
    report, report_hash = read(args.report)
    archive = None
    if args.replay:
        archive, sha = read(args.replay)
        require(sha == args.expected_sha256 and isinstance(archive, dict), 'BSC_RECENT_DIGEST')
    if args.baseline_report:
        baseline, baseline_hash = read(args.baseline_report)
        recheck(baseline, baseline_hash, report, report_hash, archive)
        print(sha, 'baseline', baseline_hash, 'report', report_hash, 'replayed calls', sum(map(len, archive['records'])))
        return
    result = compare(report, report_hash, archive)
    if args.output:
        raw = canonical(result).encode()
        with args.output.open('xb') as stream:
            stream.write(raw)
        sha = digest(raw)
    print(sha, 'calls', sum(map(len, result['records'])))


if __name__ == '__main__':
    main()
