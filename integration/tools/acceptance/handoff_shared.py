"""Reconcile recorded Geth DAG executions. This does not attest a live block."""
from hashlib import sha256
from pathlib import Path

from grid_parity import read, require
from native_valuation_vectors import digest
from ordered_split_http import audit_router_build, audit_verified_identity
from joint_quote_window import GRID_EDGE_POLICIES, integer, quote_quality


def _words(values):
    return '0x' + ''.join(f'{value:064x}' for value in values)


def _check_steps(bank, request, quote, simulation, execution_time):
    """The fixture's prefix and suffix each execute once across two branches."""
    binding = bank['binding']
    pools = {p['pool_id']: p for p in binding['pools']}
    accounts = {a['address']: a for a in bank['executionBank']['accounts']}
    steps = quote['routes']
    require(len(steps) == len(pools) == len(binding['pools']) == 5
            and len(accounts) == len(bank['executionBank']['accounts'])
            and len(steps[-1]['inputFromSteps']) == 2
            and sum(0 in step['inputFromSteps'] for step in steps) == 2, 'shared DAG topology')
    observations = simulation['outcome']['observations']
    exact = request['mode'] == 'EXACT_OUT'
    used = set()
    calldata = [int(exact), *(int(request[k], 16) for k in ('recipient', 'sellToken', 'buyToken')),
                int(quote.get('maxSellAmount', quote['consumedIn'])), int(quote['minBuyAmount']),
                quote['validity']['expiresAtMs'] // 1000, 8 * 32, len(steps)]
    for i, step in enumerate(steps):
        edge, = step['edges']
        address = edge['pool_id']
        pool, account = pools[address], accounts[address]
        swap = pool['v2']['swap']
        reserve = [int(pool['reserve0']), int(pool['reserve1'])]
        stamp = swap['block_timestamp_last']
        storage = {int(v['slot'], 16): int(v['value'], 16) for v in account['storage']}
        require(address not in used and step['poolStateFromSteps'] == []
                and account['exists'] is True and len(storage) == len(account['storage'])
                and sha256(bytes.fromhex(account['code'][2:])).hexdigest() == pool['v2']['code_sha256']
                and swap['bank_block_hash'] == binding['block']['hash']
                and swap['raw_balance0'] == pool['reserve0'] and swap['raw_balance1'] == pool['reserve1']
                and storage[8] == reserve[0] + (reserve[1] << 112) + (stamp << 224)
                and storage[12] == 1 and swap['unlocked'] is True
                and (pool['fee_numerator'], pool['fee_denominator']) == (3, 1000), 'DAG pool state')
        used.add(address)
        direction = int(not edge['zero_for_one'])
        source, dest = pool[f'token{direction}'], pool[f'token{1-direction}']
        require(edge['to'] == dest and (i or source == request['sellToken'])
                and all(0 <= j < i and steps[j]['edges'][0]['to'] == source for j in step['inputFromSteps']),
                'DAG token order')
        dx, dy = int(step['amountIn']), int(step['amountOut'])
        x, y = reserve[direction], reserve[1-direction]
        require(dx > 0 and 0 < dy < y, 'DAG fill')
        if exact:
            require(dx == 1000*x*dy // (997*(y-dy)) + 1, 'DAG inverse amount')
        else:
            require(dy == 997*dx*y // (1000*x + 997*dx), 'DAG forward amount')
        # The ExactIn terminal step takes the realized output under the global minimum.
        calldata.extend([int(source, 16), int(dest, 16), dx, dy if exact or i < len(steps)-1 else 0])
        for phase, timestamp in [('getReserves()', stamp), ('pair_reserves_after', execution_time)]:
            row, = (r for r in observations if r['target'] == address and r['phase'] == phase)
            require(row['output'] == _words([*reserve, timestamp]), 'DAG observed reserves')
            if phase == 'getReserves()':
                reserve[direction] += dx
                reserve[1-direction] -= dy
    tx = simulation['transaction']
    require(tx == dict(chain_key=request['chainKey'], to=binding['executor']['target'],
                       value='0', data='0x6dce4fca' + _words(calldata)[2:], **{'from': request['caller']})
            and simulation['splitExecutor'] == binding['executor']
            and simulation['executor'] == binding['executor']['router'], 'DAG calldata or executor')


def _check_execution(quote, proof, simulation, build):
    node = proof['nodeSimulation']
    outcome = simulation['outcome']
    execution, settlement = outcome['execution'], node['settlement']
    selection = quote['quality']['costRanking']['executionSelection']
    evidence_id = digest(proof)
    require(evidence_id == quote['verification']['evidenceId'] == simulation['quoteVerificationEvidenceId']
            and all(simulation[k] == quote[k] for k in ('quoteId', 'quoteViewId', 'snapshotRef', 'planHash',
                                                        'executionSelectionHash'))
            and simulation['quoteKind'] == quote['kind']
            and simulation['sharedDagCandidateHash'] == selection['candidateHash']
            and simulation['sharedBasisPlanHash'] == selection['sharedBasisPlanHash']
            and simulation['executionSelectionHash'] == proof['executionSelectionHash']
            == quote['verification']['executionSelectionHash']
            and simulation['nodeSimulation'] == node
            and simulation['bindingHash'] == node['bindingHash'] == selection['bindingHash']
            and digest([simulation['transaction'], simulation['transactionContext']]) == proof['transactionCommitment']
            and simulation['bundleHash'] == proof['bundleHash'] and simulation['workerHash'] == proof['workerHash']
            and simulation['authority'] == 'PROVIDED_LOCAL_STATE' and simulation['verified'] is False,
            'DAG simulation identity')
    if build is not None:
        audit_router_build(quote, build, True)
        require(all(build[k] == simulation[k] for k in (
                'quoteId', 'quoteKind', 'quoteViewId', 'snapshotRef', 'planHash', 'sharedBasisPlanHash',
                'sharedDagCandidateHash', 'executionSelectionHash', 'bindingHash', 'bundleHash', 'transaction',
                'transactionContext', 'quoteVerificationEvidenceId', 'nodeSimulation', 'costs', 'authority'))
                and build['transactionCommitment'] == proof['transactionCommitment']
                and build['simulationEvidenceHash'] == digest(simulation)
                and build['buildHash'] == digest({k: v for k, v in build.items() if k != 'buildHash'}),
                'DAG build identity')
        require(build['independentExecutionVerified'] is True and build['requiresSignature'] is True
                and all(build[k] is False for k in ('ready', 'signed', 'submitted', 'verified'))
                and build['blockers'] == ['LIVE_STATE_AND_COMPLETE_CHAIN_FEE_VALIDATION_REQUIRED'],
                'DAG local build authority')
    require(simulation['verification']['success'] is True and outcome['matches_plan'] is True
            and execution['status'] == 'SUCCESS' and execution['gas_used'] == node['gasUsed']
            and execution['output'] == node['returnData'] and execution['logs_hash'] == node['logsHash']
            and outcome['receipt_hash'] == node['localReceiptHash']
            and outcome['actual_input_consumed'] == settlement['actualInputConsumed'] == quote['consumedIn']
            and outcome['actual_buy_amount'] == settlement['actualBuyAmount'] == quote['grossBuyAmount'],
            'DAG receipt')
    for stem, prefix, amount, sign in [('caller_sell', 'callerSell', 'consumedIn', -1),
                                       ('recipient_buy', 'recipientBuy', 'grossBuyAmount', 1)]:
        before, after = (outcome['balances'][stem + '_' + side] for side in ('before', 'after'))
        require(before == settlement[prefix + 'Before'] and after == settlement[prefix + 'After']
                and int(after) - int(before) == sign * int(quote[amount]), 'DAG balance delta')


def verify_dag_allocation(quote):
    # All four ordered grid plans were tried, but two off-grid plans remain.
    # The selected DAG consists of execution steps, not ordered grid legs.
    quality, limits = quote['quality'], quote['searchPolicyLimits']
    search = quality['allocationSearch']
    if limits['policyVersion'] in GRID_EDGE_POLICIES or 'allocationLimitHit' in search:
        require(search.get('allocationLimitHit') is True, 'DAG allocation limit')
    require(search['evaluations'] == search['maxEvaluations'] == limits['maxAllocationEvaluations']
            == search['gridPlanCountLowerBound'] == 4
            and search['gridParts'] == limits['splitParts'] == 2
            and search['gridPlanCountExact'] is True and search['exhaustiveWithinGrid'] is True
            and search['singleRouteEvaluations'] == search['gridRefinementEvaluations'] == 2
            and search.get('offGridPending') == 2 and search['unattemptedSingleRoutes'] == 0
            and 'offGridEvaluations' not in search and 'selectedOutsideGrid' not in search
            and search['refinementDeadlineHit'] is False and search['budgetExhausted'] is True
            and quality['budgetExhausted'] is True and 'ALLOCATION_LIMIT' in quality['budgetReasons'],
            'DAG allocation coverage')


def _check_cache(load, label, unified, quote, endpoint):
    # The collector's live check uses the current clock. For a replay, bind the
    # age to the archived response and its deadline instead. Only age may vary.
    timestamp = integer(quote['snapshotRef']['block']['timestamp_ms'])
    expires = integer(quote['validity']['expiresAtMs'])
    age = integer(quote['stateAgeMs'])
    require(unified['legacyEndpoint'] == endpoint and quote['finality'] == 'UNKNOWN'
            and quote['validity']['maxBlock'] is None
            and all(quote[key] is None for key in ('observedHead', 'observedAtMs', 'stateAgeBlocks')),
            'DAG cache endpoint or finality')

    def observed(response, pin, earliest):
        at = timestamp + integer(response['stateAgeMs'])
        require(earliest <= at < expires and pin == digest(response)
                and digest(response | {'stateAgeMs': age}) == unified['quoteHash'],
                'DAG cache identity or age')
        return at

    carried = load(label + '/verified-legacy.json')
    cached = load(label + '/verified-cached.json')
    legacy_at = observed(carried, unified['legacyHash'], timestamp + age)
    cached_at = observed(cached, unified['cachedHash'], legacy_at)
    try:
        responses = load(label + '/verified-burst.json')
    except FileNotFoundError:
        require('verifiedBurst' not in unified, 'missing DAG burst responses')
        return
    require('verifiedBurst' in unified, 'undeclared DAG burst responses')
    burst = unified['verifiedBurst']
    samples = burst['samples']
    require(isinstance(responses, list) and isinstance(samples, list)
            and len(responses) == len(samples) == 4, 'DAG burst count')
    starts, ends = [], []
    for path, sample, response in zip(['/v1/quotes', endpoint] * 2, samples, responses, strict=True):
        start, end = integer(sample['startNs']), integer(sample['endNs'])
        latency = integer(sample['latencyNs'], 1)
        requested = integer(sample['requestedAtMs'], cached_at)
        require(sample['path'] == path and integer(sample['status']) == 200 and end - start == latency,
                'DAG burst endpoint or timing')
        at = observed(response, sample['quoteHash'], requested)
        # The request timestamp is truncated to whole milliseconds.
        require(at - requested <= (latency + 999_999) // 1_000_000, 'DAG burst response time')
        starts.append(start)
        ends.append(end)
    require(min(ends) - max(starts) == integer(burst['overlapNs'], 1), 'DAG burst overlap')


def _mode(load, label, policy, quote_only):
    exact = label == 'exact-out'
    prefix = 'exact-out-bank/' if exact else ''
    bank, headers = load(prefix + 'bank.json'), load(prefix + 'headers.json')
    source, execution = headers['source'], headers['execution']
    binding = bank['binding']
    unified, quote, proof, simulation = (load(label + '/' + name + '.json') for name in (
        'unified-verification', 'verified-quote', 'verified-evidence', 'verified-simulation'))
    require(unified.get('quoteOnly', False) is quote_only, 'DAG archive scope')
    build = None if quote_only else load(label + '/verified-build.json')
    request = unified['request']
    block = quote['snapshotRef']['block']
    expires = quote['validity']['expiresAtMs']
    require(request['mode'] == ('EXACT_OUT' if exact else 'EXACT_IN') and request['verification'] == 'VERIFIED'
            and request['chainKey'] == 'evm:1337' and request['slippageBps'] == 50
            and all(request[k] == binding[k] for k in ('caller', 'recipient'))
            and quote['routeKind'] == 'SHARED_DAG' and quote['searchPolicyLimits']['policyVersion'] == policy
            and unified['quoteHash'] == digest(quote) and unified['quoteId'] == quote['quoteId']
            and unified['evidenceId'] == digest(proof), 'DAG request, policy or identity')
    verify_dag_allocation(quote)
    tx_time = int(execution['timestamp'], 16)
    require(block == binding['block'] and block['hash'] == source['hash'] == execution['parentHash']
            and block['parent_hash'] == source['parentHash'] and block['number_or_slot'] == int(source['number'], 16)
            and block['timestamp_ms'] == int(source['timestamp'], 16)*1000
            and int(execution['number'], 16) == block['number_or_slot'] + 1
            and execution['hash'] == proof['nodeSimulation']['executionContextBlockHash']
            and source['stateRoot'] == proof['nodeSimulation']['sourceStateRoot']
            and tx_time == bank['executionBank']['runs'][0]['execution_environment']['timestamp']
            and block['timestamp_ms'] <= tx_time*1000 <= expires
            and block['timestamp_ms'] + quote['stateAgeMs'] < expires, 'DAG execution block or deadline')
    spent, bought = int(quote['consumedIn']), int(quote['grossBuyAmount'])
    if exact:
        require(str(bought) == request['buyAmount'] == quote['minBuyAmount']
                and int(quote['maxSellAmount']) == min(int(request['maxSellAmount']), (spent*10050+9999)//10000),
                'DAG input limit')
    else:
        require(str(spent) == request['sellAmount'] and int(quote['minBuyAmount']) == bought*9950//10000,
                'DAG output limit')
    audit_verified_identity(request, quote, proof, bank)
    # Use the archived response time. The rewind has already made the quote unusable.
    observed = block['timestamp_ms'] + quote['stateAgeMs']
    quote_quality(dict(request, kind=request['mode']), quote, dict(clock_skew_ms=0, max_snapshot_age_ms=observed),
                  observed)
    _check_steps(bank, request, quote, simulation, tx_time)
    _check_execution(quote, proof, simulation, build)
    base = '/v1/quotes/' + quote['quoteId']
    paths = ['/v1/quotes', '/v1/quote-exact-out' if exact else '/v1/quote']
    if quote_only:
        fast = load(label + '/quote.json')
        endpoints = set(paths)
        for q in (fast, quote):
            endpoints.update(('/v1/quotes/' + q['quoteId'] + '/simulate', '/internal/quotes/' + q['quoteId'] + '/evidence'))
        require(fast['quoteId'] != quote['quoteId'] and fast['kind'] == quote['kind']
                and set(unified['requestPaths']) == endpoints and unified['simulationHash'] == digest(simulation),
                'DAG quote-only evidence')
    else:
        paths.append(base + '/build')
    paths.append(base + '/simulate')
    _check_cache(load, label, unified, quote, paths[1])
    require(unified['rejections'] == [dict(path=p, status=409, response=dict(error='SNAPSHOT_REORGED'))
                                      for p in paths], 'DAG invalidation after rewind')
    return dict(quoteId=quote['quoteId'], planHash=quote['planHash'], executionBindingHash=quote['executionBindingHash'],
                transactionCommitment=proof['transactionCommitment'], **({} if quote_only else dict(buildHash=build['buildHash'])),
                evidenceId=digest(proof), expiresAtMs=expires, sourceBlock=block['hash'],
                executionBlock=execution['hash'], steps=len(quote['routes']), ready=False)


def verify_shared(dag_dir: Path, policy: str, *, quote_only=False) -> dict:
    files = {}

    def load(name):
        data, files[name] = read(dag_dir / name)
        return data

    try:
        if quote_only:
            require(not any((dag_dir / label / name).exists() for label in ('exact-in', 'exact-out')
                            for name in ('build.json', 'verified-build.json')), 'DAG unexpected build')
        modes = {label: _mode(load, label, policy, quote_only) for label in ('exact-in', 'exact-out')}
    except (OSError, KeyError, TypeError, IndexError, RuntimeError, ValueError, ArithmeticError) as exc:
        raise ValueError(f'shared DAG: {exc}') from exc
    return dict(policy=policy, modes=modes, files=files, **({'quote_only': True} if quote_only else {}))
