"""Check exact source, Unit and physical journal bindings across an EVM transition."""

from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_stage1_evm_body_sources import (ANCHOR_FIELDS, SCOPE, TIP_ROLES, anchored_tip, validate_approval,
                                           verify_stage1_evm_body_sources, verify_transition)


CHAIN = 'evm:137'
MANIFEST = 'a' * 64
TARGETS = 'b' * 64


def projection(height, provider_pin):
    ref = dict(block=dict(chain_key=CHAIN, number_or_slot=height, hash=f'0x{height:064x}',
                          parent_hash=f'0x{height - 1:064x}', timestamp_ms=height * 1000),
               schema_version=1, owner_service='chain-parser-go', owner_assignment_version=1, canonical_epoch=1,
               scope_hash='1' * 64, adapter_set_hash='2' * 64, writer_epoch=7, journal_seq=height - 80,
               online_generation=5)
    offset = (height - 100) * 8
    checkpoint = dict(version=2, scope='PARSER_COMMITTED_CHECKPOINT', reference=ref, holder_sha256='a' * 64,
                      topic_sha256='b' * 64, topic_id='c' * 32, partition=0, begin_offset=offset,
                      next_offset=offset + 3, unit_kind='BLOCK_COMMIT', unit_sha256=f'{height:064x}',
                      observation_unix_ms=[height * 1000, height * 1000 + 1])
    source = dict(provider_id='rpc-' + provider_pin[:24], provider_sha256=provider_pin,
                  rpc_body_sha256=f'{height + 5:064x}', body_coverage_scope='all-header-body-transactions')
    report = dict(version=1, scope='EVM_COMMITTED_BODY_SOURCE', reference=deepcopy(ref), source=source,
                  unit_kind=checkpoint['unit_kind'], unit_sha256=checkpoint['unit_sha256'])
    return checkpoint, report


class EVMBodySourceTests(unittest.TestCase):
    def setUp(self):
        sources = {role: dict(operator=f'{role}-operator', provider_sha256=pin * 64)
                   for role, pin in (('primary', 'c'), ('backup', 'd'))}
        self.approval = dict(version=1, scope=SCOPE, manifest_sha256=MANIFEST, targets_sha256=TARGETS,
                             chain_key=CHAIN, sources=sources, checkpoints=dict.fromkeys(TIP_ROLES), interval={})
        self.tips = {}
        self.rows = []
        self.primary_input = projection(100, 'c' * 64)
        for role, height in zip(TIP_ROLES, (100, 101, 102), strict=True):
            provider_pin = sources['primary' if role == 'primary' else 'backup']['provider_sha256']
            checkpoint, report = projection(height, provider_pin)
            tip = anchored_tip(checkpoint, report, CHAIN, checkpoint['unit_sha256'], provider_pin)
            tip['checkpoint_sha256'] = f'{height + 3:064x}'
            self.tips[role] = tip
            self.rows.append(dict({key: deepcopy(tip[key]) for key in ANCHOR_FIELDS}, producer_id=3, producer_epoch=1))
        self.interval = dict(version=2, scope='PARSER_COMMITTED_JOURNAL_INTERVAL', topic_id='c' * 32,
                             topic_sha256='b' * 64, partition=0, observation_unix_ms=[103000, 103002], units=self.rows,
                             old_checkpoint_sha256=self.tips['primary']['checkpoint_sha256'],
                             new_checkpoint_sha256=self.tips['backup_continued']['checkpoint_sha256'])

    def test_approved_scope_is_tied_to_distinct_endpoints_and_operators(self):
        validate_approval(self.approval, MANIFEST, TARGETS, {CHAIN})
        for key in ('provider_sha256', 'operator'):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'ENDPOINT_APPROVAL'):
                altered = deepcopy(self.approval)
                altered['sources']['backup'][key] = altered['sources']['primary'][key]
                validate_approval(altered, MANIFEST, TARGETS, {CHAIN})

    def test_same_height_receipt_with_altered_reference_and_secondary_provider_is_rejected(self):
        checkpoint, report = self.primary_input
        inputs = (CHAIN, checkpoint['unit_sha256'], 'c' * 64)
        self.assertEqual(anchored_tip(checkpoint, report, *inputs)['source'], report['source'])
        with self.assertRaisesRegex(ValueError, 'UNIT_BINDING'):
            anchored_tip(checkpoint, dict(report, reference=dict(report['reference'], scope_hash='8' * 64)), *inputs)
        with self.assertRaisesRegex(ValueError, 'PROVIDER_BINDING'):
            anchored_tip(checkpoint, report, CHAIN, checkpoint['unit_sha256'], 'd' * 64)

    def test_same_writer_and_contiguous_physical_transactional_units(self):
        verify_transition(self.tips, self.interval)
        self.rows[1]['producer_epoch'] += 1
        with self.assertRaisesRegex(ValueError, 'PRODUCER_MISMATCH'):
            verify_transition(self.tips, self.interval)
        self.rows[1]['producer_epoch'] -= 1
        self.rows[1]['unit_sha256'] = '2' * 64
        with self.assertRaisesRegex(ValueError, 'INTERVAL_TIP'):
            verify_transition(self.tips, self.interval)

    def test_new_writer_can_rebaseline_after_scope_revocation(self):
        revoked = deepcopy(self.rows[0])
        revoked.update(unit_kind='ONLINE_SCOPE_REVOKED', unit_sha256='7' * 64, begin_offset=4, next_offset=7)
        revoked['reference']['journal_seq'] += 1
        self.rows.insert(1, revoked)
        for role, row in zip(TIP_ROLES[1:], self.rows[2:], strict=True):
            tip = self.tips[role]
            for ref in (tip['reference'], row['reference']):
                ref.update(journal_seq=ref['journal_seq'] + 1, online_generation=6, writer_epoch=8)
            row['producer_epoch'] += 1
            if role == 'backup_first':
                tip['unit_kind'] = row['unit_kind'] = 'ONLINE_BASELINE_COMMIT'
        verify_transition(self.tips, self.interval)
        self.interval['version'] = 3
        for row in self.rows:
            row['commit_payload_sha256'] = row['unit_sha256']
        verify_transition(self.tips, self.interval, require_raw_units=True)
        revoked['commit_payload_sha256'] = '6' * 64
        with self.assertRaisesRegex(ValueError, 'COMMIT_PAYLOAD_PIN'):
            verify_transition(self.tips, self.interval, require_raw_units=True)
        revoked['commit_payload_sha256'] = revoked['unit_sha256']
        revoked['reference']['canonical_epoch'] += 1
        with self.assertRaisesRegex(ValueError, 'REVOCATION'):
            verify_transition(self.tips, self.interval, require_raw_units=True)

    def test_v3_source_plan_replays_the_bound_raw_interval_with_candidate_auditor(self):
        runtime = dict(before={}, after={}, clock_uncertainty_ms=0, max_checkpoint_distance_ms=500)
        self.approval.update(version=3, runtime=runtime, units_directory='units')
        self.interval['version'] = 3
        for row in self.rows:
            row['commit_payload_sha256'] = row['unit_sha256']
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def pin(name, value):
                raw = json.dumps(value).encode()
                (root / name).write_bytes(raw)
                return dict(path=name, sha256=sha256(raw).hexdigest())

            reports = {}
            for role, height in zip(TIP_ROLES, (100, 101, 102), strict=True):
                provider = self.approval['sources']['primary' if role == 'primary' else 'backup']['provider_sha256']
                checkpoint, reports[role] = projection(height, provider)
                checkpoint.update(version=3, commit_payload_sha256=checkpoint['unit_sha256'])
                entry = dict(checkpoint=pin(role + '-checkpoint.json', checkpoint), receipt=pin(role + '-receipt.json', {}),
                             unit=dict(path=role + '.pb', sha256=checkpoint['unit_sha256']), wire=pin(role + '-wire.json', {}))
                self.approval['checkpoints'][role] = entry
            self.interval['old_checkpoint_sha256'] = self.approval['checkpoints']['primary']['checkpoint']['sha256']
            self.interval['new_checkpoint_sha256'] = self.approval['checkpoints']['backup_continued']['checkpoint']['sha256']
            self.approval['interval'] = pin('interval.json', self.interval)
            approved = pin('approval.json', self.approval)

            def verify_source(_command, output, _timeout):
                output.write_text(json.dumps(reports[output.stem]))
                return {'status': 'PASSED'}

            inputs = dict(candidate={}, manifest_sha256=MANIFEST, targets_sha256=TARGETS, targets={CHAIN},
                          auditor=root / 'candidate-go-source-evidence', timeout=5)
            args = (root / approved['path'], approved['sha256'])
            with (patch('parser_stage1_evm_body_sources.verify_build_artifact'),
                  patch('parser_stage1_evm_body_sources.run_case', side_effect=verify_source),
                  patch('parser_stage1_evm_body_sources.read_body_wire_input'),
                  patch('parser_stage1_evm_body_sources.verify_body_runtime', return_value={'accepted_sockets_verified': True}),
                  patch('parser_stage1_evm_body_sources.verify_native_units', return_value='f' * 64) as native):
                verified = verify_stage1_evm_body_sources(*args, output=root / 'verified', **inputs)
                self.assertTrue(verified['raw_journal_units_verified'])
                self.assertEqual(verified['raw_journal_unit_verifier_sha256'], 'f' * 64)
                interval_pin = self.approval['interval']['sha256']
                native.assert_called_once_with(inputs['candidate'], inputs['auditor'], root / 'interval.json', interval_pin,
                                               root / 'units', dict(version=2, scope='PARSER_COMMITTED_JOURNAL_UNITS_VERIFIED',
                                                                    verdict='PASS', interval_sha256=interval_pin,
                                                                    unit_count=3, topic_id='c' * 32, begin_offset=0,
                                                                    next_offset=19), 5)
                native.side_effect = ValueError('FIELD_JOURNAL_NATIVE_VERIFICATION')
                with self.assertRaisesRegex(ValueError, 'FIELD_JOURNAL_NATIVE_VERIFICATION'):
                    verify_stage1_evm_body_sources(*args, output=root / 'rejected', **inputs)

    def test_parent_hash_must_match_even_across_endpoint_change(self):
        self.tips['backup_first']['reference']['block']['parent_hash'] = '0x' + '9' * 64
        with self.assertRaisesRegex(ValueError, 'CONTINUITY'):
            verify_transition(self.tips, self.interval)
