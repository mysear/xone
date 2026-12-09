"""Verify the stage handoff binds what Router loaded to real checkpoint evidence."""

from copy import deepcopy
from hashlib import sha256
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_stage1_snapshots import (ROUTER_SCOPE, STATE_SCOPE, copy_checkpoint, covered_rows, pool_identity,
                                    read_pool_state, same_field_checkpoint, verify_checkpoint)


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
        self.assertFalse(self.verify())
        original = dict(self.anchor, version=3, commit_payload_sha256=self.anchor['unit_sha256'])
        self.assertTrue(self.verify(anchor=original))
        with self.assertRaisesRegex(ValueError, 'CHECKPOINT_OBSERVATION'):
            self.verify(anchor=dict(original, commit_payload_sha256='f' * 64))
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

    def test_evm_checkpoint_needs_independent_values_even_when_identity_and_reference_match(self):
        witnessed = dict(pool_id=POOL['pool_id'], run='window', same_case_pool_and_block=True, missing_fields=[],
                         owner_endpoint_hosts_checked=True, restart_replayed=True)
        evidence = dict(evm_states=[dict(chain_key=CHAIN, planned_protocol='Uniswap V3', witnessed_pools=[witnessed],
                                         required_fields=['sqrt_price_x96', 'tick'])])
        selected = dict(run='window', reference=deepcopy(self.report['reference']))
        replay = dict(qualifying_runs=dict(evm=[dict(chain_key=CHAIN, planned_protocol='Uniswap V3',
                                                     qualifying_runs=[selected])], solana=[]))
        windows = [dict(run='window', chain_key=CHAIN, pools=[POOL])]
        profiles = {'Uniswap V3': {'uniswap-v3'}}

        proof = dict(POOL, fields=['sqrt_price_x96', 'tick'])

        def covered(field, delivered):
            return covered_rows(CHAIN, self.report, self.pools, field, evidence, replay, windows, profiles,
                                evm_state=delivered, anchor=self.anchor)

        self.assertEqual(covered(False, []), [])
        self.assertEqual(covered(True, []), [])
        self.assertEqual(covered(False, [proof]), ['Uniswap V3'])
        selected['reference']['block']['number_or_slot'] -= 1
        self.assertEqual(covered(False, [proof]), [])
        self.assertEqual(covered(True, [proof]), ['Uniswap V3'])
        for changed in (dict(proof, adapter_version='different'), dict(proof, fields=['tick'])):
            self.assertEqual(covered(True, [changed]), [])
        witnessed['missing_fields'] = ['ticks']
        self.assertEqual(covered(True, [proof]), [])

    def test_solana_checkpoint_requires_exact_independently_reconstructed_bank_unit(self):
        chain = 'solana:mainnet-beta'
        pool = dict(pool_id='fixture-bank-pool', protocol='raydium-cpmm', adapter_version='raydium/1')
        reference = dict(self.report['reference'], block={'chain_key': chain, 'number_or_slot': 111},
                         owner_service='chain-parser-rust')
        report = dict(self.report, reference=reference)
        anchor = dict(self.anchor, reference=reference)
        unit = {key: anchor[key] for key in ('reference', 'begin_offset', 'next_offset', 'unit_sha256', 'unit_kind')}
        pair = dict(topic_id=anchor['topic_id'], topic_sha256=anchor['topic_sha256'], units=[{}, unit])
        selected = dict(run='bank', snapshot_refs=[{}, reference], retained_kafka_pair=pair)
        replay = dict(qualifying_runs=dict(evm=[], solana=[dict(chain_key=chain, planned_protocol='Raydium CPMM',
                                                                qualifying_runs=[selected])]))
        windows = [dict(run='bank', chain_key=chain, pools=[pool])]
        profiles = {'Raydium CPMM': {'raydium-cpmm'}}

        def covered():
            return covered_rows(chain, report, pool_identity([pool]), True, dict(evm_states=[]),
                                replay, windows, profiles, evm_state=[], anchor=anchor)

        self.assertEqual(covered(), ['Raydium CPMM'])
        unit['unit_sha256'] = 'f' * 64
        self.assertEqual(covered(), [])

    def test_exported_pool_state_must_come_from_the_verified_checkpoint_and_exact_scope(self):
        import json

        exported = dict(version=1, scope=STATE_SCOPE, reference=self.report['reference'],
                        payload_sha256=self.report['payload_sha256'], pools=[dict(POOL, chain_key=CHAIN)])
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'pool-state.json'
            path.write_text(json.dumps(exported))
            self.assertEqual(read_pool_state(path, self.report, self.pools), exported['pools'])
            for changed in (dict(exported, payload_sha256='f' * 64), dict(exported, pools=[])):
                path.write_text(json.dumps(changed))
                with self.assertRaisesRegex(ValueError, 'STAGE1_CHECKPOINT_POOL_STATE'):
                    read_pool_state(path, self.report, self.pools)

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
