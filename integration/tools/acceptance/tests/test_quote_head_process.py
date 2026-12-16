"""Exercise HEAD ancestry across real Go and Router processes on local EVM data."""
from contextlib import ExitStack
import os
from pathlib import Path
import secrets
import sys
import tempfile
import time
import unittest

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE.parent), str(HERE)]
from configuration import config_for
from current_v2_evidence import POOL
from infrastructure import port
from parser_tls_process import origin
from r01_public_catalog_solana_process import read_http
from r04_solana_head_first_recovery import await_http, running
from reorg_smoke import GENESIS
from test_parser_field_process import fixture_endpoint
from test_parser_kafka_loss_process import ArchivedPairChain, cold_amounts, cold_requests


class SplitHead(ArchivedPairChain):
    latest = 102
    fork = False

    def block(self, number, secondary=False):
        block = super().block(number, secondary)
        if self.fork and number == 101:
            block['parentHash'] = '0x' + 'aa' * 32
        return block


class QuoteHeadProcessTests(unittest.TestCase):
    @unittest.skipUnless(os.getenv('XONE_HEAD_PARSER') and os.getenv('XONE_HEAD_ROUTER'),
                         'requires explicit Go parser and Router binaries')
    def test_intermediate_fork_invalidates_cached_and_fresh_quotes(self):
        with ExitStack() as stack:
            root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
            chain = SplitHead(root)
            sources = [stack.enter_context(fixture_endpoint(chain.provider(i))) for i in (False, True)]
            token = secrets.token_urlsafe(32)
            owner = config_for('chain-parser-go', root / 'owner', token, port())
            owner['history']['enabled'] = False
            owner['journal'].update(source_urls=[origin(owner)], poll_interval_ms=1000)
            pool = dict(POOL, protocol='uniswap-v2', program_id='', accounts=[])
            network, = owner['chains']
            network.update(genesis_hash=GENESIS, confirmation_tag='finalized', rpc_urls=sources,
                           auto_reorg_window=2, pools=[pool])

            def start(binary, directory, config):
                process = stack.enter_context(running(os.environ[binary], root / directory, config))
                await_http(process, lambda: read_http(origin(config) + '/health/ready', token),
                           lambda r: r['http_status'] == 200, time.monotonic() + 25, directory)

            start('XONE_HEAD_PARSER', 'owner', owner)
            router = config_for('dex-router', root / 'router', token, port())
            router['chains'] = [dict(network, rpc_urls=[], pools=[])]
            router['journal'].update(source_urls=[origin(owner)], source_auth_tokens={origin(owner): token})
            router['routing'].update(max_state_age_ms=120000, quote_ttl_ms=60000, route_activation_cost='0')
            start('XONE_HEAD_ROUTER', 'router', router)
            head_url = origin(owner) + '/internal/chains/evm:31337/quote-head'
            policy = dict(consistency='HEAD', maxAgeBlocks=2)
            # The fixture has pair identity and reserves, but no funded ExactOut evidence.
            requests = []
            for path, body in cold_requests(pool):
                requests.append((path, dict(body, statePolicy=policy)))
                if body['kind'] == 'EXACT_IN':
                    requests.append((path, dict(body, statePolicy=policy, caller='0x' + '11' * 20,
                                                recipient='0x' + '22' * 20)))
            self.assertEqual(len(requests), 6)
            self.assertEqual(
                {(body['sellToken'], body['buyToken'], body['kind'], 'caller' in body) for _, body in requests},
                {(sell, buy, kind, addressed)
                 for sell, buy in ((pool['token0'], pool['token1']), (pool['token1'], pool['token0']))
                 for kind, addressed in (('EXACT_IN', False), ('EXACT_IN', True), ('EXACT_OUT', False))})
            previous = {}
            for stage in ('initial', 'cached', 'fork', 'restored'):
                chain.fork = stage == 'fork'
                head = read_http(head_url, token)
                with self.subTest(stage=stage, service='owner'):
                    self.assertEqual(head['http_status'], 503 if chain.fork else 200)
                for i, (path, body) in enumerate(requests):
                    response = read_http(origin(router) + path, token, body)
                    if chain.fork:
                        with self.subTest(stage=stage, service='router', index=i, kind=body['kind'],
                                          sell=body['sellToken'], addressed='caller' in body):
                            self.assertEqual(response['http_status'], 503)
                            q = response['body']
                            self.assertEqual(q.get('error'), 'QUOTE_HEAD_UNAVAILABLE')
                            self.assertTrue({'quoteId', 'snapshotRef', 'routes'}.isdisjoint(q))
                        continue
                    q = response['body']
                    self.assertEqual(response['http_status'], 200, q)
                    self.assertEqual(q['snapshotRef']['block']['hash'], chain.block(100)['hash'])
                    self.assertEqual(q['observedHead']['hash'], chain.block(102)['hash'])
                    self.assertEqual(q['stateAgeBlocks'], 2)
                    sold, bought = cold_amounts(body, (1000100, 1000000), body['sellToken'] == pool['token0'])
                    self.assertEqual(q['grossBuyAmount'], bought)
                    self.assertEqual(q['requiredSellAmount' if body['kind'] == 'EXACT_OUT' else 'consumedIn'], sold)
                    if 'caller' in body:
                        self.assertEqual(q['validity']['maxBlock'], 102)
                        if stage == 'cached':
                            self.assertEqual(q['quoteId'], previous[i])
                        previous[i] = q['quoteId']
