from copy import deepcopy
from dataclasses import replace
from pathlib import Path
import sys
import unittest
from unittest.mock import patch


sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from current_v2_evidence import canonical, provider_id, sha
from parser_delivered_evm_state import SCOPE, capture_delivered_evm_state, verify_delivered_evm_state
from parser_pool_witness import SCOPE as FIXED_SCOPE
from r02_public_factory_process import CASES


URLS = ['https://rpc.first.example', 'https://rpc.second.example']
OWNERS = [dict(operator='elsewhere.example', endpoint_sha256='1' * 64),
          dict(operator='other-owner.example', endpoint_sha256='2' * 64)]
HEADER = dict(number='0x64', hash='0x' + '2' * 64, parentHash='0x' + '1' * 64, timestamp='0x3e8')
REFERENCE = dict(owner_service='chain-parser-go', writer_epoch=2, journal_seq=7,
                 block=dict(chain_key='evm:1', number_or_slot=100, hash=HEADER['hash'],
                            parent_hash=HEADER['parentHash'], timestamp_ms=1000000))
ANCHOR = dict(blockHash=HEADER['hash'], requireCanonical=True)
CODE = '0x60'
CODE_SHA = sha(bytes.fromhex(CODE[2:]))


def rpc_record(method, params, answer):
    raw = canonical(dict(id=1, jsonrpc='2.0', result=answer))
    return dict(request=dict(id=1, jsonrpc='2.0', method=method, params=params),
                response=raw, response_sha256=sha(raw.encode()))


def abi(*values):
    return '0x' + ''.join(f'{value:064x}' for value in values)


class ParserDeliveredEvmStateTests(unittest.TestCase):
    def setUp(self):
        ethereum = CASES['ethereum']
        self.case = replace(ethereum, quote_height=98, quote_successors=('0x' + '0' * 64, HEADER['hash']),
                            static_pool=dict(ethereum.static_pool, v2=dict(ethereum.static_pool['v2'],
                                                                          expected_code_sha256=CODE_SHA)),
                            factory=dict(ethereum.factory, pool_code_sha256=CODE_SHA, factory_code_sha256=CODE_SHA))
        self.static = self.pool(self.case.static_pool['id'], self.case.static_pool['token0'], self.case.static_pool['token1'])
        self.discovered = self.pool(self.case.new_pool, *sorted((self.case.base_token, self.case.new_token)))
        self.extra = self.pool('0x' + 'd' * 40, self.static['token0'], self.static['token1'])
        self.pools = [self.static, self.extra, self.discovered]
        cases = patch.dict(CASES, {'test-fixed': self.case})
        cases.start()
        self.addCleanup(cases.stop)

    def pool(self, pool_id, token0, token1):
        return dict(chain_key='evm:1', pool_id=pool_id, protocol='uniswap-v2', adapter_version='uniswap-v2/core-1',
                    token0=token0, token1=token1, reserve0='12', reserve1='35')

    def witness(self, pools, *, fixed=False):
        pools = sorted(pools, key=lambda pool: pool['pool_id'])
        factory = self.case.factory['address']
        records = [rpc_record('eth_chainId', [], '0x1'),
                   rpc_record('eth_getBlockByNumber', ['0x0', False], dict(number='0x0', hash=self.case.genesis)),
                   rpc_record('eth_getBlockByNumber', ['0x64', False], HEADER)]
        for pool in pools:
            address = pool['pool_id']
            token0, token1 = (int(pool[key], 16) for key in ('token0', 'token1'))
            for selector, value in (('0x0dfe1681', token0), ('0xd21220a7', token1), ('0xc45a0155', int(factory, 16))):
                records.append(rpc_record('eth_call', [dict(to=address, data=selector), ANCHOR], abi(value)))
            records.append(rpc_record('eth_getCode', [address, ANCHOR], CODE))
            if address == self.case.new_pool:
                records.append(rpc_record('eth_getCode', [factory, ANCHOR], CODE))
            records.extend([
                rpc_record('eth_call', [dict(to=factory, data=f'0xe6a43905{token0:064x}{token1:064x}'), ANCHOR],
                           abi(int(address, 16))),
                rpc_record('eth_call', [dict(to=address, data='0x0902f1ac'), ANCHOR], abi(12, 35, 999)),
            ])
        records.append(rpc_record('eth_getBlockByNumber', ['0x64', False], HEADER))
        evidence = dict(version=1, scope=FIXED_SCOPE if fixed else SCOPE, case='test-fixed', reference=deepcopy(REFERENCE),
                        sources=[dict(source_id=provider_id(url), records=deepcopy(records)) for url in URLS])
        if not fixed:
            evidence['pool_ids'] = [pool['pool_id'] for pool in pools]
        return evidence

    def test_selected_pool_is_verified_with_native_requests_without_counting_extra_pools(self):
        evidence = self.witness([self.static])
        rows = verify_delivered_evm_state('test-fixed', REFERENCE, self.pools, evidence, URLS, OWNERS)
        self.assertEqual(len(rows), 1)
        row, = rows
        self.assertEqual(row['pool_id'], self.static['pool_id'])
        self.assertEqual(row['adapter_version'], self.static['adapter_version'])
        self.assertIn('reserve0', row['fields'])
        self.assertRegex(row['state_sha256'], '^[0-9a-f]{64}$')

        self.static['reserve0'] = '13'
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_STATE_MISMATCH'):
            verify_delivered_evm_state('test-fixed', REFERENCE, self.pools, evidence, URLS, OWNERS)

    def test_fixed_witness_keeps_both_pools_but_accepts_distinct_owner_epochs_on_the_same_block(self):
        evidence = self.witness([self.static, self.discovered], fixed=True)
        delivered = dict(REFERENCE, writer_epoch=99, journal_seq=90)
        rows = verify_delivered_evm_state('test-fixed', delivered, self.pools, evidence, URLS, [])
        self.assertEqual({row['pool_id'] for row in rows}, {self.static['pool_id'], self.discovered['pool_id']})
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_POOL_MISSING'):
            verify_delivered_evm_state('test-fixed', delivered, [self.static], evidence, URLS, [])
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_REFERENCE'):
            different = dict(delivered, block=dict(delivered['block'], parent_hash='0x' + '3' * 64))
            verify_delivered_evm_state('test-fixed', different, self.pools, evidence, URLS, [])

    def test_fresh_wire_binds_full_reference_and_disallows_owner_or_two_aliases(self):
        evidence = self.witness([self.static])
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_REFERENCE'):
            verify_delivered_evm_state('test-fixed', dict(REFERENCE, writer_epoch=3), self.pools, evidence, URLS, OWNERS)
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_SOURCES'):
            verify_delivered_evm_state('test-fixed', REFERENCE, self.pools, evidence, URLS, [])
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_ENDPOINT'):
            verify_delivered_evm_state('test-fixed', REFERENCE, self.pools, evidence, URLS,
                                       [dict(OWNERS[0], endpoint_sha256=sha(URLS[0].encode()))])
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_OPERATORS'):
            verify_delivered_evm_state('test-fixed', REFERENCE, self.pools, evidence,
                                       ['https://eth-mainnet.g.alchemy.com', 'https://eth.blastapi.io'], OWNERS)
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_OPERATORS'):
            verify_delivered_evm_state('test-fixed', REFERENCE, self.pools, evidence,
                                       ['https://eth-mainnet.g.alchemy.com', URLS[1]],
                                       [dict(OWNERS[0], operator='blastapi.io')])

    def test_capture_can_roundtrip_and_rechecks_raw_rpc_transcript(self):
        evidence = self.witness([self.static])
        remaining = {url: iter(source['records']) for url, source in zip(URLS, evidence['sources'], strict=True)}

        def mock_wire(url, request, method):
            record = next(remaining[url])
            self.assertEqual(record['request'], request)
            self.assertEqual(request['method'], method)
            return record['response'].encode()

        with patch('parser_pool_witness.rpc_wire', side_effect=mock_wire):
            captured = capture_delivered_evm_state('test-fixed', REFERENCE, self.pools, [self.static['pool_id']], URLS, OWNERS)
        self.assertEqual(captured, evidence)
        captured['sources'][0]['records'][-1]['response_sha256'] = 'f' * 64
        with self.assertRaisesRegex(ValueError, 'DELIVERED_EVM_WITNESS_REPLAY'):
            verify_delivered_evm_state('test-fixed', REFERENCE, self.pools, captured, URLS, OWNERS)


if __name__ == '__main__':
    unittest.main()
