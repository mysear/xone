"""Exercise the approved topology and native transition join."""

from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_stage1_field_sources import (EVM_SCOPE, PLAN_SCOPE, SOLANA, SOLANA_SCOPE, TOPOLOGY_SCOPE, TIPS,
                                         verify_field_sources)


MANIFEST = 'a' * 64
TARGETS = 'b' * 64
CHAIN = 'evm:1'
TOPIC = 'd' * 32


class Stage1FieldSourceTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.targets = {CHAIN: {}, SOLANA: {}}
        self.sources = {
            role: dict(operator=role + '-operator', endpoint_sha256=endpoint * 64, control_plane_id=role + '-control',
                       physical_zone_id=role + '-zone', network_domain_id=role + '-network')
            for role, endpoint in (('primary', '1'), ('backup', '2'))
        }
        self.topology = dict(version=1, scope=TOPOLOGY_SCOPE, chain_key=CHAIN, observation_unix_ms=[95, 130],
                             sources=self.sources)
        self.transition_plan = dict(
            version=3, scope=EVM_SCOPE, chain_key=CHAIN, manifest_sha256=MANIFEST, targets_sha256=TARGETS,
            sources={role: dict(operator=source['operator'], provider_sha256=source['endpoint_sha256'])
                     for role, source in self.sources.items()},
        )
        self.tips = {
            role: dict(topic_id=TOPIC, reference={'journal_seq': 5 + index}, observation_unix_ms=[100 + 10 * index,
                                                                                                101 + 10 * index],
                       source=dict(provider_sha256=self.sources['primary' if index == 0 else 'backup']['endpoint_sha256']))
            for index, role in enumerate(TIPS)
        }
        self.transition_result = dict(verdict='PASS', scope=EVM_SCOPE, chain_key=CHAIN, targets_sha256=TARGETS,
                                      verifier_manifest_sha256=MANIFEST, recorded_owner_build_verified=True,
                                      recorded_owner_accepted_sockets_verified=True, checkpoints=self.tips,
                                      raw_journal_units_verified=True, raw_journal_unit_verifier_sha256='e' * 64)

    def put(self, name, document):
        data = json.dumps(document).encode()
        (self.root / name).write_bytes(data)
        return dict(path=name, sha256=sha256(data).hexdigest())

    def write_plan(self, **updates):
        entry = dict(transition=self.put('evm-transition.json', self.transition_plan),
                     topology=self.put('evm-topology.json', self.topology))
        return self.put('approval.json', dict(dict(version=1, scope=PLAN_SCOPE, manifest_sha256=MANIFEST,
                                                    targets_sha256=TARGETS, chains={self.topology['chain_key']: entry}), **updates))

    def verify(self, approval, **kwargs):
        return verify_field_sources(
            self.root / approval['path'], approval['sha256'], candidate={}, manifest_sha256=MANIFEST,
            targets_sha256=TARGETS, targets=self.targets, replay={}, windows=[],
            **dict(dict(evm_auditor=Path('candidate-go-source-evidence'), solana_auditor=None,
                        timeout=1, output=self.root / 'out'), **kwargs),
        )

    def test_real_hashes_dispatch_to_native_verifier_and_only_clear_supplied_chain(self):
        with patch('parser_stage1_field_sources.verify_stage1_evm_body_sources',
                   return_value=self.transition_result) as native:
            result = self.verify(self.write_plan())
        self.assertEqual(result['verdict'], 'INCONCLUSIVE')
        self.assertEqual(result['missing_chains'], [SOLANA])
        self.assertEqual(result['chains'][CHAIN]['journal_sequences'], [5, 6, 7])
        self.assertEqual(native.call_args.args[0], self.root / 'evm-transition.json')
        self.assertEqual(native.call_args.kwargs['output'], self.root / 'out' / 'evm-1')

    def test_independent_pin_and_shared_domain_are_rejected_before_native_replay(self):
        self.sources['backup']['network_domain_id'] = self.sources['primary']['network_domain_id']
        with patch('parser_stage1_field_sources.verify_stage1_evm_body_sources') as native:
            with self.assertRaisesRegex(ValueError, 'SHA-256 mismatch'):
                self.verify(dict(self.write_plan(), sha256='9' * 64))
            rejected = self.verify(self.write_plan())
            self.assertEqual(rejected['verdict'], 'INVALID_ARTIFACT')
            self.assertEqual(rejected['chains'][CHAIN]['reason'], 'STAGE1_FIELD_SOURCE_SHARED_DOMAIN')
        native.assert_not_called()

    def test_legacy_evm_listener_evidence_does_not_qualify_the_field_source(self):
        self.transition_result.pop('recorded_owner_accepted_sockets_verified')
        with patch('parser_stage1_field_sources.verify_stage1_evm_body_sources', return_value=self.transition_result):
            result = self.verify(self.write_plan())
        self.assertEqual(result['verdict'], 'INCONCLUSIVE')
        self.assertIn(CHAIN, result['missing_chains'])
        self.assertEqual(result['chains'][CHAIN]['reason'], 'STAGE1_FIELD_SOURCE_EVM_OWNER_SOCKET_UNPROVEN')

    def test_legacy_interval_or_missing_raw_verification_does_not_qualify_evm_source(self):
        self.transition_plan['version'] = 2
        with patch('parser_stage1_field_sources.verify_stage1_evm_body_sources') as native:
            legacy = self.verify(self.write_plan())
            native.assert_not_called()
        self.assertEqual(legacy['chains'][CHAIN]['reason'], 'STAGE1_FIELD_SOURCE_EVM_RAW_JOURNAL_UNPROVEN')

        self.transition_plan['version'] = 3
        self.transition_result['raw_journal_units_verified'] = False
        with patch('parser_stage1_field_sources.verify_stage1_evm_body_sources', return_value=self.transition_result):
            unchecked = self.verify(self.write_plan(), output=self.root / 'unchecked')
        self.assertEqual(unchecked['chains'][CHAIN]['reason'], 'STAGE1_FIELD_SOURCE_EVM_RAW_JOURNAL_UNPROVEN')

    def test_legacy_solana_payloads_do_not_qualify_the_field_source(self):
        self.topology['chain_key'] = SOLANA
        self.transition_plan.update(chain_key=SOLANA, version=1, scope=SOLANA_SCOPE,
                                    sources={role: {key: source[key] for key in ('operator', 'endpoint_sha256')}
                                             for role, source in self.sources.items()})
        legacy = dict(verdict='PASS', chain_key=SOLANA, scope=SOLANA_SCOPE, manifest_sha256=MANIFEST, targets_sha256=TARGETS)
        with patch('parser_stage1_field_sources.verify_stage1_solana_sources', return_value=legacy):
            result = self.verify(self.write_plan(), solana_auditor=Path('candidate-rust-source-evidence'))
        self.assertEqual(result['chains'][SOLANA]['reason'], 'STAGE1_FIELD_SOURCE_SOLANA_RAW_JOURNAL_UNPROVEN')

    def test_supplied_saved_pass_is_not_a_transition_plan(self):
        self.transition_plan = self.transition_result
        with patch('parser_stage1_field_sources.verify_stage1_evm_body_sources') as native:
            rejected = self.verify(self.write_plan())
        self.assertEqual(rejected['chains'][CHAIN]['reason'], 'STAGE1_FIELD_SOURCE_TRANSITION_BINDING')
        native.assert_not_called()

    def test_transition_must_be_observed_inside_the_approved_provider_window(self):
        detached = deepcopy(self.transition_result)
        detached['checkpoints']['backup_continued']['observation_unix_ms'][1] = 131
        with patch('parser_stage1_field_sources.verify_stage1_evm_body_sources', return_value=detached):
            rejected = self.verify(self.write_plan())
        self.assertEqual(rejected['chains'][CHAIN]['reason'], 'STAGE1_FIELD_SOURCE_TOPOLOGY_CORRIDOR')
