#!/usr/bin/env python3
"""Two candidate slots, three mined Router02 paths, two signed valuation levels."""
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
    return direct, best


def audit(quote, request, paths, book, exact, high, fixture, records, name):
    direct, best = paths
    quality = quote['quality']
    search = quality['candidateSearch']
    retained = {tuple([request['sellToken']] + [edge['to'] for edge in edges])
                for edges in quality['retainedAllocationPaths']}
    require(search['maxCandidates'] == search['retainedPaths'] == 2
            and search['candidateLimitDropped'] == 1 and search['budgetExhausted'] is True
            and quality['budgetExhausted'] is True and 'CANDIDATE_LIMIT' in quality['budgetReasons']
            and quality['retainedAllocationScope']['maxSplits'] == 1
            and retained == {tuple(row['path']) for row in paths},
            'Truncation did not preserve the direct path and best whole-order fallback')
    ranking = quality['costRanking']
    require(ranking['costAdjustmentApplied'] is True and ranking['simulationBudgetExhausted'] is False
            and ranking['selectedPlanHash'] == quote['planHash'] and len(quote['routes']) == 1,
            'Invalid candidate cost scope')
    seen = set()
    scored = []
    for plan_hash, execution in ranking['candidateExecutions'].items():
        data = execution['transaction']['data']
        words = [data[i:i + 64] for i in range(10, len(data), 64)]
        path = tuple('0x' + word[-40:] for word in words[6:])
        require(data[:10] == ('0x8803dbee' if exact else '0x38ed1739')
                and int(words[5], 16) == len(path) and path in retained and path not in seen,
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
        base = row['amount_in' if exact else 'amount_out']
        score = int(base) + (fee if exact else -fee)
        scored.append((score, plan_hash, path))
        if plan_hash == quote['planHash']:
            check_adjusted_quote(quote, request, base, fee, fixture['execution_environment']['timestamp'], True)
        records.append(dict(id=name+'-'+plan_hash, plan_hash=plan_hash, fixture=fixture,
                            execution=execution, sell_token=request['sellToken'],
                            buy_token=request['buyToken'], recipient=request['recipient']))
    # A cheap two-hop execution can dominate even a fee-free direct fill.
    if seen != retained:
        require(not high and seen == {tuple(best['path'])} and
                (scored[0][0] < int(direct['amount_in']) if exact else scored[0][0] > int(direct['amount_out'])),
                'Direct execution omitted without strict zero-fee dominance')
    score, winner, path = (min if exact else max)(scored)
    require((len(scored) == 1 or scored[0][0] != scored[1][0]) and winner == quote['planHash']
            and list(path) == (direct if high else best)['path']
            and ranking['selectedExecution'] == ranking['candidateExecutions'][winner]
            and ranking['optimizer']['signed_objective_token_units'] == str(score),
            'Measured fee ranking did not switch to the expected path')
    return dict(case=name, dropped=search['candidateLimitDropped'], hops=len(path)-1,
                objective=str(score), executions=len(scored))


def run(binary, corpus_path, output, paths, exact, high, records):
    source = paths[0]
    name = source['kind'] + ('-high' if high else '-low')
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
    env.update(XONE_NATIVE_VALUATION_CONFIG=str(config), XONE_CANDIDATE_COST_MAX_PLANS='16',
               XONE_CANDIDATE_COST_CORPUS=str(corpus_path), XONE_EVM_PATH_CASE=source['id'],
               XONE_EVM_LEGACY_FEE='1', XONE_DIRECT_LIMIT='1')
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
            row = audit(quote, request, paths, book, exact, high, fixture, records, name)
            requested_ms = time.time_ns() // 1_000_000
            check_cached_quote(quote, fetch(), requested_ms)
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
            rows.append(run(binary, corpus_path, output, paths, exact, high, records))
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
