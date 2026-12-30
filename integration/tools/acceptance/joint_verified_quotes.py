#!/usr/bin/env python3
"""Exercise one local Router with independent Geth and Solana SBF quote engines."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from threading import Barrier
import time
from urllib.parse import urlsplit

from grid_parity import digest, parse_json, read, require


ROOT = Path(__file__).resolve().parents[3]
PROVIDER = 'solana_route_economics::joint_verified_bank_provider'
ENGINES = ('evm', 'solana')
KINDS = ('EXACT_IN', 'EXACT_OUT')
EVM_MAX_PLANS = 16
RPC_FIELDS = ('calls', 'success', 'missing', 'failed', 'cancelled', 'elapsed_us',
              'accounts', 'storage_slots', 'found_accounts')


def save(path, obj):
    path.write_text(json.dumps(obj, sort_keys=True, allow_nan=False) + '\n')


def check_worker_file(harness, pin):
    worker = harness.with_name('xone-evm-worker')
    require(not worker.is_symlink() and worker.is_file() and os.access(worker, os.X_OK)
            and digest(worker.read_bytes()) == pin, 'JOINT_WORKER_FILE')


def check_worker_quote(quote, pin):
    quality = quote['quality']
    ranking = quality['costRanking']
    selected = ranking['selectedExecution']
    candidates = ranking['candidateExecutions']
    require(quote['planHash'] == ranking['selectedPlanHash'] and candidates.get(quote['planHash']) == selected,
            'JOINT_WORKER_SELECTION')
    records = [selected, quote['costs']['sourceEvidence'], quality['orderedExecution']['costs']['sourceEvidence'],
               ranking['sharedDagComparison']['shared']['execution'], *candidates.values()]
    require(all(record.get('workerHash') == pin for record in records), 'JOINT_WORKER_EVIDENCE')


def dag_calldata(quote, pools):
    """Encode the winning five-step DAG, including the quote-specific deadline."""
    exact_out = quote['kind'] == 'EXACT_OUT'
    e = quote['executionBinding']
    maximum = e['maxSellAmount'] if exact_out else quote['consumedIn']
    steps = quote['routes']
    require(len(steps) == 5 and e['expiresAtMs'] == quote['validity']['expiresAtMs'], 'JOINT_DAG_WINDOW')
    words = [int(exact_out), e['recipient'], e['sellToken'], e['buyToken'], maximum,
             e['minBuyAmount'], e['expiresAtMs'] // 1000, 256, len(steps)]
    pool_ids, intermediates = [], set()
    for step in steps:
        edge, = step['edges']
        pool = pools[edge['pool_id']]
        sell, buy = (pool['token0'], pool['token1']) if edge['zero_for_one'] else (pool['token1'], pool['token0'])
        require(edge['to'] == buy, 'JOINT_DAG_EDGE')
        pool_ids.append([edge['pool_id']])
        if buy != e['buyToken']:
            intermediates.add(buy)
        words.extend([sell, buy, step['amountIn'], step['amountOut'] if exact_out or buy != e['buyToken'] else 0])

    def word(value):
        return (int(value, 16) if str(value).startswith('0x') else int(value)).to_bytes(32, 'big')

    return bytes.fromhex('6dce4fca') + b''.join(map(word, words)), pool_ids, sorted(intermediates)


def dag_fee(costs, shared, binding_hash, run, exact_out):
    require(costs['sourceEvidence']['bindingHash'] == costs['bindingHash']
            == shared['bindingHash'] == binding_hash, 'JOINT_DAG_BINDING')
    context = run['transaction_context']
    gas = int(costs['gasUnits'])
    price = min(int(context['gas_price']), int(run['execution_environment']['base_fee'])
                + int(context['max_priority_fee_per_gas']))
    native = gas * price
    # The controlled price book values one native atom at 1/3 sell or 3/2 buy atoms.
    fee = (native + 2) // 3 if exact_out else (native * 3 + 1) // 2
    require(0 < gas <= context['gas_limit'] and costs['gasPriceNativePerUnit'] == str(price)
            and costs['gasNative'] == costs['payerNetNativeDebit'] == str(native)
            and shared['feeAtoms'] == str(fee), 'JOINT_DAG_FEE')
    return fee


def check_concurrency(info, expected):
    actual = info.get('evmConcurrency')
    require(type(actual) is int and actual in (1, 2) and actual == expected, 'JOINT_EVM_CONCURRENCY')
    return actual


def check_dag_pair(quote):
    """Audit the controlled equal-gross DAG pair, including the losing candidate."""
    from ordered_split_http import digest as commitment, shared_candidate_version

    quality = quote['quality']
    ranking = quality['costRanking']
    ordinary, shared, limit = (ranking.get(k) for k in
                               ('simulationAttempts', 'sharedSimulationAttempts', 'maxSimulationPlans'))
    require(all(type(n) is int for n in (ordinary, shared, limit))
            and limit == EVM_MAX_PLANS and ordinary > 0 and shared == 2 and ordinary + shared <= limit,
            'JOINT_EVM_BUDGET')
    primary = ranking['sharedDagComparison']
    rows = [primary, ranking['sharedPrefixComparison'], ranking['sharedSuffixComparison'],
            *ranking['sharedAlternativeComparisons']]
    compared = [row for row in rows if row.get('status') == 'COMPARED']
    require(len(compared) == shared and compared[0] is primary and compared[1].get('flow') == 'sharedDag'
            and all(type(row.get('attempts')) is int and row['attempts'] == int(row.get('status') == 'COMPARED')
                    for row in rows), 'JOINT_DAG_ATTEMPTS')
    exact_out = quote['kind'] == 'EXACT_OUT'
    gross = int(quote['consumedIn' if exact_out else 'grossBuyAmount'])
    entries = [quality['sharedDag'], *(entry for entry in quality['sharedExecutionCandidates']
                                      if entry['flow'] == 'sharedDag')]
    require(len(entries) == 2, 'JOINT_DAG_ENTRIES')
    domain = 'xone-shared-v2-' + shared_candidate_version('dag', quote)
    candidates = []
    for row, entry in zip(compared, entries):
        key, dag = row['candidateHash'], row['shared']
        candidate = entry['candidate']
        require(entry['executionSupported'] is True and row['sharedBasisPlanHash'] == entry['basisPlanHash']
                and key == entry['candidateHash'] == commitment([domain, entry['basisPlanHash'], candidate])
                and dag['input'] == candidate['sellAmount'] == quote['consumedIn']
                and dag['output'] == candidate['buyAmount'] == quote['grossBuyAmount']
                and re.fullmatch('[0-9a-f]{64}', dag.get('bindingHash', '')), 'JOINT_DAG_PAIR')
        fee = int(dag['feeAtoms'])
        objective = gross + fee if exact_out else gross - fee
        require(fee > 0 and dag['feeAtoms'] == str(fee) and dag['objectiveAtoms'] == str(objective),
                'JOINT_DAG_PAIR_OBJECTIVE')
        candidates.append(dict(candidate_hash=key, binding_hash=dag['bindingHash'], fee_atoms=str(fee),
                               objective_atoms=str(objective),
                               applied=row.get('appliedToQuote') is True))
    require(all(candidates[0][k] != candidates[1][k] for k in ('candidate_hash', 'binding_hash', 'fee_atoms')),
            'JOINT_DAG_DUPLICATE')
    winner = [c for c in candidates if c['applied']]
    best = (min if exact_out else max)(int(c['objective_atoms']) for c in candidates)
    require(len(winner) == 1 and winner[0]['objective_atoms'] == str(best), 'JOINT_DAG_SUBOPTIMAL')
    return dict(ordinary_attempts=ordinary, shared_attempts=shared, max_simulation_plans=limit,
                total_attempts=ordinary + shared, candidates=candidates)


def exact_out_grid(quote, request, binding):
    """Replay both singles and both orders of the fixed equal split against Geth reserves."""
    from joint_quote_window import digest as commitment, scope_binding
    from v2_small_quote_oracle import apply_path, pinned_state

    quality = quote['quality']
    paths = quality['retainedAllocationPaths']
    scope = scope_binding(quote)
    retained = scope['retainedAllocationScope']
    if retained.get('deferredPathCount', 0):
        # This helper is an independent four-plan oracle. Deferred paths are
        # executable only after ordered state mutation and must stay out of it.
        return None
    target = int(request['buyAmount'])
    require(quote['snapshotRef']['block'] == binding['block'] and target % 2 == 0
            and len(paths) == retained['gridParts'] == retained['maxSplits'] == 2
            and retained['gridPlanCountExact'] is True and retained['gridPlanCountLowerBound'] == 4,
            'JOINT_ORDERED_SCOPE')
    sample = dict(scopeBinding=scope, scopeSha256=commitment(scope), requestSha256=commitment(request),
                  snapshotRef=quote['snapshotRef'], retainedAllocationPaths=paths)
    state, fees = pinned_state(request, sample, dict(reference=quote['snapshotRef'], pools=binding['pools']),
                               max_paths=2)
    grid = {}
    for order in ((0,), (1,), (0, 1), (1, 0)):
        current, amounts = state, []
        for index in order:
            leg = apply_path(paths[index], target // len(order), current, fees, True)
            require(leg is not None, 'JOINT_ORDERED_LEG')
            amount, current = leg
            amounts.append(amount)
        total = sum(amounts)
        require(total <= int(request['maxSellAmount']) and total not in grid, 'JOINT_ORDERED_GRID')
        grid[total] = (order, amounts)
    return grid


def check_ordered_pruning(quote, grid, fast):
    quality = quote['quality']
    allocation, ranking = quality['allocationSearch'], quality['costRanking']
    optimizer, executions = ranking['optimizer'], ranking['candidateExecutions']
    attempts = ranking['simulationAttempts']
    dominated = optimizer.get('zero_fee_dominated_candidates', 0)
    policy = quote['searchPolicyLimits'].get('splitEvaluationPolicy')
    # Expected ordinary simulations only for this controlled four-plan grid.
    fast_attempts = {'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38': 3,
                     'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39': 2}
    require(isinstance(policy, str) and policy in fast_attempts, 'JOINT_ORDERED_POLICY')
    require(allocation['exhaustiveWithinGrid'] is True and allocation['gridPlanCountExact'] is True
            and allocation['singleRouteEvaluations'] == allocation['gridRefinementEvaluations'] == 2
            and allocation['gridPlanCountLowerBound'] == allocation['evaluations']
            == optimizer['evaluated_candidates'] == attempts + dominated == 4
            and type(dominated) is int and attempts == optimizer['priced_candidates'] == len(executions)
            and attempts == (fast_attempts[policy] if fast else 4)
            and optimizer['unavailable_candidates'] == optimizer['interrupted_candidates']
            == optimizer['execution_rejected_candidates'] == 0
            and ranking['simulationBudgetExhausted'] is False and not ranking['unavailableReasons'],
            'JOINT_ORDERED_ACCOUNTING')
    ordered = quality['orderedExecution']
    winner = min(grid)
    order, amounts = grid[winner]
    paths = quality['retainedAllocationPaths']
    routes = ordered['routes']
    require(ordered['planHash'] == ranking['selectedPlanHash'] == quote['planHash']
            and ordered['consumedIn'] == ordered['requiredSellAmount'] == str(winner)
            and len(routes) == len(order) == 2
            and all(route['edges'] == paths[i] and route['amount_in'] == str(amount)
                    and int(route['amount_out']) * 2 == int(quote['buyAmount'])
                    for route, i, amount in zip(routes, order, amounts)), 'JOINT_ORDERED_WINNER')
    seen = set()
    for plan, row in executions.items():
        actual = row['outcome']
        amount = int(actual['actual_input_consumed'])
        require(amount in grid and amount not in seen and actual['actual_buy_amount'] == quote['buyAmount']
                and ('splitExecutor' in row) == (len(grid[amount][0]) == 2)
                and (amount == winner) == (plan == ordered['planHash']), 'JOINT_ORDERED_EXECUTIONS')
        seen.add(amount)
    single = min(k for k in grid if len(grid[k][0]) == 1)
    expected = {single, winner} if fast else set(grid)
    if fast and attempts == 3:
        expected.update(k for k in grid if len(grid[k][0]) == 2)
    require(seen == expected, 'JOINT_ORDERED_EXECUTIONS')
    # In this fixture the winner beats even a zero-fee execution of every other grid plan.
    fee = (int(ordered['costs']['payerNetNativeDebit']) + 2) // 3
    objective = winner + fee
    require(0 < fee and objective < min(set(grid) - {winner})
            and optimizer['selected_cost_token_units'] == str(fee)
            and optimizer['signed_objective_token_units'] == str(objective)
            and executions[ordered['planHash']]['costs']['transactionEconomics']['sellTokenFee'] == str(fee),
            'JOINT_ORDERED_BOUND')
    return dict(split_policy=policy, ordered_input=str(winner), objective=str(objective), zero_fee_dominated=dominated,
                grid=[dict(path_indices=list(order), required_input=str(k), priced=k in seen)
                      for k, (order, _) in grid.items()])


def check_selected_dag(quote, request, report):
    from ordered_split_http import check_adjusted_quote, digest as commitment, shared_candidate_version

    quality, costs = quote['quality'], quote['costs']
    ranking = quality['costRanking']
    source = costs['sourceEvidence']
    # selectedExecution belongs to the ordered baseline. An alternative DAG
    # may win and expose only its commitment rather than its transaction.
    comparisons = [ranking['sharedDagComparison'], *ranking['sharedAlternativeComparisons']]
    applied = [row for row in comparisons if row.get('appliedToQuote')]
    require(len(applied) == 1 and applied[0]['preferred'] == 'SHARED_DAG', 'JOINT_DAG_WINNER')
    shared = applied[0]['shared']
    candidate = dict(sellAmount=quote['consumedIn'], buyAmount=quote['grossBuyAmount'], steps=quote['routes'])
    candidate_hash = commitment(['xone-shared-v2-' + shared_candidate_version('dag', quote),
                                 source['sharedBasisPlanHash'], candidate])
    require(source['candidateHash'] == applied[0]['candidateHash'] == candidate_hash
            and shared['input'] == quote['consumedIn'] and shared['output'] == quote['grossBuyAmount'],
            'JOINT_DAG_CANDIDATE')
    binding = report['binding']
    pools = {p['pool_id']: p for p in binding['pools']}
    require(len(pools) == len(binding['pools']), 'JOINT_DAG_POOLS')
    data, ids, intermediate = dag_calldata(quote, pools)
    executor = binding['executor']
    tx = dict(chain_key=request['chainKey'], **{'from': request['caller']}, to=executor['target'],
              value='0', data='0x' + data.hex())
    pool_hash = commitment([pools[key] for key in sorted(pools)])
    bound = commitment(['xone-bound-shared-v2-dag/1', candidate_hash, executor, pool_hash, tx, ids, intermediate])
    run = report['executionBank']['runs'][0]
    exact_out = quote['kind'] == 'EXACT_OUT'
    fee = dag_fee(costs, shared, bound, run, exact_out)
    base = quote['consumedIn' if exact_out else 'grossBuyAmount']
    check_adjusted_quote(quote, request, base, fee, run['execution_environment']['timestamp'], True)
    require(shared['objectiveAtoms'] == quote['feeAdjustedAmount']['signedAmountAtoms'], 'JOINT_DAG_OBJECTIVE')
    return dict(candidate_hash=candidate_hash, binding_hash=bound, calldata_sha256=digest(data),
                calldata_bytes=len(data), zero_bytes=data.count(0), gas_units=costs['gasUnits'],
                gas_native=costs['gasNative'], fee_atoms=str(fee))


@contextmanager
def started(command, cwd, env, ready, log):
    with log.open('xb') as stream, subprocess.Popen(command, cwd=cwd, env=env,
                                                    stdout=stream, stderr=subprocess.STDOUT) as proc:
        try:
            deadline = time.monotonic() + 35
            while not ready.is_file():
                require(proc.poll() is None and time.monotonic() < deadline, 'JOINT_START_' + log.stem)
                time.sleep(.05)
            yield proc, read(ready)[0]
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()


def http(info, path, body=None):
    url = urlsplit(info['api'])
    require(url.scheme == 'http' and url.hostname == '127.0.0.1' and url.port, 'JOINT_ENDPOINT')
    conn = HTTPConnection(url.hostname, url.port, timeout=65)
    try:
        conn.request('GET' if body is None else 'POST', path, None if body is None else json.dumps(body),
                     {'Content-Type': 'application/json', 'Authorization': 'Bearer ' + info['token']})
        response = conn.getresponse()
        raw = response.read((16 << 20) + 1)
        require(len(raw) <= 16 << 20, 'JOINT_RESPONSE_SIZE')
        if response.status != 200:
            raise RuntimeError(f'JOINT_HTTP_{response.status}_{parse_json(raw).get("error")}')
        return raw.decode() if path == '/metrics' else parse_json(raw)
    finally:
        conn.close()


def check_window(timing):
    require(timing.keys() == set(ENGINES), 'JOINT_ENGINES')
    overlap = min(t['end_ns'] for t in timing.values()) - max(t['start_ns'] for t in timing.values())
    require(overlap > 0, 'JOINT_NO_HTTP_OVERLAP')
    return overlap


def observation(quote):
    quality = quote['quality']
    ranking = quality['costRanking']
    return dict(quote_id=quote['quoteId'], evidence_id=quote['verification'].get('evidenceId'),
                state_age_ms=quote['stateAgeMs'], consumed_in=quote['consumedIn'],
                gross_out=quote['grossBuyAmount'], simulation_attempts=ranking.get('simulationAttempts'),
                shared_attempts=ranking.get('sharedSimulationAttempts'), request_attempts=ranking.get('requestAttempts'),
                budget_exhausted=quality.get('budgetExhausted'), budget_reasons=quality.get('budgetReasons'))


def wave(info, kind, requests, mode, path):
    gate = Barrier(2, timeout=10)
    endpoint = '/v1/quote' if kind == 'EXACT_IN' else '/v1/quote-exact-out'

    def send(engine):
        body = dict(requests[engine], verification=mode)
        gate.wait()
        requested_ms = time.time_ns() // 1_000_000
        start = time.monotonic_ns()
        quote = http(info, endpoint, body)
        end = time.monotonic_ns()
        return quote, dict(start_ns=start, end_ns=end, elapsed_ns=end - start, requested_ms=requested_ms)

    with ThreadPoolExecutor(max_workers=2) as pool:
        jobs = {engine: pool.submit(send, engine) for engine in ENGINES}
        quotes, times = {}, {}
        for engine, job in jobs.items():
            quotes[engine], times[engine] = job.result()
    save(path, dict(quotes=quotes, timing=times))
    return quotes, dict(timing=times, overlap_ns=check_window(times), window_scope='CLIENT_HTTP',
                        observations={key: observation(q) for key, q in quotes.items()})


def check_response(request, quote, mode):
    kind = request['kind']
    require(kind in KINDS and quote['kind'] == kind and quote['chainKey'] == request['chainKey']
            == quote['snapshotRef']['block']['chain_key'], 'JOINT_BINDING')
    verification = quote['verification']
    if mode == 'VERIFIED':
        require(verification['level'] == mode and verification['success'] is True
                and verification['planHash'] == quote['planHash']
                and verification['evidenceId'], 'JOINT_VERIFICATION')
    else:
        require(verification['level'] == 'INDICATIVE' and verification['success'] is False, 'JOINT_FAST')
    amount_in, amount_out = quote['consumedIn'], quote['grossBuyAmount']
    require(all(isinstance(n, str) and re.fullmatch('[1-9][0-9]*', n) for n in (amount_in, amount_out)),
            'JOINT_AMOUNTS')
    if kind == 'EXACT_IN':
        require(amount_in == request['sellAmount'], 'JOINT_INPUT')
    else:
        require(amount_out == request['buyAmount'] and int(amount_in) <= int(request['maxSellAmount']),
                'JOINT_OUTPUT')


def metric_values(text, prefixes):
    counters = {}
    for line in text.splitlines():
        if not line.startswith(prefixes):
            continue
        label, raw = line.rsplit(' ', 1)
        require(label not in counters, 'JOINT_DUPLICATE_METRIC')
        counters[label] = raw
    return counters


def rpc_delta(text, requests, phase, previous):
    """Each direction uses a fresh Router. Only the active mode may advance."""
    mode = 'FAST' if phase == 'fast' else 'VERIFIED'
    counters = metric_values(text, ('xone_quote_rpc_', 'xone_quote_chain_rpc_'))
    active = ('VERIFIED', 'FAST') if phase == 'fast' else ('VERIFIED',)
    current = {}
    for verification in ('VERIFIED', 'FAST', 'INVALID'):
        totals = dict.fromkeys(RPC_FIELDS, 0)
        if verification in active:
            current[verification] = {}
            for request in requests.values():
                chain = request['chainKey']
                labels = f'chain="{chain}",verification="{verification}"'
                values = {}
                for field in RPC_FIELDS:
                    raw = counters.pop(f'xone_quote_chain_rpc_{field}_total{{{labels}}}', '')
                    require(re.fullmatch(r'[0-9]+', raw) and int(raw) < 2**64, 'JOINT_RPC_COUNTER')
                    values[field] = int(raw)
                    totals[field] += values[field]
                current[verification][chain] = values
        for field, total in totals.items():
            label = f'xone_quote_rpc_{field}_total{{verification="{verification}"}}'
            require(counters.pop(label, None) == str(total), 'JOINT_RPC_TOTAL')
    require(not counters, 'JOINT_RPC_UNEXPECTED')
    if phase == 'fast':
        require(current['VERIFIED'] == previous['VERIFIED'], 'JOINT_RPC_MODE')

    changes = {}
    for engine, request in requests.items():
        chain = request['chainKey']
        old = previous[mode][chain] if phase == 'repeat' else dict.fromkeys(RPC_FIELDS, 0)
        delta = {key: value - old[key] for key, value in current[mode][chain].items()}
        require(min(delta.values()) >= 0, 'JOINT_RPC_REGRESSION')
        require(delta['calls'] == delta['success'] + delta['missing'] + delta['failed'] + delta['cancelled']
                and delta['failed'] == delta['cancelled'] == 0, 'JOINT_RPC_RESULTS')
        require(delta['found_accounts'] <= delta['accounts']
                and (delta['calls'] or not any(delta.values()))
                and (engine == 'evm' or not delta['storage_slots']), 'JOINT_RPC_READS')
        if phase == 'cold':
            require(delta['success'] and delta['found_accounts']
                    and (engine != 'evm' or delta['storage_slots']), 'JOINT_RPC_COLD')
        changes[chain] = delta
    return current, dict(verification=mode, by_chain=changes)


def check_metrics(text, requests):
    counters = metric_values(text, 'xone_quote_chain_')
    for engine, request in requests.items():
        for mode, count in [('FAST', 1), ('VERIFIED', 2)]:
            key = f'chain="{request["chainKey"]}",verification="{mode}"'
            for name, suffix in [('mode_requests_total', ''), ('mode_results_total', ',result="success"'),
                                 ('mode_duration_seconds_count', ''),
                                 ('quality_responses_total', f',kind="{request["kind"]}"')]:
                require(counters.get(f'xone_quote_chain_{name}{{{key}{suffix}}}') == str(count),
                        'JOINT_METRIC_' + name)
            for measured in ENGINES:
                for verdict in ('success', 'rejected', 'unavailable', 'timeout', 'cancelled'):
                    name = f'xone_quote_chain_final_verifications_total{{{key},engine="{measured}",result="{verdict}"}}'
                    expected = 0
                    if measured == engine and mode == 'VERIFIED' and verdict == 'success':
                        expected = 2 if engine == 'solana' else 1
                    require(counters.get(name) == str(expected), 'JOINT_FINAL_ENGINE')


def check_sbf_pair(cold, repeat, reference):
    from ordered_split_http import digest as commitment

    for quote in (cold, repeat):
        ranking = quote['quality']['costRanking']
        selected = ranking['selectedExecution']
        require(ranking['quoteCachePolicy'] == 'RESIMULATE_MESSAGE_AT_CURRENT_BANK'
                and ranking['simulationAttempts'] > 0, 'JOINT_SBF_POLICY')
        require(quote['snapshotRef'] == reference == selected['snapshotRef']
                and quote['verification']['executionContextBlockHash'] == reference['block']['hash']
                and selected['planHash'] == quote['planHash'] == ranking['selectedPlanHash']
                and quote['verification']['evidenceId'] == commitment(selected)
                and selected['actualInput'] == quote['consumedIn']
                and selected['actualOutput'] == quote['grossBuyAmount'], 'JOINT_SBF')
    require(all(cold[k] == repeat[k] for k in ('requestHash', 'quoteViewId', 'consumedIn', 'grossBuyAmount',
                                               'feeAdjustedAmount', 'routes', 'routeSettlements')),
            'JOINT_SBF_ECONOMICS')
    require(cold['validity']['expiresAtMs'] < repeat['validity']['expiresAtMs']
            and cold['quoteId'] != repeat['quoteId'] and cold['planHash'] != repeat['planHash']
            and cold['verification']['evidenceId'] != repeat['verification']['evidenceId'], 'JOINT_SBF_REUSE')


def exercise(info, source, report, state_root, kind, out, worker_sha256):
    from ordered_split_http import (audit_execution_binding, audit_shared_window, audit_verified_identity,
                                    check_cached_quote, digest as commitment)

    evm = info['request' if kind == 'EXACT_IN' else 'exactOutRequest']
    requests = dict(evm=dict(evm, verification='VERIFIED'), solana=info['solanaRequest'])
    require(requests['solana'] == source['request'] and all(r['kind'] == kind for r in requests.values()),
            'JOINT_INPUT_REQUEST')
    save(out / 'requests.json', requests)
    previous = {}
    waves = []
    for phase in ('cold', 'repeat', 'fast'):
        mode = 'FAST' if phase == 'fast' else 'VERIFIED'
        quotes, observed = wave(info, kind, requests, mode, out / f'{phase}.json')
        metrics = http(info, '/metrics')
        (out / ('metrics.txt' if phase == 'fast' else f'metrics-{phase}.txt')).write_text(metrics)
        previous, observed['rpc_delta'] = rpc_delta(metrics, requests, phase, previous)
        waves.append((quotes, observed))
    (cold, first), (repeat, second), (fast, last) = waves
    for engine, request in requests.items():
        for quotes, mode in [(cold, 'VERIFIED'), (repeat, 'VERIFIED'), (fast, 'FAST')]:
            check_response(request, quotes[engine], mode)
        require(cold[engine]['snapshotRef'] == fast[engine]['snapshotRef']
                and cold[engine]['quoteId'] != fast[engine]['quoteId']
                and cold[engine]['requestHash'] != fast[engine]['requestHash'], 'JOINT_MODE_ISOLATION')
    verified = cold['evm']
    check_cached_quote(verified, repeat['evm'], second['timing']['evm']['requested_ms'])
    check_sbf_pair(cold['solana'], repeat['solana'], source['snapshot']['reference'])
    audit_shared_window(requests['evm'], verified)
    audit_shared_window(evm, fast['evm'])
    audit_execution_binding(evm, fast['evm'], report['binding']['pools'])
    for quotes, observed in waves:
        observed['evm_dag_pair'] = check_dag_pair(quotes['evm'])
        observed['evm_selected_dag'] = check_selected_dag(quotes['evm'], evm, report)
        if kind == 'EXACT_OUT':
            grid = exact_out_grid(quotes['evm'], evm, report['binding'])
            if grid is not None:
                observed['evm_ordered_grid'] = check_ordered_pruning(quotes['evm'], grid, quotes is fast)
    proof = http(info, f"/internal/quotes/{verified['quoteId']}/evidence")['quote_verification_evidence']
    save(out / 'evm-proof.json', proof)
    if worker_sha256 is not None:
        require(proof.get('workerHash') == worker_sha256, 'JOINT_WORKER_PROOF')
        for wave_quotes in (cold, repeat, fast):
            check_worker_quote(wave_quotes['evm'], worker_sha256)
    unified = requests['evm'].copy()
    unified['mode'] = unified.pop('kind')
    audit_verified_identity(unified, verified, proof, report)
    node = proof['nodeSimulation']
    require(node['sourceStateRoot'] == state_root and verified['verification']['evidenceId'] == commitment(proof)
            and node['bindingHash'] == first['evm_selected_dag']['binding_hash']
            and str(node['gasUsed']) == first['evm_selected_dag']['gas_units']
            and node['settlement']['actualInputConsumed'] == verified['consumedIn']
            and node['settlement']['actualBuyAmount'] == verified['grossBuyAmount'], 'JOINT_GETH')
    check_metrics(metrics, requests)
    second['reuse_basis'] = dict(evm='IDENTICAL_VERIFIED_QUOTE_AND_EVIDENCE_EXCEPT_STATE_AGE',
                                 solana='RESIMULATE_MESSAGE_AT_CURRENT_BANK')
    second['reused'] = dict(evm=True, solana=False)
    return dict(kind=kind, cold=first, repeat=second, fast=last, verified_requests=4, fast_requests=2), cold['solana']


def run_kind(args, kind, out):
    from ordered_split_http import prepare, shared_geth_bank

    out.mkdir()
    report = read(args.bank)[0]
    require('orderedExecutor' in report['binding'], 'JOINT_ORDERED_EXECUTOR')
    with tempfile.TemporaryDirectory(prefix='xone-joint-') as temp:
        root = Path(temp)
        provider = root / 'provider'
        provider.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith('XONE_')}
        env.update(XONE_JOINT_SOLANA_DIR=str(provider), XONE_JOINT_KIND=kind)
        command = [args.provider, '--ignored', '--exact', PROVIDER]
        log = out / 'provider.log'
        with started(command, ROOT / 'dex-router/crates/quote-api', env, provider / 'ready.json', log) as (proc, source):
            save(out / 'solana-snapshot.json', source['snapshot'])
            with shared_geth_bank(args.node, report, out / 'geth', True, True) as (bank, endpoint, state_root, _):
                tokens = report['binding']['cases'][0]['legs'][0]['tokens']
                prices, _, _ = prepare(out / 'prices', 'priced', source=dict(
                    state_anchor=report['executionBank']['state_anchor'], token_in=tokens[0], token_out=tokens[-1]))
                config = dict(env, XONE_SHARED_DAG_BANK=str(bank), XONE_SHARED_NODE_RPC=endpoint,
                              XONE_SHARED_RPC_REFRESH='1', XONE_ALLOCATION_EVALUATIONS='4',
                              XONE_NATIVE_VALUATION_CONFIG=str(prices), XONE_CANDIDATE_COST_MAX_PLANS=str(EVM_MAX_PLANS),
                              XONE_JOINT_EVM_CONCURRENCY=str(args.evm_concurrency),
                              XONE_QUOTE_TTL_MS='60000')
                if args.worker_sha256 is not None:
                    config['XONE_JOINT_EVM_WORKER_SHA256'] = args.worker_sha256
                ready = root / 'info.json'
                with started([args.harness, ready], ROOT, config, ready, out / 'router.log') as (router, info):
                    concurrency = check_concurrency(info, args.evm_concurrency)
                    result, quote = exercise(info, source, report, state_root, kind, out, args.worker_sha256)
                    require(router.poll() is None and proc.poll() is None, 'JOINT_EARLY_EXIT')
                    result.update(router_pid=router.pid, provider_pid=proc.pid, evm_concurrency=concurrency)
                    save(provider / 'quote.json', quote)
                    (provider / 'release').touch()
                    require(proc.wait(timeout=20) == 0, 'JOINT_PROVIDER_FAILED')
        require(log.read_text().splitlines().count('test ' + PROVIDER + ' ... ok') == 1,
                'JOINT_PROVIDER_SKIPPED')
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ('harness', 'node', 'bank', 'provider', 'output'):
        parser.add_argument('--' + flag, type=lambda s: Path(s).resolve(), required=True)
    parser.add_argument('--worker-sha256', help='Expected SHA-256 of xone-evm-worker beside the harness')
    parser.add_argument('--evm-concurrency', type=int, choices=(1, 2), default=1)
    args = parser.parse_args()
    out = args.output
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    sources = {k: getattr(args, k) for k in ('harness', 'node', 'bank', 'provider')}
    hashes = {name: digest(path.read_bytes()) for name, path in sources.items()}
    if args.worker_sha256 is not None:
        check_worker_file(args.harness, args.worker_sha256)
        hashes['evm_worker'] = args.worker_sha256
    result = dict(scope='LOCAL_CONTROLLED_GETH_SBF_QUOTES', mainnet_verified=False, production_ready=False,
                  requested_evm_concurrency=args.evm_concurrency, passed=False, input_sha256=hashes, cases=[])
    save(out / 'report.json', result)
    for kind in KINDS:
        result['cases'].append(run_kind(args, kind, out / kind.lower()))
        save(out / 'report.json', result)
    require(all(digest(path.read_bytes()) == hashes[k] for k, path in sources.items()), 'JOINT_INPUT_CHANGED')
    if args.worker_sha256 is not None:
        check_worker_file(args.harness, args.worker_sha256)
    result['latency_ns'] = {}
    for phase in ('cold', 'repeat', 'fast'):
        times = sorted(t['elapsed_ns'] for c in result['cases'] for t in c[phase]['timing'].values())
        result['latency_ns'][phase] = dict(count=len(times), p95_ns=times[(95 * len(times) - 1) // 100])
    result.update(passed=True, artifacts={str(p.relative_to(out)): digest(p.read_bytes())
                                         for p in sorted(out.rglob('*')) if p.is_file() and p != out / 'report.json'})
    save(out / 'report.json', result)
    print(out / 'report.json')


if __name__ == '__main__':
    main()
