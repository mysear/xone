"""Test source transition evidence without promoting provider labels or unanchored snapshots."""

from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_stage1_solana_sources import (CHAIN, RAW_KAFKA_PAYLOADS_UNVERIFIED, SCOPE, TIP_ROLES, archived_source_lineage,
                                         anchored_tip, qualified_pair, validate_approval, verify_transition)


MANIFEST = 'a' * 64
TARGETS = 'b' * 64
UNIT = 'c' * 64


def snapshot(slot, parent, sequence, writer, generation):
    return dict(block=dict(chain_key=CHAIN, number_or_slot=slot, hash=f'bank-{slot}', parent_hash=f'bank-{parent}',
                           timestamp_ms=slot * 1000),
                schema_version=1, owner_service='chain-parser-rust', owner_assignment_version=1, canonical_epoch=1,
                scope_hash='1' * 64, adapter_set_hash='2' * 64, writer_epoch=writer, journal_seq=sequence,
                online_generation=generation)


def source(name, slot, parent, cursor):
    return dict(source_id=name, session_id=f'{name}-session', proto_commit='c' * 40, bank_id=slot + 100,
                wal_generation=10, wal_cursor=cursor, wal_record_sha256='3' * 64, manifest_sha256='4' * 64,
                manifest_bytes=1024, catalog_revision=1, catalog_identity='5' * 64,
                bank_account_state=dict(scope_sha256='6' * 64, state_sha256='7' * 64),
                finalized_witness=dict(source_sha256='8' * 64, slot=slot, blockhash=f'bank-{slot}',
                                       parent_slot=parent, previous_blockhash=f'bank-{parent}'))


def observation(reference, begin, time_ms):
    return dict(version=2, scope='PARSER_COMMITTED_CHECKPOINT', reference=reference,
                holder_sha256='a' * 64, topic_sha256='b' * 64, topic_id='c' * 32, partition=0,
                begin_offset=begin, next_offset=begin + 3, unit_kind='ONLINE_BASELINE_COMMIT',
                unit_sha256=UNIT, observation_unix_ms=[time_ms, time_ms + 1])


class ParserSolanaSourceTests(unittest.TestCase):
    def setUp(self):
        self.sources = {name: dict(source_id=name, operator=f'{name}-operator', endpoint_sha256=char * 64)
                        for name, char in (('primary', '1'), ('backup', '2'))}
        self.approval = dict(version=1, scope=SCOPE, chain_key=CHAIN, manifest_sha256=MANIFEST, targets_sha256=TARGETS,
                             sources=self.sources, primary_capture_sha256='3' * 64, backup_capture_sha256='4' * 64,
                             checkpoints=dict.fromkeys(TIP_ROLES))
        self.primary = snapshot(100, 99, 20, 5, 8)
        self.first = snapshot(102, 100, 23, 6, 9)
        self.continued = snapshot(104, 102, 24, 6, 10)
        self.tips = {}
        previous_state = dict(scope_sha256='6' * 64, state_sha256='0' * 64)
        for index, (role, ref, parent) in enumerate(zip(TIP_ROLES, (self.primary, self.first, self.continued),
                                                        (99, 100, 102), strict=True)):
            name = 'primary' if index == 0 else 'backup'
            body = source(name, ref['block']['number_or_slot'], parent, index + 10)
            state = dict(scope_sha256='6' * 64, state_sha256=str(index + 1) * 64)
            body['bank_account_state'] = state
            pool = [{'pool_id': 'pool-1', 'protocol': 'raydium-cpmm'}]
            lineage = archived_source_lineage({key: self.sources[name][key] for key in ('source_id', 'endpoint_sha256')},
                                              body, pool)
            lineage['bank_account_boundary'] = dict(parent_state=previous_state, bank_state=state)
            previous_state = state
            report = dict(version=1, scope='SOLANA_COMMITTED_STREAM_SOURCE', reference=ref,
                          unit_sha256=UNIT, unit_kind='ONLINE_BASELINE_COMMIT', source=body,
                          pool_state_sha256=lineage['pool_state_sha256'])
            receipt = observation(ref, 3 * index + 9, 10 * index + 1000)
            self.tips[role] = anchored_tip(receipt, report, UNIT, ref, lineage)
            if index == 0:
                self.primary_input = receipt, report, lineage

    def test_primary_to_backup_allows_revocation_gap_and_requires_a_contiguous_backup_pair(self):
        verify_transition(self.tips)
        for changes in (dict(journal_seq=25), dict(writer_epoch=7), dict(scope_hash='9' * 64)):
            with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, 'SOURCE_TRANSITION'):
                tips = deepcopy(self.tips)
                tips['backup_continued']['reference'].update(changes)
                verify_transition(tips)
        tips = deepcopy(self.tips)
        tips['backup_first']['source']['finalized_witness']['parent_slot'] = 101
        with self.assertRaisesRegex(ValueError, 'BANK_CONTINUITY'):
            verify_transition(tips)

    def test_matching_bank_hashes_do_not_substitute_for_matching_parent_accounts(self):
        for key in ('scope_sha256', 'state_sha256'):
            tips = deepcopy(self.tips)
            boundary = tips['backup_first']['bank_account_boundary']
            boundary['parent_state'] = dict(boundary['parent_state'], **{key: 'f' * 64})
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'SOURCE_ACCOUNT_BOUNDARY'):
                verify_transition(tips)
        tips = deepcopy(self.tips)
        del tips['backup_first']['bank_account_boundary']
        with self.assertRaisesRegex(ValueError, 'SOURCE_ACCOUNT_BOUNDARY'):
            verify_transition(tips)

    def test_local_boundary_replay_does_not_qualify_as_the_mainnet_transition(self):
        tips = deepcopy(self.tips)
        for tip in tips.values():
            tip['reference']['block']['chain_key'] = 'solana:localnet'
        verify_transition(tips, expected_chain='solana:localnet')
        with self.assertRaisesRegex(ValueError, 'SOURCE_TRANSITION'):
            verify_transition(tips)

    def test_tips_bind_physical_topic_and_only_exact_native_source_and_pools(self):
        receipt, report, lineage = self.primary_input
        self.assertEqual(anchored_tip(receipt, report, UNIT, self.primary, lineage)['next_offset'], 12)
        with self.assertRaisesRegex(ValueError, 'COMMITTED_TIP'):
            anchored_tip(dict(receipt, version=1), report, UNIT, self.primary, lineage)
        for altered in (dict(report, pool_state_sha256='f' * 64),
                        dict(report, source=dict(report['source'], session_id='unbound'))):
            with self.subTest(altered=altered), self.assertRaisesRegex(ValueError, 'UNIT_ARCHIVE_MISMATCH'):
                anchored_tip(receipt, altered, UNIT, self.primary, lineage)
        altered = deepcopy(lineage)
        altered['bank_account_boundary']['bank_state']['state_sha256'] = 'f' * 64
        with self.assertRaisesRegex(ValueError, 'SOURCE_ACCOUNT_BOUNDARY'):
            anchored_tip(receipt, report, UNIT, self.primary, altered)

    def test_tip_projects_raw_payload_only_from_version_three(self):
        receipt, report, lineage = self.primary_input
        legacy = anchored_tip(receipt, report, UNIT, self.primary, lineage)
        self.assertNotIn('commit_payload_sha256', legacy)
        modern = dict(receipt, version=3, commit_payload_sha256=UNIT)
        self.assertEqual(anchored_tip(modern, report, UNIT, self.primary, lineage)['commit_payload_sha256'], UNIT)
        for invalid in (dict(receipt, version=3), dict(modern, commit_payload_sha256='d' * 64), dict(modern, version=2)):
            with self.subTest(invalid=invalid), self.assertRaisesRegex(ValueError, 'COMMITTED_TIP'):
                anchored_tip(invalid, report, UNIT, self.primary, lineage)

    def test_archive_for_one_source_must_match_approved_endpoint_and_strict_pair(self):
        _, _, lineage = self.primary_input
        pin = self.approval['primary_capture_sha256']
        window = dict(run='01-solana', independent_capture_manifest_sha256=pin, capture_manifest_sha256=pin,
                      banks=[dict(source_lineage=lineage), dict(source_lineage=lineage)])
        strict = dict(qualifying_runs={'solana': [{'qualifying_runs': [{'run': '01-solana'}]}]})
        self.assertIs(qualified_pair(pin, self.sources['primary'], strict, [window]), window)
        self.assertIsNone(qualified_pair(pin, dict(self.sources['primary'], endpoint_sha256='0' * 64), strict, [window]))
        self.assertIsNone(qualified_pair(pin, self.sources['primary'], dict(qualifying_runs={'solana': []}), [window]))

    def test_legacy_archive_remains_replayable_only_when_missing_the_raw_payload_proof(self):
        _, _, lineage = self.primary_input
        pin = self.approval['primary_capture_sha256']
        window = dict(run='legacy', independent_capture_manifest_sha256=pin, capture_manifest_sha256=pin,
                      banks=[dict(source_lineage=lineage), dict(source_lineage=lineage)])
        rejection = dict(run='legacy', reason=RAW_KAFKA_PAYLOADS_UNVERIFIED)
        diagnostic = dict(qualifying_runs={'solana': [{'qualifying_runs': [], 'rejected_runs': [rejection]}]})
        self.assertIs(qualified_pair(pin, self.sources['primary'], diagnostic, [window]), window)
        rejection['reason'] = 'SOLANA_SCOPE_APPROVAL_UNBOUND'
        self.assertIsNone(qualified_pair(pin, self.sources['primary'], diagnostic, [window]))

    def test_approval_must_distinguish_source_operators_and_pinned_endpoints(self):
        validate_approval(self.approval, MANIFEST, TARGETS)
        for key in ('operator', 'endpoint_sha256', 'source_id'):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'SOURCE_INDEPENDENCE'):
                approval = deepcopy(self.approval)
                approval['sources']['backup'][key] = approval['sources']['primary'][key]
                validate_approval(approval, MANIFEST, TARGETS)
