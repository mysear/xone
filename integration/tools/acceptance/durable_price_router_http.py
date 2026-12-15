#!/usr/bin/env python3
"""Restart a real local HTTP harness against one CLI-bootstrapped price journal."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import signal
import subprocess
import time
import urllib.error
import urllib.request

from candidate_cost_http import check_adjusted_quote, check_fee
from evm_dynamic_fee_http import ROOT, check_cached_quote, require, sha
from native_valuation_http import prepare
from native_valuation_vectors import digest, sign
from online_price_operator_replay import replay as operator_replay


MODES = (
    ('EXACT_IN', 'request', '/v1/quote', ''),
    ('EXACT_OUT', 'exactOutRequest', '/v1/quote-exact-out', '-exact-out'),
)


def check_quote(q, request, book, rev, timestamp):
    exact = request['kind'] == 'EXACT_OUT'
    require(q['kind'] == request['kind'] and q['chainKey'] == request['chainKey']
            and q['refund'] == '0', 'Wrong quote request or refund')
    require(len(q['routes']) == 1, 'Unexpected split in competing path fixture')
    route = q['routes'][0]
    path = route if exact else route['path']
    require(path['tokens'][0] == request['sellToken'] and path['tokens'][-1] == request['buyToken']
            and route['amount_in'] == path['amount_in'] == q['consumedIn']
            and route['amount_out'] == path['amount_out'] == q['grossBuyAmount'], 'Wrong quote path')
    if exact:
        require(q['buyAmount'] == q['grossBuyAmount'] == request['buyAmount']
                and q['requiredSellAmount'] == q['consumedIn']
                and q['inputBudget'] == request['maxSellAmount']
                and int(q['unusedInputBudget']) == int(q['inputBudget']) - int(q['consumedIn']) >= 0,
                'Wrong target amount or input budget')
    else:
        require(q['consumedIn'] == q['sellAmount'] == request['sellAmount'], 'Wrong input amount')

    rank, costs = q['quality']['costRanking'], q['costs']
    book_hash = digest(book)
    for source in (rank, costs['sourceEvidence']):
        require(source['priceBookHash'] == book_hash and source['publicationRevision'] == rev,
                'Wrong price publication')
    require(rank['costAdjustmentApplied'] is True and costs['completeQuoteCosts'] is False
            and q['verification']['success'] is False and q['verification']['level'] == 'INDICATIVE',
            'Wrong quote fee or verification scope')
    plans = rank['candidateExecutions']
    optimizer = rank['optimizer']
    # This fixture always compares the direct path with a distinct two-hop path.
    require(len(plans) == 2 and len({p['bindingHash'] for p in plans.values()}) == 2
            and rank['simulationAttempts'] == optimizer['evaluated_candidates'] == optimizer['priced_candidates'] == 2
            and rank['simulationBudgetExhausted'] is False and rank['simulationDeadlineHit'] is False
            and rank['simulationAttemptDeadlineHits'] == optimizer['interrupted_candidates']
            == optimizer['execution_rejected_candidates'] == optimizer['unavailable_candidates'] == 0,
            'Incomplete competing path comparison')
    selected = q['planHash']
    source = costs['sourceEvidence']
    require(all(source[key] == q[key] for key in ('planHash', 'quoteViewId', 'snapshotRef')),
            'Wrong selected cost provenance')
    require(selected == rank['selectedPlanHash'] and selected in plans
            and rank['selectedExecution'] == plans[selected]
            and all(source[key] == plans[selected][key] for key in ('bindingHash', 'bundleHash', 'workerHash'))
            and costs['transactionEconomics'] == plans[selected]['costs']['transactionEconomics'],
            'Wrong selected plan or fee')
    scores = {}
    for key, candidate in plans.items():
        economics = candidate['costs']['transactionEconomics']
        require(candidate['quoteKind'] == q['kind'] and economics['priceBookHash'] == book_hash
                and candidate['verification']['success'] is True,
                'Candidate used a different publication or failed')
        side = 'sell' if exact else 'buy'
        fee = check_fee(candidate, book, request, side, 'priced')
        base = candidate['outcome']['actual_input_consumed' if exact else 'actual_buy_amount']
        scores[key] = int(base) + (fee if exact else -fee)
        if key == selected:
            check_adjusted_quote(q, request, base, fee, timestamp, True)
    best = (min if exact else max)(scores.values())
    require(scores[selected] == best and optimizer['signed_objective_token_units'] == str(best)
            and costs['rankingObjective']['signedAmountAtoms'] == str(best), 'Wrong fee-adjusted ranking')


def check_restart(reference, current):
    for kind, q in reference.items():
        for key in ('routes', 'consumedIn', 'grossBuyAmount', 'feeAdjustedAmount'):
            require(q[key] == current[kind][key], f'{kind}: {key} changed across restart')


def check_price_switch(old, new):
    for kind, before in old.items():
        after = new[kind]
        exact = kind == 'EXACT_OUT'
        previous, current = before['routes'][0], after['routes'][0]
        if not exact:
            previous, current = previous['path'], current['path']
        require(before['snapshotRef'] == after['snapshotRef'] and before['quoteViewId'] == after['quoteViewId']
                and len(previous['edges']) == 2 and len(current['edges']) == 1
                and previous['tokens'][::2] == current['tokens']
                and (int(before['consumedIn']) < int(after['consumedIn']) if exact
                     else int(before['grossBuyAmount']) > int(after['grossBuyAmount'])),
                kind + ': repricing did not displace the better gross two-hop path')


def main(binary, cli, corpus, output, *, quotes_only=False):
    binary, cli, corpus = (Path(x).resolve(strict=True) for x in (binary, cli, corpus))
    out = Path(output).resolve()
    out.mkdir(parents=True, exist_ok=False)
    case = next(c for c in json.loads(corpus.read_bytes())['cases'] if c['id'] == 'EXACT_IN-1-false')
    config, initial, policy = prepare(out/'oracle', source=dict(state_anchor=case['fixture']['state_anchor'],
        token_in=case['path'][0], token_out=case['path'][-1]))
    anchor = initial['prices'][0]['observation']['anchor']
    journal = out/'prices.journal'
    policy['publication_journal'] = str(journal)
    config.write_text(json.dumps(policy))
    path = Path(policy['observations_file'])
    env = dict(os.environ, XONE_NATIVE_VALUATION_CONFIG=str(config), XONE_CANDIDATE_COST_MAX_PLANS='16',
               XONE_CANDIDATE_COST_CORPUS=str(corpus), XONE_EVM_PATH_CASE=case['id'])
    for key in ['XONE_OP_API_SOURCE','XONE_EVM_PREPARED_HTTP','XONE_EVM_COINBASE_ALIAS','XONE_EVM_LEGACY_FEE']:
        env.pop(key, None)
    # In quote-only mode, cross the threshold where the direct route's lower fee
    # outweighs the two-hop route's better gross amount. Keep the legacy CLI fixture.
    # At 760,000 the direct path can still compete under its zero-fee bound in
    # both modes, so the optimizer must price both candidates before deciding.
    rates = {1: 760_000 if quotes_only else 10_000_000, 2: 20_000_000, 3: 30_000_000, 4: 40_000_000}
    books = {i: dict(schema_version=1, prices=[sign(p, anchor, rate, 1, revision=i) for p in policy['policies']])
             for i, rate in rates.items()}
    def install(i):
        tmp = path.with_suffix('.tmp'); tmp.write_text(json.dumps(books[i])); tmp.replace(path)
    def disk(i):
        rows = [json.loads(line) for line in journal.read_bytes().splitlines()]
        require(len(rows)==i, 'Unexpected journal length')
        previous = '0'*64
        for rev, row in enumerate(rows,1):
            h = row['high_water']
            require(h['book_hash']==digest(books[rev]) and h['revision']==rev and h['anchor']==anchor and
                    h['policy_hash']==digest(policy['policies']), 'Durable book or authority mismatch')
            previous = digest(dict(domain='xone-price-publication-journal/1',schema_version=1,
                                   sequence=rev,previous_hash=previous,high_water=h))
            require(row['entry_hash']==previous, 'Durable entry hash mismatch')
        return previous
    rejects = []
    def rejected(name, code):
        info = out/(name+'.info.json'); log = out/(name+'.log')
        with log.open('wb') as stream:
            r = subprocess.run([str(binary), str(info)],cwd=ROOT,env=env,stdout=stream,stderr=subprocess.STDOUT,timeout=30)
        require(r.returncode!=0 and not info.exists() and code in log.read_text(), 'Wrong startup rejection: '+name)
        rejects.append(dict(name=name, error=code))

    @contextlib.contextmanager
    def service(name):
        info = out/(name+'.info.json')
        with (out/(name+'.log')).open('wb') as stream:
            p = subprocess.Popen([str(binary),str(info)],cwd=ROOT,env=env,stdout=stream,stderr=subprocess.STDOUT,start_new_session=True)
            try:
                until = time.monotonic()+30
                while not info.exists():
                    require(p.poll() is None and time.monotonic()<until, 'Router did not start: '+name)
                    time.sleep(.05)
                yield json.loads(info.read_bytes())
            finally:
                if p.poll() is None: os.killpg(p.pid,signal.SIGINT)
                try: p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(p.pid,signal.SIGKILL); p.wait()

    def call(info, label, endpoint, body=None, status=200):
        data = None if body is None else json.dumps(body).encode()
        request=urllib.request.Request(info['api']+endpoint,data=data, headers={
            'Authorization':'Bearer '+info['token'],'Content-Type':'application/json'})
        try: response=urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request,timeout=20)
        except urllib.error.HTTPError as e: response=e
        with response:
            raw=response.read(); (out/(label+'.json')).write_bytes(raw)
            require(response.code==status, f'{label}: expected {status}, saw {response.code}')
            return json.loads(raw)
    quotes, hits, closed = [], [], []
    def evidence(info, label, q, current):
        row = call(info, label, '/internal/quotes/' + q['quoteId'] + '/evidence')
        require(row['quote'] == q and row['price_current'] is current, label + ': wrong quote evidence')

    def quote_pair(info, label, rev):
        pair = {}
        for kind, key, endpoint, suffix in MODES:
            name = label + suffix
            request = info[key]
            require(request['kind'] == kind, 'Wrong harness request')
            q = call(info, name, endpoint, request)
            check_quote(q, request, books[rev], rev, case['fixture']['execution_environment']['timestamp'])
            requested_ms = time.time_ns() // 1_000_000
            cached = call(info, name + '-cached', endpoint, request)
            check_cached_quote(q, cached, requested_ms)
            hits.append(name)
            evidence(info, name + '-evidence', q, True)
            quotes.append(dict(label=name, kind=kind, revision=rev, quote_id=q['quoteId']))
            pair[kind] = q
        return pair

    install(1); rejected('missing','PRICE_PUBLICATION_JOURNAL_UNAVAILABLE')
    require(not journal.exists(),'Router bootstrapped missing journal')
    payload=dict(policy=policy,book=books[1],anchor=anchor,execution_timestamp_ms=anchor['timestamp_ms'])
    r=subprocess.run([str(cli),'initialize',str(journal)],input=json.dumps(payload).encode(),capture_output=True,timeout=10,check=True)
    (out/'bootstrap.json').write_bytes(r.stdout); disk(1)
    route='/internal/native-valuation/reload'
    publication='/internal/native-valuation/publication'
    with service('first') as info:
        old=quote_pair(info,'first-quote',1); rejected('concurrent-writer','PRICE_PUBLICATION_JOURNAL_IN_USE')
        require(call(dict(info,token='invalid'),'unauthenticated',publication,{'operation':'status'},401)['error']=='UNAUTHORIZED','Unauthenticated publication status')
        for label,rev,changed in [('unchanged',1,False),('advance',2,True),('idempotent',2,False)]:
            install(rev)
            if changed:
                before=journal.read_bytes()
                preview=call(info,'preview-two',publication,{'operation':'preview'})
                require(preview['bankAnchor']==anchor and preview['bankConsensusAttested'] is False,'Preview bank authority mismatch')
                require(preview['wouldAdvance'] and not preview['published'] and preview['candidateBookHash']==digest(books[2]) and preview['baseEntryHash']==disk(1),'Incorrect preview')
                apply=dict(operation='apply', **{k:preview[k] for k in ['baseEntryHash','candidateBookHash']})
                install(3)
                require(call(info,'candidate-conflict',publication,apply,409)['error']=='NATIVE_VALUATION_PUBLICATION_PRECONDITION','Changed candidate accepted')
                install(2)
                require(call(info,'base-conflict',publication,dict(apply,baseEntryHash='0'*64),409)['error']=='NATIVE_VALUATION_PUBLICATION_PRECONDITION','Changed base accepted')
                status=call(info,'before-apply',publication,{'operation':'status'})
                require(status['bankAnchor']==anchor and status['bankConsensusAttested'] is False,'Active bank authority mismatch')
                require(status['priceBookHash']==digest(books[1]) and status['journalEntryHash']==disk(1) and journal.read_bytes()==before,'Preview changed current state')
                v=call(info,label,publication,apply)
                require(call(info,'stale-apply',publication,apply,409)['error']=='NATIVE_VALUATION_PUBLICATION_PRECONDITION','Stale apply accepted')
            else:
                v=call(info,label,route,{})
            require(v['changed'] is changed and v['journalEntryHash']==disk(rev) and v['journalSequence']==rev and
                    v['restartRollbackProtected'] is True and v['fsyncConfirmed'] is True and v['productionVerified'] is False,'Wrong publish receipt')
        for kind, q in old.items():
            evidence(info, 'superseded-' + kind, q, False)
        if not quotes_only:
            v=call(info,'old-build','/v1/quotes/'+old['EXACT_IN']['quoteId']+'/build',{},409)
            require(v['error']=='NATIVE_VALUATION_QUOTE_PRICE_CHANGED','Old quote not revoked')
        new = quote_pair(info,'new-quote',2)
        if quotes_only:
            check_price_switch(old, new)
        for kind, q in old.items():
            require(all(q[key] != new[kind][key] for key in ('quoteId', 'requestHash')),
                    kind + ': changed price reused old identity')
    install(1); rejected('rollback','PRICE_PUBLICATION_JOURNAL_ROLLBACK_OR_CONFLICT')
    install(3); rejected('unpublished','PRICE_PUBLICATION_JOURNAL_ADVANCE_REQUIRED')
    install(2)
    with service('restarted') as info:
        status=call(info,'after-restart',publication,{'operation':'status'})
        require(status['bankAnchor']==anchor and status['bankConsensusAttested'] is False,'Recovered bank authority mismatch')
        require(status['priceBookHash']==digest(books[2]) and status['journalEntryHash']==disk(2) and status['publicationRevision']==2,'Status did not recover committed head')
        check_restart(new, quote_pair(info,'restart-quote',2))
        journal.rename(out/'saved.journal'); journal.write_bytes(b'{}\n'); install(3)
        require(call(info,'replaced',route,{},503)['error']=='PRICE_PUBLICATION_JOURNAL_REPLACED','Replaced writer not rejected')
        for kind, key, endpoint, suffix in MODES:
            result = call(info, 'closed-quote' + suffix, endpoint, info[key], 503)
            require(result['error'] == 'NATIVE_VALUATION_DURABLE_UNAVAILABLE', 'Old snapshot after disk error')
            closed.append(kind)
    install(2); rejected('corrupt','PRICE_PUBLICATION_JOURNAL_CORRUPT')
    journal.rename(out/'corrupt.journal'); (out/'saved.journal').rename(journal); disk(2)
    with service('recovered') as info:
        check_restart(new, quote_pair(info,'recovered-quote',2))
    operator_journal = out/'operator.journal'
    operator_journal.write_bytes(journal.read_bytes())
    operator_config = out/'operator-config.json'
    operator_config.write_text(json.dumps(dict(policy, publication_journal=str(operator_journal))))
    env['XONE_NATIVE_VALUATION_CONFIG'] = str(operator_config)
    with service('operator') as info:
        operator_replay(info, operator_config, cli, out/'operator-run', path, operator_journal, books, anchor['timestamp_ms'])
    report=dict(passed=True,startup_rejections=rejects,normal_http_quotes=len(quotes),durable_revisions=[1,2],
                quotes=quotes,cache_hits=len(hits),closed_quote_kinds=closed,old_build_rejection_checked=not quotes_only,
                two_hop_to_direct_checked=quotes_only,
                online_candidate_and_base_preconditions_verified=True,
                operator_apply_once_and_readback_verified=True,
                production_ready=False,publicTransactionsSubmitted=False,harness_sha256=sha(binary),cli_sha256=sha(cli),
                artifacts={str(p.relative_to(out)):sha(p) for p in sorted(out.rglob('*')) if p.is_file()})
    (out/'report.json').write_text(json.dumps(report,indent=2)+'\n')
    print(json.dumps(dict(passed=True, startup_rejections=len(rejects), normal_http_quotes=len(quotes))))


if __name__=='__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('binary', 'cli', 'corpus', 'output'):
        parser.add_argument(name)
    parser.add_argument('--quotes-only', action='store_true', help='Skip the legacy build rejection probe')
    main(**vars(parser.parse_args()))
