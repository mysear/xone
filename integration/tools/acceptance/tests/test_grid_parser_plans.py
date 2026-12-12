"""Unit checks for the process transcript after independent MPT verification."""
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from grid_parser_plans import check_factory, check_supplement


class FactoryTranscriptTest(unittest.TestCase):
    def setUp(self):
        self.factory = '0x' + 'aa' * 20
        self.pair = '0x' + 'bb' * 20
        self.pool = dict(pool_id=self.pair, v2={'factory': self.factory},
                         token0='0x' + '11' * 20, token1='0x' + '22' * 20)
        self.anchor = {'blockHash': '0x' + 'ee' * 32, 'requireCanonical': True}
        self.keys = ['0x' + c * 64 for c in '12']
        self.request = [self.factory, self.keys, self.anchor]
        self.entries = [dict(key=key, value=self.pair, proof=['0xab']) for key in self.keys]
        self.proof = dict(address=self.factory, storageProof=self.entries[::-1])
        self.fields = dict(factory_request=dict(method='eth_getProof', params=self.request),
                           factory_proof=self.proof, proofs=[self.proof])

    def check(self, calls):
        check_factory(self.pool, self.fields, calls, self.anchor)

    def test_get_pair_requires_both_directions_at_the_same_anchor(self):
        self.pool['protocol'] = 'uniswap-v2-complete'
        response = sha256(json.dumps('0x' + self.pair[2:].zfill(64)).encode()).hexdigest()
        calls = []
        for a, b in [('1', '2'), ('2', '1')]:
            data = '0xe6a43905' + (a * 40).zfill(64) + (b * 40).zfill(64)
            calls.append(dict(method='eth_call', params=[dict(to=self.factory, data=data), self.anchor],
                              result_sha256=response, error=None))
        self.check(calls)
        for bad in [calls[:1], calls[1:], [calls[0], calls[0]], calls + [dict(calls[1], result_sha256='wrong')]]:
            with self.assertRaises(ValueError):
                self.check(bad)
        changed = deepcopy(calls)
        changed[1]['params'][1]['requireCanonical'] = False
        with self.assertRaises(ValueError):
            self.check(changed)

    def test_native_factory_reply_matches_requested_slots_and_wire_order(self):
        self.pool['protocol'] = 'pancake-v2'
        result = dict(self.proof, storageProof=self.entries)
        response = sha256(json.dumps(result, sort_keys=True).encode()).hexdigest()
        call = dict(method='eth_getProof', params=self.request, result_sha256=response, error=None)
        self.check([call])
        for keys in (self.keys[:1], self.keys[::-1], self.keys[1:] * 2):
            with self.assertRaises(ValueError):
                self.check([dict(call, params=[self.factory, keys, self.anchor])])
        for bad in (dict(call, result_sha256='wrong'), dict(call, error='failed'),
                    dict(call, params=[self.factory, self.keys, 'latest'])):
            with self.assertRaises(ValueError):
                self.check([bad])
        self.entries[1]['value'] = '0x0'
        with self.assertRaisesRegex(ValueError, 'bidirectional factory proof'):
            self.check([call])

    def test_supplement_is_required_for_supplied_factory_fields(self):
        with self.assertRaisesRegex(ValueError, 'original supplement'):
            check_supplement(None, {'case': self.fields}, None, None)
