"""Authenticate the six fixed LFJ requests and reconstruct their FAST plans."""
import argparse
import json
from hashlib import sha256
from pathlib import Path
import sys

from grid_commitment import _hash, _require, _route, _verify
from grid_parity import fixed_input_digest, parse_json


DEPLOYMENT = 'avalanche-lfj-v21'
REPORT_SHA = 'b677c2f68f77b944c1dac8617cf2dc49fc0a00a555c43e6267d6219ba3486634'
PROTOCOL_VIEW = 'bf5a319bd4fae738a6f4b4137d4ff435b8ee316aee02817c8f29e7ddb9c265d9'


def verify_lfj(grid, directory, *, fixed_inputs=False):
    raw = (Path(directory) / DEPLOYMENT / 'report.json').read_bytes()
    report_sha = sha256(raw).hexdigest()
    _require(fixed_inputs is True or report_sha == REPORT_SHA, 'LFJ report')
    report = parse_json(raw)
    input_sha = fixed_input_digest(DEPLOYMENT, report)
    snapshot = report['parser_baseline']['body']
    if fixed_inputs:
        # The shared pin covers the reference and all pools. Bind the rest of
        # this snapshot explicitly; the process logs do not authenticate it.
        block = snapshot['reference']['block']
        anchor = dict(height=block['number_or_slot'], hash=block['hash'])
        _require(type(report['schema_version']) is int and report['schema_version'] == 1 and
                 report['chain'] == 'avalanche' and report['profile'] == 'lfj-lb-v21' and
                 _hash(report['fixed_H']) == _hash(anchor), 'LFJ identity')
        metadata = {k: v for k, v in snapshot.items() if k not in ('reference', 'pools')}
        expected = {'source': 'CURRENT_CHAIN_STATE', 'history_gaps': [
            {'from': 1, 'to': anchor['height'] - 1, 'reason': 'HEAD_FIRST_HISTORY_DECOUPLED'}]}
        _require(_hash(metadata) == _hash(expected), 'LFJ snapshot metadata')
    snapshot_sha = _hash(snapshot)
    _require(_hash(grid['snapshot']) == snapshot_sha, 'LFJ snapshot')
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
    return dict(mode='fixed-inputs' if fixed_inputs else 'original-report',
                report_sha256=report_sha, original_report=report_sha == REPORT_SHA,
                fixed_inputs_sha256=input_sha, snapshot_sha256=snapshot_sha)


if __name__ == '__main__':
    cli = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    cli.add_argument('directory', type=Path)
    cli.add_argument('--fixed-inputs', action='store_true',
                     help='Verify a fresh replay against the fixed input pin without claiming original report identity')
    args = cli.parse_args()
    raw_grid = sys.stdin.buffer.read()
    evidence = verify_lfj(parse_json(raw_grid), args.directory, fixed_inputs=args.fixed_inputs)
    print(json.dumps(dict(evidence, grid_sha256=sha256(raw_grid).hexdigest())))
