from copy import deepcopy
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bsc_recent_quotes as quotes


class RecentQuotes(unittest.TestCase):
    def setUp(self):
        self.block = dict(chain_key='evm:56', number_or_slot=101, hash='0x' + 'ab' * 32,
                          parent_hash='0x' + 'cd' * 32, timestamp_ms=9000)
        self.swap = dict(bank_block_number=101, bank_block_hash=self.block['hash'], bank_unix_timestamp=9,
                         unlocked=True, price0_cumulative_last='8', price1_cumulative_last='12', block_timestamp_last=7,
                         factory_code_sha256=quotes.CASE.factory['factory_code_sha256'])
        self.pool = dict(chain_key='evm:56', pool_id=quotes.PAIR['id'],
                         v2=dict(factory=quotes.CASE.factory['address'], code_sha256=quotes.CASE.factory['pool_code_sha256'],
                                 swap=self.swap))
        for key in ('token0', 'token1', 'protocol', 'fee_numerator', 'fee_denominator'):
            self.pool[key] = quotes.PAIR[key]
        self.reserves(10**24, 10**21)

    def reserves(self, x, y):
        self.pool.update(reserve0=str(x), reserve1=str(y))
        self.swap.update(raw_balance0=str(x), raw_balance1=str(y))

    def window(self):
        self.reserves(10000, 10000)
        first = deepcopy(dict(snapshot=dict(pools=[self.pool], reference=dict(block=self.block)),
                              rows=[dict(quote=dict(consumedIn='20', grossBuyAmount='19'))]))
        self.block.update(number_or_slot=102, parent_hash=self.block['hash'], hash='0x' + 'ef' * 32, timestamp_ms=10000)
        self.swap.update(bank_block_hash=self.block['hash'], bank_block_number=102, bank_unix_timestamp=10,
                         block_timestamp_last=10, price0_cumulative_last=str(8 + (3 << 112)),
                         price1_cumulative_last=str(12 + (3 << 112)))
        self.reserves(12000, 8400)
        second = dict(snapshot=dict(pools=[self.pool], reference=dict(block=self.block)),
                      rows=[dict(quote=dict(consumedIn='20', grossBuyAmount='13'))])
        ref = dict(blockHash=self.block['hash'], blockNumber='0x66', transactionIndex='0x0',
                   transactionHash='0x' + 'ee' * 32)
        logs = []
        for x, y, output in ((11000, 9100, 900), (12000, 8400, 700)):
            for topics, words in (([quotes.SYNC], [x, y]), ([quotes.V2_SWAP_TOPIC] + ['0x' + '0' * 64] * 2,
                                                           [1000, 0, 0, output])):
                logs.append(dict(ref, topics=topics, address=quotes.PAIR['id'], logIndex=hex(len(logs)),
                                 removed=False, data='0x' + ''.join(map(quotes._word, words))))
        return first, second, [dict(ref, status='0x1', logs=logs)]

    def test_two_swaps_advance_cumulative_price_once(self):
        a, b, r = self.window()
        result = quotes.transition(a, b, (r, deepcopy(r)))
        self.assertTrue(result['changed'])
        self.assertEqual([s['amount1_out'] for s in result['swaps']], ['900', '700'])
        self.swap['price0_cumulative_last'] = '8'
        with self.assertRaisesRegex(ValueError, 'SWAP_STATE'):
            quotes.transition(a, b, (r, r))

    def test_reject_different_sources_and_invalid_fee_product(self):
        a, b, r = self.window()
        altered = deepcopy(r)
        altered[0]['logs'][1]['topics'][1] = '0x' + '0' * 63 + '1'
        with self.assertRaisesRegex(ValueError, 'SWAP_SOURCES'):
            quotes.transition(a, b, (r, altered))
        r[0]['logs'][0]['data'] = '0x' + quotes._word(11000) + quotes._word(9091)
        r[0]['logs'][1]['data'] = '0x' + ''.join(map(quotes._word, [1000, 0, 0, 909]))
        with self.assertRaisesRegex(ValueError, 'SWAP_SYNC'):
            quotes.transition(a, b, (r, r))

    def test_idle_child_must_retain_reserves_and_accumulators(self):
        a, b, r = self.window()
        r[0]['logs'] = []
        with self.assertRaisesRegex(ValueError, 'SWAP_STATE'):
            quotes.transition(a, b, (r, r))
        self.reserves(10000, 10000)
        self.swap.update(block_timestamp_last=7, price0_cumulative_last='8', price1_cumulative_last='12')
        b['rows'] = a['rows']
        self.assertEqual(quotes.transition(a, b, (r, r)), dict(swaps=[], changed=False))

    def test_four_router_requests_and_rounding(self):
        rows = [quotes._fill(self.pool, r) for _, r in quotes._requests()]
        self.assertEqual(len(rows), 4)
        self.assertEqual(rows[0], (10**18, 9975 * 10**21 // (10000 * 10**6 + 9975)))
        self.assertEqual(rows[3], (10**21 * 10000 // (999999 * 9975) + 1, 10**18))
        self.reserves(9975, 2)
        request = dict(list(quotes._requests())[1][1], buyAmount='1')
        self.assertEqual(quotes._fill(self.pool, request), (10001, 1))
        self.swap['raw_balance0'] = '9974'
        with self.assertRaisesRegex(ValueError, 'BALANCES'):
            quotes._fill(self.pool, request)

    def test_reject_different_anchor_or_fee(self):
        snapshot = dict(pools=[self.pool], reference=dict(block=self.block))
        self.assertIs(quotes._pool(snapshot), self.pool)
        for item, key, changed in ((self.swap, 'bank_block_number', 102), (self.pool, 'fee_numerator', 30),
                                   (self.swap, 'unlocked', False)):
            original = item[key]
            item[key] = changed
            with self.assertRaisesRegex(ValueError, 'BSC_RECENT_POOL'):
                quotes._pool(snapshot)
            item[key] = original

    def test_retry_only_unrecorded_online_http_429(self):
        url = quotes.SOURCES[1]
        witness = quotes.WitnessRPC(url, 17)
        error = ValueError('curl: (22) The requested URL returned error: 429')
        raw = b'{"jsonrpc":"2.0","id":1,"result":"0x38"}'
        with patch('parser_pool_witness.rpc_wire', side_effect=[error, raw]), patch.object(quotes.time, 'sleep') as sleep:
            self.assertEqual(quotes._read(witness, 'eth_chainId', []), '0x38')
            sleep.assert_called_once_with(1)
        self.assertEqual(len(witness.records), 1)
        with patch('parser_pool_witness.rpc_wire', side_effect=error) as wire, patch.object(quotes.time, 'sleep') as sleep:
            with self.assertRaisesRegex(ValueError, 'alchemy.com/public:eth_chainId:2'):
                quotes._read(witness, 'eth_chainId', [])
            self.assertEqual(wire.call_count, 4)
            self.assertEqual([c.args[0] for c in sleep.call_args_list], [1, 2, 4])
        replay = quotes.WitnessRPC(url, 17, witness.records)
        with patch.object(replay, 'exchange', side_effect=error), patch.object(quotes.time, 'sleep') as sleep:
            with self.assertRaisesRegex(ValueError, 'BSC_RECENT_RPC'):
                quotes._read(replay, 'eth_chainId', [])
            sleep.assert_not_called()

    def test_rehashed_binding_must_match_pinned_pool_amounts_and_deadline(self):
        from joint_quote_window import digest
        req = next(quotes._requests())[1]
        ref = dict(block=self.block, canonical_epoch=1)
        self.pool['adapter_version'] = 'v2'
        snapshot = dict(reference=ref, pools=[self.pool])
        edge = dict(protocol=self.pool['protocol'], pool_id=self.pool['pool_id'])
        routes = [dict(path=dict(edges=[edge]))]
        ctx = dict(chain_key=req['chainKey'], caller=req['caller'], recipient=req['recipient'],
                   sell_token=req['sellToken'], buy_token=req['buyToken'], deadline_ms=10000, slippage_bps=50)
        allocation = dict(routes=routes, sell_amount=req['sellAmount'], gross_buy_amount='20',
                          net_buy_amount='20', refund='0')
        plan = digest(dict(context=ctx, snapshot=ref, economic_policy_hash='policy',
                           min_buy_amount='19', allocation=allocation))
        request_hash = digest(dict(request=req, view_id=digest(ref), policy='policy', engine='engine',
                                   candidate_search='strategy', search_policy_hash='search'))
        q = dict(kind='EXACT_IN', requestHash=request_hash, quoteViewId=digest(ref), economicPolicyHash='policy',
                 engineVersion='engine', searchPolicyHash='search', quality=dict(candidateSearch=dict(strategy='strategy')),
                 planHash=plan, routes=routes, consumedIn=req['sellAmount'], grossBuyAmount='20', minBuyAmount='19',
                 refund='0', costs={}, protocolViewIds={'pancake-v2@v2': 'view'},
                 validity=dict(expiresAtMs=10000, canonicalEpoch=1, maxBlock=None))
        step = dict(routeIndex=0, hopIndex=0, poolId=edge['pool_id'], protocol=edge['protocol'],
                    adapterVersion='v2', protocolViewId='view')
        q['executionBinding'] = dict(version='xone-execution-binding/1', mode='EXACT_IN', chainKey=req['chainKey'],
            caller=req['caller'], recipient=req['recipient'], sellToken=req['sellToken'], buyToken=req['buyToken'],
            planHash=plan, requestHash=request_hash, quoteViewId=digest(ref), consumedIn=req['sellAmount'],
            grossBuyAmount='20', minBuyAmount='19', maxSellAmount=None, refund='0', executionSelectionHash=None,
            expiresAtMs=10000, steps=[step], allowedProtocols=['pancake-v2'], touchedPoolIds=[edge['pool_id']],
            routesHash=digest(routes), costsHash=digest({}))

        def rehash(value):
            value['executionBindingHash'] = digest(value['executionBinding'])
            value['quoteId'] = digest(dict(request_hash=value['requestHash'], plan_hash=value['planHash'],
                                           execution_binding_hash=value['executionBindingHash'],
                                           expires=value['validity']['expiresAtMs']))

        rehash(q)
        self.assertEqual(quotes._binding(req, q, snapshot), q['executionBindingHash'])
        altered = deepcopy(q)
        altered['requestHash'] = altered['executionBinding']['requestHash'] = '0' * 64
        rehash(altered)
        with self.assertRaisesRegex(ValueError, 'REQUEST_HASH'):
            quotes._binding(req, altered, snapshot)
        for key, value in [('expiresAtMs', 0), ('steps', [dict(step, poolId='bad')]), ('planHash', 'bad'),
                           ('routesHash', 'bad'), ('costsHash', 'bad'), ('minBuyAmount', '18'), ('consumedIn', '5')]:
            altered = deepcopy(q)
            altered['executionBinding'][key] = value
            rehash(altered)
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, 'Execution binding'):
                quotes._binding(req, altered, snapshot)
        q['validity']['expiresAtMs'] = 0
        rehash(q)
        with self.assertRaisesRegex(ValueError, 'DEADLINE'):
            quotes._binding(req, q, snapshot)
        q['validity']['expiresAtMs'] = q['executionBinding']['expiresAtMs'] = 11000
        rehash(q)
        with self.assertRaisesRegex(ValueError, 'PLAN'):
            quotes._binding(req, q, snapshot)

    def test_cross_run_requires_original_digest_and_replays_both_sources_without_network(self):
        from joint_quote_window import digest

        def run(start):
            views = []
            for gen in (1, 2):
                ref = dict(block=self.block, owner_service='chain-parser-go', online_generation=gen,
                           journal_seq=gen, canonical_epoch=1, scope_hash='scope')
                rows = []
                for i, (_, req) in enumerate(quotes._requests()):
                    paid, received = quotes._fill(self.pool, req)
                    identity = dict(request_hash=digest(req), plan_hash=digest([start, gen, i]),
                                    execution_binding_hash=digest({}), expires=start)
                    prefix = 'xo-' if req['kind'] == 'EXACT_OUT' else ''
                    q = dict(kind=req['kind'], quoteId=prefix + digest(identity), quoteViewId=digest(ref),
                             requestHash=identity['request_hash'], executionBinding={}, executionBindingHash=digest({}),
                             planHash=identity['plan_hash'], validity=dict(expiresAtMs=start), searchPolicyHash='policy',
                             consumedIn=str(paid), grossBuyAmount=str(received))
                    rows.append(dict(request=req, quote=q))
                views.append(dict(snapshot=dict(reference=ref, pools=[deepcopy(self.pool)], source='CURRENT_CHAIN_STATE'),
                                  view=digest(ref), rows=rows))
            mark = dict(blockHash=self.block['hash'], numberOrSlot='101', timestampMs='9000', canonicalEpoch='1',
                        journalSeq='1', onlineGeneration='1')
            reply = dict(status=503, body=dict(chainKey='evm:56', error='CHAIN_NOT_READY', stateWatermark=mark))
            rejected = [dict(kind=req['kind'], sell_token=req['sellToken'], reply=reply) for _, req in quotes._requests()]
            return dict(case='bsc-recent-pancake-v2', passed=True, archive_sha256='a' * 64, views=views,
                        parser_pids=[1, 2], router_pid=3, parser_sha256='b' * 64, router_sha256='c' * 64,
                        withdrawn=dict(ready=False, rejected=rejected))

        header = dict(number='0x65', timestamp='0x9', hash=self.block['hash'], parentHash=self.block['parent_hash'])
        replies = ['0x38', header] + ['0x' + result for _, _, result in quotes._calls(self.pool)]
        answers = {url: iter(replies) for url in quotes.SOURCES}
        old, new = run(10000), run(11000)
        # Stub unrelated quote internals only. The source records, old-report
        # binding, process, identities and cross-run checks are exercised here.
        with patch.object(quotes, 'verify_fills'), patch.object(quotes, '_binding', return_value=digest({})), \
                patch('joint_quote_window.audit_search_policy') as audit:
            with patch('parser_pool_witness.rpc_wire', side_effect=lambda url, *_: quotes.canonical(
                    dict(jsonrpc='2.0', id=1, result=next(answers[url]))).encode()):
                archive = quotes.compare(old, digest(old))
            original = deepcopy(archive)
            with patch('parser_pool_witness.rpc_wire', side_effect=AssertionError('unexpected network')):
                quotes.recheck(old, digest(old), new, digest(new), archive)
                self.assertEqual(audit.call_count, 16)
                self.assertEqual(archive, original)
                with self.assertRaisesRegex(ValueError, 'BASELINE_REQUIRED'):
                    quotes.recheck(old, digest(old), old, digest(old), archive)
                with self.assertRaisesRegex(ValueError, 'RECENT_ARCHIVE'):
                    quotes.recheck(old, 'e' * 64, new, digest(new), archive)
                for path, value, code in [
                    (('archive_sha256',), 'd' * 64, 'BASELINE_ARCHIVE'),
                    (('units',), [{}], 'BASELINE_UNITS'),
                    (('views', 0, 'snapshot', 'reference', 'owner_service'), 'bad', 'BASELINE'),
                    (('views', 0, 'rows', 0, 'quote', 'quoteId'), 'bad', 'QUOTE_ID'),
                    (('views', 0, 'rows', 0, 'quote', 'searchPolicyHash'), 'bad', 'MIXED_POLICIES'),
                    (('withdrawn', 'rejected', 0, 'reply', 'status'), 200, 'WITHDRAWN'),
                    (('withdrawn', 'rejected', 0, 'reply', 'body', 'stateWatermark', 'journalSeq'), '2', 'WITHDRAWN'),
                ]:
                    bad = deepcopy(new)
                    obj = bad
                    for k in path[:-1]:
                        obj = obj[k]
                    obj[path[-1]] = value
                    with self.subTest(path=path), self.assertRaisesRegex(ValueError, code):
                        quotes.recheck(old, digest(old), bad, digest(bad), archive)

    def test_offline_source_recomputes_expected_amount_and_anchor(self):
        header = dict(number='0x65', timestamp='0x9', hash=self.block['hash'], parentHash=self.block['parent_hash'])
        answers = iter(['0x38', header] + ['0x' + result for _, _, result in quotes._calls(self.pool)])

        def wire(*_):
            return quotes.canonical(dict(jsonrpc='2.0', id=1, result=next(answers))).encode()

        url = quotes.SOURCES[0]
        with patch('parser_pool_witness.rpc_wire', side_effect=wire):
            records = quotes._source(url, self.block, self.pool, None)
        self.assertEqual(len(records), 17)
        self.assertEqual(quotes._source(url, self.block, self.pool, records), records)
        final = records[-1]
        final['response'] = quotes.canonical(dict(jsonrpc='2.0', id=1, result='0x' + '0' * 256))
        final['response_sha256'] = quotes.digest(final['response'].encode())
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_CALL'):
            quotes._source(url, self.block, self.pool, records)
        records[2]['request']['params'][1]['requireCanonical'] = False
        with self.assertRaisesRegex(RuntimeError, 'WITNESS_REQUEST'):
            quotes._source(url, self.block, self.pool, records)
