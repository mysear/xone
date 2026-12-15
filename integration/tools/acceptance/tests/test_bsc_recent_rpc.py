from contextlib import ExitStack
from copy import deepcopy
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bsc_recent_rpc as recent
from public_rpc_smoke import rpc_wire


class RecentTest(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / 'recent.json.gz'
        self.height = 140000001
        self.header = dict(number=hex(self.height), hash='0x' + 'a' * 64, stateRoot='0x' + 'b' * 64,
                           parentHash='0x' + 'c' * 64, timestamp='0x123')
        self.key = recent.rpc_request_key(recent.HEADER, [hex(self.height), False])
        with patch.object(recent, 'capture_rpc_reply', side_effect=self.reply):
            self.rpc = recent.RecentRPC(self.path)
        self.pool = recent.CASE.static_pool
        self.primary = self.rpc.rows[recent.SOURCES[0]]
        for address in (recent.CASE.factory['address'], self.pool['id'], self.pool['token0'], self.pool['token1']):
            anchor = dict(blockHash=self.header['hash'], requireCanonical=True)
            self.primary[recent.rpc_request_key('eth_getProof', [address, [], anchor])] = dict(address=address)

    def reply(self, endpoint, request, method):
        if method == 'eth_chainId':
            value = '0x38'
        elif request['params'][0] == '0x0':
            value = dict(hash=recent.CASE.genesis)
        elif request['params'][0] == 'finalized' and endpoint == recent.SOURCES[1]:
            value = dict(self.header, number=hex(self.height + 1), hash='0x' + 'd' * 64)
        else:
            value = deepcopy(self.header)
        return dict(jsonrpc='2.0', id=request['id'], result=value)

    def test_replay_retains_lower_finalized_head_and_disables_network(self):
        digest = self.rpc.finish()
        with patch.object(recent, '_capture', side_effect=AssertionError), ExitStack() as stack:
            offline = recent.RecentRPC(self.path, digest)
            self.assertEqual(offline.block['number_or_slot'], self.height)
            for url in offline.serve(stack):
                req = dict(id=1, jsonrpc='2.0', method=recent.HEADER, params=['latest', False])
                raw = rpc_wire(url, req, recent.HEADER, loopback=True)
                self.assertIn(self.header['hash'].encode(), raw)
            self.assertEqual(offline.finish(), digest)
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_DIGEST'):
            recent.RecentRPC(self.path, '0' * 64)
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_EXISTS'):
            recent.RecentRPC(self.path)

    def test_changed_genesis_finality_or_root(self):
        for index, key, field, value in (
                (0, recent.rpc_request_key(recent.HEADER, ['0x0', False]), 'hash', 'bad'),
                (0, recent.FINAL, 'hash', '0x' + '9' * 64),
                (1, self.key, 'stateRoot', '0x' + '1' * 64)):
            rows = deepcopy(self.rpc.rows)
            rows[recent.SOURCES[index]][key][field] = value
            with self.assertRaisesRegex(ValueError, 'BSC_RECENT_'):
                recent._anchor(rows)

    def test_wrong_proof_and_missing_ledger(self):
        key = next(key for key in self.primary if self.pool['token1'] in key)
        self.primary[key]['address'] = self.pool['token0']
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_PROOF_ANCHOR'):
            self.rpc.finish()
        del self.primary[key]
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_PROOF_COVERAGE'):
            self.rpc.finish()
        self.assertFalse(self.path.exists())

    def test_missing_replay_request_never_falls_back(self):
        offline = recent.RecentRPC(self.path, self.rpc.finish())
        with ExitStack() as stack:
            url = offline.serve(stack)[0]
            req = dict(id=2, jsonrpc='2.0', method='eth_getCode', params=[self.pool['id'], hex(self.height)])
            with self.assertRaises(ValueError):
                rpc_wire(url, req, req['method'], loopback=True)
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_INCOMPLETE'):
            offline.finish()
