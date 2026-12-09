"""Exercise the SLO collector's approved inputs, clock and worker boundary."""

import json
from pathlib import Path
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path[:0] = [str(Path(__file__).resolve().parents[1]), str(Path(__file__).resolve().parent)]
import parser_field_sampler as sampler
import parser_field_slo_collect as campaign
from parser_field_slo import PREFLIGHT_SCOPE
from test_parser_field_release import field_fixture
from test_parser_runtime_receipt import artifact


PIN = '1' * 64
WALL_MS = 1_760_000_001_000


def local_worker(path, policy, policy_sha256, paths, window, barrier, *, owner_pid=None):
    if owner_pid != paths.get('expected_pid'):
        raise ValueError('Unexpected worker PID input')
    barrier.wait(timeout=8)
    path.mkdir(mode=0o700)
    sampler.atomic_json(path / 'capture.json', dict(policy_sha256=policy_sha256, chain=policy['chain_key'],
                                                   first_sample_unix_ms=window.start_unix_ms))


class SloCollectionTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def approved_inputs(self):
        targets, target_sha = campaign.read_object(campaign.TARGETS, campaign.MAX_INPUT_BYTES)
        plan = dict(version=1, scope=PREFLIGHT_SCOPE, manifest_sha256=PIN, targets_sha256=target_sha,
                    window=dict(start_unix_ms=WALL_MS + 1_000, end_unix_ms=WALL_MS + 6_000,
                                min_common_overlap_ms=2_000), chains={})
        local_path = self.root / 'private-local-material'
        local_path.write_text('private local input', encoding='ascii')
        rows = {}
        for index, target in enumerate(targets['targets'].values()):
            chain = target['chain_key']
            policy = field_fixture(solana=chain.startswith('solana:')).policy
            policy.update(chain_key=chain, genesis_hash=target['genesis_hash'], sample_count=4)
            file = self.root / f'policy-{index}.json'
            digest = artifact(file, policy)
            plan['chains'][chain] = dict(policy_sha256=digest, max_sample_gap_ms=500,
                                         min_common_qualified_samples=2)
            rows[chain] = dict.fromkeys(campaign.INPUT_FIELDS, local_path.name)
            rows[chain].update(policy=file.name, parser_token_file=None)
        inputs = self.root / 'inputs.json'
        plan_path = self.root / 'preflight.json'
        pin = artifact(plan_path, plan)
        return plan, plan_path, pin, inputs, rows, local_path

    def test_all_input_policies_are_independently_pinned_before_worker_start(self):
        plan, plan_path, pin, inputs, rows, local_path = self.approved_inputs()
        artifact(inputs, rows)

        loaded = campaign.read_inputs(inputs, plan)
        self.assertEqual(set(loaded), campaign.LAUNCH_CHAINS)
        for chain, (policy, policy_pin, paths) in loaded.items():
            self.assertEqual(policy['chain_key'], chain)
            self.assertEqual(policy_pin, plan['chains'][chain]['policy_sha256'])
            self.assertEqual(paths['parser_url_file'], local_path)
        (self.root / rows['evm:1']['policy']).write_text('{}', encoding='ascii')
        with patch.object(campaign.multiprocessing, 'get_context') as spawn:
            with self.assertRaisesRegex(ValueError, 'SHA-256 mismatch'):
                campaign.collect_all(plan_path, pin, inputs, self.root / 'output')
        spawn.assert_not_called()
        self.assertFalse((self.root / 'output').exists())

    def test_node_local_input_requires_all_policies_and_only_selected_credentials(self):
        plan, plan_path, pin, inputs, rows, local_path = self.approved_inputs()
        chain = 'solana:mainnet-beta'
        for key, row in rows.items():
            if key == chain:
                continue
            if key == 'evm:1':
                row['parser_tls_key_file'] = 'not-present-on-this-node'
            else:
                rows[key] = {'policy': row['policy']}
        artifact(inputs, rows)
        loaded = campaign.read_inputs(inputs, plan, selected_chain=chain)
        self.assertEqual(set(loaded), campaign.LAUNCH_CHAINS)
        self.assertEqual(loaded[chain][2]['parser_tls_key_file'], local_path)
        for key in campaign.LAUNCH_CHAINS - {chain}:
            self.assertEqual(loaded[key][2], {'policy': self.root / rows[key]['policy']})
        with self.assertRaisesRegex(ValueError, 'FIELD_SLO_COLLECTION_INPUT'):
            campaign.read_inputs(inputs, plan)

        (self.root / rows['evm:1']['policy']).write_text('{}', encoding='ascii')
        output = self.root / 'node-output'
        with patch.object(campaign.multiprocessing, 'get_context') as spawn:
            with self.assertRaisesRegex(ValueError, 'SHA-256 mismatch'):
                campaign.collect_all(plan_path, pin, inputs, output, chain=chain, owner_pid=42)
        spawn.assert_not_called()
        self.assertFalse(output.exists())

    def test_owner_mode_requires_a_known_chain_and_positive_pid_before_preflight(self):
        modes = [('evm:1', None), (None, 42), ('evm:1', 0), ('evm:1', -1), ('evm:31337', 42)]
        with patch.object(campaign, 'read_slo_preflight') as preflight:
            for chain, pid in modes:
                with self.subTest(chain=chain, pid=pid):
                    with self.assertRaisesRegex(ValueError, 'FIELD_SLO_COLLECTION_OWNER_MODE'):
                        campaign.collect_all(self.root / 'preflight', PIN, self.root / 'inputs', self.root / 'output',
                                             chain=chain, owner_pid=pid)
        preflight.assert_not_called()

    def test_common_window_uses_the_maximum_clock_error_on_both_edges(self):
        plan = {'window': dict(start_unix_ms=WALL_MS + 1000, end_unix_ms=WALL_MS + 5000,
                               min_common_overlap_ms=3_000),
                'chains': {chain: dict(max_sample_gap_ms=1_100) for chain in ('first', 'second')}}
        policy = dict(sample_count=4, interval_ms=1_050, clock_uncertainty_ms=19)
        inputs = {'first': (policy, PIN, {}), 'second': (dict(policy, clock_uncertainty_ms=2), PIN, {})}
        with (patch.object(campaign.time, 'time_ns', return_value=WALL_MS * 1_000_000),
              patch.object(campaign.time, 'monotonic', return_value=20)):
            windows = campaign.sample_windows(plan, inputs)
        window = windows['first']
        self.assertEqual(windows['second'], window)
        self.assertEqual((window.start_unix_ms, window.end_unix_ms), (WALL_MS + 1020, WALL_MS + 4980))
        self.assertAlmostEqual(window.start, 21.020)
        self.assertAlmostEqual(window.end, 24.980)
        self.assertAlmostEqual(window.last_sample, 24.188)

    def test_unequal_policies_reach_a_common_window_without_violating_minimum_spacing(self):
        start = WALL_MS + 1000
        plan = dict(window=dict(start_unix_ms=start, end_unix_ms=start + 4201, min_common_overlap_ms=3000),
                    chains={'four': dict(max_sample_gap_ms=1200), 'six': dict(max_sample_gap_ms=1200)})
        four = dict(sample_count=4, interval_ms=250, clock_uncertainty_ms=0)
        six = dict(sample_count=6, interval_ms=800, clock_uncertainty_ms=0)
        with (patch.object(campaign.time, 'time_ns', return_value=WALL_MS * 1_000_000),
              patch.object(campaign.time, 'monotonic', return_value=20)):
            windows = campaign.sample_windows(plan, {'four': (four, PIN, {}), 'six': (six, PIN, {})})
        self.assertEqual(windows['four'].start, windows['six'].start)
        self.assertAlmostEqual(windows['four'].last_sample - windows['four'].start, 3.3)
        self.assertAlmostEqual(windows['six'].last_sample - windows['six'].start, 4)

    def test_infeasible_approved_campaign_is_rejected_before_worker_start(self):
        for label, window_ms, max_gap, interval in (
            ('spacing', 4_000, 1_100, 1_101),
            ('spacing after clock uncertainty', 4_000, 1_100, 1_070),
            ('common overlap after clock uncertainty', 4_000, 1_010, 950),
            ('window edges', 6_000, 1_100, 1_050),
        ):
            with self.subTest(label=label):
                start = WALL_MS + 1_000
                plan = dict(window=dict(start_unix_ms=start, end_unix_ms=start + window_ms,
                                        min_common_overlap_ms=3_000),
                            chains={'evm:137': dict(max_sample_gap_ms=max_gap)})
                policy = dict(sample_count=4, interval_ms=interval, clock_uncertainty_ms=19)
                inputs = {'evm:137': (policy, PIN, {})}
                output = self.root / 'output'
                with (patch.object(campaign, 'read_slo_preflight', return_value=plan),
                      patch.object(campaign, 'read_inputs', return_value=inputs),
                      patch.object(campaign.time, 'time_ns', return_value=WALL_MS * 1_000_000),
                      patch.object(campaign.multiprocessing, 'get_context') as spawn):
                    with self.assertRaisesRegex(ValueError, 'FIELD_SLO_COLLECTION_WINDOW_INFEASIBLE'):
                        campaign.collect_all(self.root / 'preflight', PIN, self.root / 'inputs', output)
                spawn.assert_not_called()
                self.assertFalse(output.exists())

    def test_worker_validates_local_credentials_before_releasing_first_request(self):
        endpoints = {}
        for kind in ('parser', 'witness'):
            path = self.root / kind
            path.write_bytes(f'https://{kind}.example/private-sentinel\n'.encode())
            endpoints[f'{kind}_url_file'] = path
        paths = dict(endpoints, parser_token_file=None, **{
            f'parser_tls_{part}_file': self.root / part for part in ('ca', 'cert', 'key')
        })
        barrier = Mock()
        barrier.wait.side_effect = campaign.BrokenBarrierError()
        window = sampler.SampleWindow(10, 11, WALL_MS, WALL_MS + 1000)
        with (patch.object(campaign, 'configured_sampler') as configure, patch.object(campaign, 'collect') as collect,
              patch.object(campaign.time, 'monotonic', return_value=5)):
            with self.assertRaises(SystemExit) as failure:
                campaign.collect_worker(self.root / 'capture', {}, PIN, paths, window, barrier, owner_pid=42)
        self.assertEqual(failure.exception.code, 1)
        self.assertEqual(configure.call_args.args[1:3],
                         ('https://parser.example/private-sentinel', 'https://witness.example/private-sentinel'))
        self.assertEqual(configure.call_args.kwargs['owner_pid'], 42)
        barrier.wait.assert_called_once_with(timeout=5)
        barrier.abort.assert_called_once()
        collect.assert_not_called()

    def test_spawned_workers_share_window_and_index_contains_only_raw_capture_bindings(self):
        now = time.monotonic()
        window = sampler.SampleWindow(now + 1, now + 8, WALL_MS + 1000, WALL_MS + 8000)
        inputs = {chain: (dict(chain_key=chain, max_sample_ms=1000), PIN, {'private': 'local-material-only'})
                  for chain in campaign.LAUNCH_CHAINS}
        output = self.root / 'output'
        with (patch.object(campaign, 'read_slo_preflight', return_value={}),
              patch.object(campaign, 'read_inputs', return_value=inputs),
              patch.object(campaign, 'sample_windows', return_value=dict.fromkeys(inputs, window)),
              patch.object(campaign, 'collect_worker', local_worker)):
            result = campaign.collect_all(self.root / 'preflight', PIN, self.root / 'inputs', output)
        self.assertEqual(set(result), {'version', 'scope', 'preflight_sha256', 'complete', 'captures'})
        self.assertIs(result['complete'], True)
        self.assertEqual(set(result['captures']), campaign.LAUNCH_CHAINS)
        for chain, row in result['captures'].items():
            name = campaign.capture_name(chain)
            path = output / name
            self.assertEqual(row, dict(status='COLLECTED', path=name, sha256=campaign.file_identity(path)['sha256']))
            self.assertEqual(json.loads(path.read_bytes())['first_sample_unix_ms'], window.start_unix_ms)
        self.assertEqual(json.loads((output / 'capture-index.json').read_bytes()), result)

    def test_node_local_worker_uses_all_chain_schedule_and_indexes_only_its_capture(self):
        chain = 'evm:1'
        pid = 42
        now = time.monotonic()
        window = sampler.SampleWindow(now + 1, now + 8, WALL_MS + 1000, WALL_MS + 8000)
        inputs = {key: (dict(chain_key=key, max_sample_ms=1000), PIN, {}) for key in campaign.LAUNCH_CHAINS}
        inputs[chain][2]['expected_pid'] = pid
        output = self.root / 'node-output'
        plan = {'scope': PREFLIGHT_SCOPE}
        inputs_path = self.root / 'inputs'
        with (patch.object(campaign, 'read_slo_preflight', return_value=plan),
              patch.object(campaign, 'read_inputs', return_value=inputs) as read_inputs,
              patch.object(campaign, 'sample_windows', return_value=dict.fromkeys(inputs, window)) as schedule,
              patch.object(campaign, 'collect_worker', local_worker)):
            result = campaign.collect_all(self.root / 'preflight', PIN, inputs_path, output, chain=chain, owner_pid=pid)
        read_inputs.assert_called_once_with(inputs_path, plan, selected_chain=chain)
        schedule.assert_called_once_with(plan, inputs)
        name = campaign.capture_name(chain)
        self.assertEqual(result, dict(version=1, scope=campaign.SCOPE, preflight_sha256=PIN, complete=True,
                                      captures={chain: dict(status='COLLECTED', path=name,
                                                            sha256=campaign.file_identity(output / name)['sha256'])}))
        self.assertEqual({path.name for path in output.iterdir()}, {'evm-1', 'capture-index.json'})
        self.assertEqual(json.loads((output / 'capture-index.json').read_bytes()), result)

    def timed_capture(self, name, end, last_sample=None, wall_offset_ms=0):
        clock = [5.]
        sampler_impl = Mock(started=0.)
        starts = []

        def sample(*, deadline):
            starts.append(clock[0])
            self.assertEqual(deadline, end)
            started_ms = int(clock[0] * 1000)
            clock[0] += .005
            return {'status': {'started_ms': started_ms}}

        output = self.root / name
        policy = dict(sample_count=4, interval_ms=100, max_sample_ms=200)
        window = sampler.SampleWindow(10, end, WALL_MS + 10_000, WALL_MS + round(end * 1000), last_sample)
        sampler_impl.sample.side_effect = sample
        sampler_impl.identity.return_value = {}

        def run():
            with (patch.object(sampler.time, 'time_ns',
                               side_effect=lambda: ((WALL_MS + wall_offset_ms) * 1_000_000
                                                    + round(clock[0] * 1_000_000_000))),
                  patch.object(sampler.time, 'monotonic', side_effect=lambda: clock[0]),
                  patch.object(sampler.time, 'sleep', side_effect=lambda delay: clock.__setitem__(0, clock[0] + delay)),
                  patch.object(sampler, 'report_capture', return_value={'verdict': 'INCONCLUSIVE'})):
                return sampler.collect(SimpleNamespace(output=output, policy_sha256=PIN), policy,
                                       sampler=sampler_impl, window=window)

        return run, output, starts, sampler_impl

    def test_schedule_starts_at_shared_deadline_and_preserves_complete_capture(self):
        run, output, starts, sampler_impl = self.timed_capture('complete', 11)
        self.assertEqual(run()['verdict'], 'INCONCLUSIVE')
        self.assertEqual(len(starts), 4)
        for actual, expected in zip(starts, (10, 10.1, 10.2, 10.3), strict=True):
            self.assertAlmostEqual(actual, expected)
        self.assertEqual(sampler_impl.identity.call_args_list[0].kwargs, dict(deadline=10))
        self.assertTrue((output / 'report.json').is_file())

    def test_campaign_worker_spreads_attempts_through_the_planned_last_sample(self):
        run, _, starts, _ = self.timed_capture('paced', 11, last_sample=10.9)
        run()
        for actual, expected in zip(starts, (10, 10.3, 10.6, 10.9), strict=True):
            self.assertAlmostEqual(actual, expected)

    def test_waits_for_utc_start_without_moving_the_monotonic_deadline(self):
        run, _, starts, _ = self.timed_capture('utc-start', 11, last_sample=10.9, wall_offset_ms=-150)
        run()
        for actual, expected in zip(starts, (10.15, 10.3, 10.6, 10.9), strict=True):
            self.assertAlmostEqual(actual, expected)
        run, output, starts, _ = self.timed_capture('late-utc-start', 10.1, wall_offset_ms=-150)
        with self.assertRaisesRegex(ValueError, 'FIELD_SLO_COLLECTION_WINDOW_EXHAUSTED'):
            run()
        self.assertEqual(starts, [])
        self.assertTrue((output / 'capture.json').is_file())

    def test_expired_window_preserves_partial_capture_without_a_report(self):
        run, output, starts, _ = self.timed_capture('partial', 10.15)
        with self.assertRaisesRegex(ValueError, 'FIELD_SLO_COLLECTION_WINDOW_EXHAUSTED'):
            run()
        capture = json.loads((output / 'capture.json').read_bytes())
        self.assertEqual(len(capture['samples']), 2)
        self.assertEqual(len(starts), 2)
        self.assertFalse((output / 'report.json').is_file())


if __name__ == '__main__':
    unittest.main()
