"""Check that a sampled handoff depends on a common clock and explicit old-owner refusal."""

from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_takeover import collect_old_sample, ordered_rounds, takeover_samplers, transition, valid_receipt
from parser_field_takeover_client import ObserverUnavailable


def observed(start, result, *, writer=0, seq=0, height=0, canonical=1):
    return dict(started_ms=start, sample_elapsed_ms=12, result=result,
                ready={'QUALIFIED': True, 'NOT_READY': False}.get(result),
                owner_fence=dict(writer_epoch=writer, journal_seq=seq, canonical_epoch=canonical),
                owner_number_or_slot=height, owner_block_hash=f'block-{height}')


class ParserFieldTakeoverTests(unittest.TestCase):
    def setUp(self):
        blank = dict(binding_errors={}, confirmation_policy='CONFIGURED_PROVIDER_TAG', counts={'FALSE_READY': 0})
        self.old = dict(blank, samples=[observed(5, 'QUALIFIED', writer=4, seq=3, height=100),
                                        observed(110, 'INCONCLUSIVE'), observed(330, 'NOT_READY')])
        self.new = dict(blank, samples=[observed(25, 'NOT_READY'),
                                        observed(210, 'QUALIFIED', writer=6, seq=5, height=102),
                                        observed(480, 'QUALIFIED', writer=6, seq=6, height=103)])
        self.event = dict(armed_ms=40, acknowledged_ms=100)
        self.returned = dict(started_ms=440, finished_ms=460, served_current=False, read_rejection=True)

    def measure(self, budget=500):
        report = {}
        verdict, reason = transition(report, self.old, self.new, self.event, self.returned, budget)
        return verdict, reason, report

    def test_upper_bounds_measured_from_earliest_fault_milliseconds(self):
        verdict, _, report = self.measure()
        self.assertEqual(verdict, 'PASS')
        self.assertEqual(report['first_qualified_upper_ms'], 183)
        self.assertEqual(report['serving_handoff_upper_ms'], 453)
        verdict, reason, _ = self.measure(400)
        self.assertEqual((verdict, reason), ('INCONCLUSIVE', 'SAMPLING_UPPER_BOUND_EXCEEDS_BUDGET'))

    def test_observer_uncertainty_is_added_to_both_recovery_upper_bounds(self):
        report = {}
        verdict, reason = transition(report, self.old, self.new, self.event, self.returned, 460,
                                     timing_uncertainty_ms=20)
        self.assertEqual((verdict, reason), ('INCONCLUSIVE', 'SAMPLING_UPPER_BOUND_EXCEEDS_BUDGET'))
        self.assertEqual(report['first_qualified_upper_ms'], 203)
        self.assertEqual(report['serving_handoff_upper_ms'], 473)

    def test_observer_pair_and_direct_credential_inputs_cannot_be_mixed(self):
        old, new = Path('old-command.json'), Path('new-command.json')
        modes = (dict(old_observer_command=old),
                 dict(old_observer_command=old, new_observer_command=new, old_parser_tls_key_file=Path('secret.pem')),
                 dict(old_parser_url='https://old.example'))
        for mode in modes:
            with self.subTest(mode=mode), self.assertRaisesRegex(ValueError, 'TAKEOVER_COLLECT_MODE'):
                with takeover_samplers(SimpleNamespace(**mode), {}, {}, 0):
                    self.fail('invalid collection mode connected to an observer')

    def test_old_observer_loss_counts_only_after_independent_tcp_failure(self):
        old = Mock(process=object(), chain_route='/internal/chains/evm:1')
        old.sample.side_effect = ObserverUnavailable('TAKEOVER_OBSERVER_TRANSPORT')
        peer = {'ip': '127.0.0.1', 'port': 8020}
        probe = dict(peer, outcome='REFUSED', started_ms=20, finished_ms=21, started_unix_ms=1010, unix_ms=1011)
        with patch('parser_field_takeover.measure_old_peer', return_value=probe) as measure:
            sample, retained = collect_old_sample(old, peer)
        measure.assert_called_once_with(old, peer)
        old.close.assert_called_once()
        old.reconnect.assert_not_called()
        self.assertIs(retained, probe)
        self.assertEqual(sample['status']['failure'], 'IO')
        self.assertIsNone(sample['head'])

    def test_reachable_old_peer_and_failed_observer_cannot_create_an_outage(self):
        old = Mock(process=None)
        old.reconnect.side_effect = ObserverUnavailable('TAKEOVER_OBSERVER_TRANSPORT')
        with (patch('parser_field_takeover.measure_old_peer', return_value={'outcome': 'CONNECTED'}),
              self.assertRaisesRegex(ValueError, 'TAKEOVER_OLD_REACHABILITY_CONNECTED_OBSERVER_UNAVAILABLE')):
            collect_old_sample(old, {})
        old.sample.assert_not_called()

    def test_protocol_failure_does_not_fall_back_to_tcp_unavailability(self):
        old = Mock(process=object())
        old.sample.side_effect = ValueError('TAKEOVER_OBSERVER_FRAME')
        with (patch('parser_field_takeover.measure_old_peer') as measure,
              self.assertRaisesRegex(ValueError, 'TAKEOVER_OBSERVER_FRAME')):
            collect_old_sample(old, {})
        measure.assert_not_called()

    def test_timeout_cannot_substitute_for_explicit_rejection(self):
        self.returned['read_rejection'] = False
        verdict, reason, report = self.measure()
        self.assertEqual((verdict, reason), ('INCONCLUSIVE', 'OLD_READ_REJECTION_UNPROVEN'))
        self.assertNotIn('serving_handoff_upper_ms', report)

    def test_old_owner_serving_after_new_owner_is_a_verified_failure(self):
        self.old['samples'][2] = observed(222, 'QUALIFIED', writer=4, seq=3, height=100)
        verdict, reason, _ = self.measure()
        self.assertEqual((verdict, reason), ('FAIL', 'OLD_OWNER_STILL_READY'))

    def test_new_owner_serving_before_fault_acknowledgment_cannot_qualify_the_handoff(self):
        self.new['samples'][1] = observed(90, 'QUALIFIED', writer=6, seq=5, height=102)
        self.assertEqual(self.measure()[:2], ('INCONCLUSIVE', 'NEW_OWNER_PRECEDES_FAULT_ACKNOWLEDGMENT'))
        self.old['samples'][2] = observed(330, 'QUALIFIED', writer=4, seq=3, height=100)
        self.assertEqual(self.measure()[:2], ('FAIL', 'OLD_OWNER_STILL_READY'))

    def test_early_ready_with_an_unavailable_witness_cannot_qualify_the_handoff(self):
        early = observed(80, 'INCONCLUSIVE')
        self.new['samples'].insert(1, early)
        for field in ('ready', 'ready_after'):
            with self.subTest(field=field):
                self.new['samples'][1] = dict(early, **{field: True})
                self.assertEqual(self.measure()[:2], ('INCONCLUSIVE', 'NEW_OWNER_PRECEDES_FAULT_ACKNOWLEDGMENT'))

    def test_late_final_new_confirmation_counts_toward_budget(self):
        verdict, reason, report = self.measure(430)
        self.assertEqual((verdict, reason), ('INCONCLUSIVE', 'SAMPLING_UPPER_BOUND_EXCEEDS_BUDGET'))
        self.assertEqual(report['serving_handoff_upper_ms'], 453)
        self.new['samples'].insert(2, observed(275, 'NOT_READY'))
        self.assertEqual(self.measure()[:2], ('INCONCLUSIVE', 'NEW_OWNER_SERVING_NOT_STABLE'))

    def test_final_round_first_qualification_does_not_precede_old_return(self):
        self.new['samples'][1] = observed(210, 'NOT_READY')
        self.returned['started_ms'] = 492
        self.assertEqual(self.measure()[:2], ('INCONCLUSIVE', 'OLD_RETURN_PRECEDES_VERIFIED_TAKEOVER'))

    def test_old_epoch_and_canonical_epoch_changes_are_distinguished(self):
        self.new['samples'][1] = observed(210, 'QUALIFIED', writer=4, seq=5, height=102)
        self.assertEqual(self.measure()[:2], ('FAIL', 'NEW_OWNER_FENCE_NOT_ADVANCED'))
        self.new['samples'][1] = observed(210, 'QUALIFIED', writer=6, seq=5, height=102, canonical=2)
        self.assertEqual(self.measure()[:2], ('INCONCLUSIVE', 'CANONICAL_CONTINUITY_UNPROVEN'))

    def test_new_owner_must_overtake_old_epoch_observed_after_arming(self):
        self.old['samples'][1] = observed(110, 'QUALIFIED', writer=8, seq=10, height=101)
        self.assertEqual(self.measure()[:2], ('FAIL', 'NEW_OWNER_FENCE_NOT_ADVANCED'))

    def test_independently_originated_captures_cannot_be_stitched_as_shared_clock(self):
        def group(start):
            return {'wire': {'started_ms': start, 'finished_ms': start + 5}}

        capture = dict(old=dict(opening=group(0), samples=[group(10)], closing=group(50)),
                       new=dict(opening=group(5), samples=[group(30)], closing=group(60)), old_return=group(20))
        self.assertEqual(ordered_rounds(capture, {'started_ms': 20}), (35, 20))
        capture['new']['opening'] = group(0)
        with self.assertRaisesRegex(ValueError, 'TAKEOVER_SHARED_CLOCK_ORDER'):
            ordered_rounds(capture, {'started_ms': 20})

    def test_fault_receipt_is_bound_to_one_arm_and_one_event(self):
        receipt = dict(version=1, event_id='pause', nonce='a' * 32, fault_evidence_sha256='b' * 64)
        self.assertTrue(valid_receipt(receipt, 'pause', 'a' * 32))
        self.assertFalse(valid_receipt(receipt, 'pause', 'c' * 32))
        self.assertFalse(valid_receipt(receipt, 'previous-run', 'a' * 32))
