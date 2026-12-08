from contextlib import ExitStack
from copy import deepcopy
import hashlib
import json
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import call, patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from current_v2_evidence import provider_id
from r02_public_factory_process import proxy, rpc_request_key, slipstream_event_identity
from slipstream_history_window import (
    ACTIVE, ACTIVE_HEIGHT, LEGACY, READ_ONLY_METHODS, audit_state, capture_cached_blocks, history_job, verify_follow,
)


class SlipstreamHistoryWindowTests(unittest.TestCase):
    def test_active_receipt_cache_keeps_exact_methods_and_original_provider_replies(self):
        url, height = 'https://one.example', 12
        header = dict(number=hex(height), hash='block', parentHash='parent', transactions=['tx'],
                      receiptsRoot='receipts', transactionsRoot='txs', stateRoot='state')
        body = dict(header, transactions=[dict(hash='tx')])
        receipt = dict(transactionHash='tx', blockHash='block', transactionIndex='0x0', logs=[])
        hash_key = rpc_request_key('eth_getBlockByHash', ['block', False])
        receipt_key = rpc_request_key('eth_getBlockReceipts', ['block'])
        cached = {hash_key: header, receipt_key: [receipt]}
        with patch('slipstream_history_window.rpc', side_effect=[header, body]) as read:
            result = capture_cached_blocks(url, [height], cached)
        self.assertEqual(read.call_args_list, [call(url, 'eth_getBlockByNumber', ['0xc', False]),
                                               call(url, 'eth_getBlockByNumber', ['0xc', True])])
        self.assertEqual(result[hash_key], cached[hash_key])
        self.assertEqual(result[receipt_key], cached[receipt_key])
        self.assertEqual(result[rpc_request_key('eth_getTransactionReceipt', ['tx'])], receipt)

    def test_active_window_pins_three_exact_swaps_even_if_other_views_agree(self):
        previous = dict(block=dict(number_or_slot=ACTIVE_HEIGHT, hash=ACTIVE.current_hashes[0]), journal_seq=2)
        block = dict(number_or_slot=ACTIVE_HEIGHT + 1, hash=ACTIVE.current_hashes[1],
                     parent_hash=ACTIVE.current_hashes[0])
        reference = dict(previous, block=block, journal_seq=3)
        snapshot = dict(reference=reference, pools=[])
        expected = [slipstream_event_identity(ACTIVE.case, block, swap) for _, swap in ACTIVE.case.expected_slipstream_swaps]
        normalized = dict(decoder_version='base-slipstream-swaps/1', reverted_blocks=[],
                          blocks=[dict(block=block, swaps=deepcopy(expected))])
        record = dict(reference=reference, pools=[], kind='BLOCK_COMMIT', normalized_facts=normalized)
        journal = dict(status=200, body=[record])
        with (patch('slipstream_history_window.factory_receipt_logs'),
              patch('slipstream_history_window.slipstream_receipt_swaps', return_value=expected),
              patch('slipstream_history_window.slipstream_pool', return_value={'core': expected[-1]['concentrated']})):
            self.assertEqual(verify_follow(previous, snapshot, journal, [{}, {}], ACTIVE), (record, 3))
        mutated = normalized['blocks'][0]['swaps']
        mutated[0]['amount0_in'] = '1'
        with (patch('slipstream_history_window.factory_receipt_logs'),
              patch('slipstream_history_window.slipstream_receipt_swaps', return_value=mutated)):
            with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_HISTORY_ACTIVE_EXPECTED_SWAPS'):
                verify_follow(previous, snapshot, journal, [{}, {}], ACTIVE)
        self.assertEqual(LEGACY.spacing, 200)
        self.assertEqual(LEGACY.case.creation_height, 48157126)

    def test_rpc_proxy_denies_a_batch_with_an_out_of_window_method(self):
        requests = [dict(jsonrpc='2.0', id=1, method='eth_chainId', params=[]),
                    dict(jsonrpc='2.0', id=2, method='eth_sendRawTransaction', params=['0x'])]
        denied = threading.Event()
        with ExitStack() as stack, patch('r02_public_factory_process.subprocess.run') as upstream:
            address = proxy(stack, 'https://example.invalid', lambda: 1,
                            allowed_methods=READ_ONLY_METHODS, offline_miss=denied)
            with self.assertRaises(HTTPError) as error:
                urlopen(Request(address, data=json.dumps(requests).encode()), timeout=2)
            self.assertEqual(error.exception.code, 403)
            self.assertTrue(denied.is_set())
            upstream.assert_not_called()

    def test_offline_witness_cannot_fall_back_to_http(self):
        endpoints = ['https://one.example', 'https://two.example']
        block = {'number_or_slot': 67575372}
        snapshot = {'reference': {'block': block}, 'pools': []}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            evidence = dict(block=block, sources=[dict(source_id=provider_id(url), records=None) for url in endpoints])
            data = json.dumps(evidence).encode()
            (path / 'pool-state.json').write_bytes(data)
            with patch('slipstream_history_window.read_endpoint') as read:
                with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_HISTORY_RETAINED_WITNESSES'):
                    audit_state(endpoints, snapshot, path, path / 'pool-state.json', hashlib.sha256(data).hexdigest())
                read.assert_not_called()

    def test_fixed_history_job_requires_the_exact_older_block_and_owner_epoch(self):
        old = {'number_or_slot': 48157126, 'hash': 'old'}
        initial = {'block': {'number_or_slot': 67575370, 'hash': 'current'}, 'canonical_epoch': 2}
        job = dict(Reason='ACCEPTANCE_FIXED_HISTORY_GAP', From=48157126, To=48157126,
                   Next=48157127, Done=True, LastHash='old', Baseline=initial['block'], CanonicalEpoch=2)
        status = dict(history=dict(Queue=dict(Jobs=[job], AcceptanceFixedHeight=48157126, Complete=False)))
        self.assertEqual(history_job(status, old, initial), job)
        job['CanonicalEpoch'] = 1
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_HISTORY_FIXED_JOB'):
            history_job(status, old, initial)
