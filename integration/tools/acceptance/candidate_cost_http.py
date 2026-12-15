#!/usr/bin/env python3
"""Normal per-candidate local worker ranking with independent original execution."""
import argparse
import copy
from decimal import Decimal, localcontext
from fractions import Fraction
import json
from math import ceil, floor
import os
from pathlib import Path
import signal
import subprocess
import time
import urllib.error
import urllib.request
from evm_dynamic_fee_http import ROOT, check_cached_quote, require, sha
from native_valuation_http import prepare
from native_valuation_vectors import digest, sign


def assert_objective_bound(quote, request, pools, exact):
    sell, buy = request['sellToken'], request['buyToken']

    # Compose each path's unrounded V2 exchange as r*x/(1+c*x).
    def curves(token, visited, rate, curvature):
        if token == buy:
            yield rate, curvature
            return
        if len(visited) == 4:
            return
        for pool in pools:
            if pool['token0'] == token:
                target, debit, credit = pool['token1'], pool['reserve0'], pool['reserve1']
            elif pool['token1'] == token:
                target, debit, credit = pool['token0'], pool['reserve1'], pool['reserve0']
            else:
                continue
            if target not in visited:
                require(pool['token_behavior'] == 'standard' and
                        (pool['fee_numerator'], pool['fee_denominator']) == (3, 1000),
                        'Bound test requires standard V2 transfers and fees')
                factor = Fraction(997, 1000 * int(debit))
                yield from curves(target, visited | {target}, rate * factor * int(credit),
                                  curvature + rate * factor)

    paths = sorted(curves(sell, {sell}, Fraction(1), Fraction(0)))
    require(len(paths) == 2, 'Bound test graph changed')
    (other, _), (rate, curvature) = paths
    amount = int(request['buyAmount' if exact else 'sellAmount'])
    # In this corpus the faster path dominates even at the full fill. Solve
    # the marginal price directly, independently of the router's binary search.
    fill = amount / (rate - curvature * amount) if exact else amount
    parts = 1 << 20
    lower = floor(parts / (1 + curvature * fill) ** 2)
    require(0 < lower < parts and rate * lower / parts > other,
            'Second path contributes to the marginal-price envelope')

    # The tangent with slope s has intercept r/c*(1-sqrt(s/r))^2.
    # Evaluate both adjacent prices at high precision before rounding to atoms.
    with localcontext() as context:
        context.prec = 96
        capacity = rate / curvature
        bounds = []
        for index in (lower, lower + 1):
            fraction = Decimal(index) / parts
            slope = fraction * rate.numerator / rate.denominator
            intercept = (Decimal(capacity.numerator) / capacity.denominator
                         * (1 - fraction.sqrt()) ** 2)
            bounds.append((amount - intercept) / slope if exact else slope * amount + intercept)
        limit = ceil(max(bounds)) if exact else floor(min(bounds))
    if exact:
        gap = int(quote['requiredSellAmount']) - limit
    else:
        gap = limit - int(quote['grossBuyAmount'])
    require(gap >= 0 and quote['quality']['objectiveBound'] == dict(
        scope='RETAINED_STANDARD_V2_PATHS_AT_SNAPSHOT',
        objective='REQUIRED_INPUT_LOWER_BOUND' if exact else 'GROSS_OUTPUT_UPPER_BOUND',
        candidatePaths=len(paths), limitAtoms=str(limit), gapAtoms=str(gap),
    ), 'Quote bound differs from independent V2 curve envelope')


def check_fee(execution, book, request, side, mode):
    economics = execution['costs']['transactionEconomics']
    price = next((p['observation'] for p in book['prices']
                  if p['observation']['token'] == request[side + 'Token']), None)
    if price is None:
        reason = 'AUTHORIZED_TOKEN_PRICE_UNAVAILABLE'
    elif mode in ('stale', 'future'):
        reason = 'NATIVE_VALUATION_TIME'
    else:
        debit = int(execution['costs']['payerNetNativeDebit'])
        fee = ceil(Fraction(debit * int(price['token_atoms']), int(price['native_atoms'])))
        if fee < 2**256:
            require(economics[side + 'TokenFee'] == str(fee), f'{side} fee conversion differs')
            return fee
        reason = 'AMOUNT_OVERFLOW'
    require(economics.get(side + 'TokenFee') is None and economics[side + 'UnavailableReason'] == reason,
            f'{side} price availability changed')
    return None


def check_adjusted_quote(quote, request, base, fee, timestamp, applied):
    """Use the independently settled amount and priced payer debit, not the ranking score."""
    exact = quote['kind'] == 'EXACT_OUT'
    require(quote['netSellAmountEstimate' if exact else 'netBuyAmountEstimate'] is None,
            'Local execution fees cannot establish complete net amounts')
    require(quote['consumedIn' if exact else 'grossBuyAmount'] == base,
            'Fee adjustment does not use actual settlement')
    if fee is None:
        reason = quote['costs']['transactionEconomics']['sellUnavailableReason' if exact else 'buyUnavailableReason']
        require(quote['feeAdjustedAmount'] is None and reason and quote['unavailableReason'] == reason,
                'Missing target price must keep the selected fee conversion unavailable')
        return
    expected = dict(token=request['sellToken' if exact else 'buyToken'], baseAtoms=base,
                    feeAtoms=str(fee), signedAmountAtoms=str(int(base) + (fee if exact else -fee)),
                    chainFeeCompleteness='LOCAL_EVM_ONLY', rankingApplied=applied,
                    valuationTimestampMs=timestamp * 1000)
    require(quote['unavailableReason'] == 'COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE'
            and quote['feeAdjustedAmount'] == expected
            and quote['feeAdjustedAmount']['rankingApplied'] is applied,
            f'Wrong partial fee adjustment: {quote["feeAdjustedAmount"]} expected {expected}')


def boundary_ttl_ms(now_seconds):
    # Crossing a zero low byte of the encoded deadline changes calldata gas.
    # Reserve 30s for startup and 4 x 15s for calibration and boundary quotes.
    until_zero = (-(now_seconds + 60)) % 256
    return 160_000 if until_zero <= 90 else 60_000


def boundary_quotes(call, endpoint, request, case, initial, policy, output):
    """Keep the fixture and request fixed while crossing the strict zero-fee bound."""
    from candidate_fee_boundary import boundary_rate, check_boundary

    def capture(label, path, body=None):
        status, result = call(path, body)
        (output / (label + '.json')).write_text(json.dumps(result, indent=2) + '\n')
        require(status == 200, f'{label}: unexpected HTTP {status}')
        return result

    anchor = initial['prices'][0]['observation']['anchor']
    active = Path(policy['observations_file'])
    (output / 'calibration-book.json').write_bytes(active.read_bytes())
    calibration = capture('calibration', endpoint, request)
    require(calibration['quality']['costRanking']['priceBookHash'] == digest(initial),
            'Calibration did not use the low price book')
    previous = calibration
    rows = []
    for revision, delta in enumerate((-1, 0, 1), 1):
        label = f'revision-{revision}'
        rate = boundary_rate(case, request, calibration, delta)
        book = dict(schema_version=1, prices=[
            sign(p, anchor, *rate, revision=revision) for p in policy['policies']])
        raw = json.dumps(book, indent=2) + '\n'
        (output / (label + '-book.json')).write_text(raw)
        pending = active.with_suffix('.tmp')
        pending.write_text(raw)
        pending.replace(active)
        receipt = capture(label + '-reload', '/internal/native-valuation/reload', {})
        require(receipt['changed'] is True and receipt['productionVerified'] is False
                and receipt['publicationRevision'] == revision and receipt['priceBookHash'] == digest(book),
                'Price change did not publish the signed revision')
        q = capture(label + '-quote', endpoint, request)
        require(q['quoteViewId'] == calibration['quoteViewId'] and q['snapshotRef'] == calibration['snapshotRef']
                and q['quoteId'] != previous['quoteId'] and q['requestHash'] != previous['requestHash'],
                'Boundary quote reused an identity or changed the pool snapshot')
        summary = check_boundary(case, request, book, q, delta)
        requested_ms = time.time_ns() // 1_000_000
        cached = capture(label + '-cached', endpoint, request)
        check_cached_quote(q, cached, requested_ms)
        evidence = capture(label + '-evidence', '/internal/quotes/' + q['quoteId'] + '/evidence')
        require(evidence['price_current'] is True and evidence['quote'] == q
                and evidence['execution_plan']['plan_hash'] == q['planHash'], 'Boundary evidence detached')
        rows.append(dict(kind=request['kind'], delta=delta, revision=revision, quote_id=q['quoteId'],
                         price_book_hash=digest(book), result=summary))
        previous = q
    return rows


def run(binary, output, corpus, *, exact=False, mode='priced', limit=16, legacy=False, quotes_only=False):
    output.mkdir(parents=True,exist_ok=False)
    source=next(c for c in corpus['cases'] if c['id']==('EXACT_OUT-1-false' if exact and mode != 'boundary' else 'EXACT_IN-1-false'))
    timestamp = source['fixture']['execution_environment']['timestamp']
    pricing_source=dict(state_anchor=source['fixture']['state_anchor'],token_in=source['path'][0],token_out=source['path'][-1])
    config,book,policy=prepare(output/'oracle', mode if mode in ['stale','future','missing-buy','underflow','overflow'] else 'priced',pricing_source)
    if mode in ('priced', 'boundary'):
        rate = 10_000 if mode == 'boundary' else 10_000_000
        for i,p in enumerate(policy['policies']):book['prices'][i]=sign(p,book['prices'][i]['observation']['anchor'],rate,1)
        Path(policy['observations_file']).write_text(json.dumps(book)+'\n')
    info_path=output/'info.json';env=dict(os.environ)
    for key in ['XONE_OP_API_SOURCE','XONE_EVM_PREPARED_HTTP','XONE_EVM_COINBASE_ALIAS','XONE_EVM_LEGACY_FEE']:env.pop(key,None)
    env.update(XONE_NATIVE_VALUATION_CONFIG=str(config),XONE_CANDIDATE_COST_MAX_PLANS=str(limit),XONE_CANDIDATE_COST_CORPUS=str(corpus['_path']),XONE_EVM_PATH_CASE=source['id'])
    if legacy:env['XONE_EVM_LEGACY_FEE']='1'
    if mode == 'boundary':
        env['XONE_QUOTE_TTL_MS'] = str(boundary_ttl_ms(time.time_ns() // 1_000_000_000))
    with (output/'process.log').open('wb') as log:
        process=subprocess.Popen([str(binary),str(info_path)],cwd=ROOT,env=env,stdout=log,stderr=subprocess.STDOUT,start_new_session=True)
        try:
            until=time.monotonic()+30
            while not info_path.exists():
                require(process.poll() is None,'Candidate HTTP startup failed: '+str(output));require(time.monotonic()<until,'Candidate startup timeout');time.sleep(.05)
            info=json.loads(info_path.read_bytes());opener=urllib.request.build_opener(urllib.request.ProxyHandler({}))
            def call(path,body=None):
                data=None if body is None else json.dumps(body).encode()
                request=urllib.request.Request(info['api']+path,data=data,headers={'Authorization':'Bearer '+info['token'],'Content-Type':'application/json'})
                try:
                    with opener.open(request,timeout=20) as response:return response.status,json.load(response)
                except urllib.error.HTTPError as e:return e.code,json.load(e)
            request=info['exactOutRequest'] if exact else info['request'];endpoint='/v1/quote-exact-out' if exact else '/v1/quote'
            if mode == 'boundary':
                require(request['kind'] == ('EXACT_OUT' if exact else 'EXACT_IN'), 'Unexpected boundary request')
                return boundary_quotes(call, endpoint, request, source, book, policy, output)
            start=time.monotonic();status,q=call(endpoint,request);elapsed=time.monotonic()-start
            require(status==200,'Candidate quote failed: '+json.dumps(q));ranking=q['quality']['costRanking'];optimizer=ranking['optimizer']
            assert_objective_bound(q, request, source['pools'], exact)
            require(ranking['selectedPlanHash']==q['planHash'] and ranking['scope']=='LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY' and ranking['productionVerified'] is False and ranking['completeQuoteCostRanking'] is False,'Candidate scope overclaimed')
            require(q['verification']['level']=='INDICATIVE' and q['verification']['success'] is False and q['netSellAmountEstimate' if exact else 'netBuyAmountEstimate'] is None,'Local cost promoted production/full net')
            # An interrupted plan is neither scored nor admitted as unpriced.
            evaluated = min(limit, 2)
            # The low sell-side fee leaves the two-hop input strictly below
            # even the zero-fee direct route. Prove that pruning independently.
            dominated = int(exact and mode in ('missing-buy', 'underflow', 'overflow'))
            if dominated:
                direct, = (p for p in source['pools']
                           if {p['token0'], p['token1']} == {request['sellToken'], request['buyToken']})
                reserves = {direct['token'+i]: int(direct['reserve'+i]) for i in ('0','1')}
                target = int(request['buyAmount'])
                minimum = (1000 * reserves[request['sellToken']] * target
                           // (997 * (reserves[request['buyToken']] - target)) + 1)
                require(len(q['routes'][0]['edges']) == 2 and
                        int(optimizer['signed_objective_token_units']) < minimum,
                        'Direct route was pruned without a strict zero-fee bound')
            require(optimizer['evaluated_candidates'] == evaluated
                    and optimizer['interrupted_candidates'] == 2 - evaluated
                    and optimizer.get('zero_fee_dominated_candidates', 0) == dominated
                    and ranking['simulationAttempts'] == evaluated - dominated
                    and len(ranking['candidateExecutions']) == evaluated - dominated,
                    'Candidate set/plan budget changed')
            applied=mode in ['priced','underflow']
            if exact and mode in ['missing-buy','overflow']:applied=True
            require(ranking['costAdjustmentApplied']==applied,'Incomplete coverage did not uniformly fall back')
            require(ranking['simulationBudgetExhausted']==(limit<2),'Simulation truncation not disclosed')
            reasons = q['quality']['budgetReasons']
            require(isinstance(reasons, list) and len(set(reasons)) == len(reasons)
                    and q['quality']['budgetExhausted'] is bool(reasons)
                    and ('SIMULATION_LIMIT' in reasons) == (limit < 2)
                    and ('PRICING_INTERRUPTED' in reasons) == (evaluated < 2),
                    'Incorrect simulation or pricing budget reasons')
            if limit<2:require(q['quality']['budgetExhausted'] is True and ranking['unavailableReasons']=={'MAX_SIMULATION_PLANS':1},'Plan budget was hidden or changed')
            selected=ranking['selectedExecution'];costs=q['costs']
            if selected is None:
                require(costs['gasUnits'] is None and costs['gasNative'] is None and costs['chainFeeCompleteness']=='UNAVAILABLE','Unexecuted selected plan borrowed candidate costs')
            else:
                require(costs['scope']=='SELECTED_LOCAL_CANDIDATE_TRANSACTION' and costs['selectedPlanHash']==q['planHash'] and costs['completeQuoteCosts'] is False,'Selected partial cost scope changed')
                for field in ['gasUnits','gasNative','nativeKnownSubtotal','payerNetNativeDebit','transactionEconomics','feeBreakdown','bindingHash','authority','chainFeeCompleteness','missingComponents']:
                    require(costs[field]==selected['costs'][field],'Selected quote cost detached: '+field)
                source=costs['sourceEvidence']
                require(source['planHash']==q['planHash'] and source['bindingHash']==selected['bindingHash'] and source['bundleHash']==selected['bundleHash'] and source['workerHash']==selected['workerHash'] and source['quoteViewId']==q['quoteViewId'] and source['snapshotRef']==q['snapshotRef'] and source['productionVerified'] is False,'Selected quote provenance detached')
                require(costs['quoteRankingApplied']==applied and costs['totalNativeEstimate'] is None and costs['netBuyAmountEstimate'] is None and costs['netSellAmountEstimate'] is None and costs['deductedFromQuoteOutput'] is False,'Partial fee estimate promoted complete or deducted twice')
                valued = isinstance(costs['transactionEconomics'].get('sellTokenFee' if exact else 'buyTokenFee'), str)
                require(valued == applied, 'Fee availability changed for the ranking token')
                require(costs['tokenValuationStatus']==('CONFIGURED_ORACLE_AUTHORIZED_WITH_PER_SIDE_AVAILABILITY' if valued else 'UNAVAILABLE'),'Per-side price availability changed')
            records=[];scored=[]
            for h,execution in ranking['candidateExecutions'].items():
                require(execution['verification']['success'] is True,'Candidate execution mismatch')
                fees = {side: check_fee(execution, book, request, side, mode) for side in ('buy', 'sell')}
                fee = fees['sell' if exact else 'buy']
                if h == q['planHash']:
                    base = execution['outcome']['actual_input_consumed' if exact else 'actual_buy_amount']
                    check_adjusted_quote(q, request, base, fee, timestamp, applied)
                if fee is not None:
                    outcome = execution['outcome']
                    score=int(outcome['actual_input_consumed'])+fee if exact else int(outcome['actual_buy_amount'])-fee
                    scored.append((score,h,fee))
                # ABI tail deadline must be the final quote deadline, never renewed.
                calldata=execution['transaction']['data'];words=[calldata[10+i:10+i+64] for i in range(0,len(calldata)-10,64)]
                require(int(words[4],16)==q['validity']['expiresAtMs']//1000,'Candidate/final deadline detached')
                if not quotes_only:
                    records.append(dict(id=output.name+'-'+h,plan_hash=h,fixture=json.loads(info_path.with_suffix('.state.json').read_bytes())['fixture'],execution=execution,sell_token=request['sellToken'],buy_token=request['buyToken'],recipient=request['recipient']))
            if applied:
                chosen=(min if exact else max)(scored)[1]
                score, _, fee = next(row for row in scored if row[1] == chosen)
                require(chosen==q['planHash'] and optimizer['signed_objective_token_units']==str(score),'Normal API did not optimize measured candidate economics')
                require(costs['rankingObjective'] == {
                    'token': request['sellToken' if exact else 'buyToken'],
                    'signedAmountAtoms': str(score),
                    'feeAtoms': str(fee),
                    'chainFeeCompleteness': 'LOCAL_EVM_ONLY',
                }, 'Published objective differs from independently valued settlement')
                # Costly two-hop route has better raw amounts; priced costs prefer direct.
                if mode=='priced':
                    edges = q['routes'][0]['edges'] if exact else q['routes'][0]['path']['edges']
                    require(len(edges) == (1 if evaluated == 2 else 2),
                            'Unexpected priced route for execution budget')
                if mode=='underflow' and not exact:require(int(optimizer['signed_objective_token_units'])<0,'Negative objectives were clamped')
            else:
                require('rankingObjective' not in costs, 'Gross fallback disclosed an adjusted objective')
                require(len(q['routes'][0]['edges'] if exact else q['routes'][0]['path']['edges'])==2,'Uniform raw fallback dropped an unpriced candidate')
            requested_ms = time.time_ns() // 1_000_000
            status,cached=call(endpoint,request)
            if limit < 2:
                require(status == 200 and cached['quoteId'] != q['quoteId']
                        and cached['validity']['expiresAtMs'] > q['validity']['expiresAtMs']
                        and cached['quality']['costRanking']['optimizer']['interrupted_candidates'] == 1
                        and cached['quality']['budgetReasons'] == reasons
                        and cached['quality']['costRanking']['simulationAttempts'] == 1
                        and all(cached[field] == q[field] for field in
                                ('requestHash', 'quoteViewId', 'routes', 'consumedIn', 'grossBuyAmount',
                                 'feeAdjustedAmount', 'unavailableReason')),
                        'Interrupted scoring was reused or changed the allocation')
            else:
                require(status == 200, 'Cached candidate quote failed')
                check_cached_quote(q, cached, requested_ms)
            status,evidence=call('/internal/quotes/'+q['quoteId']+'/evidence');require(status==200 and evidence['quote']==q and evidence['execution_plan']['plan_hash']==q['planHash'],'Selected quote cache/evidence binding lost')
            if not quotes_only and ranking['selectedExecution'] is not None:
                status,simulation=call('/v1/quotes/'+q['quoteId']+'/simulate',{})
                require(status==200 and simulation['bindingHash']==ranking['selectedExecution']['bindingHash'] and simulation['transaction']==ranking['selectedExecution']['transaction'] and simulation['outcome']==ranking['selectedExecution']['outcome'],'Final selected simulation differs from scored calldata/outcome')
                (output/'simulation.json').write_text(json.dumps(simulation,indent=2)+'\n')
            bad=copy.deepcopy(request);bad['candidateCosts']={'fee':'0'};status,rejected=call(endpoint,bad);require(status>=400,'Client cost override accepted')
            artifacts = dict(quote=q, evidence=evidence, rejected=rejected)
            if quotes_only:
                artifacts['repeat'] = cached
            else:
                artifacts['replay-input'] = dict(records=records)
            for name,value in artifacts.items():(output/(name+'.json')).write_text(json.dumps(value,indent=2)+'\n')
            return dict(mode=mode,exact_out=exact,legacy=legacy,limit=limit,seconds=elapsed,records=records,cost_adjustment_applied=applied)
        finally:
            if process.poll() is None:
                os.killpg(process.pid,signal.SIGTERM)
                try:process.wait(timeout=5)
                except subprocess.TimeoutExpired:os.killpg(process.pid,signal.SIGKILL);process.wait()


def main(binary,corpus_path,output,*,quotes_only=False):
    binary=Path(binary).resolve();output=Path(output).resolve();output.mkdir(parents=True,exist_ok=False)
    corpus_path=Path(corpus_path).resolve();corpus=json.loads(corpus_path.read_bytes());corpus['_path']=str(corpus_path);rows=[];records=[]
    for exact in [False,True]:
        for mode,limit,legacy in [('priced',16,False),('priced',16,True),('priced',1,False),('stale',16,False),('future',16,False),('missing-buy',16,False),('underflow',16,False),('overflow',16,False)]:
            row=run(binary,output/(f'{int(exact)}-{mode}-{limit}-{int(legacy)}'),corpus,exact=exact,mode=mode,limit=limit,legacy=legacy,quotes_only=quotes_only)
            records.extend(row.pop('records'));rows.append(row)
    if quotes_only:
        boundaries = []
        for exact in (False, True):
            boundaries.extend(run(binary, output / f'{int(exact)}-boundary', corpus,
                                  exact=exact, mode='boundary', quotes_only=True))
        report = dict(passed=True, quotes_only=True, cases=rows, boundaries=boundaries,
                      independent_original_replays=0, production_ready=False,
                      oracle_scope='PINNED_TEST_SIGNERS_SYNTHETIC_RATIO_NOT_LIVE_MARKET',
                      harness_sha256=sha(binary), corpus_sha256=sha(corpus_path),
                      artifacts={str(p.relative_to(output)):sha(p) for p in sorted(output.rglob('*')) if p.is_file()})
        (output/'report.json').write_text(json.dumps(report, indent=2)+'\n')
        print(json.dumps(dict(passed=True, cases=len(rows), boundaries=len(boundaries))))
        return
    replay=output/'original-replay-input.json';replay.write_text(json.dumps(dict(records=records),indent=2)+'\n')
    result=subprocess.run(['node','integration/tools/ci/candidate-cost-original-replay.cjs',str(replay),str(output/'original-replay.json')],cwd=ROOT,capture_output=True,text=True,timeout=300)
    (output/'original-replay.log').write_text(result.stdout+result.stderr);require(result.returncode==0,'Original candidate execution replay failed: '+result.stdout+result.stderr)
    (output/'report.json').write_text(json.dumps(dict(passed=True,cases=rows,candidate_executions=len(records),independent_original_replays=len(records),oracle_scope='PINNED_TEST_SIGNERS_SYNTHETIC_RATIO_NOT_LIVE_MARKET',harness_sha256=sha(binary),corpus_sha256=sha(corpus_path),artifacts={str(p.relative_to(output)):sha(p) for p in sorted(output.rglob('*')) if p.is_file()},production_ready=False),indent=2)+'\n')

if __name__=='__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('corpus_path')
    parser.add_argument('output')
    parser.add_argument('--quotes-only', action='store_true',
                        help='Check quote pricing boundaries without final simulation or transaction replay')
    main(**vars(parser.parse_args()))
