"""Check the strict zero-fee bound in token atoms against independent V2 math."""

from candidate_cost_http import check_adjusted_quote, check_fee
from evm_dynamic_fee_http import require
from native_valuation_vectors import digest


def _paths(case, request):
    """Enumerate the direct pool and all simple two-hop paths in the fixture."""
    sell, buy = request['sellToken'], request['buyToken']
    exact = request['kind'] == 'EXACT_OUT'
    require(exact or request['kind'] == 'EXACT_IN', 'Unknown quote mode')
    graph = {}
    for p in case['pools']:
        require(p['protocol'] == 'uniswap-v2-complete' and
                (p['fee_numerator'], p['fee_denominator']) == (3, 1000), 'Unexpected V2 fee')
        for i in (0, 1):
            graph.setdefault(p[f'token{i}'], []).append((p, i))

    paths = {}
    for first, i in graph[sell]:
        mid = first[f'token{1-i}']
        if mid == buy:
            paths.setdefault(1, []).append([(first, i)])
        elif mid != sell:
            for second, j in graph[mid]:
                if second[f'token{1-j}'] == buy:
                    paths.setdefault(2, []).append([(first, i), (second, j)])
    require([len(paths.get(n, [])) for n in (1, 2)] == [1, 1], 'Expected two V2 paths')
    result = []
    for n in (1, 2):
        legs, = paths[n]
        amount = int(request['buyAmount' if exact else 'sellAmount'])
        amounts = [str(amount)]
        for p, i in reversed(legs) if exact else legs:
            x, y = int(p[f'reserve{i}']), int(p[f'reserve{1-i}'])
            require(x > 0 and y > 0 and amount > 0 and (not exact or y > amount),
                    'Invalid V2 liquidity')
            if exact:
                amount = x * amount * 1000 // ((y - amount) * 997) + 1
            else:
                amount = 997 * amount * y // (1000 * x + 997 * amount)
            amounts.append(str(amount))
        edges = [dict(pool_id=p['pool_id'], protocol=p['protocol'], zero_for_one=i == 0,
                      to=p[f'token{1-i}']) for p, i in legs]
        result.append((edges, amounts[::-1] if exact else amounts))
    return result


def _boundary(case, request, q, delta):
    require(type(delta) is int and delta in (-1, 0, 1), 'Expected a one-atom boundary')
    (_, direct), (edges, amounts) = _paths(case, request)
    exact = request['kind'] == 'EXACT_OUT'
    gap = int(direct[0]) - int(amounts[0]) if exact else int(amounts[-1]) - int(direct[-1])
    require(gap > 1, 'Two-hop path must have a strict gross advantage')
    require(q['kind'] == request['kind'] and q['chainKey'] == request['chainKey']
            and q['refund'] == '0' and len(q['routes']) == 1, 'Wrong request or route count')
    route = q['routes'][0]
    path = route if exact else route['path']
    require(path['tokens'] == [request['sellToken']] + [e['to'] for e in edges]
            and path['edges'] == edges
            and q['consumedIn'] == route['amount_in'] == path['amount_in'] == amounts[0]
            and q['grossBuyAmount'] == route['amount_out'] == path['amount_out'] == amounts[-1],
            'Two-hop quote differs from V2 replay')
    if exact:
        require(path['amounts'] == amounts and q['requiredSellAmount'] == amounts[0]
                and q['buyAmount'] == amounts[-1] and q['inputBudget'] == request['maxSellAmount']
                and int(q['unusedInputBudget']) == int(q['inputBudget']) - int(amounts[0]) >= 0,
                'Wrong exact output legs or budget')
    else:
        require(q['sellAmount'] == amounts[0], 'Wrong exact input')
    return direct, amounts, gap


def boundary_rate(case, request, calibration_quote, delta):
    _, _, gap = _boundary(case, request, calibration_quote, delta)
    rank = calibration_quote['quality']['costRanking']
    selected = rank['candidateExecutions'][calibration_quote['planHash']]
    debit = int(selected['costs']['payerNetNativeDebit'])
    require(selected == rank['selectedExecution'] and debit > 0, 'Invalid calibration debit')
    return gap + delta, debit


def check_boundary(case, request, book, quote, delta):
    q = quote
    direct, amounts, gap = _boundary(case, request, q, delta)
    exact = request['kind'] == 'EXACT_OUT'
    side = 'sell' if exact else 'buy'
    token = request[side + 'Token']
    price, = (p['observation'] for p in book['prices'] if p['observation']['token'] == token)
    revision = price.get('publication_revision', 0)
    book_hash = digest(book)
    quality, costs = q['quality'], q['costs']
    rank = quality['costRanking']
    opt, plans = rank['optimizer'], rank['candidateExecutions']
    pruned = int(delta < 0)
    require(quality['budgetExhausted'] is False and quality['budgetReasons'] == []
            and rank['simulationBudgetExhausted'] is False and rank['simulationDeadlineHit'] is False
            and rank['simulationAttemptDeadlineHits'] == opt['interrupted_candidates']
            == opt['execution_rejected_candidates'] == opt['unavailable_candidates'] == 0,
            'Pruning confused with an interrupted or rejected comparison')
    require(opt['evaluated_candidates'] == 2 and opt.get('zero_fee_dominated_candidates', 0) == pruned
            and rank['simulationAttempts'] == opt['priced_candidates'] == len(plans) == 2 - pruned
            and len({p['bindingHash'] for p in plans.values()}) == len(plans),
            'Incorrect strict zero-fee pruning')
    selected = q['planHash']
    source = costs['sourceEvidence']
    require(selected == rank['selectedPlanHash'] == costs['selectedPlanHash'] and selected in plans
            and plans[selected] == rank['selectedExecution']
            and all(source[k] == q[k] for k in ('planHash', 'quoteViewId', 'snapshotRef'))
            and all(source[k] == plans[selected][k] for k in ('bindingHash', 'bundleHash', 'workerHash'))
            and costs['transactionEconomics'] == plans[selected]['costs']['transactionEconomics'],
            'Detached candidate evidence')
    require(rank['costAdjustmentApplied'] is True and opt['cost_adjustment_applied'] is True
            and costs['completeQuoteCosts'] is False and rank['productionVerified'] is False
            and q['verification']['success'] is False, 'Wrong local fee coverage')
    scores = {}
    for key, candidate in plans.items():
        expected = amounts if key == selected else direct
        result, economics = candidate['outcome'], candidate['costs']['transactionEconomics']
        require(candidate['quoteKind'] == q['kind'] and candidate['verification']['success'] is True
                and result['actual_input_consumed'] == expected[0]
                and result['actual_buy_amount'] == expected[-1], 'Candidate differs from V2 replay')
        require(all(row['priceBookHash'] == book_hash and row['publicationRevision'] == revision
                    for row in (rank, source, economics)), 'Wrong candidate price')
        fees = {s: check_fee(candidate, book, request, s, 'priced') for s in ('buy', 'sell')}
        base = expected[0] if exact else expected[-1]
        scores[key] = int(base) + (fees[side] if exact else -fees[side])
        if key == selected:
            require(fees[side] == gap + delta and int(price['token_atoms']) *
                    int(candidate['costs']['payerNetNativeDebit']) == fees[side] * int(price['native_atoms']),
                    'Calibrated price missed the atom boundary')
            check_adjusted_quote(q, request, base, fees[side], case['fixture']['execution_environment']['timestamp'], True)
    score = scores[selected]
    require(score == (min if exact else max)(scores.values())
            and opt['signed_objective_token_units'] == str(score)
            and opt['selected_cost_token_units'] == str(gap + delta)
            and costs['rankingObjective'] == dict(token=token, feeAtoms=str(gap + delta),
                signedAmountAtoms=str(score), chainFeeCompleteness='LOCAL_EVM_ONLY'),
            'Wrong boundary objective')
    return dict(kind=q['kind'], delta=delta, gross_advantage=str(gap), fee=str(gap + delta),
                direct_amounts=direct, two_hop_amounts=amounts, objective=str(score),
                pruned=pruned, priced=len(plans), quote_id=q['quoteId'], price_book_hash=book_hash)
