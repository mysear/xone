#!/usr/bin/env python3
"""Limit retained paths, allocation evaluations or fee attempts on three mined Router02 paths."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import urllib.request

from candidate_cost_http import check_adjusted_quote, check_fee
from evm_dynamic_fee_http import ROOT, check_cached_quote, require, sha
from joint_quote_window import GROSS_SEED_ORDER, NET_SEED_ORDER, REQUEST_BUDGET_POLICIES
from native_valuation_http import prepare
from native_valuation_vectors import sign


def mined_paths(corpus, exact):
    kind = 'EXACT_OUT' if exact else 'EXACT_IN'
    rows = {c['id']: c for c in corpus['cases'] if c['kind'] == kind}
    direct, best, other = [rows[f'{kind}-{name}-false'] for name in ('1', '2', 'via3')]
    require(len(rows) == 3 and len(direct['path']) == 2 and len(best['path']) == len(other['path']) == 3
            and best['path'][1] != other['path'][1], 'Expected three distinct paths')
    for row in (direct, best, other):
        receipt = row['expected']
        require(row['authority'] == 'LOCAL_ORIGINAL_ROUTER_MINED_TRANSACTION'
                and receipt['status'] == 1 and receipt['transaction_hash']
                and row['fixture']['state_anchor'] == direct['fixture']['state_anchor']
                and row['pools'] == direct['pools'] and row['recipient'] == direct['recipient']
                and [row['path'][0], row['path'][-1]] == direct['path']
                and row['amount_in'] == receipt['actual_input']
                and row['amount_out'] == receipt['actual_output']
                and row['amount_out' if exact else 'amount_in'] == str(10**20),
                'Original Router receipt, order or snapshot mismatch')
    amounts = [int(c['amount_in' if exact else 'amount_out']) for c in (best, other, direct)]
    require(amounts[0] < amounts[1] < amounts[2] if exact else amounts[0] > amounts[1] > amounts[2],
            'Both indirect paths must beat the direct path before fees')
    return direct, best, other


def audit(quote, request, paths, book, exact, high, fixture, records, name, fee_seed, single):
    direct, best, _ = paths
    quality = quote['quality']
    search = quality['candidateSearch']
    allocation_scope = quality['retainedAllocationScope']
    deferred = allocation_scope.get('deferredPathCount', 0)
    retained_paths = quality['retainedAllocationPaths']
    ordinary_paths = retained_paths[:-deferred] if deferred else retained_paths
    retained = {tuple([request['sellToken']] + [edge['to'] for edge in edges])
                for edges in ordinary_paths}
    count = 3 if fee_seed else 2
    require(search['maxCandidates'] == search['retainedPaths'] == count
            and search['candidateLimitDropped'] == 3 - count and search['budgetExhausted'] is (not fee_seed)
            and allocation_scope['maxSplits'] == 1
            and type(deferred) is int and 0 <= deferred < allocation_scope['pathCount']
            and allocation_scope['pathCount'] == count + deferred
            and retained == {tuple(row['path']) for row in paths[:count]},
            'Unexpected retained candidate set')
    ranking = quality['costRanking']
    optimizer = ranking['optimizer']
    interrupted = fee_seed and high
    reasons = ['SIMULATION_LIMIT', 'PRICING_INTERRUPTED'] if interrupted else (
        [] if fee_seed else ['CANDIDATE_LIMIT'])
    if single:
        reasons.append('ALLOCATION_LIMIT')
    evaluations = 1 if single else count
    limits = quote['searchPolicyLimits']
    require(limits['policyVersion'] in REQUEST_BUDGET_POLICIES and limits['maxSplits'] == 1
            and limits['evmCandidateCostMaxPlans'] == (2 if fee_seed else 16)
            and limits['singleRouteCostSeedOrder'] == (GROSS_SEED_ORDER if fee_seed else NET_SEED_ORDER),
            'Wrong fee probe policy')
    probe = search['executionFeePruning']
    observations = {row['planHash']: row['fee'] for row in probe['observations']}
    if fee_seed:
        require(probe['reason'] == 'NOT_PROBED' and not observations
                and probe['simulationAttempts'] == 0, 'Unexpected pre-pruning simulation')
    else:
        require(probe['reason'] == 'ALL_FULL_PATHS_PRICED'
                and probe['paths'] == probe['simulationAttempts'] == len(probe['observations']) == len(observations) == 3
                and probe['objective'] == ('MIN_INPUT_PLUS_EXECUTION_FEE' if exact else 'MAX_OUTPUT_MINUS_EXECUTION_FEE')
                and probe['feeUnit'] == ('SELL_TOKEN_ATOMS' if exact else 'BUY_TOKEN_ATOMS'),
                'Missing comparable full-order paths')
    # Pricing interruptions and the allocation cap are independent.
    allocation = quality['allocationSearch']
    require(allocation['allocationLimitHit'] is single and allocation['refinementDeadlineHit'] is False
            and allocation['evaluations'] == allocation['singleRouteEvaluations'] == evaluations
            and allocation['unattemptedSingleRoutes'] == count - evaluations
            and (not single or allocation['maxEvaluations'] == limits['maxAllocationEvaluations'] == 1)
            and allocation['budgetExhausted'] is (interrupted or single)
            and allocation['exhaustiveWithinGrid'] is not (interrupted or single),
            f'{name}: retained route coverage or allocation budget misreported')
    require(quality['budgetReasons'] == reasons and quality['budgetExhausted'] is bool(reasons)
            and ranking['simulationBudgetExhausted'] is interrupted
            and ranking['unavailableReasons'] == ({'MAX_SIMULATION_PLANS': 1} if interrupted else {})
            and ranking['maxSimulationPlans'] == (2 if fee_seed else 16)
            and optimizer['interrupted_candidates'] == int(interrupted)
            and optimizer['evaluated_candidates'] == evaluations - int(interrupted)
            and optimizer.get('zero_fee_dominated_candidates', 0) == (0 if high else evaluations - 1),
            f'{name}: candidate truncation, zero-fee bounds or execution budget misreported: '
            f'expected {reasons}, got {quality["budgetReasons"]}, '
            f'unavailable {ranking["unavailableReasons"]}, interrupted {optimizer["interrupted_candidates"]}')
    require(ranking['costAdjustmentApplied'] is True
            and ranking['selectedPlanHash'] == quote['planHash'] and len(quote['routes']) == 1,
            'Invalid candidate cost scope')
    expected = set() if single and high else {tuple(best['path'])}
    if high:
        expected.add(tuple(direct['path']))
    seen = set()
    scored = []
    for plan_hash, execution in ranking['candidateExecutions'].items():
        data = execution['transaction']['data']
        words = [data[i:i + 64] for i in range(10, len(data), 64)]
        path = tuple('0x' + word[-40:] for word in words[6:])
        require(data[:10] == ('0x8803dbee' if exact else '0x38ed1739')
                and int(words[5], 16) == len(path) and path in expected and path not in seen,
                'Unexpected Router02 calldata path')
        seen.add(path)
        row = direct if list(path) == direct['path'] else best
        outcome = execution['outcome']
        require(execution['verification']['success'] is True
                and execution['transaction']['to'] == row['executor']['target']
                and outcome['matches_plan'] is True and outcome['execution']['status'] == 'SUCCESS'
                and outcome['actual_input_consumed'] == row['expected']['actual_input']
                and outcome['actual_buy_amount'] == row['expected']['actual_output'],
                'Candidate disagrees with independent original Router settlement')
        fee = check_fee(execution, book, request, 'sell' if exact else 'buy', 'priced')
        if not fee_seed:
            require(observations.get(plan_hash) == str(fee), 'Pre-probed fee disagrees with priced execution')
        base = row['amount_in' if exact else 'amount_out']
        score = int(base) + (fee if exact else -fee)
        scored.append((score, plan_hash, path))
        if plan_hash == quote['planHash']:
            check_adjusted_quote(quote, request, base, fee, fixture['execution_environment']['timestamp'], True)
        records.append(dict(id=name+'-'+plan_hash, plan_hash=plan_hash, fixture=fixture,
                            execution=execution, sell_token=request['sellToken'],
                            buy_token=request['buyToken'], recipient=request['recipient']))
    require(seen == expected and optimizer['priced_candidates'] == len(seen)
            and ranking['simulationAttempts'] == (len(seen) if fee_seed else len(observations)),
            'Unexpected billed plans or missing Router02 executions')
    # Prove every low-valuation skip against the independent mined amounts.
    if not high:
        for row in paths[:count]:
            if tuple(row['path']) not in seen:
                require(scored[0][0] < int(row['amount_in']) if exact else scored[0][0] > int(row['amount_out']),
                        'Execution omitted without strict zero-fee dominance')
    score, winner, path = (min if exact else max)(scored)
    require((len(scored) == 1 or scored[0][0] != scored[1][0]) and winner == quote['planHash']
            and list(path) == (direct if high else best)['path']
            and ranking['selectedExecution'] == ranking['candidateExecutions'][winner]
            and ranking['optimizer']['signed_objective_token_units'] == str(score),
            'Measured fee ranking did not switch to the expected path')
    return dict(case=name, dropped=search['candidateLimitDropped'], hops=len(path)-1, budget_reasons=reasons,
                dominated=optimizer.get('zero_fee_dominated_candidates', 0), retained=count,
                objective=str(score), executions=len(scored))


def run(binary, corpus_path, output, paths, exact, high, records, fee_seed, single=False):
    source = paths[0]
    name = source['kind'] + ('-high' if high else '-low') + ('-fee-seed' if fee_seed else '')
    if single:
        name += '-one-evaluation'
    directory = output / name
    config, book, policy = prepare(directory/'oracle', source=dict(
        state_anchor=source['fixture']['state_anchor'], token_in=source['path'][0], token_out=source['path'][-1]))
    # Match the mined reference gas price (legacy 2 gwei). The high
    # valuation flips the fee ranking while leaving net output positive.
    ratio = 30_000 if high else 1
    for i, p in enumerate(policy['policies']):
        book['prices'][i] = sign(p, book['prices'][i]['observation']['anchor'], ratio, 1)
    Path(policy['observations_file']).write_text(json.dumps(book)+'\n')
    info_path = directory/'info.json'
    env = {key: value for key, value in os.environ.items() if not key.startswith('XONE_')}
    env.update(XONE_NATIVE_VALUATION_CONFIG=str(config), XONE_CANDIDATE_COST_MAX_PLANS='2' if fee_seed else '16',
               XONE_CANDIDATE_COST_CORPUS=str(corpus_path), XONE_EVM_PATH_CASE=source['id'],
               XONE_EVM_LEGACY_FEE='1', XONE_DIRECT_LIMIT='fee-seed' if fee_seed else '1')
    if single:
        env['XONE_ALLOCATION_EVALUATIONS'] = '1'
    with (directory/'process.log').open('wb') as log:
        process = subprocess.Popen([str(binary), str(info_path)], cwd=ROOT, env=env, stdout=log,
                                   stderr=subprocess.STDOUT, start_new_session=True)
        try:
            deadline = time.monotonic() + 30
            while not info_path.exists():
                require(process.poll() is None and time.monotonic() < deadline, 'Harness startup failed: '+name)
                time.sleep(.05)
            info = json.loads(info_path.read_bytes())
            request = info['exactOutRequest' if exact else 'request']
            endpoint = '/v1/quote-exact-out' if exact else '/v1/quote'
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            def fetch():
                req = urllib.request.Request(info['api']+endpoint, data=json.dumps(request).encode(),
                    headers={'Authorization': 'Bearer '+info['token'], 'Content-Type': 'application/json'})
                with opener.open(req, timeout=20) as response:
                    return json.load(response)
            quote = fetch()
            (directory/'quote.json').write_text(json.dumps(quote)+'\n')
            fixture = json.loads(info_path.with_suffix('.state.json').read_bytes())['fixture']
            row = audit(quote, request, paths, book, exact, high, fixture, records, name, fee_seed, single)
            requested_ms = time.time_ns() // 1_000_000
            repeated = fetch()
            if fee_seed and high:
                # Interrupted pricing must be recomputed, even for an identical request.
                (directory/'repriced.json').write_text(json.dumps(repeated)+'\n')
                require(repeated['quoteId'] != quote['quoteId']
                        and repeated['validity']['expiresAtMs'] > quote['validity']['expiresAtMs']
                        and all(repeated[key] == quote[key] for key in (
                            'requestHash', 'quoteViewId', 'searchPolicyHash', 'routes',
                            'consumedIn', 'grossBuyAmount', 'feeAdjustedAmount')),
                        'Interrupted pricing was reused or changed the allocation')
                # Replay only first-response executions against the original contracts.
                require(audit(repeated, request, paths, book, exact, high, fixture, [], name, fee_seed, single) == row,
                        'Repricing changed the candidate budget or objective')
            else:
                check_cached_quote(quote, repeated, requested_ms)
            return row
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()


def main(binary, corpus_path, output):
    binary, corpus_path, output = (Path(p).resolve() for p in (binary, corpus_path, output))
    output.mkdir(parents=True, exist_ok=False)
    corpus = json.loads(corpus_path.read_bytes())
    records, rows = [], []
    for exact in (False, True):
        paths = mined_paths(corpus, exact)
        for high in (False, True):
            rows.append(run(binary, corpus_path, output, paths, exact, high, records, False))
            rows.append(run(binary, corpus_path, output, paths, exact, high, records, False, single=True))
            rows.append(run(binary, corpus_path, output, paths, exact, high, records, True))
    replay = output/'replay-input.json'
    replay.write_text(json.dumps(dict(records=records))+'\n')
    with (output/'original-replay.log').open('wb') as log:
        subprocess.run(['node', 'integration/tools/ci/candidate-cost-original-replay.cjs',
                        str(replay), str(output/'original-replay.json')], cwd=ROOT,
                       stdout=log, stderr=subprocess.STDOUT, timeout=300, check=True)
    result = json.loads((output/'original-replay.json').read_bytes())
    require(result['passed'] and result['input_sha256'] == sha(replay)
            and [r['id'] for r in result['records']] == [r['id'] for r in records], 'Incomplete original replay')
    report = dict(passed=True, cases=rows, independent_replays=len(records), harness_sha256=sha(binary),
                  corpus_sha256=sha(corpus_path), production_ready=False)
    (output/'report.json').write_text(json.dumps(report, indent=2)+'\n')
    print(json.dumps(report))


if __name__ == '__main__':
    main(*sys.argv[1:])
