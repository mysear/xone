#!/usr/bin/env python3
"""Check local Agave quotes against native math at each request's own Parser record."""
import argparse
import json
from pathlib import Path
import sys

from bank_grid_oracle import CPMM, ENGINES, Oracle
from bank_grid_parity import FAILURES, amounts, canonical, inventory
from grid_parity import read, require


CHAIN = 'solana:localnet'
ORCA = 'orca-whirlpools-static'
CLMM = 'raydium-clmm-static'
FAMILIES = {CPMM: 'raydium', ORCA: 'orca', CLMM: 'rayclmm'}
# Protocol, pool, token0 and token1 from the three fixed local validator fixtures.
IDENTITIES = '9302db870380bfd5462cf73f1d5060c18899f400f7cbd6adef7d00a8583c8a75'


def pools_by_protocol(snapshot):
    pools = snapshot['pools']
    identities = sorted([p['protocol'], p['pool_id'], p['token0'], p['token1']] for p in pools)
    require(canonical(identities) == IDENTITIES and all(
        p['chain_key'] == CHAIN and p['adapter_version'] == ENGINES[p['protocol']][3]
        and p['token_behavior'] == 'standard' for p in pools), 'unexpected local Bank pools')
    return {p['protocol']: p for p in pools}


def request_cases(pools):
    for path in [(CPMM,), (ORCA,), (CLMM,), (CPMM, ORCA)]:
        for zero in (True, False):
            legs = path if zero else path[::-1]
            tokens = [pools[legs[0]]['token0' if zero else 'token1']]
            tokens.extend(pools[protocol]['token1' if zero else 'token0'] for protocol in legs)
            for kind in ('EXACT_IN', 'EXACT_OUT'):
                req = dict(chainKey=CHAIN, kind=kind, sellToken=tokens[0], buyToken=tokens[-1],
                           verification='FAST', slippageBps=50, constraints=dict(maxHops=len(legs)))
                if kind == 'EXACT_IN':
                    req['sellAmount'] = '1000'
                else:
                    req.update(buyAmount='17' if path == (CLMM,) else '100', maxSellAmount='1000')
                yield req, (legs, zero, tokens)


def requests(pools):
    expected = {canonical(req): spec for req, spec in request_cases(pools)}
    require(len(expected) == 16, 'ambiguous local pool paths')
    return expected


def protocol_view(pool, reference, graph):
    # Each local protocol has a single pool in its partition.
    protocol, adapter = pool['protocol'], pool['adapter_version']
    caps = dict(schemaVersion=1, modelVersion='xone-protocol-capabilities/45',
                protocol=protocol, adapterVersion=adapter, family=FAMILIES[protocol],
                quoteModes=['EXACT_IN', 'EXACT_OUT'], tokenBehavior='standard',
                surplusPolicy='EXACT_TARGET',
                requiresFundsContext=False, exactOutRouteScope='SINGLE_POOL_ORDERED_ALLOCATION',
                exactOutCombinations=[], executionPreparation=True, executionRouteScope='SINGLE_POOL_SINGLE_ROUTE',
                unsignedTransaction=True, rpcSimulation=True, accountCreation=True,
                nativeFunding=True, nativeSolTrading=False, independentSimulation=True,
                walletSubmission=True, independentProductionVerification=False,
                productionReady=False, executionBlocker=None)
    return canonical(dict(schemaVersion=1, parentViewId=canonical(reference), reference=reference,
                          protocol=protocol, adapterVersion=adapter, stateHash=canonical([pool]),
                          graphVersion=graph, capabilities=caps))


def compare(row, expected, oracle):
    legs, zero, tokens = expected
    req, quote, snapshot = row['request'], row['response'], row['owner_snapshot']
    pools = pools_by_protocol(snapshot)
    ref = snapshot['reference']
    require(ref['block']['chain_key'] == CHAIN and ref['owner_service'] == 'chain-parser-rust'
            and canonical(ref) == canonical(quote['snapshotRef']) == quote['quoteViewId'],
            'wrong owner reference or quote view')
    require(row['http_status'] == 200 and 'error' not in quote and quote['estimateOnly'] is True
            and quote['verification']['success'] is False
            and all(quote[k] == req[k] for k in ('chainKey', 'sellToken', 'buyToken', 'kind')),
            'unexpected quote response')
    route, = quote['routes']
    exact_out = req['kind'] == 'EXACT_OUT'
    path = route if exact_out else route['path']
    edges = path['edges']
    require(path['tokens'] == tokens and len(edges) == len(legs), 'wrong route')
    views = {}
    for i, (protocol, edge) in enumerate(zip(legs, edges)):
        p = pools[protocol]
        require(edge['pool_id'] == p['pool_id'] and edge['protocol'] == protocol
                and edge['zero_for_one'] is zero and edge['to'] == tokens[i+1]
                and edge.get('from_token', tokens[i]) == tokens[i], 'wrong pool or direction')
        views[protocol + '@' + p['adapter_version']] = protocol_view(p, ref, quote['graphVersion'])
    require(views == quote['protocolViewIds'], 'wrong protocol state or view')
    actual = amounts(req, quote, route, path, planned=False)
    # Feed only independent outputs into the next leg, backwards for ExactOut.
    specified = req['buyAmount' if exact_out else 'sellAmount']
    hops = [None] * len(legs)
    for i in (reversed(range(len(legs))) if exact_out else range(len(legs))):
        proof = oracle.quote(pools[legs[i]], zero, int(specified), exact_out)
        require(proof['amount_out' if exact_out else 'amount_in'] == specified,
                'native specified amount mismatch')
        specified = proof['amount_in' if exact_out else 'amount_out']
        hops[i] = dict(edge=edges[i], proof=proof)
    native = [hops[0]['proof']['amount_in']] + [h['proof']['amount_out'] for h in hops]
    require(actual == native, 'native amount mismatch')
    return dict(kind=req['kind'], tokens=tokens, snapshot_ref=ref, owner_sha256=canonical(snapshot),
                amounts=actual, reference=native, deltas=['0'] * len(actual), hops=hops)


def stage(rows, expected, oracle, withdrawn=False):
    pending = expected.copy()
    cases = []
    records = {}
    require(isinstance(rows, list) and len(rows) == 16, 'expected 16 requests')
    for index, row in enumerate(rows):
        key = canonical(row['request'])
        require(key in pending, 'duplicate or unexpected request')
        spec = pending.pop(key)
        if withdrawn:
            q = row['response']
            require(row['http_status'] == 503 and q['chainKey'] == CHAIN
                    and q['error'] == 'CHAIN_NOT_READY' and 'owner_snapshot' not in row
                    and set(q) <= {'chainKey', 'error', 'stateWatermark'}, 'quote not withdrawn')
        else:
            # The Router commits only the partitions it used. Bind the entire
            # owner record, including unused pools, across requests on that head.
            snapshot = row['owner_snapshot']
            seq = snapshot['reference']['journal_seq']
            graph = row['response']['graphVersion']
            require(type(seq) is int and seq > 0 and type(graph) is int and graph > 0,
                    'invalid journal sequence or graph version')
            identity = (canonical(snapshot), graph)
            require(records.setdefault(seq, identity) == identity,
                    'conflicting owner snapshot or graph at one journal sequence')
            cases.append(dict(index=index, **compare(row, spec, oracle)))
    if withdrawn:
        return dict(withdrawn=len(rows))
    pools = {p['pool_id']: p for p in rows[0]['owner_snapshot']['pools']}
    cells, mixed = inventory(cases, pools)
    require(len(cells) == 12 and len(mixed) == 4, 'incomplete direct or mixed coverage')
    return dict(rows=cases, matched_cells=len(cells), mixed_route_indices=mixed,
                matched_hops=sum(len(case['hops']) for case in cases))


def evaluate(directory):
    report = dict(scope='SOLANA_LOCALNET_PER_REQUEST_NATIVE_MATH', production=False,
                  sbf_executed=False, mainnet_verified=False, same_bank_claimed=False,
                  passed=False, stages={}, inputs={}, errors=[])
    phase = 'setup'
    try:
        oracle = Oracle()
        report['evidence'] = oracle.evidence
        previous = 0
        for phase in ('initial', 'replayed', 'withdrawn', 'restarted'):
            name = phase + '-quotes.json'
            rows, report['inputs'][name] = read(directory / name)
            if phase == 'initial':
                expected = requests(pools_by_protocol(rows[0]['owner_snapshot']))
            result = stage(rows, expected, oracle, phase == 'withdrawn')
            if phase != 'withdrawn':
                sequences = [case['snapshot_ref']['journal_seq'] for case in result['rows']]
                require(all(type(n) is int and n > previous for n in sequences),
                        'no journal advance after recovery')
                # check_routes awaits each request before issuing the next.
                # Only the live capture has this ordering contract.
                require(all(a <= b for a, b in zip(sequences, sequences[1:])),
                        'journal sequence regressed within serial quotes')
                previous = sequences[-1]
            report['stages'][phase] = result
        report['passed'] = True
    except FAILURES as exc:
        report['errors'].append(f'{phase}: {exc}')
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    parser.add_argument('output', type=Path)
    args = parser.parse_args()
    with args.output.open('x') as stream:
        report = evaluate(args.directory)
        json.dump(report, stream, indent=2)
        stream.write('\n')
    print(json.dumps({k: report[k] for k in ('scope', 'passed', 'errors')}))
    return int(not report['passed'])


if __name__ == '__main__':
    sys.exit(main())
