import json
from contextlib import ExitStack
from dataclasses import replace
from pathlib import Path
import sys
import unittest
from unittest.mock import patch
from urllib.request import Request, urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from r02_public_factory_process import CASES, prefetch_receipts, proxy, rpc_request_key, slipstream_reference


class CapturedRPCProxyTests(unittest.TestCase):
    def test_slipstream_reference_retries_rate_limit_without_changing_the_pinned_read(self):
        case = CASES['slipstream-swaps-follow']
        error = ValueError('eth_getBlockByNumber curl: (56) The requested URL returned error: 429')
        with (patch('r02_public_factory_process.rpc', side_effect=error) as read,
              patch('r02_public_factory_process.time.sleep') as sleep):
            with self.assertRaisesRegex(ValueError, '429'):
                slipstream_reference(case, case.sources[0])
            self.assertEqual([call.args for call in read.call_args_list],
                             [(case.sources[0], 'eth_getBlockByNumber', [hex(case.quote_height), False])] * 4)
            self.assertEqual([call.args[0] for call in sleep.call_args_list], [0.5, 1, 2])

    def test_bulk_receipt_response_is_retained_only_for_its_source(self):
        case = replace(CASES['bsc-v3-recovery'], probe_height=12, quote_height=12)
        block_hash = '0x' + 'a' * 64
        tx_hash = '0x' + 'b' * 64
        header = {'number': '0xc', 'hash': block_hash}
        receipt = {'blockHash': block_hash, 'transactionHash': tx_hash}

        def batch(_endpoint, calls):
            method, _params = calls[0]
            if method == 'eth_chainId':
                return ['0x38', {'hash': case.genesis}]
            if method == 'eth_getBlockByNumber':
                return [dict(header, transactions=[tx_hash]), dict(header, transactions=[{'hash': tx_hash}])]
            self.assertEqual(calls, [('eth_getTransactionReceipt', [tx_hash])])
            return [receipt]

        with (patch('r02_public_factory_process.capture_rpc_batch', side_effect=batch),
              patch('r02_public_factory_process.capture_rpc_reply',
                    return_value={'jsonrpc': '2.0', 'id': 0, 'result': [receipt]}) as bulk):
            captured = prefetch_receipts(case)

        first, second = case.sources
        bulk.assert_called_once_with(first, {'jsonrpc': '2.0', 'id': 0, 'method': 'eth_getBlockReceipts',
                                            'params': [block_hash]}, 'eth_getBlockReceipts')
        bulk_key = rpc_request_key('eth_getBlockReceipts', [block_hash])
        tx_key = rpc_request_key('eth_getTransactionReceipt', [tx_hash])
        self.assertEqual(captured[first][bulk_key], [receipt])
        self.assertNotIn(bulk_key, captured[second])
        self.assertEqual(captured[first][tx_key], captured[second][tx_key])

    def test_captured_batch_keeps_request_ids_and_response_shape(self):
        header = {'number': '0x12', 'hash': '0xexample'}
        recorded = {
            rpc_request_key('eth_chainId', []): '0x1',
            rpc_request_key('eth_getBlockByNumber', ['0x12', False]): header,
        }
        requests = [
            {'jsonrpc': '2.0', 'id': 9, 'method': 'eth_chainId'},
            {'jsonrpc': '2.0', 'id': 3, 'method': 'eth_getBlockByNumber', 'params': ['finalized', False]},
        ]
        expected = [
            {'jsonrpc': '2.0', 'id': 9, 'result': '0x1'},
            {'jsonrpc': '2.0', 'id': 3, 'result': header},
        ]
        with ExitStack() as stack, patch('r02_public_factory_process.subprocess.run') as upstream:
            url = proxy(stack, 'https://example.invalid', lambda: 0x12, recorded)

            def send(body):
                request = Request(url, data=json.dumps(body).encode(), headers={'Content-Type': 'application/json'})
                with urlopen(request, timeout=3) as response:
                    return json.load(response)

            self.assertEqual(send(requests), expected)
            self.assertEqual(send(requests[1:]), expected[1:])
            self.assertEqual(send(requests[0]), expected[0])
            upstream.assert_not_called()


if __name__ == '__main__':
    unittest.main()
