"""Authenticate the six fixed LFJ requests and reconstruct their FAST plans."""
import json
from hashlib import sha256
from pathlib import Path
import sys

from grid_commitment import _hash, _require, _route, _verify


REPORT_SHA = 'b677c2f68f77b944c1dac8617cf2dc49fc0a00a555c43e6267d6219ba3486634'
PROTOCOL_VIEW = 'bf5a319bd4fae738a6f4b4137d4ff435b8ee316aee02817c8f29e7ddb9c265d9'


def verify_lfj(grid, directory):
    raw = (Path(directory) / 'avalanche-lfj-v21' / 'report.json').read_bytes()
    _require(sha256(raw).hexdigest() == REPORT_SHA, 'LFJ report')
    report = json.loads(raw)
    snapshot = report['parser_baseline']['body']
    _require(_hash(grid['snapshot']) == _hash(snapshot), 'LFJ snapshot')
    pool, = snapshot['pools']
    forward = report['quote_request']
    reverse = dict(forward, sellToken=pool['token1'], buyToken=pool['token0'],
                   sellAmount=report['original_VM_recipient_delta'])

    def target(req, amount):
        result = dict(req, kind='EXACT_OUT', buyAmount=amount, slippageBps=0, maxSellAmount=str(2**256 - 1))
        del result['sellAmount']
        return result

    requests = [forward, target(forward, '134'), reverse, target(reverse, '16343038735308'),
                target(forward, '135'), target(reverse, '16343038735307')]
    _require(_hash([r['request'] for r in grid['rows']]) == _hash(requests), 'LFJ request matrix')
    for row in grid['rows']:
        req, q, build = row['request'], row['response'], row['build']
        _verify(req, q, row['execution_plan'], 'grid', _route, lfj_surplus=True)
        _require(q['snapshotRef'] == snapshot['reference'] and q['protocolViewIds'] == {
            pool['protocol'] + '@' + pool['adapter_version']: PROTOCOL_VIEW}, 'LFJ protocol view')
        edge = dict(pool_id=pool['pool_id'], protocol=pool['protocol'], to=req['buyToken'],
                    zero_for_one=req['sellToken'] == pool['token0'])
        amounts = dict(amount_in=q['consumedIn'], amount_out=q['grossBuyAmount'])
        path = dict(**amounts, tokens=[req['sellToken'], req['buyToken']], edges=[edge])
        if req['kind'] == 'EXACT_OUT':
            route = dict(**path, amounts=[q['consumedIn'], q['grossBuyAmount']], factory=pool['lfj']['factory'])
            if q['outputSurplus'] != '0':
                route['target_output'] = req['buyAmount']
        else:
            route = dict(**amounts, path=path)
        _require(_hash(q['routes']) == _hash([route]), 'LFJ route')
        binding = build['binding']
        _require(binding['pool_state_hashes'] == {pool['pool_id']: _hash(pool)}, 'LFJ pool state hash')
        _require(all(build.get(k) == q.get(k) for k in (
            'planHash', 'quoteId', 'quoteViewId', 'executionBindingHash', 'routeSettlementHash', 'snapshotRef'))
            and binding['plan_hash'] == q['planHash'] and build['costsHash'] == _hash(q['costs']),
            'LFJ built plan')
        _require(build['bindingHash'] == binding['binding_hash'] ==
                 _hash(['lfj-single/1', dict(binding, binding_hash='')]), 'LFJ binding hash')
        if 'rpc' in row:
            rpc = row['rpc']
            _require(('latest' in rpc) == ('latestCall' in rpc), 'LFJ incomplete latest evidence')
            checks = ['funding', 'simulation']
            if 'latest' in rpc:
                checks.append('latest')
            for name in checks:
                checked = dict(rpc[name])
                _require(checked.pop('buildHash') == _hash(checked), 'LFJ RPC build hash')
                _require(all(checked[k] == v for k, v in build.items() if k not in {
                    'authority', 'deploymentVerified', 'callerBalance', 'callerApproval', 'blockers'
                }), 'LFJ RPC changed template')


if __name__ == '__main__':
    verify_lfj(json.load(sys.stdin), sys.argv[1])
