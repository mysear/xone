"""Check that independent Solana Kafka observations bind the exact audited Bank pair."""

from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_stage1_solana_retained_pair import (OBSERVATION_SCOPE, SCOPE, UNIT_SCOPE, validate_pair_observation,
                                                verify_pair_projection)


class SolanaRetainedPairTests(unittest.TestCase):
    def setUp(self):
        refs = [dict(writer_epoch=7, journal_seq=seq, block=dict(number_or_slot=slot))
                for seq, slot in ((25, 200), (26, 201))]
        # A native topic hash names a configured topic. Its UUID identifies the actual instance.
        self.window = dict(owner_journal_transport='kafka', owner_kafka_publications_verified=True,
                           owner_kafka_topic_sha256='a' * 64, capture_manifest_sha256='1' * 64,
                           independent_capture_manifest_sha256='1' * 64, snapshot_refs=refs)
        self.units = [dict(reference=ref, begin_offset=offset, next_offset=offset + 3, producer_id=5,
                           producer_epoch=2, unit_kind='ONLINE_BASELINE_COMMIT', unit_sha256=digest * 64)
                      for ref, offset, digest in zip(refs, (4, 8), ('c', 'd'), strict=True)]
        self.approval = dict(version=1, scope=SCOPE, capture_manifest_sha256='1' * 64, topic_id='b' * 32,
                             observation={}, first_unit={}, second_unit={})
        self.observation = dict(version=1, scope=OBSERVATION_SCOPE, topic_id='b' * 32, topic_sha256='a' * 64,
                                partition=0, observation_unix_ms=[1000, 1010], units=self.units)

    def test_exact_pair_is_bound_to_the_independently_pinned_archive(self):
        self.assertEqual(validate_pair_observation(self.approval, self.observation, self.window), self.units)
        self.window['independent_capture_manifest_sha256'] = '2' * 64
        with self.assertRaisesRegex(ValueError, 'PAIR_APPROVAL'):
            validate_pair_observation(self.approval, self.observation, self.window)

    def test_another_topic_instance_or_partition_is_rejected(self):
        for change in (dict(topic_id='f' * 32), dict(topic_sha256='e' * 64), dict(partition=1)):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, 'PAIR_TOPIC'):
                validate_pair_observation(self.approval, dict(self.observation, **change), self.window)

    def test_deployed_archive_pins_the_topic_instance(self):
        self.window['owner_kafka_topic_id'] = self.approval['topic_id']
        self.assertEqual(validate_pair_observation(self.approval, self.observation, self.window), self.units)
        self.window['owner_kafka_topic_id'] = 'f' * 32
        with self.assertRaisesRegex(ValueError, 'PAIR_APPROVAL'):
            validate_pair_observation(self.approval, self.observation, self.window)

    def test_version_two_requires_each_physical_commit_digest_and_legacy_keeps_its_shape(self):
        self.assertEqual(validate_pair_observation(self.approval, self.observation, self.window), self.units)
        with self.assertRaisesRegex(ValueError, 'PAIR_REFERENCE'):
            validate_pair_observation(self.approval, dict(self.observation, version=2), self.window)
        units = [dict(row, commit_payload_sha256=row['unit_sha256']) for row in self.units]
        modern = dict(self.observation, version=2, units=units)
        self.assertEqual(validate_pair_observation(self.approval, modern, self.window), units)
        with self.assertRaisesRegex(ValueError, 'PAIR_REFERENCE'):
            validate_pair_observation(self.approval, dict(modern, version=1), self.window)
        units[1]['commit_payload_sha256'] = 'f' * 64
        with self.assertRaisesRegex(ValueError, 'PAIR_COMMIT_PAYLOAD'):
            validate_pair_observation(self.approval, modern, self.window)

    def test_different_producer_or_reused_physical_position_is_rejected(self):
        for change in (dict(producer_epoch=3), dict(begin_offset=6)):
            units = deepcopy(self.units)
            units[1].update(change)
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, 'PAIR_ORDER'):
                validate_pair_observation(self.approval, dict(self.observation, units=units), self.window)

    def test_broker_projection_must_match_archived_lineage_and_pools(self):
        unit = self.units[0]
        lineage = dict(source=dict(source_id='observed-source', session_id='session', bank_id=200),
                       pool_state_sha256='5' * 64)
        report = dict(version=1, scope=UNIT_SCOPE, reference=unit['reference'], unit_sha256=unit['unit_sha256'],
                      unit_kind=unit['unit_kind'], **lineage)
        bank = dict(source_lineage=lineage)
        verify_pair_projection(report, unit, bank)
        for change in (dict(pool_state_sha256='6' * 64), dict(source=dict(lineage['source'], session_id='other'))):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, 'PAIR_BODY'):
                verify_pair_projection(dict(report, **change), unit, bank)
