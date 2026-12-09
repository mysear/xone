from copy import deepcopy
from dataclasses import replace
import unittest
from unittest.mock import patch

from test_parser_delivered_evm_state import (
    ANCHOR, CODE, CODE_SHA, HEADER, OWNERS, REFERENCE, URLS, provider_id, rpc_record,
)
from parser_delivered_evm_state import SCOPE, verify_delivered_evm_state
from r02_public_factory_process import CASES


Q96 = 1 << 96


def abi(*values):
    return '0x' + ''.join(f'{value % (1 << 256):064x}' for value in values)


class ParserPoolWitnessV3Tests(unittest.TestCase):
    def fixture(self, case_name, *, fee_protocol=0, extended=True, observation_initialized=1):
        real_case = CASES[case_name]
        case = replace(real_case, factory=dict(real_case.factory, pool_code_sha256=CODE_SHA,
                                              factory_code_sha256=CODE_SHA, tick_word_radius=0,
                                              max_initialized_ticks=8))
        reference = dict(REFERENCE, block=dict(REFERENCE['block'], chain_key=case.chain))
        token0, token1 = sorted((case.base_token, case.new_token))
        protocol = case.factory['version']
        pool = dict(chain_key=case.chain, pool_id=case.new_pool, protocol=protocol,
                    adapter_version=f'{protocol}/core-1', token0=token0, token1=token1, fee_numerator=500,
                    v3=dict(code_sha256=CODE_SHA, sqrt_price_x96=str(Q96), tick=0, liquidity='1000',
                            tick_spacing=10, tick_words=[dict(word_pos=0, bitmap='3')],
                            ticks=[dict(tick=0, liquidity_gross='22', liquidity_net='-4'),
                                   dict(tick=10, liquidity_gross='33', liquidity_net='5')]))
        if fee_protocol:
            pool['v3']['fee_protocol'] = fee_protocol
        if extended:
            pool['v3']['swap_fees'] = dict(
                fee_growth_global0_x128='101', fee_growth_global1_x128='102', protocol_fees0='3', protocol_fees1='4',
                ticks=[dict(tick=0, fee_growth_outside0_x128='21', fee_growth_outside1_x128='22'),
                       dict(tick=10, fee_growth_outside0_x128='31', fee_growth_outside1_x128='32')])
            pool['v3']['oracle'] = dict(
                bank_unix_timestamp=1000, observation_index=1, observation_cardinality=2,
                observation_cardinality_next=3,
                latest_observation=dict(block_timestamp=995, tick_cumulative='-7',
                                        seconds_per_liquidity_cumulative_x128='246'),
                ticks=[dict(tick=0, tick_cumulative_outside='-12', seconds_per_liquidity_outside_x128='400',
                            seconds_outside=6),
                       dict(tick=10, tick_cumulative_outside='8', seconds_per_liquidity_outside_x128='500',
                            seconds_outside=8)])

        factory = case.factory['address']
        records = [rpc_record('eth_chainId', [], hex(int(case.chain.split(':')[1]))),
                   rpc_record('eth_getBlockByNumber', ['0x0', False], dict(number='0x0', hash=case.genesis)),
                   rpc_record('eth_getBlockByNumber', ['0x64', False], HEADER)]

        def call(selector, *values, to=case.new_pool):
            records.append(rpc_record('eth_call', [dict(to=to, data=selector), ANCHOR], abi(*values)))

        call('0x0dfe1681', int(token0, 16))
        call('0xd21220a7', int(token1, 16))
        call('0xc45a0155', int(factory, 16))
        records.extend(rpc_record('eth_getCode', [address, ANCHOR], CODE) for address in (case.new_pool, factory))
        call('0x3850c7bd', Q96, 0, 1, 2, 3, fee_protocol, 1)
        call('0xd0c93a7c', 10)
        call('0x1a686502', 1000)
        call('0xddca3f43', 500)
        call(f'0x1698ee82{int(token0, 16):064x}{int(token1, 16):064x}{500:064x}', int(case.new_pool, 16), to=factory)
        call('0xd0c93a7c', 10)
        call(f'0x5339c296{0:064x}', 3)
        call(f'0xf30dba93{0:064x}', 22, -4, 21, 22, -12, 400, 6, 1)
        call(f'0xf30dba93{10:064x}', 33, 5, 31, 32, 8, 500, 8, 1)
        if protocol == 'pancake-v3':
            call('0x540d4918', 0)
        if extended:
            call('0xf3058399', 101)
            call('0x46141319', 102)
            call('0x1ad8b03b', 3, 4)
            call(f'0x252c09d7{1:064x}', 995, -7, 246, observation_initialized)
        records.append(rpc_record('eth_getBlockByNumber', ['0x64', False], HEADER))
        evidence = dict(version=1, scope=SCOPE, case='test-v3-state', reference=reference, pool_ids=[case.new_pool],
                        sources=[dict(source_id=provider_id(url), records=deepcopy(records)) for url in URLS])
        return case, reference, pool, evidence

    def verify(self, fixture):
        case, reference, pool, evidence = fixture
        with patch.dict(CASES, {'test-v3-state': case}):
            row, = verify_delivered_evm_state('test-v3-state', reference, [pool], evidence, URLS, OWNERS)
        return row

    def test_extended_protocol_fee_and_oracle_use_pinned_raw_words_for_both_deployments(self):
        for case, fee in [('ethereum-v3-follow', 0), ('ethereum-v3-follow', 4 | (7 << 4)),
                          ('bsc-v3-follow', 1500 | (3000 << 16))]:
            with self.subTest(case=case, fee=fee):
                fixture = self.fixture(case, fee_protocol=fee)
                self.assertTrue({'fee_protocol', 'swap_fees', 'oracle'} <= set(self.verify(fixture)['fields']))
                fixture[2]['v3']['swap_fees']['protocol_fees0'] = '5'
                with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_STATE_MISMATCH'):
                    self.verify(fixture)
                fixture[2]['v3']['swap_fees']['protocol_fees0'] = '3'
                fixture[2]['v3']['oracle']['ticks'][0]['tick_cumulative_outside'] = '-11'
                with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_STATE_MISMATCH'):
                    self.verify(fixture)

    def test_legacy_core_transcript_remains_exact_and_cannot_prove_optional_state(self):
        case = 'ethereum-v3-follow'
        legacy = self.fixture(case, extended=False)
        self.assertTrue({'fee_protocol', 'swap_fees', 'oracle'}.isdisjoint(self.verify(legacy)['fields']))
        full_pool = self.fixture(case)[2]
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_REPLAY'):
            self.verify((legacy[0], legacy[1], full_pool, legacy[3]))

    def test_oracle_latest_must_be_initialized_and_only_contains_native_fields(self):
        case = 'ethereum-v3-follow'
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_REPLAY'):
            self.verify(self.fixture(case, observation_initialized=0))
        fixture = self.fixture(case)
        fixture[2]['v3']['oracle']['observations'] = []
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_STATE_MISMATCH'):
            self.verify(fixture)


if __name__ == '__main__':
    unittest.main()
