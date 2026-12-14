"""Normal-process replay must reject unrecorded calls and changed fixed-H identity."""
import json
from pathlib import Path
import shutil
import sys
import tempfile
import unittest
from unittest.mock import patch

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
import r01_fixed_evm_replay as fixed
import r01_public_catalog_evm_process as process

AVALANCHE = 'avalanche-getter-anchor.43nmhr50'
BSC = 'bsc-lm-proof.CnFonFFC'


class QuoterObservationTests(unittest.TestCase):
    def test_bidirectional_observations_require_both_matching_rpc_calls(self):
        quoter = json.loads(fixed.read_blob(fixed.ROOT, fixed.ETHEREUM_V3_QUOTER))
        weth = '0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2'
        usdc = '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48'
        report = {
            'quote_request': {'chainKey': 'evm:1', 'sellToken': weth,
                              'buyToken': usdc, 'sellAmount': '100000000000000'},
            'quote': {'body': {
                'snapshotRef': {'block': {'hash': quoter['anchor']['hash'],
                                          'number_or_slot': 26511767}},
                'quality': {'candidateScope': [quoter['pool']]},
                'grossBuyAmount': '165469',
            }},
            'reverse_quote': {
                'request': {'chainKey': 'evm:1', 'sellToken': usdc,
                            'buyToken': weth, 'sellAmount': '165469'},
                'reply': {'body': {'grossBuyAmount': '99899734307169'}},
            },
        }
        fixed.verify_ethereum_v3_quoter(quoter, report)
        reverse = report['reverse_quote']['request']
        with patch.dict(reverse, sellToken=weth), self.assertRaisesRegex(ValueError, 'FIXED_QUOTER_REQUEST'):
            fixed.verify_ethereum_v3_quoter(quoter, report)
        with patch.dict(quoter, observations=quoter['observations'][:2]), self.assertRaisesRegex(ValueError, 'FIXED_QUOTER_TWO_SOURCES'):
            fixed.verify_ethereum_v3_quoter(quoter, report)
        response = quoter['observations'][1]['response']
        with patch.dict(response, result='0x' + '00' * 128), self.assertRaisesRegex(ValueError, 'FIXED_QUOTER_RESPONSE'):
            fixed.verify_ethereum_v3_quoter(quoter, report)


class GridProbeTests(unittest.TestCase):
    def setUp(self):
        self.forward = dict(chainKey='evm:1', kind='EXACT_IN', sellToken='A', buyToken='B', sellAmount='200',
                            caller='sender', recipient='recipient', slippageBps=50, verification='FAST')
        self.reverse = dict(self.forward, sellToken='B', buyToken='A', sellAmount='100')
        self.report = dict(parser_baseline=dict(body=dict(reference='block')), quote_request=self.forward,
                           quote=self.reply('200', '100'), pool_gross_equals_original_VM_recipient_delta=True)
        self.responses = [self.reply('100', '198'), self.reply('199', '100', True), self.reply('100', '198', True)]

    @staticmethod
    def reply(sold, bought, out=False):
        body = dict(kind='EXACT_OUT' if out else 'EXACT_IN', quoteId='quote', planHash='plan',
                    executionBindingHash='execution', quoteViewId='view', snapshotRef='block',
                    consumedIn=sold, grossBuyAmount=bought, refund='0')
        if out:
            body.update(requiredSellAmount=sold, buyAmount=bought)
        return dict(status=200, body=body)

    def test_grid_preserves_addresses_and_uses_each_output_as_its_own_target(self):
        with patch.object(process, 'read_http', side_effect=self.responses) as read:
            process.GridProbe(exact_out=True).probe('router', 'token', self.report)
        out = dict(chainKey='evm:1', kind='EXACT_OUT', caller='sender', recipient='recipient',
                   maxSellAmount=str(2**256 - 1), slippageBps=0, verification='FAST')
        requests = [dict(out, sellToken='A', buyToken='B', buyAmount='100'),
                    dict(out, sellToken='B', buyToken='A', buyAmount='198')]
        self.assertEqual([call.args for call in read.call_args_list],
                         [('router/v1/quote', 'token', self.reverse),
                          ('router/v1/quote-exact-out', 'token', requests[0]),
                          ('router/v1/quote-exact-out', 'token', requests[1])])
        self.assertEqual(self.report['process_reverse_exact_in'], dict(request=self.reverse, reply=self.responses[0]))
        self.assertEqual(self.report['process_exact_out'],
                         [dict(request=req, reply=reply) for req, reply in zip(requests, self.responses[1:], strict=True)])

    def test_original_v2_only_requests_addressed_reverse(self):
        with patch.object(process, 'read_http', return_value=self.responses[0]) as read:
            process.GridProbe(exact_out=False).probe('router', 'token', self.report)
        read.assert_called_once_with('router/v1/quote', 'token', self.reverse)
        self.assertNotIn('process_exact_out', self.report)

    def test_grid_rejects_rejected_estimated_stale_and_mismatched_directions(self):
        probe = process.GridProbe(exact_out=True)
        for index, change in [(0, dict(snapshotRef='other')), (0, dict(estimateOnly=True)),
                              (1, dict(buyAmount='198')), (1, dict(executionBindingHash='')),
                              (2, dict(quoteViewId='other')), (2, dict(requiredSellAmount='99'))]:
            with self.subTest(index=index, change=change), patch.dict(self.responses[index]['body'], change), \
                    patch.object(process, 'read_http', side_effect=self.responses), \
                    self.assertRaisesRegex(ValueError, 'GRID_PROCESS_'):
                probe.probe('router', 'token', self.report)
        with patch.object(process, 'read_http', return_value=dict(status=503)), \
                self.assertRaisesRegex(ValueError, 'GRID_PROCESS_REVERSE'):
            probe.probe('router', 'token', self.report)


class PublicProcessTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(cls.enterClassContext(tempfile.TemporaryDirectory())).resolve()
        fixed_archive_dir = fixed.BASE / 'evidence'
        base = cls.root / fixed.BASE.relative_to(fixed.ROOT)
        cls.history = base / 'evm-continuation-v2'
        for name in ('avalanche-uniswap-v3-101597996.tar.gz', 'bsc-pancake-v3-136166651.tar.gz'):
            fixed.unpack(fixed_archive_dir / name, fixed.ARCHIVES[name], workspace=cls.root)
        cls.enterClassContext(patch.object(process, 'ROOT', cls.root))

    def reference(self, path):
        return {'path': path.relative_to(self.root).as_posix(),
                'sha256': process.sha256(path.read_bytes())}

    def test_family_capability_does_not_promote_lfj_or_velodrome(self):
        self.assertIsNone(process.normal_profile('lfj-liquidity-book'))
        self.assertIsNone(process.normal_profile('velodrome-v2'))
        self.assertEqual(process.normal_profile('uniswap-v3'), 'uniswap-v3')
        self.assertEqual(process.normal_profile('aerodrome-v2'), 'aerodrome-v2-volatile')

    def test_fixed_h_call_refuses_wrong_anchor_and_public_writes(self):
        rpc = process.FixedRPC(self.history / AVALANCHE, {}, [])
        call = {'to': '0x' + '12' * 20, 'data': '0x12345678'}
        self.assertEqual(rpc.dispatch('eth_chainId', []), '0xa86a')
        with self.assertRaisesRegex(ValueError, 'NORMAL_METHOD_NOT_CAPTURED'):
            rpc.dispatch('eth_sendRawTransaction', ['0x12'])
        with self.assertRaisesRegex(ValueError, 'NORMAL_WRONG_FIXED_HASH'):
            rpc.dispatch('eth_call', [call, {'blockHash': '0x' + '00' * 32, 'requireCanonical': True}])
        with self.assertRaisesRegex(ValueError, 'NORMAL_UNRECORDED_PUBLIC_ABI_CALL'):
            rpc.dispatch('eth_call', [call, {'blockHash': rpc.header['hash'], 'requireCanonical': True}])

    def test_recent_only_endpoint_genesis_failure_keeps_exact_public_fallback(self):
        source = self.history / BSC
        anchor_path = source / 'anchor.json'
        anchor = process.load_json(anchor_path)
        original = anchor_path.read_bytes()
        self.addCleanup(anchor_path.write_bytes, original)
        shutil.copyfile(self.root / anchor['genesis']['path'], source / 'auxiliary-genesis.json')
        anchor['genesis'] = self.reference(source / 'genesis.json')
        failed = process.load_json(source / 'genesis.json')
        self.assertIn('error', failed['response'])
        anchor_path.write_text(json.dumps(anchor))
        rpc = process.FixedRPC(source, {}, [])
        genesis = rpc.dispatch('eth_getBlockByNumber', ['0x0', False])
        self.assertEqual(genesis['hash'], '0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b')

    def test_preserved_failed_public_attempt_does_not_poison_success_cache(self):
        source = self.history / AVALANCHE
        anchor = process.load_json(source / 'anchor.json')['anchor']
        sample = source / 'deployment-capture-2_cqma8f/1/samples/avalanche-uniswap-v3/04-eth_call.json'
        record = process.load_json(sample)
        response = record['response']
        request = {'id': response['id'], 'method': record['method'], 'params': record['params']}
        success = source / 'test-success-batch.json'
        success.write_text(json.dumps({'requests': [request], 'response': [response]}))
        failed = source / 'test-failed-batch.json'
        failed.write_text(json.dumps({'requests': [request],
                                      'response': {'error': {'code': -32000, 'message': 'unavailable'}}}))
        capture = {'catalog_row': {'anchor': anchor}, 'call_count': 1,
                   'public_batches': [self.reference(failed), self.reference(success)]}
        target = request['params'][0]
        self.assertEqual(process.captured_calls(capture),
                         {process.call_key(target['to'], target['data']): response['result']})

    def test_actual_original_receipts_and_block_projection_remain_bound(self):
        source = self.history / AVALANCHE
        receipts_wire = source / '023-block-receipts.json'
        shutil.copyfile(receipts_wire, source / 'canonical-native-receipts.json')
        rpc = process.FixedRPC(source, {}, [])
        block = rpc.dispatch('eth_getBlockByNumber', ['finalized', False])
        self.assertEqual(block['hash'], rpc.header['hash'])
        self.assertEqual(block['transactions'], [tx['hash'] for tx in rpc.header['transactions']])
        receipts = rpc.dispatch('eth_getBlockReceipts', [block['hash']])
        self.assertEqual(receipts, process.load_json(receipts_wire)['response']['result'])
        self.assertEqual([receipt['transactionHash'] for receipt in receipts], block['transactions'])
        self.assertTrue(all(receipt['blockHash'] == block['hash'] for receipt in receipts))
        with self.assertRaisesRegex(ValueError, 'NORMAL_UNRECORDED_HEADER'):
            rpc.dispatch('eth_getBlockByNumber', ['0x123', False])


if __name__ == '__main__':
    unittest.main()
