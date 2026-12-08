import json
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from current_v2_evidence import provider_id, sha
from slipstream_history_witness import OBSERVATION, _aggregate, _request, verify_active_witness_source, word


class SlipstreamHistoryWitnessTests(unittest.TestCase):
    def setUp(self):
        self.endpoint = 'https://witness.example'
        self.block = dict(chain_key='evm:8453', number_or_slot=50, hash='0x' + 'ab' * 32)
        self.anchor = dict(blockHash=self.block['hash'], requireCanonical=True)
        self.address = '0x' + '11' * 20
        self.pool = '0x' + '22' * 20
        self.origin = '0x' + '33' * 20
        self.case = SimpleNamespace(chain='evm:8453', new_pool=self.pool, factory={
            'version': 'aerodrome-slipstream', 'slipstream': {'origins': [self.origin], 'max_observations': 2},
        })
        self.selection = OBSERVATION + word(0)
        self.result = '0x' + ''.join(word(value) for value in (12, 3, 4, 1))
        self.batch_result = '0x' + ''.join(word(value) for value in (50, 64, 1, 32, 128)) + self.result[2:]
        self.direct_request = _request('eth_chainId', [])
        self.item = dict(
            source_id=provider_id(self.endpoint), records=[self.record(self.direct_request, '0x2105')],
            oracle_multicall=dict(endpoint=self.endpoint,
                code=self.record(_request('eth_getCode', [self.address, self.anchor]), '0x15'),
                groups=[self.record(_aggregate(self.address, self.pool, self.anchor, [self.selection]), self.batch_result)]),
        )
        deployment = patch.dict('slipstream_history_witness.V3_MULTICALL', {'evm:8453': (self.address, sha(b'\x15'))})
        deployment.start()
        self.addCleanup(deployment.stop)

    @staticmethod
    def record(request, result):
        response = json.dumps(dict(id=1, jsonrpc='2.0', result=result))
        return dict(request=request, response=response, response_sha256=sha(response.encode()))

    def test_mixed_replay_checks_caller_and_consumes_each_view_once(self):
        witness = verify_active_witness_source(self.endpoint, self.item, self.block, self.case)
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_BATCH_WITNESS_UNCONSUMED'):
            witness.require_consumed()
        call = dict(to=self.pool, data=self.selection, **{'from': self.address})
        request = _request('eth_call', [call, self.anchor])
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_BATCH_WITNESS_GETTER'):
            witness.exchange(self.endpoint, request, 'eth_call')
        call['from'] = self.origin
        self.assertEqual(witness.exchange(self.endpoint, request, 'eth_call')['result'], self.result)
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_BATCH_WITNESS_GETTER'):
            witness.exchange(self.endpoint, request, 'eth_call')
        self.assertEqual(witness.exchange(self.endpoint, self.direct_request, 'eth_chainId')['result'], '0x2105')
        witness.require_consumed()

    def test_rejects_batch_for_another_anchor_and_duplicate_getters(self):
        groups = self.item['oracle_multicall']['groups']
        request = groups[0]['request']
        wrong_anchor = dict(self.anchor, blockHash='0x' + 'cd' * 32)
        groups[0] = self.record(_aggregate(self.address, self.pool, wrong_anchor, [self.selection]), self.batch_result)
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_BATCH_WITNESS_REQUEST'):
            verify_active_witness_source(self.endpoint, self.item, self.block, self.case)
        groups[:] = [self.record(request, self.batch_result)] * 2
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_BATCH_WITNESS_REQUEST'):
            verify_active_witness_source(self.endpoint, self.item, self.block, self.case)
