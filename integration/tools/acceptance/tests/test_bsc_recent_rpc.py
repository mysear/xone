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

    def capture_window(self):
        hashes = ['0x' + digit * 64 for digit in '234']
        headers = {hex(self.height - 3 + i): dict(self.header, number=hex(self.height - 3 + i), hash=h,
                                                 parentHash=hashes[i - 1], transactions=[h])
                   for i, h in enumerate(hashes)}
        log = dict(address=self.pool['id'], blockNumber=hex(self.height - 2), blockHash=hashes[1],
                   transactionHash=hashes[1], topics=[recent.V2_SWAP_TOPIC], data='0x01', logIndex='0x0')

        def reply(endpoint, request, method):
            if method == 'eth_getLogs':
                value = [log]
            elif method == recent.HEADER and request['params'][0] in headers:
                value = headers[request['params'][0]]
            else:
                return self.reply(endpoint, request, method)
            return dict(jsonrpc='2.0', id=request['id'], result=deepcopy(value))

        with patch.object(recent, 'capture_rpc_reply', side_effect=reply):
            window = recent.RecentRPC(self.path, window=True)
        for header in headers.values():
            h = header['hash']
            key = recent.rpc_request_key('eth_getBlockReceipts', [h])
            for source in window.rows.values():
                source[key] = [dict(transactionHash=h, blockNumber=header['number'], blockHash=h,
                                    transactionIndex='0x0', logs=[deepcopy(log)] if h == hashes[1] else [])]
            for address in (recent.CASE.factory['address'], self.pool['id'], self.pool['token0'], self.pool['token1']):
                anchor = dict(blockHash=h, requireCanonical=True)
                key = recent.rpc_request_key('eth_getProof', [address, [], anchor])
                window.rows[recent.SOURCES[0]][key] = dict(address=address)
        return window

    def test_swap_window_requires_all_blocks_and_replays_offline(self):
        window = self.capture_window()
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_INCOMPLETE'):
            window.finish()
        self.assertEqual(window.advance()['number_or_slot'], self.height - 2)
        self.assertEqual(window.advance()['number_or_slot'], self.height - 1)
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_ADVANCE'):
            window.advance()
        digest = window.finish()
        with patch.object(recent, 'rpc', side_effect=AssertionError):
            replay = recent.RecentRPC(self.path, digest, window=True)
            self.assertEqual(replay.blocks, window.blocks)
            replay.advance()
            replay.advance()
            self.assertEqual(replay.finish(), digest)

    def test_bad_parent_or_empty_discovery_rejected(self):
        window = self.capture_window()
        key = recent.rpc_request_key(recent.HEADER, [hex(self.height - 2), False])
        for rows in window.rows.values():
            rows[key]['parentHash'] = self.header['hash']
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_PARENT'):
            recent._blocks(window.rows, True)
        source = window.rows[recent.SOURCES[0]]
        source[next(k for k in source if 'eth_getLogs' in k)] = []
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_NO_SWAP'):
            recent._blocks(window.rows, True)

    def test_missing_middle_proof_or_changed_receipt(self):
        window = self.capture_window()
        middle = window.advance()
        window.advance()
        receipt = window.receipts(middle)[1][0]
        receipt['transactionIndex'] = '0x1'
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_RECEIPTS'):
            window.finish()
        receipt['transactionIndex'] = '0x0'
        receipt['logs'][0]['data'] = '0x02'
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_SWAP_LOGS'):
            window.finish()
        receipt['logs'][0]['data'] = '0x01'
        source = window.rows[recent.SOURCES[0]]
        del source[next(k for k in source if 'eth_getProof' in k and middle['hash'] in k)]
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_PROOF_COVERAGE'):
            window.finish()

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
