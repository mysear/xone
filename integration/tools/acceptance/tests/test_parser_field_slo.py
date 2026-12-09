"""Verify campaign decisions after individual Parser release observations are replayed."""

from hashlib import sha256
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch


TESTS = Path(__file__).resolve().parent
sys.path[:0] = [str(TESTS.parent), str(TESTS)]
from parser_field_evidence import RESULTS, sampling_statistics
from parser_field_slo import PREFLIGHT_SCOPE, verify_campaign
from test_parser_build_manifest import manifest
from test_parser_field_release import field_fixture
from test_parser_runtime_receipt import artifact


TARGETS = TESTS.parents[2] / 'config' / 'chain-targets.json'
START_MS = 1_760_000_001_000
WINDOW_MS = 800
SAMPLE_COUNT = 4


class FieldSloTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.manifest = self.directory / 'manifest.json'
        self.candidate = manifest()
        self.candidate['build']['rust_profile'] = 'release'
        self.manifest_pin = artifact(self.manifest, self.candidate)
        raw_targets = TARGETS.read_bytes()
        targets = json.loads(raw_targets)['targets']
        self.assertEqual(len(targets), 8)
        self.approval = dict(version=1, manifest_sha256=self.manifest_pin, targets_sha256=sha256(raw_targets).hexdigest(),
                             window=dict(start_unix_ms=START_MS, end_unix_ms=START_MS + WINDOW_MS,
                                         min_common_overlap_ms=600), chains={})
        self.inputs = {}
        self.observations = {}
        self.socket_bindings = {}
        for index, (name, target) in enumerate(targets.items()):
            self.add_chain(name, target, index)

    def add_chain(self, name, target, index):
        chain = target['chain_key']
        fixture = field_fixture(solana=chain.startswith('solana:'))
        fixture.policy.update(chain_key=chain, genesis_hash=target['genesis_hash'],
                              sample_count=SAMPLE_COUNT, interval_ms=40, min_qualified_samples=3)
        directory = self.directory / name
        directory.mkdir()
        policy_path = directory / 'policy.json'
        policy_pin = artifact(policy_path, fixture.policy)
        capture_path = directory / 'capture.json'
        capture_pin = artifact(capture_path, {'version': 1, 'policy_sha256': policy_pin})
        approval_path = directory / 'approval.json'
        approval_pin = artifact(approval_path, dict(version=1, capture_sha256=capture_pin,
                                                    manifest_sha256=self.manifest_pin, instances={}))
        receipt = directory / 'runtime.json'
        receipt_pin = artifact(receipt, {'chain_key': chain})
        self.approval['chains'][chain] = dict(policy_sha256=policy_pin, capture_sha256=capture_pin,
                                              approval_sha256=approval_pin, max_sample_gap_ms=250)
        self.inputs[chain] = dict(policy=f'{name}/policy.json', capture=f'{name}/capture.json',
                                 approval=f'{name}/approval.json', runtime_receipts=[[f'{name}/runtime.json', receipt_pin]])
        self.observations[chain] = dict(scope='FIELD', chain_key=chain, policy_sha256=policy_pin)
        self.sample(chain, [offset + index for offset in (50, 270, 490, 710)])

    def sample(self, chain, offsets, *, false_ready=False, not_ready=()):
        rows = []
        for index, offset in enumerate(offsets):
            start = START_MS + offset
            result = 'FALSE_READY' if false_ready and index == 1 else 'QUALIFIED'
            if index in not_ready:
                result = 'NOT_READY'
            rows.append(dict(result=result, started_ms=10 + offset - offsets[0], started_unix_ms=start,
                             unix_ms=start + 3, sample_finished_unix_ms=start + 15, sample_elapsed_ms=15,
                             status_http_complete=True, status_elapsed_ms=3, state_age_max_ms=800,
                             head_age_max_ms=400, block_lag=1, slot_lag=2))
        counts = {result: sum(sample['result'] == result for sample in rows) for result in RESULTS}
        self.observations[chain].update(verdict='FAIL' if false_ready else 'PASS', counts=counts, samples=rows,
                                        sampling_statistics=sampling_statistics(rows, SAMPLE_COUNT, chain.startswith('solana:')))

    def bind_common_plan(self, *, minimum=2):
        plan = self.directory / 'preflight.json'
        preflight = {key: self.approval[key] for key in ('version', 'manifest_sha256', 'targets_sha256', 'window')}
        preflight['scope'] = PREFLIGHT_SCOPE
        preflight['chains'] = {chain: dict(policy_sha256=row['policy_sha256'], max_sample_gap_ms=row['max_sample_gap_ms'],
                                          min_common_qualified_samples=minimum)
                               for chain, row in self.approval['chains'].items()}
        capture_pins = {chain: {key: row[key] for key in ('capture_sha256', 'approval_sha256')}
                        for chain, row in self.approval['chains'].items() if chain in self.inputs}
        return dict(version=2, preflight=dict(path=plan.name, sha256=artifact(plan, preflight)), captures=capture_pins)

    def run_campaign(self, approval_document=None):
        approval = self.directory / 'campaign.json'
        pin = artifact(approval, self.approval if approval_document is None else approval_document)
        inputs = self.directory / 'inputs.json'
        artifact(inputs, self.inputs)
        replayed = set()

        def replay(args):
            self.assertEqual(args.mode, 'sample')
            self.assertEqual((Path(args.manifest), args.manifest_sha256), (self.manifest, self.manifest_pin))
            chain = json.loads(Path(args.policy).read_bytes())['chain_key']
            self.assertNotIn(chain, replayed)
            source = self.inputs[chain]
            approved = self.approval['chains'][chain]
            for key in ('policy', 'capture', 'approval'):
                self.assertEqual(Path(getattr(args, key)), self.directory / source[key])
                self.assertEqual(getattr(args, f'{key}_sha256'), approved[f'{key}_sha256'])
            replayed.add(chain)
            result = dict(scope='FIELD_PARSER_RELEASE_BINDING', field_release_verified=True,
                          manifest_sha256=self.manifest_pin, source=self.candidate['source'],
                          capture_sha256=args.capture_sha256, approval_sha256=args.approval_sha256,
                          observation=dict(self.observations[chain], field_release_verified=True))
            if chain in self.socket_bindings:
                result['parser_accepted_sockets_verified'] = self.socket_bindings[chain]
            return result

        with patch('parser_field_slo.verify_release', side_effect=replay):
            return verify_campaign(approval, pin, inputs, self.manifest), replayed

    def test_all_eight_independently_replayed_chains_share_a_qualified_window(self):
        report, replayed = self.run_campaign()
        self.assertEqual(report['verdict'], 'PASS')
        self.assertEqual(replayed, set(self.inputs))
        self.assertEqual(set(report['chains']), set(self.inputs))
        self.assertEqual(report['missing_chains'], [])
        self.assertEqual(report['common_observation_ms'], 628)
        self.assertTrue(all(row['common_window']['counts']['QUALIFIED'] == 2 for row in report['chains'].values()))
        for chain, row in report['chains'].items():
            policy = json.loads((self.directory / self.inputs[chain]['policy']).read_bytes())
            self.assertEqual(row['source_approval'], dict(
                owner_operators=sorted(set(policy['source_operators']['owner'])),
                witness_operator=policy['source_operators']['witness'], witness_url_sha256=policy['witness_url_sha256'],
            ))

    def test_release_socket_binding_is_projected_without_changing_standalone_verdict(self):
        self.socket_bindings = {'evm:1': True, 'evm:10': False, 'evm:56': 1}
        report, _ = self.run_campaign(self.bind_common_plan())
        self.assertEqual(report['verdict'], 'PASS')
        for chain, row in report['chains'].items():
            self.assertIs(row['parser_accepted_sockets_verified'], chain == 'evm:1')

    def test_qualification_outside_the_shared_interval_cannot_pass(self):
        chain = next(iter(self.inputs))
        policy = self.directory / self.inputs[chain]['policy']
        pinned = artifact(policy, dict(json.loads(policy.read_bytes()), min_qualified_samples=2))
        self.approval['chains'][chain]['policy_sha256'] = pinned
        self.observations[chain]['policy_sha256'] = pinned
        self.sample(chain, [50, 270, 490, 710], not_ready=(1, 2))
        report, _ = self.run_campaign()
        self.assertGreaterEqual(report['common_observation_ms'], 600)
        self.assertEqual(report['chains'][chain]['verdict'], 'PASS')
        self.assertEqual(report['chains'][chain]['common_window']['counts']['NOT_READY'], 2)
        self.assertEqual(report['chains'][chain]['common_window']['verdict'], 'FAIL')
        self.assertEqual(report['verdict'], 'FAIL')

        for index, row in enumerate(self.observations[chain]['samples']):
            for field in ('started_unix_ms', 'unix_ms', 'sample_finished_unix_ms'):
                row[field] += 5 * index
        report, _ = self.run_campaign()
        self.assertFalse(report['chains'][chain]['checks']['clock_consistent'])
        self.assertEqual(report['chains'][chain]['common_window']['verdict'], 'INCONCLUSIVE')
        self.assertEqual(report['verdict'], 'INCONCLUSIVE')

    def test_preflight_pins_common_threshold_separately_from_post_capture_approval(self):
        approval = self.bind_common_plan()
        report, _ = self.run_campaign(approval)
        self.assertEqual(report['version'], 2)
        self.assertEqual(report['preflight_sha256'], approval['preflight']['sha256'])
        self.assertEqual(report['verdict'], 'PASS')
        plan = self.directory / approval['preflight']['path']
        plan.write_bytes(plan.read_bytes() + b'\n')
        with self.assertRaisesRegex(ValueError, 'evidence size or SHA-256 mismatch'):
            self.run_campaign(approval)
        with self.assertRaisesRegex(ValueError, '^FIELD_SLO_PREFLIGHT_SAMPLE_COUNT$'):
            self.run_campaign(self.bind_common_plan(minimum=3))

    def test_serial_sparse_and_missing_observations_do_not_pass(self):
        first, second, *_ = self.inputs
        self.sample(first, [20, 70, 120, 170])
        self.sample(second, [565, 615, 665, 715])
        for row in self.approval['chains'].values():
            row['max_sample_gap_ms'] = WINDOW_MS
        report, _ = self.run_campaign()
        self.assertEqual(report['verdict'], 'INCONCLUSIVE')
        self.assertEqual(report['common_observation_ms'], 0)
        self.sample(first, [50, 300, 350, 710])
        self.sample(second, [50, 270, 490, 710])
        self.approval['chains'][first]['max_sample_gap_ms'] = 250
        report, _ = self.run_campaign()
        self.assertEqual(report['verdict'], 'INCONCLUSIVE')
        self.assertFalse(report['chains'][first]['checks']['sample_spacing_met'])
        self.sample(first, [50, 270, 490, 710])
        del self.inputs[second]
        report, replayed = self.run_campaign()
        self.assertEqual(report['verdict'], 'INCONCLUSIVE')
        self.assertNotIn(second, replayed)
        self.assertEqual(report['missing_chains'], [second])

    def test_false_ready_fails_even_with_seven_qualified_chains(self):
        chain = next(iter(self.inputs))
        self.sample(chain, [50, 270, 490, 710], false_ready=True)
        report, replayed = self.run_campaign()
        self.assertEqual(replayed, set(self.inputs))
        self.assertEqual(report['verdict'], 'FAIL')
        self.assertFalse(report['chains'][chain]['checks']['no_false_ready'])
        self.assertGreaterEqual(report['common_observation_ms'], self.approval['window']['min_common_overlap_ms'])

    def test_campaign_rejects_unapproved_candidate_and_policy_bytes(self):
        changed = dict(self.candidate, source=dict(self.candidate['source'], tree='8' * 40))
        artifact(self.manifest, changed)
        with self.assertRaisesRegex(ValueError, 'build manifest SHA-256 did not match'):
            self.run_campaign()
        self.assertEqual(artifact(self.manifest, self.candidate), self.manifest_pin)
        chain = next(iter(self.inputs))
        policy = self.directory / self.inputs[chain]['policy']
        artifact(policy, dict(json.loads(policy.read_bytes()), min_qualified_samples=1))
        with self.assertRaisesRegex(ValueError, 'evidence size or SHA-256 mismatch'):
            self.run_campaign()


if __name__ == '__main__':
    unittest.main()
