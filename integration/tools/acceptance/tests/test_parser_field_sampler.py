"""Check the requests made when a Parser advances during a sample."""

from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_sampler import SOL_FINALIZED, SOL_HEADER, Sampler


def ready(height):
    return {'ready': True, 'snapshot_ref': {'block': {'number_or_slot': height}}}


class ParserFieldSamplerTests(unittest.TestCase):
    def sample(self, chain, tag, before, after, rpc_responses):
        policy = dict(chain_key=chain, confirmation_tag=tag, max_sample_ms=1000)
        sampler = Sampler(policy, 'http://localhost:8080', 'http://localhost:8081', None)
        trace = Mock()
        trace.owner.side_effect = [('initial status', ready(before)), ('rechecked status', ready(after))]
        trace.rpc.side_effect = rpc_responses
        with (patch.object(sampler, 'owner_read', trace.owner), patch.object(sampler, 'rpc_read', trace.rpc),
              patch('parser_field_sampler.time.monotonic', return_value=10)):
            result = sampler.sample(deadline=10.5)
        return result, trace.mock_calls, sampler.chain_route + '/status'

    def test_evm_recheck_reads_only_changed_intermediate_height_before_head_confirmation(self):
        result, calls, route = self.sample('evm:8453', 'safe', 101, 102, [
            ('witness head', {'number': '0x67'}), ('initial anchor', {}),
            ('changed anchor unavailable', None), ('witness head again', {}),
        ])
        self.assertEqual(result['anchor_after'], 'changed anchor unavailable')
        self.assertEqual(calls, [
            call.owner(route, 10.5),
            call.rpc('eth_getBlockByNumber', ['safe', False], 10.5),
            call.rpc('eth_getBlockByNumber', ['0x65', False], 10.5),
            call.owner(route, 10.5),
            call.rpc('eth_getBlockByNumber', ['0x66', False], 10.5),
            call.rpc('eth_getBlockByNumber', ['0x67', False], 10.5),
        ])

    def test_solana_recheck_uses_exact_finalized_slot_inside_witness_range(self):
        result, calls, route = self.sample('solana:mainnet-beta', 'finalized', 104, 107, [
            ('witness slot', 110), ('witness head', {}), ('initial anchor', {}), ('changed anchor', {}),
        ])
        self.assertEqual(result['anchor_after'], 'changed anchor')
        self.assertIsNone(result['head_recheck'])
        self.assertEqual(calls, [
            call.owner(route, 10.5),
            call.rpc('getSlot', [SOL_FINALIZED], 10.5),
            call.rpc('getBlock', [110, SOL_HEADER], 10.5),
            call.rpc('getBlock', [104, SOL_HEADER], 10.5),
            call.owner(route, 10.5),
            call.rpc('getBlock', [107, SOL_HEADER], 10.5),
        ])

    def test_no_duplicate_or_out_of_range_second_witness_read(self):
        for after in (101, 103, 104, True, None):
            with self.subTest(after=after):
                result, calls, route = self.sample('evm:8453', 'finalized', 101, after, [
                    ('witness head', {'number': '0x67'}), ('initial anchor', {}),
                ])
                self.assertNotIn('anchor_after', result)
                self.assertEqual(calls, [
                    call.owner(route, 10.5),
                    call.rpc('eth_getBlockByNumber', ['finalized', False], 10.5),
                    call.rpc('eth_getBlockByNumber', ['0x65', False], 10.5),
                    call.owner(route, 10.5),
                ])
