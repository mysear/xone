from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import native_cold_kafka as cold


class ColdKafkaTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.receipt = dict(version=2, scope=cold.OBSERVATION_SCOPE, topic_id='ab' * 16,
                            topic_sha256=sha256(cold.TOPIC.encode()).hexdigest(), partition=0, units=[])
        self.samples = []
        for i, name in enumerate(('first.pb', 'second.pb')):
            ref = dict(journal_seq=4+i, writer_epoch=2, block=dict(
                chain_key='solana:localnet', number_or_slot=25+i, hash=str(25+i), parent_hash=str(24+i)))
            message = ('kind: "ONLINE_BASELINE_COMMIT" snapshot { reference { journal_seq: %d } '
                       'pools { pool_id: "pool" } history_gaps { from: 5 to: 24 '
                       'reason: "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN" } }') % ref['journal_seq']
            payload = subprocess.run(
                ['protoc', '--proto_path=' + str(cold.PROTO), '--encode=dex.v1.JournalUnit', 'dex/v1/state.proto'],
                input=message.encode(), stdout=subprocess.PIPE, check=True, timeout=10,
            ).stdout
            (self.root / name).write_bytes(payload)
            digest = sha256(payload).hexdigest()
            self.receipt['units'].append(dict(reference=ref, producer_epoch=0, producer_id=2,
                                              begin_offset=12+i*4, next_offset=15+i*4,
                                              unit_kind='ONLINE_BASELINE_COMMIT', unit_sha256=digest,
                                              commit_payload_sha256=digest))
            self.samples.append(dict(ready=True, chain_key='solana:localnet', reference=ref,
                                     topic_id=self.receipt['topic_id'], scope_pool_count=1,
                                     cursor=dict(partition=0, topic=cold.TOPIC, offset=15+i*4),
                                     history_gaps=[{'from': 5, 'to': 24,
                                                    'reason': 'HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN'}]))
        (self.root / 'receipt.json').write_text(json.dumps(self.receipt))

    def test_observed_pair(self):
        self.assertEqual(cold.verify(self.root, self.samples)['units'], self.receipt['units'])

    def test_recovery_starts_at_clipped_floor(self):
        quoted = self.root / 'kafka' / 'pair'
        quoted.mkdir(parents=True)
        (quoted / 'receipt.json').write_text(json.dumps(self.receipt))
        floor = dict(reference=dict(journal_seq=3, writer_epoch=1, block=dict(number_or_slot=4)),
                     topic_id=self.receipt['topic_id'], next_offset=11, history_gaps=[])
        sample = self.samples[0]
        first = dict(reference=sample['reference'], kind='ONLINE_BASELINE_COMMIT', pools=[{}])
        with patch.object(cold, 'collect', return_value=self.root):
            result = cold.audit_first(None, None, self.root, floor, first, sample)
            self.assertEqual(result['history_gaps'], sample['history_gaps'])
            for changed in [dict(floor, next_offset=10), dict(floor, history_gaps=sample['history_gaps'])]:
                with self.assertRaisesRegex(ValueError, 'first retained'):
                    cold.audit_first(None, None, self.root, changed, first, sample)
            sample['history_gaps'][0]['reason'] = 'HEAD_FIRST_YELLOWSTONE_REPLAY_EXPIRED'
            with self.assertRaisesRegex(ValueError, 'first retained gap'):
                cold.audit_first(None, None, self.root, floor, first, sample)

    def test_committed_source_matches_owner_snapshot(self):
        unit = self.receipt['units'][0]
        snapshot = dict(reference=unit['reference'], history_gaps=self.samples[0]['history_gaps'],
                        pools=[dict(pool_id='pool', reserve0='10')])
        source = {key: 'a' * 64 for key in cold.SOURCE_FIELDS}
        source.update(bank_account_state=dict(scope_sha256='b' * 64, state_sha256='c' * 64),
                      finalized_witness=None, wal_cursor=11)
        snapshot['source'] = json.dumps(dict(source, version=1, kind='YELLOWSTONE_INDEPENDENT_VERSIONED_BANK'))
        decoded = dict(version=1, scope='SOLANA_COMMITTED_STREAM_SOURCE', reference=unit['reference'],
                       unit_sha256=unit['unit_sha256'], unit_kind=unit['unit_kind'], source=source,
                       pool_state_sha256=cold.canonical_json_digest(snapshot['pools']))
        cold.check_lineage(decoded, unit, snapshot, self.samples[0])
        for changed in [dict(decoded, source=dict(source, wal_cursor=10)),
                        dict(decoded, pool_state_sha256='d' * 64)]:
            with self.assertRaisesRegex(ValueError, 'KAFKA_PAIR_BODY'):
                cold.check_lineage(changed, unit, snapshot, self.samples[0])

    def test_changed_receipt_or_body(self):
        sample = self.samples[1]
        for target, key, value in ((sample, 'topic_id', 'cd' * 16), (sample['cursor'], 'offset', 20),
                                   (sample['reference'], 'journal_seq', 6), (sample, 'scope_pool_count', 2),
                                   (sample['history_gaps'][0], 'from', 6)):
            with self.subTest(key=key):
                old, target[key] = target[key], value
                with self.assertRaises(ValueError):
                    cold.verify(self.root, self.samples)
                target[key] = old
        (self.root / 'first.pb').write_bytes((self.root / 'second.pb').read_bytes())
        with self.assertRaisesRegex(ValueError, 'payload'):
            cold.verify(self.root, self.samples)
