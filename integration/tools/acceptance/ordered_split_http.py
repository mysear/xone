"""Compare unified and legacy quotes over a mined shared-pool bank.

Set XONE_VERIFIED_BURST=1 with --shared-geth-refresh to exercise four
overlapping VERIFIED cache reads per amount mode.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import select
import socket
import subprocess
import sys
from threading import Barrier
import time
import urllib.request

from candidate_cost_http import check_adjusted_quote
from evm_dynamic_fee_http import ROOT, check_cached_quote, require
from joint_quote_window import COMPARISON_POLICIES, audit_shared_search, quote_quality, shared_candidate_version
from native_valuation_http import prepare
from native_valuation_vectors import digest


def audit_router_build(quote, built, selected):
    tx = built['transaction']
    escrow = built['approvalForMaximumInput']
    observed = built['costs']['callerApproval']
    # Shared prefix, suffix and DAG encode the maximum debit in different slots.
    slot = {'e433d66a': 2, '5dcfea7f': 1, '312028a8': 1, '6dce4fca': 4}.get(tx['data'][2:10])
    maximum = quote.get('maxSellAmount', quote.get('sellAmount'))
    if slot is not None:
        encoded = str(int(tx['data'][10 + 64 * slot:10 + 64 * (slot + 1)], 16))
        if selected:
            require(encoded == maximum, 'selected shared call has the wrong payment limit')
        maximum = encoded
    require(built['transactionCommitment'] == digest([tx, built['transactionContext']])
            and built['expiresAtMs'] == quote['validity']['expiresAtMs']
            and built['quoteKind'] == quote['kind']
            and escrow['token'] == quote['executionBinding']['sellToken']
            and escrow['owner'] == tx['from'] == quote['executionBinding']['caller']
            and escrow['spender'] == tx['to']
            and escrow['bindingHash'] == built['bindingHash']
            and escrow['observedAllowance'] == observed['observedAllowance']
            and escrow['requiredInput'] == maximum
            and escrow['status'] == ('SUFFICIENT' if int(escrow['observedAllowance']) >= int(maximum)
                                     else 'APPROVAL_REQUIRED'), 'incorrect router transaction or approval limit')
    if selected:
        require(built['executionScope'] == 'SELECTED_QUOTE'
                and built['executionBindingHash'] == quote['executionBindingHash']
                and built['costsHash'] == digest(quote['costs']), 'selected quote identity missing')
    else:
        require(built['executionScope'] == 'EXPLICIT_SHARED_CANDIDATE'
                and 'executionBindingHash' not in built and 'costsHash' not in built,
                'explicit candidate mislabeled as the selected quote')


def audit_execution_binding(request, quote, pools):
    """Use the actual winning routes, never the pre-selection ordered basis."""
    by_id = {p['pool_id']: p for p in pools}
    require(len(by_id) == len(pools), 'Ambiguous replay pool')
    steps = []
    for i, route in enumerate(quote['routes']):
        for j, edge in enumerate(route.get('path', route)['edges']):
            pool = by_id[edge['pool_id']]
            require(pool['chain_key'] == request['chainKey'] and pool['protocol'] == edge['protocol'],
                    'Execution step refers to a different chain or protocol')
            key = pool['protocol'] + '@' + pool['adapter_version']
            steps.append(dict(routeIndex=i, hopIndex=j, poolId=pool['pool_id'], protocol=pool['protocol'],
                              adapterVersion=pool['adapter_version'], protocolViewId=quote['protocolViewIds'][key]))
    require(steps, 'Empty execution')
    expected = {k: request[k] for k in ('chainKey', 'caller', 'recipient', 'sellToken', 'buyToken')}
    expected.update({k: quote[k] for k in ('planHash', 'quoteViewId', 'requestHash', 'consumedIn',
                                          'grossBuyAmount', 'minBuyAmount', 'refund')})
    expected.update(version='xone-execution-binding/1', mode=request.get('mode', request.get('kind')),
                    executionSelectionHash=quote.get('executionSelectionHash'),
                    expiresAtMs=quote['validity']['expiresAtMs'], maxSellAmount=quote.get('maxSellAmount'),
                    allowedProtocols=list(dict.fromkeys(s['protocol'] for s in steps)),
                    touchedPoolIds=list(dict.fromkeys(s['poolId'] for s in steps)), steps=steps,
                    routesHash=digest(quote['routes']), costsHash=digest(quote['costs']))
    commitment = digest(expected)
    require(quote['executionBinding'] == expected and quote['executionBindingHash'] == commitment
            and digest(quote['executionBinding']) == commitment,
            'Execution binding differs from final steps, costs, or request')
    return commitment


def audit_shared_suffix(quote, pools, exact_out=False):
    # The best merged suffix can be seeded by the other branch order. Replay
    # the one bound to the selected ordered plan, even when it is not first.
    quality = quote['quality']
    entries = [quality['sharedSuffix']] + [
        row for row in quality.get('sharedExecutionCandidates', []) if row['flow'] == 'sharedSuffix']
    version = shared_candidate_version('suffix', quote)
    for row in entries:
        require(row['scope'] == 'SNAPSHOT_SHARED_V2_SUFFIX_REPLAY'
                and row['candidateHash'] == digest([
                    f'xone-shared-v2-{version}', row['basisPlanHash'], row['candidate']
                ]), 'Invalid shared suffix commitment')
    evidence, = [row for row in entries if row['basisPlanHash'] == quote['planHash']]
    candidate = evidence['candidate']
    state = {pool['pool_id']: [int(pool['reserve0']), int(pool['reserve1'])]
             for pool in pools}

    def swap_path(edges, amount):
        for edge in edges:
            reserves = state[edge['pool_id']]
            direction = 0 if edge['zero_for_one'] else 1
            credit = 1 - direction
            output = amount * 997 * reserves[credit] // (reserves[direction] * 1000 + amount * 997)
            reserves[direction] += amount
            reserves[credit] -= output
            amount = output
        return amount

    def exact_out_path(edges, amount):
        amounts = [amount]
        for edge in reversed(edges):
            reserves = state[edge['pool_id']]
            direction = 0 if edge['zero_for_one'] else 1
            wanted = amounts[-1]
            amounts.append(reserves[direction] * wanted * 1000 //
                           ((reserves[1 - direction] - wanted) * 997) + 1)
        for edge, required, received in zip(edges, reversed(amounts[1:]), reversed(amounts[:-1]), strict=True):
            reserves = state[edge['pool_id']]
            direction = 0 if edge['zero_for_one'] else 1
            reserves[direction] += required
            reserves[1 - direction] -= received
        return amounts[-1]

    steps = candidate['steps']
    branches, suffix = steps[:-1], steps[-1]
    require(len(branches) == len(quote['routes']), 'Shared suffix branch count changed')
    intermediate = input_total = 0
    last_step = {}
    if exact_out:
        output = int(quote['buyAmount'])
        suffix_input = exact_out_path(suffix['edges'], output)
    for index, (branch, route) in enumerate(zip(branches, quote['routes'], strict=True)):
        edges = branch['edges']
        dependencies = sorted({last_step[edge['pool_id']] for edge in edges if edge['pool_id'] in last_step})
        require(branch['inputFromSteps'] == []
                and branch['poolStateFromSteps'] == dependencies
                and edges + suffix['edges'] == route.get('path', route)['edges'],
                'Shared prefix dependencies mismatch')
        for edge in edges:
            last_step[edge['pool_id']] = index
        if exact_out:
            result = int(branch['amountOut'])
            amount = exact_out_path(edges, result)
        else:
            amount = int(branch['amountIn'])
            result = swap_path(edges, amount)
        require(branch['amountIn'] == str(amount), 'Shared prefix input differs from replay')
        require(branch['amountOut'] == str(result), 'Shared prefix output differs from replay')
        input_total += amount
        intermediate += result
    if exact_out:
        require(intermediate == suffix_input and input_total <= int(quote['inputBudget']),
                'ExactOut funding or target mismatch')
        expected_input = str(input_total)
    else:
        output = swap_path(suffix['edges'], intermediate)
        expected_input = quote['sellAmount']
    require(suffix['inputFromSteps'] == list(range(len(branches)))
            and suffix['poolStateFromSteps'] == [] and suffix['amountIn'] == str(intermediate)
            and suffix['amountOut'] == candidate['buyAmount'] == str(output),
            'Merged suffix did not consume each prefix output once')
    require(candidate['sellAmount'] == expected_input == str(input_total),
            'Shared candidate input is not conserved')


def audit_ordered_budget(q, mode):
    quality = q['quality']
    ranking = quality['costRanking']
    optimizer, allocation = ranking['optimizer'], quality['allocationSearch']
    rows = ranking['candidateExecutions']
    reasons = ranking['unavailableReasons']
    cap = 1 if mode == 'budget' else 16
    attempts = ranking['simulationAttempts']
    interrupted = optimizer['interrupted_candidates']
    dominated = optimizer.get('zero_fee_dominated_candidates', 0)
    singles = sum('splitExecutor' not in row for row in rows.values())
    require(audit_shared_search(q) is not None and allocation['gridPlanCountExact']
            and allocation['gridPlanCountLowerBound'] == 4
            and ranking['maxSimulationPlans'] == q['searchPolicyLimits']['evmCandidateCostMaxPlans'] == cap
            and len(rows) <= attempts <= cap
            and optimizer['evaluated_candidates'] == optimizer['priced_candidates']
            + optimizer['unavailable_candidates'] + dominated
            and allocation['evaluations'] == optimizer['evaluated_candidates'] + interrupted
            and optimizer['execution_rejected_candidates'] == 0, 'ordered evaluation accounting')
    require(ranking['simulationBudgetExhausted'] is bool(interrupted)
            and ('PRICING_INTERRUPTED' in quality['budgetReasons']) is bool(interrupted)
            and ('SIMULATION_LIMIT' in quality['budgetReasons']) is bool(reasons.get('MAX_SIMULATION_PLANS'))
            and (not reasons.get('MAX_SIMULATION_PLANS') or attempts == cap)
            and attempts == len(rows) + reasons.get('SIMULATION_ATTEMPT_DEADLINE', 0)
            + reasons.get('SIMULATION_BUSY', 0) + reasons.get('SIMULATION_DEADLINE_EXHAUSTED', 0),
            'candidate budget disclosure')
    if mode == 'budget':
        require(singles == len(rows) == attempts == 1 and interrupted == 1
                and reasons == {'MAX_SIMULATION_PLANS': 1}
                and len(q['routes']) == 1 and q['planHash'] in rows
                and allocation['unattemptedSingleRoutes'] == 1
                and optimizer['best_single_route']['selected_improvement_token_units'] == '0',
                'single execution budget did not preserve the priced baseline')
        return
    require(allocation['singleRouteEvaluations'] == 2 and allocation['gridRefinementEvaluations'] == 2
            and 1 <= singles <= 2 and singles + dominated >= 2, 'incomplete direct route coverage')
    if mode == 'missing-executor':
        require(len(rows) == singles and reasons['EXECUTION_ADAPTER_UNSUPPORTED'] ==
                optimizer['unavailable_candidates'] == optimizer['evaluated_candidates'] - singles - dominated
                and optimizer['unavailable_candidates'] >= 2, 'missing split executor coverage')
    else:
        require(len(rows) - singles >= 2 and optimizer['evaluated_candidates'] == len(rows) + dominated,
                'incomplete priced or unpriced split coverage')


def audit_ordered_comparison(q, request, scores):
    ranking = q['quality']['costRanking']
    rows = ranking['candidateExecutions']
    out = q['kind'] == 'EXACT_OUT'
    best = min if out else max
    single = best((key for key, row in rows.items() if 'splitExecutor' not in row), key=scores.get)
    execution = rows[single]
    input_amount, output = (execution['outcome'][key] for key in ('actual_input_consumed', 'actual_buy_amount'))
    winner, baseline = scores[q['planHash']], scores[single]
    gain = baseline - winner if out else winner - baseline
    fee = baseline - int(input_amount) if out else int(output) - baseline
    row = q['quality']['orderedSingleRouteComparison']
    plan = row['singlePlan']
    route, = plan['allocation']['routes']
    pools = [edge['pool_id'] for edge in route.get('path', route)['edges']]
    require(plan['plan_hash'] == single == digest({k: v for k, v in plan.items() if k != 'plan_hash'})
            and plan['snapshot'] == q['snapshotRef'] and plan['economic_policy_hash'] == q['economicPolicyHash']
            and plan['context'] == dict(chain_key=request['chainKey'], caller=request['caller'],
                recipient=request['recipient'], sell_token=request['sellToken'], buy_token=request['buyToken'],
                slippage_bps=request['slippageBps'], deadline_ms=q['validity']['expiresAtMs'])
            and route['amount_in'] == input_amount and route['amount_out'] == output
            and pools == ranking['optimizer']['best_single_route']['pools']
            and gain > 0 and str(gain) == ranking['optimizer']['best_single_route']['selected_improvement_token_units'],
            'incorrect single plan or net improvement')
    expected = dict(scope='EVALUATED_ORDERED_EVM_SINGLE_ROUTES', mode=q['kind'], quoteViewId=q['quoteViewId'],
                    requestHash=q['requestHash'], selectedPlanHash=q['planHash'],
                    selectedExecutionHash=digest(rows[q['planHash']]), token=request['sellToken' if out else 'buyToken'],
                    priceBookHash=ranking['priceBookHash'], publicationRevision=ranking['publicationRevision'],
                    singlePlan=plan, singlePlanHash=single, singleBindingHash=execution['bindingHash'],
                    singleExecutionHash=digest(execution), pools=pools, input=input_amount, output=output,
                    feeAtoms=str(fee), objectiveAtoms=str(baseline), selectedObjectiveAtoms=str(winner),
                    improvementAtoms=str(gain))
    seal = digest(expected)
    require(row == dict(expected, comparisonHash=seal)
            and q['costs']['sourceEvidence']['orderedSingleRouteComparisonHash'] == seal,
            'ordered comparison does not bind executed candidates')


def scenario(binary, bank_path, report, directory, mode):
    binding = report['binding']
    tokens = binding['cases'][0]['legs'][0]['tokens']
    reset = mode.startswith('reset-approval')
    wrapping = mode.startswith('wrap')
    sequential = wrapping or reset or mode in ('approval', 'approval-expired')
    policy_mode = mode.removesuffix('-expired')
    replay_key = {'wrap-router-reset': 'wrapRouterResetReplay', 'wrap-router-approval': 'wrapRouterApprovalReplay', 'wrap': 'wrapReplay', 'wrap-approval': 'wrapApprovalReplay', 'wrap-reset': 'wrapResetApprovalReplay', 'reset-approval': 'resetApprovalReplay', 'approval': 'approvalReplay'}
    bank = report['executionBank'][replay_key[policy_mode]] if sequential else report['executionBank']
    source = dict(state_anchor=bank['state_anchor'],
                  token_in=tokens[0], token_out=tokens[-1])
    config, book, policy = prepare(directory / 'prices', 'stale' if mode == 'stale' else 'priced', source)
    env = {k: v for k, v in os.environ.items() if not k.startswith('XONE_')}
    env.update(XONE_SPLIT_BANK=str(bank_path), XONE_NATIVE_VALUATION_CONFIG=str(config),
               XONE_CANDIDATE_COST_MAX_PLANS='1' if mode == 'budget' else '16')
    if sequential:
        env['XONE_SPLIT_APPROVAL_REPLAY'] = policy_mode if wrapping else 'reset' if reset else '1'
    if mode.endswith('-expired'):
        from native_valuation_vectors import sign
        until = bank['sequences'][0]['runs'][-1]['execution_environment']['timestamp'] * 1000
        for index, entry in enumerate(book['prices']):
            obs = entry['observation']
            book['prices'][index] = sign(policy['policies'][index], obs['anchor'], int(obs['token_atoms']), int(obs['native_atoms']), until=until)
        Path(policy['observations_file']).write_text(json.dumps(book))
    if mode == 'missing-executor':
        env['XONE_SPLIT_NO_EXECUTOR'] = '1'
    info_path = directory / 'info.json'
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with (directory / 'process.log').open('w') as log:
        process = subprocess.Popen([binary, info_path], cwd=ROOT, env=env, stdout=log, stderr=log)
        try:
            start = time.monotonic()
            while not info_path.is_file():
                require(process.poll() is None and time.monotonic() - start < 30, 'startup: ' + str(directory))
                time.sleep(.05)
            info = json.loads(info_path.read_bytes())
            for exact, endpoint, key in [(False, 'quote', 'request'), (True, 'quote-exact-out', 'exactOutRequest')]:
                request = urllib.request.Request(info['api'] + '/v1/' + endpoint,
                    data=json.dumps(info[key]).encode(), headers={'Authorization': 'Bearer ' + info['token'], 'Content-Type': 'application/json'})
                with opener.open(request, timeout=65) as response:
                    q = json.load(response)
                (directory / (endpoint + '.json')).write_text(json.dumps(q) + '\n')
                audit_execution_binding(info[key], q, binding['pools'])
                ranking = q['quality']['costRanking']
                q = q | q['quality'].get('orderedExecution', {})
                rows = ranking['candidateExecutions']
                audit_ordered_budget(q, mode)
                if mode != 'budget':
                    require(len(q['routes']) == 2 and len({r.get('path', r)['edges'][-1]['pool_id'] for r in q['routes']}) == 1, 'expected shared final pool')
                    audit_shared_suffix(q, binding['pools'], exact)
                require(ranking['costAdjustmentApplied'] is (mode in ('priced', 'budget', 'approval', 'reset-approval', 'wrap', 'wrap-approval', 'wrap-reset', 'wrap-router-reset', 'wrap-router-approval')), 'partial pricing influenced ranking')
                require(ranking['completeQuoteCostRanking'] is False and q['verification']['level'] == 'INDICATIVE', 'unsupported verification scope')
                selected = rows.get(q['planHash'])
                require(selected == ranking['selectedExecution'], 'selected evidence mismatch')
                if selected is None:
                    require(q['costs']['gasNative'] is None, 'borrowed another plan fee')
                else:
                    require(q['costs']['bindingHash'] == selected['bindingHash'] and q['costs']['gasNative'] == selected['costs']['gasNative'], 'selected fee disclosure mismatch')
                if mode == 'missing-executor':
                    require(selected is None, 'missing split executor produced execution evidence')
                if mode == 'budget' or not ranking['costAdjustmentApplied']:
                    require('orderedSingleRouteComparison' not in q['quality']
                            and 'orderedSingleRouteComparisonHash' not in (q['costs'].get('sourceEvidence') or {}),
                            'unexpected ordered comparison')
                if wrapping:
                    audit_wrap(rows, bank, mode, exact, q, selected)
                    continue
                if sequential:
                    audit_approval(rows, bank, mode, exact, q, selected)
                    continue
                if mode != 'priced':
                    continue
                scores = {}
                for plan, row in rows.items():
                    costs, outcome = row['costs'], row['outcome']
                    economics = costs['transactionEconomics']
                    require(row['bundleHash'] == info['bundleHash'] and economics['priceBookHash'] == ranking['priceBookHash'] and economics['bindingHash'] == row['bindingHash'], 'mixed sources')
                    require(costs['balanceReconciliation']['status'] == 'MATCHED' and economics['actualInput'] == outcome['actual_input_consumed'] and economics['actualOutput'] == outcome['actual_buy_amount'], 'missing measured amounts')
                    target = row.get('splitExecutor', row['executor'])['target']
                    require(target == row['transaction']['to'] and row['transactionContext'] == report['executionBank']['runs'][0]['transaction_context'], 'transaction identity')
                    approval = costs['callerApproval']
                    require(approval['bindingHash'] == row['bindingHash'] and approval['spender'] == target and
                            approval['owner'] == row['transaction']['from'] and approval['token'] == tokens[0] and
                            approval['requiredInput'] == outcome['actual_input_consumed'], 'allowance identity')
                    if 'splitExecutor' in row:
                        require(approval['status'] == 'SUFFICIENT' and int(approval['observedAllowance']) >= int(approval['requiredInput'])
                                and costs['approvalNative'] == '0', 'batch caller allowance not reconciled')
                    else:
                        require(approval['status'] == 'UNKNOWN' and costs['approvalNative'] is None, 'absent direct probe priced')
                    tx = row['transactionContext']
                    env_block = report['executionBank']['runs'][0]['execution_environment']
                    debit = outcome['execution']['gas_used'] * min(int(tx['gas_price']),
                        int(env_block['base_fee']) + int(tx['max_priority_fee_per_gas']))
                    fee = (debit + 2) // 3 if exact else (debit * 3 + 1) // 2
                    scores[plan] = int(outcome['actual_input_consumed']) + fee if exact else int(outcome['actual_buy_amount']) - fee
                    require(str(debit) == costs['payerNetNativeDebit'] == economics['payerNetNativeDebit']
                            and str(scores[plan]) == economics['feeAdjustedSellAmount' if exact else 'feeAdjustedBuyAmount'],
                            'ordinary gas or fee conversion mismatch')
                require(scores[q['planHash']] == (min if exact else max)(scores.values()), 'wrong fee-adjusted winner')
                audit_ordered_comparison(q, info[key], scores)
        finally:
            process.terminate()
            process.wait(timeout=10)


def audit_wrap(rows, bank, mode, exact, quote, selected):
    runs = bank['sequences'][0]['runs']
    deposit = runs[0]
    scores = {}
    for plan, row in rows.items():
        costs, out = row['costs'], row['outcome']
        wrap, native = out['wrap'], out['native_fees']
        approval = costs['callerApproval']
        expected_allowance = 2**256 - 1
        if 'splitExecutor' in row and mode.startswith(('wrap-reset', 'wrap-approval')):
            expected_allowance = int(mode.startswith('wrap-reset'))
        if 'splitExecutor' not in row and mode.startswith('wrap-router-'):
            expected_allowance = int(mode.startswith('wrap-router-reset'))
        require(approval['spender'] == row['transaction']['to'] and int(approval['observedAllowance']) == expected_allowance, 'source spender allowance')
        if expected_allowance >= int(out['actual_input_consumed']):
            require(approval['status'] == 'SUFFICIENT' and costs['approvalNative'] == '0', 'existing allowance fee')
        principal = int(out['actual_input_consumed']) - 1
        require(wrap['token_before'] == '1' and wrap['token_after'] == out['balances']['caller_sell_before'] == out['actual_input_consumed'], 'wrapped token continuity')
        require(int(wrap['transaction']['value']) == principal and wrap['transaction']['to'] == deposit['to'] and wrap['transaction']['data'] == deposit['data'], 'deposit transaction')
        charges, reserves = [], []
        schedule = runs if expected_allowance < int(out['actual_input_consumed']) else runs[:2]
        swap = schedule[-1]
        receipts = [wrap] + [out[key] for key in ('allowance_reset', 'approval') if out.get(key)]
        for run, gas in zip(schedule, [r['gas_used'] for r in receipts] + [out['execution']['gas_used']], strict=True):
            tx, env = run['transaction_context'], run['execution_environment']
            charges.append(gas * min(int(tx['gas_price']), int(env['base_fee']) + int(tx['max_priority_fee_per_gas'])))
            reserves.append(int(tx['gas_price']) * tx['gas_limit'])
        fees = sum(charges)
        require(wrap['gas_used'] == int(deposit['gasUsed']) and int(costs['wrapNative']) == charges[0] and int(costs['gasNative']) == charges[-1], 'operation fees')
        for before, after in zip(receipts, receipts[1:]):
            require(before['payer_after'] == after['payer_before'], 'funding operation continuity')
        if len(receipts) > 1:
            require(int(costs['approvalNative']) == sum(charges[1:-1]) and int(receipts[-1]['transaction']['data'][-64:], 16) == int(out['actual_input_consumed']), 'combined approval bound')
        require(receipts[-1]['payer_after'] == native['caller_before'] and int(wrap['payer_before']) - int(native['caller_after']) == principal + fees, 'payer continuity')
        funding = costs['nativeFunding']
        require(int(funding['wrappedPrincipalNative']) == principal and int(funding['totalNetDebitNative']) == principal + fees, 'funding includes principal')
        require(int(funding['minimumOpeningBalanceNative']) == principal + max(sum(charges[:i]) + reserve for i, reserve in enumerate(reserves)), 'opening balance')
        require(int(costs['payerNetNativeDebit']) == int(costs['nativeKnownSubtotal']) == fees, 'fee-only ranking input')
        economics = costs['transactionEconomics']
        require(economics['additionalOperationsIncluded'] and economics['valuationTimestampMs'] == swap['execution_environment']['timestamp'] * 1000, 'settlement time')
        side = 'sell' if exact else 'buy'
        if mode.endswith('-expired') and swap == runs[-1]:
            require(economics[side + 'UnavailableReason'] == 'NATIVE_VALUATION_TIME', 'expired price used')
        else:
            fee = (fees + 2) // 3 if exact else (fees * 3 + 1) // 2
            require(int(economics[side + 'TokenFee']) == fee, 'principal counted as fee')
            scores[plan] = int(out['actual_input_consumed']) + fee if exact else int(out['actual_buy_amount']) - fee
    if len(scores) == len(rows):
        require(scores[quote['planHash']] == (min if exact else max)(scores.values()), 'wrap fee ranking')
    require(selected is not None and quote['costs']['scope'] == ('SELECTED_LOCAL_WRAP_APPROVAL_AND_SWAP' if selected['outcome'].get('approval') else 'SELECTED_LOCAL_WRAP_AND_SWAP') and quote['costs']['nativeFunding'] == selected['costs']['nativeFunding'], 'selected funding disclosure')


def audit_approval(rows, bank, mode, exact, quote, selected):
    runs = bank['sequences'][0]['runs']
    first, approval, last = runs[0], runs[-2], runs[-1]
    scores = {}
    for plan, row in rows.items():
        costs, out = row['costs'], row['outcome']
        economics = costs['transactionEconomics']
        split = 'splitExecutor' in row
        require(economics['additionalOperationsIncluded'] is split, 'candidate scope')
        swap = last if split else first
        expected_fee = lambda run, gas: gas * min(int(run['transaction_context']['gas_price']), int(run['execution_environment']['base_fee']) + int(run['transaction_context']['max_priority_fee_per_gas']))
        swap_fee = expected_fee(swap, out['execution']['gas_used'])
        require(int(costs['gasNative']) == swap_fee and row['transactionContext'] == swap['transaction_context'], 'swap fee/context')
        approval_fee = 0
        if split:
            receipt = out['approval']
            approval_fee = expected_fee(approval, receipt['gas_used'])
            if len(runs) == 3:
                reset_receipt = out['allowance_reset']
                reset_fee = expected_fee(first, reset_receipt['gas_used'])
                require(int(reset_receipt['transaction']['data'][-64:], 16) == 0 and reset_receipt['block_hash'] == first['execution_environment']['block_hash'], 'reset binding')
                require(reset_receipt['payer_after'] == receipt['payer_before'] and reset_receipt['beneficiary_after'] == receipt['beneficiary_before'], 'reset continuity')
                require([f['kind'] for f in costs['feeBreakdown']] == ['CALLER_ALLOWANCE_RESET','CALLER_APPROVAL','EVM_EXECUTION'] and int(costs['feeBreakdown'][0]['amountNative']) == reset_fee, 'reset breakdown')
                approval_fee += reset_fee
            require(int(costs['approvalNative']) == approval_fee and receipt['block_hash'] == approval['execution_environment']['block_hash'], 'approval fee/block')
            require(receipt['payer_after'] == out['native_fees']['caller_before'] and receipt['beneficiary_after'] == out['native_fees']['coinbase_before'], 'sequence continuity')
            require(int(receipt['transaction']['data'][-64:], 16) == int(out['actual_input_consumed']), 'approval amount')
        require(int(costs['nativeKnownSubtotal']) == int(costs['payerNetNativeDebit']) == swap_fee + approval_fee, 'combined fee')
        prefix = peak = 0
        schedule = runs if split else [first]
        receipts = ([out['allowance_reset']] if split and len(runs) == 3 else []) + ([out['approval']] if split else [])
        for run, charge in zip(schedule, [int(r['execution_fee']) for r in receipts] + [swap_fee], strict=True):
            tx = run['transaction_context']
            peak = max(peak, prefix + int(tx['gas_limit']) * int(tx['gas_price']))
            prefix += charge
        funding = costs['nativeFunding']
        require(int(funding['minimumOpeningBalanceNative']) == peak and int(funding['totalNetDebitNative']) == prefix, 'sequence funding peak')
        require(funding['bindingHash'] == row['bindingHash'] and int(funding['sourceBalanceNative']) >= peak and funding['additionalNativeRequired'] == '0', 'opening balance evidence')
        require(economics['valuationTimestampMs'] == swap['execution_environment']['timestamp'] * 1000, 'settlement time')
        side = 'sell' if exact else 'buy'
        if mode.endswith('-expired') and split:
            require(economics[side + 'UnavailableReason'] == 'NATIVE_VALUATION_TIME', 'expired settlement priced')
        else:
            fee = (swap_fee + approval_fee + 2) // 3 if exact else ((swap_fee + approval_fee) * 3 + 1) // 2
            require(int(economics[side + 'TokenFee']) == fee, 'combined token conversion')
            scores[plan] = int(out['actual_input_consumed']) + fee if exact else int(out['actual_buy_amount']) - fee
    if mode in ('approval', 'reset-approval'):
        require(scores[quote['planHash']] == (min if exact else max)(scores.values()), 'approval fee ranking')
    require(selected is not None and quote['costs']['approvalNative'] == selected['costs']['approvalNative'], 'selected approval disclosure')


@contextmanager
def shared_geth_bank(node, report, output, cancun=False, refresh=False):
    output.mkdir(parents=True)
    bank = report['executionBank']
    environment = bank['runs'][0]['execution_environment']
    genesis = output / 'genesis.json'
    genesis_config = dict(
        config=dict.fromkeys(('homesteadBlock', 'eip150Block', 'eip155Block', 'eip158Block',
                              'byzantiumBlock', 'constantinopleBlock', 'petersburgBlock',
                              'istanbulBlock', 'berlinBlock', 'londonBlock', 'mergeNetsplitBlock',
                              'terminalTotalDifficulty', 'shanghaiTime'), 0) | {'chainId': environment['chain_id']},
        timestamp=hex(int(time.time()) - 2), gasLimit=hex(environment['gas_limit']), difficulty='0x0',
        baseFeePerGas=hex(int(bank['state_anchor']['base_fee_per_gas'])),
        alloc={account['address']: dict(balance=hex(int(account['balance'])), nonce=hex(account['nonce']),
                                        code=account['code'], storage={row['slot']: row['value']
                                            for row in account['storage'] if int(row['value'], 16)})
               for account in bank['accounts'] if account['exists']},
    )
    beacon_address = '0x000f3df6d732807ef1319fb7b8bb8522d0beac02'
    # Geth v1.16.7 params.BeaconRootsCode.
    beacon_code = ('0x3373fffffffffffffffffffffffffffffffffffffffe14604d57602036146024575f5ffd5b'
                   '5f35801560495762001fff810690815414603c575f5ffd5b62001fff01545f5260205ff35b'
                   '5f5ffd5b62001fff42064281555f359062001fff015500')
    if cancun:
        genesis_config['config']['cancunTime'] = 0
        genesis_config['alloc'][beacon_address] = dict(balance='0x0', nonce='0x1', code=beacon_code)
    genesis.write_text(json.dumps(genesis_config))
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        port = listener.getsockname()[1]
    endpoint = f'http://127.0.0.1:{port}'
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def rpc(method, params):
        payload = dict(jsonrpc='2.0', id=1, method=method, params=params)
        request = urllib.request.Request(endpoint, json.dumps(payload).encode(),
                                         {'Content-Type': 'application/json'})
        with opener.open(request, timeout=5) as response:
            result = json.load(response)
        require('result' in result, str(result))
        return result['result']

    with (output / 'geth.log').open('w') as log, subprocess.Popen(
            [node, genesis, str(port)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log) as geth:
        try:
            start = time.monotonic()
            while True:
                try:
                    first = rpc('eth_getBlockByNumber', ['0x0', False])
                    break
                except urllib.error.URLError:
                    require(geth.poll() is None and time.monotonic() - start < 20, 'Geth startup')
                    time.sleep(.05)
            for _ in range(2):
                geth.stdin.write(b'mine\n')
                geth.stdin.flush()
                require(select.select([geth.stdout], [], [], 10)[0] and geth.stdout.readline(), 'Geth mining')
            source, execution = (rpc('eth_getBlockByNumber', [hex(height), False]) for height in (1, 2))
            require(source and execution and ('parentBeaconBlockRoot' in execution) == cancun, 'EVM fork headers')
            if refresh:
                (output / 'headers.json').write_text(json.dumps(dict(source=source, execution=execution)) + '\n')
            anchor = bank['state_anchor']
            anchor.update(block_number=1, block_hash=source['hash'], parent_hash=source['parentHash'],
                          timestamp=int(source['timestamp'], 16), genesis_hash=first['hash'],
                          base_fee_per_gas=str(int(source['baseFeePerGas'], 16)))
            environment.update(block_number=2, block_hash=execution['hash'], parent_hash=execution['parentHash'],
                               timestamp=int(execution['timestamp'], 16), coinbase=execution['miner'],
                               prevrandao=execution['mixHash'], base_fee=str(int(execution['baseFeePerGas'], 16)))
            if cancun:
                environment.update(fork='cancun', parent_beacon_block_root=execution['parentBeaconBlockRoot'],
                                   excess_blob_gas=int(execution['excessBlobGas'], 16))
                index = environment['timestamp'] % 8191
                slots = [f'0x{key:064x}' for key in (index, index + 8191)]
                bank['accounts'].append(dict(address=beacon_address, exists=True, balance='0', nonce=1,
                    code=beacon_code, storage=[dict(slot=slot, value=rpc('eth_getStorageAt',
                        [beacon_address, slot, {'blockHash': source['hash'], 'requireCanonical': True}]))
                        for slot in slots]))
            if refresh:
                caller = next(a for a in bank['accounts'] if a['address'] == report['binding']['caller'])
                caller['balance'] = str(int(caller['balance']) + 1)
            report['binding']['block'].update(number_or_slot=1, hash=source['hash'],
                                              parent_hash=source['parentHash'], timestamp_ms=anchor['timestamp'] * 1000)
            for pool in report['binding']['pools']:
                pool['v2']['swap'].update(bank_block_hash=source['hash'], bank_block_number=1,
                                          bank_unix_timestamp=anchor['timestamp'])
            path = output / 'bank.json'
            path.write_text(json.dumps(report))
            yield path, endpoint, source['stateRoot'], rpc
        finally:
            geth.terminate()
            geth.wait(timeout=10)


def audit_verified_identity(request, quote, proof, report):
    environment = report['executionBank']['runs'][0]['execution_environment']
    verification = quote['verification']
    node = proof['nodeSimulation']
    require(quote['kind'] == request['mode'] and quote['chainKey'] == request['chainKey']
            and verification['level'] == 'VERIFIED' and verification['success'] is True
            and verification['planHash'] == quote['planHash'] == proof['planHash']
            and verification['simulatorVersion'] == proof['simulatorVersion']
            and proof['snapshotRef'] == quote['snapshotRef']
            and proof['requestHash'] == quote['requestHash']
            and node['authority'] == 'CANONICAL_RPC_SIMULATED'
            and node['sourceBlockHash'] == quote['snapshotRef']['block']['hash'] == environment['parent_hash']
            and node['executionContextBlockHash'] == verification['executionContextBlockHash'] == environment['block_hash']
            and node['evidenceHash'] == digest({k: v for k, v in node.items() if k != 'evidenceHash'}),
            'verification detached from the request, source block or execution block')
    identity = dict(request_hash=quote['requestHash'], plan_hash=quote['planHash'],
                    execution_binding_hash=audit_execution_binding(request, quote, report['binding']['pools']),
                    expires=quote['validity']['expiresAtMs'], verified_evm_evidence_id=digest(proof),
                    verified_execution_block_hash=environment['block_hash'])
    basis = quote
    if 'executionSelectionHash' in quote:
        identity['execution_selection_hash'] = quote['executionSelectionHash']
        basis = quote['quality'].get('orderedExecution') or quote['quality']['sharedBasis']
    exact_out = request['mode'] == 'EXACT_OUT'
    # The Geth fixture's caller and miner differ. Price the actual execution
    # charge with the two fixed ratios signed in native_valuation_http.prepare.
    debit = int(node['executionFee']['amountWei'])
    require(request['caller'] != environment['coinbase']
            and quote['costs']['payerNetNativeDebit'] == str(debit),
            'Selected payer debit differs from the Geth execution charge')
    base = node['settlement']['actualInputConsumed' if exact_out else 'actualBuyAmount']
    fee = (debit + 2) // 3 if exact_out else (3 * debit + 1) // 2
    check_adjusted_quote(quote, request, base, fee, environment['timestamp'], True)
    if exact_out or 'routeSettlements' in basis:
        tag = 'exact-out-route-settlement/v1' if exact_out else 'exact-in-route-settlement/v1'
        identity['route_settlement_hash'] = digest([tag, quote['planHash'], basis['routeSettlements']])
        require(identity['route_settlement_hash'] == basis['routeSettlementHash'], 'settlement hash mismatch')
    require(quote['quoteId'] == ('xo-' if exact_out else '') + digest(identity),
            'verified quote ID does not commit to the evidence and execution block')


def audit_shared_window(request, quote):
    # Local historical banks exercise the same quality rules as the live
    # window. Live latency and state-age gates are measured in that window.
    observed = time.time_ns() // 1_000_000
    sample = quote_quality(request, quote, dict(clock_skew_ms=0, max_snapshot_age_ms=observed), observed)
    rows = sample['sharedSearch']
    require(rows is not None, 'missing shared search counters')
    ranking = quote['quality']['costRanking']
    if (sample['sharedRouteKind'] and quote['searchPolicyLimits']['policyVersion'] in COMPARISON_POLICIES
            and ranking['scope'] == 'LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY'
            and ranking['executionSelection']['scope'] == 'LOCAL_EVM_EXECUTION_FEES'):
        # Reprice every single Router02 transaction in this fixed V2 bank
        # using its observed payer debit and the pinned conversion ratio.
        exact = quote['kind'] == 'EXACT_OUT'
        scores = []
        for execution in ranking['candidateExecutions'].values():
            if not execution.get('verification', {}).get('success'):
                continue
            if not execution['transaction']['data'].startswith('0x8803dbee' if exact else '0x38ed1739'):
                continue
            outcome = execution['outcome']
            native = outcome['native_fees']
            debit = int(native['caller_before']) - int(native['caller_after'])
            scores.append(int(outcome['actual_input_consumed']) + (debit + 2) // 3 if exact
                          else int(outcome['actual_buy_amount']) - (3 * debit + 1) // 2)
        if scores:
            selected = int(sample['executionFeeObjectiveAtoms'])
            delta = min(scores) - selected if exact else selected - max(scores)
            require(sample['singleRouteBaselineBasis'] == 'shared-vs-evaluated-local-single'
                    and sample['singleRouteImprovementAtoms'] == str(delta),
                    'shared improvement does not match the executed Router02 singles')
    if 'sharedDag' in quote['quality']:
        require(rows['sharedDag']['refinementReplays'] > 0 and rows['sharedDag']['branchEvaluations'] > 0,
                'large shared fixture omitted DAG refinement work')


def audit_interrupted_quotes(post, request, endpoint, report, output, rewind, state_root):
    """The normal off-grid search outruns the fee budget. Its result must not be a cache hit."""
    legacy = request | {'verification': 'VERIFIED'}
    unified = legacy.copy()
    unified['mode'] = unified.pop('kind')
    records = []
    for path, body in (('/v1/quotes', unified), ('/v1/' + endpoint, legacy)):
        status, quote = post(path, body)
        require(status == 200, str(quote))
        audit_shared_window(legacy, quote)
        ranking = quote['quality']['costRanking']
        require(ranking['optimizer']['interrupted_candidates'] > 0 and ranking['simulationBudgetExhausted']
                and quote['quality']['allocationSearch']['offGridEvaluations'] > 0,
                'expected off-grid pricing interruption')
        reasons = quote['quality']['budgetReasons']
        require(quote['quality']['budgetExhausted'] is True and isinstance(reasons, list)
                and len(reasons) == len(set(reasons)) and 'PRICING_INTERRUPTED' in reasons
                and 'SIMULATION_LIMIT' in reasons,
                'verified selection lost pricing or simulation truncation')
        status, record = post(f"/internal/quotes/{quote['quoteId']}/evidence")
        require(status == 200, str(record))
        proof = record['quote_verification_evidence']
        audit_verified_identity(unified, quote, proof, report)
        baseline = proof['nodeSimulation']
        require(digest(proof) == quote['verification']['evidenceId']
                and baseline['sourceStateRoot'] == state_root
                and baseline['settlement']['actualInputConsumed'] == quote['consumedIn']
                and baseline['settlement']['actualBuyAmount'] == quote['grossBuyAmount'],
                'interrupted pricing detached verification from the selected amounts')
        (output / f"interrupted-{len(records)}.json").write_text(json.dumps(dict(quote=quote, proof=proof)) + '\n')
        records.append(quote)
    first, second = records
    require(first['quoteId'] != second['quoteId']
            and first['validity']['expiresAtMs'] < second['validity']['expiresAtMs']
            and all(first[field] == second[field] for field in ('requestHash', 'snapshotRef', 'quoteViewId', 'kind')),
            'interrupted result was reused or compared on a different request')
    rewind()
    rejections = []
    for quote in records:
        for action in ('build', 'simulate'):
            path = f"/v1/quotes/{quote['quoteId']}/{action}"
            status, invalid = post(path, {})
            require(status == 409 and invalid['error'] == 'SNAPSHOT_REORGED', str(invalid))
            rejections.append(dict(path=path, status=status, response=invalid))
    audit = dict(request=unified, quoteIds=[q['quoteId'] for q in records], rejections=rejections,
                 interrupted=[q['quality']['costRanking']['optimizer']['interrupted_candidates'] for q in records])
    (output / 'unified-verification.json').write_text(json.dumps(audit, indent=2) + '\n')


def verified_burst(post, cached, unified, endpoint, legacy, output):
    calls = [('/v1/quotes', unified), ('/v1/' + endpoint, legacy)] * 2
    gate = Barrier(len(calls), timeout=10)
    origin = time.monotonic_ns()

    def read(call):
        path, body = call
        client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        gate.wait()
        started = time.monotonic_ns() - origin
        requested_ms = time.time_ns() // 1_000_000
        status, quote = post(path, body, client)
        finished = time.monotonic_ns() - origin
        require(status == 200, str(quote))
        check_cached_quote(cached, quote, requested_ms)
        return dict(path=path, status=status, requestedAtMs=requested_ms, startNs=started,
                    endNs=finished, latencyNs=finished - started, quoteHash=digest(quote)), quote

    with ThreadPoolExecutor(max_workers=len(calls)) as workers:
        results = list(workers.map(read, calls))
    samples = [sample for sample, _ in results]
    overlap = min(s['endNs'] for s in samples) - max(s['startNs'] for s in samples)
    require(overlap > 0, 'VERIFIED client requests did not overlap')
    (output / 'verified-burst.json').write_text(json.dumps([q for _, q in results]) + '\n')
    return dict(overlapNs=overlap, samples=samples)


def check_quote_path(path):
    require(path in ('/v1/quote', '/v1/quote-exact-out', '/v1/quotes')
            or re.fullmatch(r'/(?:v1/quotes/(?:xo-)?[0-9a-f]{64}/simulate|internal/quotes/(?:xo-)?[0-9a-f]{64}/evidence)', path),
            'unexpected quote-only endpoint')


def shared_flow_scenario(binary, bank, report, output, mode='priced', flow='suffix', exact_out=None,
                         node=None, rewind=None, refresh=False, interrupted=False, *, quote_only=False):
    output.mkdir(parents=True)
    info_path = output / 'ready.json'
    env = {key: value for key, value in os.environ.items() if not key.startswith('XONE_')}
    env[f'XONE_SHARED_{flow.upper()}_BANK'] = str(bank)
    if node:
        env['XONE_SHARED_NODE_RPC'] = node[0]
    if refresh:
        env['XONE_SHARED_RPC_REFRESH'] = '1'
        if not interrupted:
            # Two whole orders and both ordered half splits fit the pricing budget.
            env['XONE_ALLOCATION_EVALUATIONS'] = '4'
    quality_field = 'shared' + flow.title()
    candidate_field = quality_field + 'CandidateHash'
    mismatch = f'EXECUTION_SHARED_{flow.upper()}_HASH_MISMATCH'
    ttl_ms = 10000
    compare = 'orderedExecutor' in report['binding']
    if quote_only:
        require(refresh and node and rewind and compare and not interrupted and flow == 'dag' and mode == 'priced',
                'quote-only requires a refreshed shared DAG comparison')
    if compare:
        tokens = report['binding']['cases'][0]['legs'][0]['tokens']
        config, _, _ = prepare(output / 'prices', 'stale' if mode == 'stale' else 'priced', source=dict(
            state_anchor=report['executionBank']['state_anchor'], token_in=tokens[0], token_out=tokens[-1]))
        env.update(XONE_NATIVE_VALUATION_CONFIG=str(config),
                   XONE_CANDIDATE_COST_MAX_PLANS='4' if mode == 'budget' else '16')
        if mode == 'missing-executor':
            env[f'XONE_SHARED_{flow.upper()}_NO_EXECUTOR'] = '1'
        ttl_ms = 20000
    env['XONE_QUOTE_TTL_MS'] = str(60_000 if node else ttl_ms)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with (output / 'process.log').open('w') as log:
        process = subprocess.Popen([binary, info_path], cwd=ROOT, env=env, stdout=log, stderr=log)
        try:
            start = time.monotonic()
            while not info_path.is_file():
                require(process.poll() is None and time.monotonic() - start < 30, f'shared {flow} startup')
                time.sleep(.05)
            info = json.loads(info_path.read_bytes())

            paths = []

            def post(path, body=None, client=opener):
                if quote_only:
                    check_quote_path(path)
                    paths.append(path)
                data = None if body is None else json.dumps(body).encode()
                request = urllib.request.Request(info['api'] + path, data=data,
                    headers={'Authorization': 'Bearer ' + info['token'], 'Content-Type': 'application/json'})
                try:
                    with client.open(request, timeout=65) as response:
                        return response.status, json.load(response)
                except urllib.error.HTTPError as error:
                    return error.code, json.load(error)

            if exact_out is None:
                exact_out = report['binding']['cases'][0]['exactOut']
            endpoint, key = ('quote-exact-out', 'exactOutRequest') if exact_out else ('quote', 'request')
            if interrupted:
                return audit_interrupted_quotes(post, info[key], endpoint, report, output, rewind, node[1])
            status, quote = post('/v1/' + endpoint, info[key])
            require(status == 200, str(quote))
            audit_shared_window(info[key], quote)
            execution_hash = audit_execution_binding(info[key], quote, report['binding']['pools'])
            (output / 'quote.json').write_text(json.dumps(quote) + '\n')
            candidate = quote['quality'][quality_field]
            ordered_quote = quote | quote['quality'].get('orderedExecution', {})
            version = shared_candidate_version(flow, quote)
            if flow == 'suffix':
                audit_shared_suffix(ordered_quote, report['binding']['pools'], exact_out)
            else:
                require(candidate['executionSupported'] == (mode != 'missing-executor')
                        and candidate['basisPlanHash'] == quote['planHash']
                        and candidate['candidateHash'] == digest([
                            f'xone-shared-v2-{version}', quote['planHash'], candidate['candidate']
                        ]), f'{flow} evidence or execution availability mismatch')
                steps = candidate['candidate']['steps']
                if flow == 'prefix':
                    require(len(steps) == len(ordered_quote['routes']) + 1 and
                            int(steps[0]['amountOut']) == sum(int(step['amountIn']) for step in steps[1:]),
                            'shared prefix amount conservation')
                else:
                    final = steps[-1]
                    require(len(steps) == 5 and len(final['inputFromSteps']) == 2 and
                            int(final['amountIn']) == sum(int(steps[i]['amountOut']) for i in final['inputFromSteps']),
                            'shared DAG join amount conservation')
                for action in (('simulate',) if quote_only else ('simulate', 'build')):
                    path = f"/v1/quotes/{quote['quoteId']}/{action}"
                    status, invalid = post(path, {candidate_field: candidate['candidateHash'],
                                                  'sharedSuffixCandidateHash': '0' * 64})
                    expected_error = 'INVALID_BUILD_REQUEST' if path.endswith('/build') else 'INVALID_SIMULATION_REQUEST'
                    require(status == 400 and invalid['error'] == expected_error, str(invalid))
            if compare:
                ranking = quote['quality']['costRanking']
                comparison = ranking[quality_field + 'Comparison']
                if mode != 'priced':
                    expected = {
                        'budget': 'SIMULATION_BUDGET_EXHAUSTED',
                        'stale': 'ORDERED_VALUATION_UNAVAILABLE',
                        'missing-executor': f'SHARED_{flow.upper()}_EXECUTOR_UNAVAILABLE',
                    }[mode]
                    require(comparison == dict(status=expected, candidateHash=candidate['candidateHash'], attempts=0),
                            str(comparison))
                    return
                require(comparison['status'] == 'COMPARED', str(comparison))
                require(comparison['candidateHash'] == candidate['candidateHash'] and
                        comparison['basisPlanHash'] == quote['planHash'] and
                        comparison['priceBookHash'] == ranking['priceBookHash'] and
                        comparison['publicationRevision'] == ranking['publicationRevision'] and
                        ranking['simulationAttempts'] + comparison['attempts'] <= ranking['maxSimulationPlans'],
                        'candidate comparison identity or budget')
                alternatives = ranking.get('sharedAlternativeComparisons', [])
                attempts = comparison['attempts'] + sum(row['attempts'] for row in alternatives)
                require(attempts == ranking['sharedSimulationAttempts']
                        and ranking['simulationAttempts'] + attempts <= ranking['maxSimulationPlans'],
                        'shared alternatives exceeded their pricing budget')
                contenders = [(comparison, candidate, comparison['shared']['execution'])]
                for row in alternatives:
                    if row['status'] != 'COMPARED':
                        require(not row.get('appliedToQuote'), 'unpriced candidate selected')
                        continue
                    alternative, = [entry for entry in quote['quality']['sharedExecutionCandidates']
                                    if entry['candidateHash'] == row['candidateHash']]
                    require(row['flow'] == alternative['flow'] == quality_field
                            and row['basisPlanHash'] == quote['planHash']
                            and row['sharedBasisPlanHash'] == alternative['basisPlanHash']
                            and row['ordered'] == comparison['ordered']
                            and row['priceBookHash'] == ranking['priceBookHash']
                            and row['publicationRevision'] == ranking['publicationRevision']
                            and row['candidateHash'] == digest([
                                f'xone-shared-v2-{version}', alternative['basisPlanHash'], alternative['candidate']
                            ]), 'wrong alternative candidate or comparison basis')
                    # Alternative rows carry a digest instead of a full execution. Re-execute the
                    # candidate and remove only the HTTP envelope before checking the commitment.
                    status, result = post(f"/v1/quotes/{quote['quoteId']}/simulate",
                                          {candidate_field: row['candidateHash']})
                    require(status == 200 and result['verification']['success']
                            and all(result[field] == quote[field] for field in
                                    ('quoteId', 'planHash', 'quoteViewId', 'snapshotRef'))
                            and result[candidate_field] == row['candidateHash']
                            and result['sharedBasisPlanHash'] == row['sharedBasisPlanHash'], str(result))
                    envelope = {'quoteId', 'planHash', 'quoteViewId', 'snapshotRef', candidate_field, 'sharedBasisPlanHash'}
                    execution = {k: v for k, v in result.items() if k not in envelope}
                    require(digest(execution) == row['shared']['executionEvidenceHash'],
                            'alternative worker execution evidence mismatch')
                    (output / f"alternative-{len(contenders)}.json").write_text(json.dumps(result) + '\n')
                    contenders.append((row, alternative, execution))
                scored = []
                for comparison, candidate, shared_execution in contenders:
                    executions = (ranking['selectedExecution'], shared_execution)
                    require(comparison['shared']['input'] == candidate['candidate']['sellAmount']
                            and comparison['shared']['output'] == candidate['candidate']['buyAmount'],
                            'shared amounts differ from candidate')
                    objectives = []
                    for name, execution in zip(('ordered', 'shared'), executions):
                        row = comparison[name]
                        actual = execution['outcome']
                        network = int(execution['costs']['payerNetNativeDebit'])
                        fee = (network + 2) // 3 if exact_out else (network * 3 + 1) // 2
                        objective = int(actual['actual_input_consumed']) + fee if exact_out else int(actual['actual_buy_amount']) - fee
                        require(row['bindingHash'] == execution['bindingHash'] and
                                int(row['feeAtoms']) == fee and int(row['objectiveAtoms']) == objective and
                                row['input'] == actual['actual_input_consumed'] and row['output'] == actual['actual_buy_amount'],
                                'candidate comparison fee or amount mismatch')
                        objectives.append((-objective, -int(actual['actual_input_consumed']), int(actual['actual_buy_amount']))
                                          if exact_out else (objective, int(actual['actual_buy_amount'])))
                    ordered_objective, shared_objective = objectives
                    preferred = ('TIED' if ordered_objective == shared_objective else f'SHARED_{flow.upper()}'
                                 if shared_objective > ordered_objective else 'ORDERED_SPLIT')
                    require(comparison['preferred'] == preferred, 'candidate comparison did not select the best objective')
                    scored.append((shared_objective, comparison, candidate, shared_execution))
                best = max(score for score, *_ in scored)
                applied = [row for row in scored if row[1]['appliedToQuote']]
                require(len(applied) == int(best > ordered_objective), 'wrong number of applied candidates')
                score, comparison, candidate, winner = applied[0] if applied else scored[0]
                require(not applied or score == best, 'a competing shared plan has a better net objective')
                preferred = comparison['preferred']
                choice = ranking.get('executionSelection')
                if preferred == f'SHARED_{flow.upper()}':
                    check_adjusted_quote(quote, info[key],
                                         winner['outcome']['actual_input_consumed' if exact_out else 'actual_buy_amount'],
                                         int(comparison['shared']['feeAtoms']),
                                         report['executionBank']['runs'][0]['execution_environment']['timestamp'], True)
                    require(choice['kind'] == preferred and choice['candidateHash'] == candidate['candidateHash']
                            and choice['steps'] == candidate['candidate']['steps']
                            and choice['sharedBasisPlanHash'] == candidate['basisPlanHash']
                            and choice['input'] == comparison['shared']['input']
                            and choice['output'] == comparison['shared']['output']
                            and choice['bindingHash'] == comparison['shared']['bindingHash']
                            and choice['objectiveAtoms'] == comparison['shared']['objectiveAtoms']
                            and choice['feeAtoms'] == comparison['shared']['feeAtoms']
                            and choice['executionFeeNative'] == winner['costs']['gasNative']
                            and choice['payerNetNativeDebit'] == winner['costs']['payerNetNativeDebit'],
                            'selected shared plan did not carry the audited comparison')
                    require(choice['selectionHash'] == digest({
                        key: value for key, value in choice.items() if key != 'selectionHash'
                    }), 'selected shared plan hash mismatch')
                    identity = {'request_hash': quote['requestHash'], 'plan_hash': quote['planHash'],
                                'expires': quote['validity']['expiresAtMs'],
                                'execution_binding_hash': execution_hash,
                                'execution_selection_hash': choice['selectionHash']}
                    ordered_settlement = quote['quality']['orderedExecution'].get('routeSettlementHash')
                    if ordered_settlement:
                        identity['route_settlement_hash'] = ordered_settlement
                    require(quote['quoteId'] == ('xo-' if exact_out else '') + digest(identity),
                            'quote ID did not bind the selected execution')
                    require(comparison['appliedToQuote']
                            and quote['executionSelectionHash'] == choice['selectionHash']
                            and quote['routeKind'] == choice['kind']
                            and quote['consumedIn'] == choice['input']
                            and quote['grossBuyAmount'] == choice['output']
                            and quote['minBuyAmount'] == choice['minBuyAmount']
                            and quote['routes'] == choice['steps']
                            and quote['costs']['bindingHash'] == choice['bindingHash']
                            and quote['costs']['rankingObjective']['signedAmountAtoms'] == choice['objectiveAtoms'],
                            'quote did not publish the selected amounts, topology and fees')
                    if exact_out:
                        require(quote['requiredSellAmount'] == choice['input']
                                and quote['maxSellAmount'] == choice['maxSellAmount']
                                and int(quote['unusedInputBudget']) == int(quote['inputBudget']) - int(choice['input']),
                                'selected ExactOut limits do not match the quote')
                else:
                    require(choice is None and not comparison['appliedToQuote']
                            and 'executionSelectionHash' not in quote, 'ordered split remained preferable')
            path = f"/v1/quotes/{quote['quoteId']}/simulate"
            status, replay = post(path, {candidate_field: candidate['candidateHash']})
            require(status == 200 and replay['verification']['success'], str(replay))
            outcome = replay['outcome']
            require(replay['planHash'] == quote['planHash']
                    and replay[candidate_field] == candidate['candidateHash']
                    and replay['sharedBasisPlanHash'] == candidate['basisPlanHash']
                    and replay['transaction']['to'] == report['binding']['executor']['target']
                    and outcome['actual_buy_amount'] == candidate['candidate']['buyAmount']
                    and outcome['actual_input_consumed'] == candidate['candidate']['sellAmount'],
                    'candidate replay mismatch')
            if exact_out:
                required = int(outcome['actual_input_consumed'])
                cap = min((required * 10050 + 9999) // 10000, int(quote['inputBudget']))
                require(int(outcome['unused_input_budget']) == cap - required and
                        outcome['actual_buy_amount'] == quote['buyAmount'], 'ExactOut limit mismatch')
            require(replay['authority'] == 'PROVIDED_LOCAL_STATE' and not replay['verified']
                    and replay['costs']['callerApproval']['status'] == 'SUFFICIENT',
                    'candidate evidence scope or allowance')
            build_path = f"/v1/quotes/{quote['quoteId']}/build"
            destinations = (path,) if quote_only else (path, build_path)
            if node:
                selection = quote['quality']['costRanking'].get('executionSelection') if compare else None
                requests = [{candidate_field: candidate['candidateHash']}]
                if selection:
                    requests.append({'executionSelectionHash': selection['selectionHash']})
                if not quote_only and not quote.get('executionSelectionHash'):
                    status, invalid = post(build_path, {'checkEvmSimulation': True})
                    require(status == 400 and invalid['error'] == 'INVALID_BUILD_REQUEST', str(invalid))
                for selected in requests:
                    request = selected | {'checkEvmSimulation': True}
                    status, checked = post(path, request)
                    require(status == 200, str(checked))
                    observed = checked['nodeSimulation']
                    if refresh:
                        require(checked['bundleHash'] != replay['bundleHash']
                                and int(checked['outcome']['native_fees']['caller_before']) + 1
                                == int(outcome['native_fees']['caller_before']), 'Geth caller proof was not used')
                    base_fee = int(replay['executionBaseFee'])
                    tx = replay['transactionContext']
                    gas_price = min(int(tx['gas_price']), base_fee + int(tx['max_priority_fee_per_gas']))
                    gas_used = observed['gasUsed']
                    require(observed['executionFee'] == dict(gasPriceWei=str(gas_price),
                                amountWei=str(gas_used * gas_price), baseFeeBurnedWei=str(gas_used * base_fee),
                                priorityFeeWei=str(gas_used * (gas_price - base_fee)))
                            and observed['executionFee']['amountWei'] == replay['fees']['evmFeeWei'],
                            'Geth execution fee mismatch')
                    require(checked['transaction'] == replay['transaction']
                            and checked['bindingHash'] == observed['bindingHash'] == replay['bindingHash']
                            and observed['authority'] == 'CANONICAL_RPC_SIMULATED'
                            and observed['sourceStateRoot'] == node[1]
                            and observed['sourceBlockHash'] == report['executionBank']['state_anchor']['block_hash']
                            and observed['executionContextBlockHash'] == report['executionBank']['runs'][0]['execution_environment']['block_hash']
                            and observed['gasUsed'] == outcome['execution']['gas_used']
                            and observed['logsHash'] == outcome['execution']['logs_hash']
                            and observed['settlement']['actualInputConsumed'] == outcome['actual_input_consumed']
                            and observed['settlement']['actualBuyAmount'] == outcome['actual_buy_amount']
                            and observed['evidenceHash'] == digest({key: v for key, v in observed.items() if key != 'evidenceHash'}),
                            'Geth candidate evidence mismatch')
                    if 'executionSelectionHash' in selected:
                        require(selection['executionBlockHash'] == observed['executionContextBlockHash']
                                and selection['executionFeeNative'] == observed['executionFee']['amountWei']
                                and selection['payerNetNativeDebit'] == checked['costs']['payerNetNativeDebit'],
                                'Geth execution differs from the fee-ranked selection')
                    if not quote_only:
                        status, built_checked = post(build_path, request)
                        require(status == 200 and all(built_checked[key] == value for key, value in selected.items())
                                and built_checked['nodeSimulation'] == observed
                                and built_checked['transaction'] == checked['transaction']
                                and built_checked['bindingHash'] == checked['bindingHash']
                                and built_checked['simulationEvidenceHash'] == digest(checked)
                                and built_checked['buildHash'] == digest({k: v for k, v in built_checked.items() if k != 'buildHash'})
                                and not built_checked['ready'] and not built_checked['verified'], str(built_checked))
                    filename = 'node-selection.json' if 'executionSelectionHash' in selected else 'node-simulation.json'
                    (output / filename).write_text(json.dumps(checked) + '\n')
            status, invalid = post(path, {candidate_field: '0' * 64})
            require(status == 422 and invalid['error'] == mismatch,
                    str(invalid))
            if not quote_only:
                build_request = {candidate_field: candidate['candidateHash']}
                status, built = post(build_path, build_request)
                require(status == 200, str(built))
                audit_router_build(quote, built, False)
                for field in ('quoteId', 'quoteViewId', 'planHash', 'snapshotRef', candidate_field,
                              'bindingHash', 'bundleHash', 'transaction', 'transactionContext', 'costs', 'authority'):
                    require(built[field] == replay[field], 'build evidence mismatch for ' + field)
                require(built['requiresSignature'] and not any(built[key] for key in ('signed', 'submitted', 'ready', 'verified')),
                        'build authority or signing status')
                require(built['simulationEvidenceHash'] == digest(replay) and
                        built['buildHash'] == digest({key: value for key, value in built.items() if key != 'buildHash'}),
                        'build or simulation evidence hash mismatch')
            if compare:
                chosen = quote['quality']['costRanking'].get('executionSelection')
                for destination in destinations:
                    status, invalid = post(destination, {'executionSelectionHash': '0' * 64})
                    require(status == 422 and invalid['error'] == 'EXECUTION_SELECTION_HASH_MISMATCH', str(invalid))
                if chosen:
                    selection_request = {'executionSelectionHash': chosen['selectionHash']}
                    status, selected_replay = post(path, selection_request)
                    require(status == 200 and selected_replay['executionSelectionHash'] == chosen['selectionHash']
                            and selected_replay['transaction'] == replay['transaction']
                            and selected_replay['bindingHash'] == chosen['bindingHash'], str(selected_replay))
                    if not quote_only:
                        status, selected_build = post(build_path, selection_request)
                        require(status == 200 and selected_build['executionSelectionHash'] == chosen['selectionHash']
                                and selected_build['transaction'] == built['transaction']
                                and selected_build['bindingHash'] == chosen['bindingHash']
                                and selected_build['simulationEvidenceHash'] == digest(selected_replay), str(selected_build))
                    if quote.get('executionSelectionHash'):
                        if not quote_only:
                            audit_router_build(quote, selected_build, True)
                        status, default_replay = post(path, {})
                        require(status == 200 and default_replay == selected_replay, str(default_replay))
                        if not quote_only:
                            status, default_build = post(build_path, {})
                            require(status == 200 and default_build == selected_build, str(default_build))
            if not quote_only:
                status, invalid = post(build_path, {candidate_field: '0' * 64})
                require(status == 422 and invalid['error'] == mismatch, str(invalid))
                if not quote.get('executionSelectionHash') and (not compare or flow == 'suffix'):
                    status, invalid = post(build_path, {})
                    default_error = 'EXECUTION_ADAPTER_UNSUPPORTED' if exact_out else 'INDEPENDENT_SIMULATION_UNAVAILABLE'
                    require(status == 422 and invalid['error'] == default_error, str(invalid))
            if not node:
                expires = quote['validity']['expiresAtMs'] / 1000
                time.sleep(max(0, expires - time.time()) + .05)
                status, invalid = post(build_path, build_request)
                require(status == 409 and invalid['error'] == 'QUOTE_EXPIRED', str(invalid))
            if refresh and compare:
                verified_request = info[key] | {'verification': 'VERIFIED'}
                unified_request = verified_request.copy()
                unified_request['mode'] = unified_request.pop('kind')
                status, verified = post('/v1/quotes', unified_request)
                (output / 'verified-quote.json').write_text(json.dumps(verified) + '\n')
                require(status == 200 and verified['verification']['level'] == 'VERIFIED'
                        and verified['quoteId'] != quote['quoteId']
                        and verified['requestHash'] != quote['requestHash'], str(verified))
                audit_shared_window(verified_request, verified)
                require(verified['quality']['costRanking']['optimizer']['interrupted_candidates'] == 0
                        and 'PRICING_INTERRUPTED' not in verified['quality']['budgetReasons']
                        and verified['quality']['allocationSearch']['evaluations'] == 4,
                        'cache scenario requires four fully priced allocations')
                status, record = post(f"/internal/quotes/{verified['quoteId']}/evidence")
                require(status == 200, str(record))
                proof = record['quote_verification_evidence']
                audit_verified_identity(unified_request, verified, proof, report)
                baseline = proof['nodeSimulation']
                selection_hash = verified.get('executionSelectionHash')
                require(proof.get('executionSelectionHash') == selection_hash
                        and verified['verification'].get('executionSelectionHash') == selection_hash
                        and baseline['sourceStateRoot'] == node[1]
                        and baseline['settlement']['actualInputConsumed'] == verified['consumedIn']
                        and baseline['settlement']['actualBuyAmount'] == verified['grossBuyAmount']
                        and verified['verification']['evidenceId'] == digest(proof), str(record))
                requested_ms = time.time_ns() // 1_000_000
                status, carried = post('/v1/' + endpoint, verified_request)
                (output / 'verified-legacy.json').write_text(json.dumps(carried) + '\n')
                require(status == 200, str(carried))
                check_cached_quote(verified, carried, requested_ms)
                requested_ms = time.time_ns() // 1_000_000
                status, cached = post('/v1/quotes', unified_request)
                (output / 'verified-cached.json').write_text(json.dumps(cached) + '\n')
                require(status == 200, str(cached))
                check_cached_quote(carried, cached, requested_ms)
                burst = None
                if os.environ.get('XONE_VERIFIED_BURST') == '1':
                    burst = verified_burst(post, cached, unified_request, endpoint, verified_request, output)
                verified_build_path = f"/v1/quotes/{verified['quoteId']}/build"
                if not quote_only:
                    status, verified_build = post(verified_build_path, {})
                    require(status == 200 and verified_build['independentExecutionVerified']
                            and verified_build['quoteVerificationEvidenceId'] == verified['verification']['evidenceId']
                            and verified_build['nodeSimulation'] == baseline
                            and verified_build['bindingHash'] == baseline['bindingHash']
                            and verified_build['planHash'] == verified['planHash']
                            and verified_build.get('routeLimits') == proof.get('routeLimits')
                            and proof['transactionCommitment'] == digest([
                                verified_build['transaction'], verified_build.get('transactionContext')
                            ])
                            and verified_build['requiresSignature']
                            and not any(verified_build[field] for field in ('ready', 'signed', 'submitted')),
                            str(verified_build))
                    audit_router_build(verified, verified_build, True)
                verified_simulate_path = f"/v1/quotes/{verified['quoteId']}/simulate"
                if flow == 'dag':
                    # Fetch the same node-backed fixture as VERIFIED pricing.
                    # Only the worker result is part of executionEvidenceHash.
                    alternatives = verified['quality']['costRanking']['sharedAlternativeComparisons']
                    for i, row in enumerate((r for r in alternatives if r['status'] == 'COMPARED'), 1):
                        require(row['flow'] == quality_field, 'unexpected alternative flow')
                        status, replay = post(verified_simulate_path,
                                              {candidate_field: row['candidateHash'], 'checkEvmSimulation': True})
                        require(status == 200, f"VERIFIED alternative HTTP {status}: {replay.get('error')}")
                        envelope = {'quoteId', 'planHash', 'quoteViewId', 'snapshotRef',
                                    candidate_field, 'sharedBasisPlanHash', 'nodeSimulation'}
                        require(replay['verification']['success']
                                and all(replay[k] == verified[k] for k in ('quoteId', 'planHash', 'quoteViewId', 'snapshotRef'))
                                and replay[candidate_field] == row['candidateHash']
                                and replay['sharedBasisPlanHash'] == row['sharedBasisPlanHash']
                                and replay['nodeSimulation']['sourceStateRoot'] == node[1],
                                'VERIFIED alternative context mismatch')
                        actual = digest({k: v for k, v in replay.items() if k not in envelope})
                        expected = row['shared']['executionEvidenceHash']
                        require(actual == expected, f"VERIFIED alternative worker {actual} != {expected}, "
                                f"bundle match={replay['bundleHash'] == verified['costs']['sourceEvidence']['bundleHash']}")
                        (output / f'verified-alternative-{i}.json').write_text(json.dumps(replay) + '\n')
                status, verified_simulation = post(verified_simulate_path, {})
                require(status == 200 and verified_simulation.get('executionSelectionHash') == selection_hash
                        and verified_simulation['quoteVerificationEvidenceId'] == verified['verification']['evidenceId']
                        and verified_simulation['nodeSimulation'] == baseline
                        and proof['transactionCommitment'] == digest([
                            verified_simulation['transaction'], verified_simulation.get('transactionContext')
                        ]), str(verified_simulation))
                if not quote_only:
                    require(verified_build['simulationEvidenceHash'] == digest(verified_simulation)
                            and verified_build['buildHash'] == digest({k: v for k, v in verified_build.items()
                                                                      if k != 'buildHash'}), str(verified_simulation))
                if quote.get('executionSelectionHash'):
                    choice = verified['quality']['costRanking']['executionSelection']
                    require(selection_hash and choice['selectionHash'] == selection_hash
                            and verified['routeKind'] == quote['routeKind']
                            and verified['routes'] == quote['routes']
                            and verified['consumedIn'] == quote['consumedIn']
                            and verified['grossBuyAmount'] == quote['grossBuyAmount']
                            and (quote_only or verified_build['executionSelectionHash'] == selection_hash)
                            and baseline['bindingHash'] == choice['bindingHash'],
                            'verified quote did not promote the independently verified shared plan')
                if selection_hash:
                    selection = verified['quality']['costRanking']['executionSelection']
                    require(verified['verification']['reusedLocalExecution'] == (selection['scope'] != 'GROSS_AMOUNTS'),
                            'completed shared executions must be reused for independent validation')
                    verification_search = verified['quality']['verifiedExecutionSearch']
                    verified_attempt = verification_search['attempts'][-1]
                    require(verified_attempt['status'] == 'VERIFIED' and verified_attempt['kind'] == 'SHARED'
                            and verified_attempt['candidateHash'] == verified['quality']['costRanking']['executionSelection']['candidateHash']
                            and verified_attempt['planHash'] == verified['planHash']
                            and len(verification_search['attempts']) <= verification_search['eligibleAttempts']
                            <= verified['searchPolicyLimits']['maxVerifiedQuoteExecutions'],
                            'verification attempts do not bind the selected plan or exceed their cap')
                    if not quote_only:
                        status, explicit_build = post(verified_build_path, {'executionSelectionHash': selection_hash})
                        require(status == 200 and explicit_build == verified_build, str(explicit_build))
                else:
                    ranking = verified['quality']['costRanking']
                    selected_execution = ranking.get('candidateExecutions', {}).get(verified['planHash']) or {}
                    reused = selected_execution.get('verification', {}).get('success', False)
                    require(verified['verification']['reusedLocalExecution'] == reused,
                            'the selected ordered execution must be reused when already completed')
                if not quote_only:
                    (output / 'verified-build.json').write_text(json.dumps(verified_build) + '\n')
                (output / 'verified-evidence.json').write_text(json.dumps(proof) + '\n')
                (output / 'verified-simulation.json').write_text(json.dumps(verified_simulation) + '\n')
                audit = dict(request=unified_request, legacyEndpoint='/v1/' + endpoint,
                             quoteHash=digest(verified), legacyHash=digest(carried), cachedHash=digest(cached),
                             evidenceId=digest(proof), quoteId=verified['quoteId'], rejections=[])
                if burst:
                    audit['verifiedBurst'] = burst
            if rewind:
                rewind()
                if refresh and compare:
                    probes = [('/v1/quotes', unified_request), ('/v1/' + endpoint, verified_request)]
                    if not quote_only:
                        probes.append((verified_build_path, {}))
                    for destination, body in [*probes, (verified_simulate_path, {})]:
                        status, invalid = post(destination, body)
                        require(status == 409 and invalid['error'] == 'SNAPSHOT_REORGED'
                                and 'quoteId' not in invalid and 'transaction' not in invalid, str(invalid))
                        audit['rejections'].append(dict(path=destination, status=status, response=invalid))
                for destination in destinations:
                    for selected in requests:
                        status, invalid = post(destination, selected | {'checkEvmSimulation': True})
                        require(status == 409 and invalid['error'] == 'EVM_NODE_SIMULATION_REORGED', str(invalid))
            if node:
                status, evidence = post(f"/internal/quotes/{quote['quoteId']}/evidence")
                require(status == 200 and evidence['shared_node_evidence'] == {
                    candidate['candidateHash']: dict(kind=quality_field, simulationEvidenceHash=digest(checked),
                                                     transactionCommitment=digest(checked['transaction']),
                                                     nodeSimulation=observed)
                }, str(evidence))
            (output / 'simulation.json').write_text(json.dumps(replay) + '\n')
            if not quote_only:
                (output / 'build.json').write_text(json.dumps(built) + '\n')
            if refresh and compare:
                if quote_only:
                    audit.update(quoteOnly=True, requestPaths=paths, simulationHash=digest(verified_simulation))
                (output / 'unified-verification.json').write_text(json.dumps(audit, indent=2) + '\n')
            summary = dict(passed=True, quoteOnly=True) if quote_only else dict(passed=True, scenarios=7 if compare else 6)
            (output / 'report.json').write_text(json.dumps(summary) + '\n')
        finally:
            process.terminate()
            process.wait(timeout=10)


def run_shared_geth(binary, source, output, node, flow, cancun, refresh, bank_dir, modes, interrupted=False, *,
                    quote_only=False):
    report = json.loads(source.read_bytes())
    if refresh:
        require('orderedExecutor' in report['binding'], 'VERIFIED comparison requires an ordered executor')
    with shared_geth_bank(node, report, bank_dir, cancun, refresh) as (bank, endpoint, state_root, rpc):
        def rewind():
            rpc('debug_setHead', ['0x1'])
            require(rpc('eth_getBlockByNumber', ['0x2', False]) is None, 'Geth execution block rewind')

        for exact_out in modes:
            key = 'exact-out' if exact_out else 'exact-in'
            shared_flow_scenario(binary, bank, report, output / key, flow=flow, exact_out=exact_out,
                                 node=(endpoint, state_root), rewind=rewind if refresh or exact_out else None,
                                 refresh=refresh, interrupted=interrupted, quote_only=quote_only)


if __name__ == '__main__' and sys.argv[1:2] in (
        ['--shared-geth'], ['--shared-geth-cancun'], ['--shared-geth-refresh'], ['--shared-geth-interrupted']):
    flow = sys.argv[2]
    require(flow in ('prefix', 'suffix', 'dag'), 'Unsupported shared flow')
    quote_only = sys.argv[3:4] == ['--quote-only']
    require(not quote_only or (sys.argv[1] == '--shared-geth-refresh' and flow == 'dag'),
            '--quote-only requires --shared-geth-refresh dag')
    binary, bank, output, node = (Path(arg).resolve() for arg in sys.argv[4 if quote_only else 3:])
    summary = dict(passed=True, amount_modes=2)
    interrupted = sys.argv[1] == '--shared-geth-interrupted'
    if sys.argv[1] == '--shared-geth-refresh' or interrupted:
        # Rewinding removes block 2. Start from the original input for each mode.
        run_shared_geth(binary, bank, output, node, flow, True, True, output, (False,), interrupted, quote_only=quote_only)
        run_shared_geth(binary, bank, output, node, flow, True, True, output / 'exact-out-bank', (True,), interrupted,
                        quote_only=quote_only)
        summary['unified'] = {key: json.loads((output / key / 'unified-verification.json').read_bytes())
                              for key in ('exact-in', 'exact-out')}
    else:
        run_shared_geth(binary, bank, output, node, flow, sys.argv[1] == '--shared-geth-cancun',
                        False, output, (False, True))
    (output / 'report.json').write_text(json.dumps(summary) + '\n')
elif __name__ == '__main__' and sys.argv[1:2] == ['--shared-suffix']:
    binary, bank, output = map(lambda arg: Path(arg).resolve(), sys.argv[2:])
    report = json.loads(bank.read_bytes())
    shared_flow_scenario(binary, bank, report, output)
    if 'orderedExecutor' in report['binding']:
        modes = ('budget', 'stale', 'missing-executor')
        for mode in modes:
            shared_flow_scenario(binary, bank, report, output / mode, mode)
        (output / 'report.json').write_text(json.dumps(dict(passed=True, scenarios=1 + len(modes))) + '\n')
elif __name__ == '__main__' and sys.argv[1:2] in (['--shared-prefix'], ['--shared-dag']):
    binary, bank, output = map(lambda arg: Path(arg).resolve(), sys.argv[2:])
    report = json.loads(bank.read_bytes())
    flow = sys.argv[1].removeprefix('--shared-')
    for exact_out in (False, True):
        key = 'exact-out' if exact_out else 'exact-in'
        shared_flow_scenario(binary, bank, report, output / key, flow=flow, exact_out=exact_out)
    if 'orderedExecutor' in report['binding']:
        for mode in ['budget', 'stale', 'missing-executor']:
            shared_flow_scenario(binary, bank, report, output / mode, mode, flow=flow, exact_out=True)
    (output / 'report.json').write_text(json.dumps(dict(
        passed=True, amount_modes=2, fee_comparison='orderedExecutor' in report['binding']
    )) + '\n')
elif __name__ == '__main__':
    wrapping = sys.argv[1:2] == ['--wrap']
    binary, bank, output = map(lambda arg: Path(arg).resolve(), sys.argv[2:] if wrapping else sys.argv[1:])
    report = json.loads(bank.read_bytes())
    for mode in (['wrap', 'wrap-expired', 'wrap-approval', 'wrap-approval-expired', 'wrap-reset', 'wrap-reset-expired','wrap-router-approval','wrap-router-approval-expired','wrap-router-reset','wrap-router-reset-expired'] if wrapping else ['priced', 'budget', 'stale', 'missing-executor', 'approval', 'approval-expired', 'reset-approval', 'reset-approval-expired']):
        scenario(binary, bank, report, output / mode, mode)
    (output / 'report.json').write_text(json.dumps(dict(passed=True, scenarios=20 if wrapping else 16)) + '\n')
