from copy import deepcopy
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import base_active_word_witness as witness
from slipstream_history_window import ACTIVE, ACTIVE_HEIGHT


def wire(endpoint, request, method):
    height = request['params'][0]
    index = int(height, 16) - ACTIVE_HEIGHT
    header = dict(number=height, hash=ACTIVE.current_hashes[index], parentHash=ACTIVE.current_hashes[index - 1],
                  timestamp='0x10')
    return witness.canonical(dict(id=1, jsonrpc='2.0', result=header)).encode()


class WordWitnessTest(unittest.TestCase):
    def setUp(self):
        views = []
        for i in (0, 1, 2, 2):
            block = dict(chain_key='evm:8453', number_or_slot=ACTIVE_HEIGHT + i, timestamp_ms=16000,
                         hash=ACTIVE.current_hashes[i], parent_hash=ACTIVE.current_hashes[i - 1])
            views.append(dict(reference=dict(block=block), pools=[dict(tick=i)]))
        self.report = dict(case='base-active-static-cross-words', passed=True, rpc_sha256=witness.RPC_SHA,
                           word_archive_sha256='b' * 64, views=views)
        self.digest = 'a' * 64
        self.enterContext(patch.object(witness, 'checks', return_value=range(72)))
        self.state = self.enterContext(patch.object(witness, 'verify_state', return_value=269))
        with patch('parser_pool_witness.rpc_wire', side_effect=wire) as rpc:
            self.archive = witness.compare(self.report, self.digest)
            self.assertEqual(rpc.call_count, 6)
        self.enterContext(patch('parser_pool_witness.rpc_wire', side_effect=AssertionError('offline')))

    def test_three_blocks_two_sources_and_offline_replay(self):
        self.assertEqual(self.state.call_count, 6)
        self.assertEqual(witness.compare(self.report, self.digest, self.archive), self.archive)
        self.assertEqual(self.state.call_count, 12)
        for source, endpoint in zip(self.archive['sources'], witness.DEFAULT_RPC, strict=True):
            self.assertEqual(source['source_id'], witness.provider_id(endpoint))
            self.assertEqual(source['tick_counts'], [269] * 3)

    def test_reject_changed_or_unconsumed_evidence(self):
        for key, value in [('report_sha256', '0' * 64), ('word_archive_sha256', '0' * 64),
                           ('sources', self.archive['sources'][::-1]), ('sources', self.archive['sources'][:1])]:
            with self.assertRaises(ValueError):
                witness.compare(self.report, self.digest, dict(self.archive, **{key: value}))
        records = self.archive['sources'][0]['records']
        for replacement in [None, records[:-1], records + records[-1:], records[::-1],
                            [dict(records[0], response_sha256='0' * 64), *records[1:]]]:
            changed = deepcopy(self.archive)
            changed['sources'][0]['records'] = replacement
            with self.assertRaises((ValueError, RuntimeError)):
                witness.compare(self.report, self.digest, changed)

    def test_reject_changed_header_or_restart_pool(self):
        for view, field, key in [(0, 'reference', 'block'), (3, 'pools', 0)]:
            report = deepcopy(self.report)
            report['views'][view][field][key]['extra'] = True
            with self.assertRaises(ValueError):
                witness.compare(report, self.digest, self.archive)
