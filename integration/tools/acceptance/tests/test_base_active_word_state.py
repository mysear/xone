import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from base_active_word_state import verify_state
from current_v2_evidence import sha
from public_rpc_smoke import V3_MULTICALL
from slipstream_history_window import ACTIVE, ACTIVE_HEIGHT, ACTIVE_NEW_POOL, SLIPSTREAM_PROTOCOL
from slipstream_parser_pool_witness import word


def encode(values):
    return '0x' + ''.join(map(word, values))


class BaseWordStateTests(unittest.TestCase):
    def setUp(self):
        chain = 'evm:8453'
        self.block = dict(chain_key=chain, number_or_slot=ACTIVE_HEIGHT, hash=ACTIVE.current_hashes[0], timestamp_ms=1000)
        self.anchor = dict(blockHash=self.block['hash'], requireCanonical=True)
        address = V3_MULTICALL[chain][0]
        runtime = patch.dict(V3_MULTICALL, {chain: (address, sha(b'\x15'))})
        runtime.start()
        self.addCleanup(runtime.stop)
        masks = [1, 2**128 - 1, 1]
        words = [dict(word_pos=i, bitmap=str(mask)) for i, mask in enumerate(masks, -9)]
        indices = [-230400, *range(-204800, -192000, 100), -179200]
        self.indices = iter(indices)
        thin = [dict(tick=i, liquidity_gross='5', liquidity_net='-4') for i in indices]
        ticks = [dict(t, staked_liquidity_net='-1', fee_growth_outside0='6', fee_growth_outside1='7',
                      reward_growth_outside='8', tick_cumulative_outside='-9', seconds_per_liquidity_outside_x128='10',
                      seconds_outside=11, initialized=True) for t in thin]
        factory = ACTIVE.case.factory
        core = dict(factory=factory['address'], factory_code_sha256=factory['factory_code_sha256'],
                    implementation=factory['pool_implementation'], code_sha256=factory['pool_code_sha256'],
                    implementation_code_sha256=factory['pool_implementation_code_sha256'], tick_spacing=100,
                    tick_words=words, ticks=thin, tick=-203537, sqrt_price_x96='123', liquidity='456')
        self.state = dict(core=core, factory_registered=True, unlocked=True, block_number=ACTIVE_HEIGHT,
                          block_hash=self.block['hash'], timestamp=1, ticks=ticks, observation_index=1,
                          observation_cardinality=2, observation_cardinality_next=3)
        self.pool = dict(chain_key=chain, pool_id=ACTIVE_NEW_POOL, protocol=SLIPSTREAM_PROTOCOL,
                         token0=ACTIVE.case.new_token, token1=ACTIVE.case.base_token, slipstream_context=self.state)
        self.calls = dict(zip(['0x3850c7bd', '0x1a686502', '0xd0c93a7c', *['0x5339c296' + word(i) for i in (-9, -8, -7)]],
                              [encode([123, -203537, 1, 2, 3, 1]), *[encode([n]) for n in (456, 100, *masks)]]))
        self.groups = []
        self.height = ACTIVE_HEIGHT

    def exchange(self, request):
        call, anchor = request['params']
        self.assertEqual(anchor, self.anchor)
        if request['method'] == 'eth_getCode':
            result = '0x15'
        elif call['to'] == ACTIVE_NEW_POOL:
            result = self.calls.pop(call['data'])
        else:
            data = call['data']
            count = int(data[74:138], 16)
            self.groups.append(count)
            offsets = [32 * (count + 11 * i) for i in range(count)]
            rows = []
            for _ in range(count):
                self.assertIn('f30dba93' + word(next(self.indices)), data)
                rows.extend([320, 5, -4, -1, 6, 7, 8, -9, 10, 11, 1])
            result = encode([self.height, 64, count, *offsets, *rows])
        response = json.dumps(dict(id=1, jsonrpc='2.0', result=result))
        return dict(request=request, response=response, response_sha256=sha(response.encode()))

    def verify(self):
        return verify_state('https://witness.example', self.block, self.pool, self.exchange)

    def test_full_negative_word_window(self):
        self.assertEqual(self.verify(), 130)
        self.assertFalse(self.calls)
        self.assertEqual(self.groups, [128, 2])

    def test_wrong_slot(self):
        self.state['observation_cardinality_next'] = 4
        with self.assertRaisesRegex(ValueError, 'BASE_WORD_STATE_SLOT'):
            self.verify()

    def test_wrong_outer_word(self):
        self.state['core']['tick_words'][0]['bitmap'] = '0'
        with self.assertRaisesRegex(ValueError, 'BASE_WORD_STATE_BITMAP'):
            self.verify()

    def test_wrong_multicall_height(self):
        self.height += 1
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_BATCH_WITNESS_HEIGHT'):
            self.verify()

    def test_wrong_outer_tick_detail(self):
        self.state['ticks'][-1]['staked_liquidity_net'] = '1'
        with self.assertRaisesRegex(ValueError, 'BASE_WORD_STATE_TICKS'):
            self.verify()

    def test_wrong_core_projection(self):
        self.state['core']['ticks'][0]['liquidity_net'] = '0'
        with self.assertRaisesRegex(ValueError, 'BASE_WORD_STATE_TICKS'):
            self.verify()
