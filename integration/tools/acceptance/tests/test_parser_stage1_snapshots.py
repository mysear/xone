"""Verify the stage handoff binds what Router loaded to real checkpoint evidence."""

from copy import deepcopy
from hashlib import sha256
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_stage1_snapshots import (ROUTER_SCOPE, copy_checkpoint, covered_rows, pool_identity, same_field_checkpoint,
                                    verify_checkpoint)


CHAIN = 'evm:8453'
OWNER = 'chain-parser-go'
TOPIC = 'canonical.evm-8453.v1'
POOL = dict(pool_id='0x' + 'a' * 40, protocol='uniswap-v3', adapter_version='v1')
PINS = dict(checkpoint_manifest='1' * 64, checkpoint_payload='2' * 64, journal_unit='3' * 64)


class Stage1SnapshotTests(unittest.TestCase):
    def setUp(self):
        reference = dict(block={'chain_key': CHAIN, 'number_or_slot': 100}, owner_service=OWNER, writer_epoch=3, journal_seq=4)
        self.anchor = dict(version=2, scope='PARSER_COMMITTED_CHECKPOINT', reference=reference,
                           holder_sha256='4' * 64, topic_sha256=sha256(TOPIC.encode()).hexdigest(), topic_id='a' * 32,
                           partition=0, begin_offset=10, next_offset=13, unit_kind='BLOCK_COMMIT',
                           unit_sha256=PINS['journal_unit'], observation_unix_ms=[1000, 1100])
        self.report = dict(version=1, scope=ROUTER_SCOPE, reference=deepcopy(reference),
                           manifest_sha256=PINS['checkpoint_manifest'], payload_sha256=PINS['checkpoint_payload'],
                           journal_unit_sha256=PINS['journal_unit'], journal_unit_kind='BLOCK_COMMIT',
                           cursor=dict(topic=TOPIC, partition=0, offset=13),
                           history_gaps=[{'from': 90, 'to': 95, 'reason': 'HEAD_FIRST'}], pools=[POOL],
                           quote_view_id='b' * 64, graph_version=1)
        self.pools = pool_identity([POOL])

    def verify(self, *, report=None, anchor=None):
        return verify_checkpoint(anchor or self.anchor, report or self.report, CHAIN, OWNER, PINS, self.pools)

    def test_actual_loaded_snapshot_must_match_native_unit_cursor_and_exact_pool_scope(self):
        self.verify()
        for changes, reason in (
            (dict(journal_unit_sha256='f' * 64), 'CHECKPOINT_OBSERVATION'),
            (dict(cursor=dict(self.report['cursor'], topic='wrong-topic')), 'REFERENCE_OR_CURSOR'),
            (dict(cursor=dict(self.report['cursor'], offset=12)), 'REFERENCE_OR_CURSOR'),
            (dict(reference=dict(self.report['reference'], writer_epoch=True)), 'REFERENCE_OR_CURSOR'),
            (dict(pools=[dict(POOL, adapter_version='different')]), 'APPROVED_SCOPE'),
        ):
            with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, reason):
                self.verify(report=dict(self.report, **changes))
        with self.assertRaisesRegex(ValueError, 'CHECKPOINT_OBSERVATION'):
            self.verify(anchor=dict(self.anchor, version=1))

    def test_live_handoff_binds_native_topic_unit_full_reference_and_history(self):
        field_case = dict(name='live', router_approval_sha256='c' * 64)
        continued = dict(reference=self.report['reference'], next_offset=self.anchor['next_offset'],
                         history_gaps=self.report['history_gaps'], unit_sha256=self.anchor['unit_sha256'],
                         unit_kind=self.anchor['unit_kind'])
        handoff = dict(approval_sha256='c' * 64, kafka_topic_id=self.anchor['topic_id'],
                       kafka_topic_sha256=self.anchor['topic_sha256'], checkpoints={'continued': continued})
        self.assertTrue(same_field_checkpoint(field_case, {'live': handoff}, self.anchor, self.report))
        self.assertFalse(same_field_checkpoint(field_case, {'live': handoff}, self.anchor, dict(self.report, history_gaps=[])))
        self.assertFalse(same_field_checkpoint(field_case, {'live': handoff}, dict(self.anchor, topic_id='d' * 32), self.report))

    def test_later_checkpoint_needs_the_matching_field_anchor_and_a_witnessed_pool(self):
        witnessed = dict(pool_id=POOL['pool_id'], run='window', same_case_pool_and_block=True, missing_fields=[],
                         owner_endpoint_hosts_checked=True, restart_replayed=True)
        evidence = dict(evm_states=[dict(chain_key=CHAIN, planned_protocol='Uniswap V3', witnessed_pools=[witnessed])])
        selected = dict(run='window', reference=deepcopy(self.report['reference']))
        replay = dict(qualifying_runs=dict(evm=[dict(chain_key=CHAIN, planned_protocol='Uniswap V3',
                                                     qualifying_runs=[selected])], solana=[]))
        windows = [dict(run='window', chain_key=CHAIN, pools=[POOL])]
        profiles = {'Uniswap V3': {'uniswap-v3'}}

        def covered(field):
            return covered_rows(CHAIN, self.report, self.pools, field, evidence, replay, windows, profiles)

        self.assertEqual(covered(False), ['Uniswap V3'])
        selected['reference']['block']['number_or_slot'] -= 1
        self.assertEqual(covered(False), [])
        self.assertEqual(covered(True), ['Uniswap V3'])
        witnessed['missing_fields'] = ['ticks']
        self.assertEqual(covered(True), [])

    def test_portable_copy_is_original_exclusive_and_pin_checked(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source, target = root / 'source', root / 'bootstrap.pb'
            source.write_bytes(b'original wire bytes')
            with self.assertRaisesRegex(ValueError, 'CHECKPOINT_BYTES'):
                copy_checkpoint(source, 'f' * 64, target, 64)
            self.assertFalse(target.exists())
            pin = sha256(source.read_bytes()).hexdigest()
            copy_checkpoint(source, pin, target, 64)
            self.assertEqual(target.read_bytes(), source.read_bytes())
            with self.assertRaises(FileExistsError):
                copy_checkpoint(source, pin, target, 64)
