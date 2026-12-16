import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import kafka_takeover_load as load
from configuration import sample_for


class PeerLoadTests(unittest.TestCase):
    def test_swap_state_matches_the_temporary_bank(self):
        with TemporaryDirectory() as folder:
            root = Path(folder)
            for chain, buy in [('solana:localnet', 'B'), ('evm:31337', 'C')]:
                stamp = 1797385000123
                sample_for(chain, root, stamp)
                load.prepare_fixture(chain, root)
                bank = json.loads((root / (chain.replace(':', '-') + '.json')).read_text())
                block = bank['reference']['block']
                self.assertEqual(block['timestamp_ms'], stamp // 1000 * 1000)
                for pool in bank['pools']:
                    if chain.startswith('solana:'):
                        state = pool['raydium_cpmm']
                        self.assertEqual(state['bank_slot'], block['number_or_slot'])
                    else:
                        state = pool['v2']['swap']
                        self.assertEqual(state['bank_block_hash'], block['hash'])
                        self.assertEqual(state['bank_block_number'], block['number_or_slot'])
                    self.assertEqual(state['bank_unix_timestamp'], stamp // 1000)
                tokens = {p[k] for p in bank['pools'] for k in ('token0', 'token1')}
                for kind in load.PATHS:
                    req = load.request_for(chain, buy, kind, 0)
                    self.assertIn(req['sellToken'], tokens)
                    self.assertIn(req['buyToken'], tokens)
                    self.assertFalse(tokens.intersection('ABC'))

    def setUp(self):
        self.old = dict(block=dict(chain_key='evm:31337'), canonical_epoch=1, writer_epoch=2,
                        online_generation=3, journal_seq=4, owner_service='chain-parser-go',
                        owner_assignment_version=1)
        self.new = dict(self.old, writer_epoch=3, online_generation=4, journal_seq=5)
        self.peer = 'solana:localnet'
        self.ref = dict(block=dict(chain_key=self.peer), online_generation=6)
        self.views = {alias: dict(snapshot_ref=self.ref, quote_view_id='v', graph_version=i)
                      for i, alias in enumerate(load.ROUTERS, 1)}
        self.fault = False
        self.issued = 0

    def run_window(self, *, switch=12, change=None, stagger=False, rewind=False):
        processes = {alias: SimpleNamespace(pid=i, poll=lambda: None)
                     for i, alias in enumerate(load.ROUTERS, 1)}

        def current(alias, target):
            if stagger and self.fault:
                if (self.issued, alias) in ((16, 'router2'), (20, 'router1')):
                    if rewind and self.issued == 20:
                        return 200, dict(chain_key=target, ready=True, snapshot_ref=self.old)
                    return 503, dict(error='CHAIN_NOT_READY')
            ref = self.new if self.fault and self.issued >= switch else self.old
            return 200, dict(chain_key=target, ready=True, snapshot_ref=ref)

        def trigger():
            self.assertEqual(self.issued, 4)
            self.fault = True

        def reply(url, token, request, *, capture_request_id):
            alias, path = url.split('/', 1)
            kind = request['kind']
            self.assertTrue(capture_request_id)
            self.assertEqual('/' + path, load.PATHS[kind])
            self.issued += 1
            identity = f"{kind}-{request['slippageBps']}"
            result = dict(chainKey=self.peer, kind=kind, snapshotRef=self.ref,
                          graphVersion=self.views[alias]['graph_version'], quoteViewId='v',
                          onlineGeneration=6, quoteId=identity, requestHash=identity,
                          consumedIn='10003', grossBuyAmount='9876', refund='0')
            if kind == 'EXACT_OUT':
                result.update(consumedIn='9100', requiredSellAmount='9100',
                              buyAmount='9000', grossBuyAmount='9000')
            if change and self.fault and kind == 'EXACT_OUT':
                result.update(change)
            return dict(body=result, request_id=str(self.issued), http_status=200)

        with patch.object(load, 'read_http', side_effect=reply), patch.object(load.time, 'sleep'):
            return load.exercise('evm:31337', self.peer, 'B', self.old, self.views,
                                 processes, str, 'token', current, trigger)

    def test_crossing_sample_is_not_counted_as_old(self):
        window = self.run_window(switch=16)
        self.assertEqual([b['old_on_both'] for b in window['batches']], [True, True, False])
        self.assertEqual(window['promoted'], self.new)
        self.assertEqual(self.issued, 16)

    def test_one_complete_old_batch_is_not_enough(self):
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_LOAD_MISSED'):
            self.run_window()

    def test_separate_ready_observations_do_not_complete_takeover(self):
        window = self.run_window(switch=16, stagger=True)
        self.assertEqual(self.issued, 24)
        self.assertIsNone(window['batches'][-2]['after']['router1'])
        self.assertEqual(window['batches'][-1]['after'], dict.fromkeys(load.ROUTERS, self.new))

    def test_seen_promotion_cannot_rewind_while_peer_is_pending(self):
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_REWIND'):
            self.run_window(switch=16, stagger=True, rewind=True)

    def test_exact_out_drift_and_view_change_fail(self):
        for change, reason in [
            (dict(consumedIn='9101', requiredSellAmount='9101'), 'PEER_DRIFT'),
            (dict(quoteViewId='other'), 'PEER_VIEW'),
            (dict(refund='1'), 'PEER_VIEW'),
            (dict(grossBuyAmount='8999'), 'PEER_OUTPUT'),
        ]:
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, reason):
                self.run_window(change=change)

    def test_promotion_requires_same_owner_and_fork_and_new_writer(self):
        for field in ('canonical_epoch', 'writer_epoch', 'owner_service', 'journal_seq'):
            value = 2 if field in ('canonical_epoch', 'writer_epoch') else self.old[field]
            if field == 'owner_service':
                value = 'other'
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'TAKEOVER_WRITER'):
                load.promoted(self.old, dict(self.new, **{field: value}))
