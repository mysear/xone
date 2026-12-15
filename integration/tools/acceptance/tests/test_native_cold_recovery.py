from copy import deepcopy
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import native_cold_recovery as cold
from r01_public_catalog_solana_rebuild import VerificationError


def reference(seq, epoch, slot):
    return dict(block=dict(number_or_slot=slot), journal_seq=seq, writer_epoch=epoch, online_generation=seq,
                scope_hash='scope', owner_assignment_version=1, adapter_set_hash='adapters')


class ColdRecoveryTests(unittest.TestCase):
    def setUp(self):
        original = {'from': 1, 'to': 4, 'reason': 'HEAD_FIRST_CURRENT_BANK_BASELINE'}
        offline = {'from': 10, 'to': 88, 'reason': 'HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN'}
        self.floor = dict(reference=reference(8, 1, 9), history_gaps=[original])
        self.first = dict(reference=reference(9, 2, 89), kind='ONLINE_BASELINE_COMMIT')
        self.quoted = dict(reference=reference(12, 2, 92), history_gaps=[original, offline])

    def test_offline_gap_ends_before_first_commit_even_when_quotes_arrive_later(self):
        cold.check_restored(self.floor, self.first, self.quoted)
        for change in [{'from': 9}, {'to': 87}, {'to': 91}, {'reason': 'HEAD_FIRST_CURRENT_BANK_BASELINE'}]:
            snapshot = deepcopy(self.quoted)
            snapshot['history_gaps'][1].update(change)
            with self.subTest(change=change), self.assertRaises(VerificationError):
                cold.check_restored(self.floor, self.first, snapshot)
        with self.assertRaises(VerificationError):
            cold.check_restored(self.floor, self.first, dict(self.quoted, history_gaps=self.quoted['history_gaps'][1:]))

    def test_require_first_commit_and_new_writer_on_same_scope(self):
        for change in [dict(journal_seq=10), dict(writer_epoch=1)]:
            first = dict(self.first, reference=dict(self.first['reference'], **change))
            with self.subTest(change=change), self.assertRaises(VerificationError):
                cold.check_restored(self.floor, first, self.quoted)
        with self.assertRaises(VerificationError):
            cold.check_restored(self.floor, dict(self.first, kind='ONLINE_SCOPE_REVOKED'), self.quoted)
        for change in [dict(scope_hash='different'), dict(writer_epoch=1), dict(online_generation=8)]:
            snapshot = dict(self.quoted, reference=dict(self.quoted['reference'], **change))
            with self.subTest(change=change), self.assertRaises(VerificationError):
                cold.check_restored(self.floor, self.first, snapshot)

    def test_retention_requires_exact_topic_and_boundary(self):
        floor = dict(self.floor, next_offset=31, topic_id='original')
        before = dict(topic_id='original', earliest=0, latest=32)
        with patch.object(cold, 'projection', return_value=dict(expired=True, floor=floor)), \
                patch.object(cold, 'expire_owner_cursor'), patch.object(cold, 'watermark') as watermark:
            for after in (dict(before, earliest=31), dict(before, earliest=32, topic_id='replacement'),
                          dict(before, earliest=32, latest=33)):
                watermark.side_effect = [before, after]
                with self.subTest(after=after), self.assertRaises(VerificationError):
                    cold.clip(Mock(), Mock(), self.floor)

    def test_quote_must_bind_graph_and_complete_history(self):
        head = dict(graph_version=8)
        quality = dict(historyIndependent=True, historyGaps=self.quoted['history_gaps'])
        quote = dict(quality=quality, graphVersion=8, snapshotRef=self.quoted['reference'])
        row = dict(http_status=200, response=quote)
        cold.check_quote(row, head, self.quoted)
        for change in [dict(quality=dict(quality, historyIndependent=False)),
                       dict(quality=dict(quality, historyGaps=self.floor['history_gaps'])),
                       dict(graphVersion=7), dict(snapshotRef=self.first['reference'])]:
            with self.subTest(change=change), self.assertRaises(VerificationError):
                cold.check_quote(dict(row, response=dict(quote, **change)), head, self.quoted)

    def test_router_lag_uses_original_owner_body_for_each_quoted_head(self):
        floor = dict(self.floor, topic_id='physical', next_offset=31)
        process, peer = Mock(), Mock()
        process.poll.return_value = None
        snapshots, heads, quotes = [], [], []
        for seq in range(9, 13):
            ref = reference(seq, 2, 80 + seq)
            ref['block'].update(hash=str(seq), parent_hash=str(seq - 1))
            snapshot = dict(self.quoted, reference=ref, source=f'original-{seq}')
            snapshots.append(dict(http_status=200, body=snapshot))
            head = dict(ready=True, scope_pool_count=3, topic_id='physical', graph_version=seq,
                        reference=ref, quote_view_id=cold.canonical_json_digest(ref),
                        history_gaps=snapshot['history_gaps'], cursor=dict(topic=cold.TOPIC, partition=0, offset=4*seq))
            heads.append(dict(http_status=200, body=head))
            quality = dict(historyIndependent=True, historyGaps=snapshot['history_gaps'])
            quote = dict(graphVersion=seq, snapshotRef=ref, quality=quality)
            quotes.extend(dict(http_status=200, response=quote) for _ in range(16))
        first = dict(self.first, reference=snapshots[0]['body']['reference'])
        journal = dict(http_status=200, body=[first])
        peer.read.side_effect = [dict(http_status=503)] * 2 + heads[:2]
        startup = [dict(http_status=None), dict(http_status=200, body={'live': True})]
        with patch.object(cold, 'get', side_effect=[*startup, snapshots[0], journal, *snapshots[1:]]), \
                patch.object(cold, 'pools_by_protocol'), patch.object(cold.time, 'sleep'), \
                patch.object(cold, 'request_cases', return_value=[({}, None)] * 16), \
                patch.object(cold, 'estimate', side_effect=quotes):
            record, pair = cold.pair_samples(process, {}, {}, peer, floor, 0, {})
        self.assertEqual(record, first)
        self.assertEqual([sample['snapshot']['source'] for sample in pair], ['original-9', 'original-10'])


if __name__ == '__main__':
    unittest.main()
