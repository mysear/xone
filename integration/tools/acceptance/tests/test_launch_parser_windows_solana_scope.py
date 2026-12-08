import hashlib
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from launch_parser_windows import (
    PARSER_BANK_SCOPE, PARSER_HANDOFF_SCOPE, canonical_json_digest, planned_matrix, solana_approval_inputs,
    solana_scope_inputs, solana_window, stage1_evidence, stage_solana_approval,
)


def replayed_scope_fixture(mode='retained', *, handoff=False, pool_ids=('pool-a',)):
    target = dict(chain_key='solana:mainnet-beta', genesis_hash='fixture-genesis', family='solana',
                  planned_protocols=['Raydium CPMM'])
    scope = PARSER_HANDOFF_SCOPE if handoff else PARSER_BANK_SCOPE

    def bank(slot, pool_ids):
        block = dict(chain_key=target['chain_key'], number_or_slot=slot,
                     hash=f'bank-{slot}', parent_hash=f'bank-{slot - 1}')
        pin = dict(chain=target['chain_key'], slot=slot, blockhash=block['hash'], archive_checksum='archive')
        scope_hash = canonical_json_digest(pool_ids)
        reference = dict(block=block, scope_hash=scope_hash, adapter_set_hash='adapter-set')
        digest = '1' * 64
        selected = dict(block=block, scope_hash=scope_hash, adapter_set_hash='adapter-set',
                        native_transactions=dict(ordered_receipt_details_sha256=digest),
                        pools=[dict(pool_id=pool_id, protocol='raydium-cpmm') for pool_id in pool_ids])
        verification = dict(**pin, scope=scope, rpc_witness_mode=mode,
                            verified=True, evidence_only=True, offline_archive_verified=True,
                            transaction_metadata_verified=True, parent_account_state_verified=True,
                            bank_evidence_sha256=digest, ordered_receipt_details_sha256=digest,
                            scope_hash=scope_hash, exact_scope_set=True, pool_ids=pool_ids, pools=len(pool_ids))
        audit = dict(checksum=pin['archive_checksum'], bank_evidence_sha256=digest,
                     bank_evidence=dict(genesis_hash=target['genesis_hash'], selected=selected))
        return pin, dict(snapshot_ref=reference), dict(verification=verification, owner_replay=audit)

    first_pin, before, first = bank(10, ['pool-a'] if handoff else list(pool_ids))
    last_pin, after, report = bank(11, ['pool-a', 'pool-b'] if handoff else list(pool_ids))
    capture = dict(**last_pin, predecessor=first_pin, published_banks=[before, after])
    report.update(capture=capture, consecutive_predecessor=first)
    if handoff:
        report['verification'].update(scope_handoff_verified=True, journal_publications_verified=True,
                                      handoff_anchor_slot=10, handoff_anchor_blockhash='bank-10')
    return report, capture, target


def retained_response_digests():
    return dict(predecessor=dict(genesis='2' * 64, block='3' * 64), terminal=dict(genesis='4' * 64, block='5' * 64))


def stage1_scope_evidence(mode, *, bound, capture_pin, independent_capture_pin):
    expected_handoff = dict(before=['pool-a'], after=['pool-a', 'pool-b'])
    outcomes = []
    for handoff in (False, True):
        report, capture, target = replayed_scope_fixture(mode, handoff=handoff, pool_ids=expected_handoff['after'])
        capture['rpc_witness_response_sha256'] = retained_response_digests()
        for bank in (report['consecutive_predecessor'], report):
            bank['verification']['retained_rpc_responses_bound'] = bound
        outcome = solana_window(report, capture, target, mode, None if handoff else expected_handoff['after'],
                                expected_handoff if handoff else None)
        outcome.update(run='handoff' if handoff else 'same-scope', status='PASSED', capture_manifest_sha256=capture_pin)
        if handoff:
            outcome.update(expected_handoff_sha256='8' * 64, independent_handoff_approval_sha256='8' * 64)
        else:
            outcome.update(expected_scope_sha256='9' * 64, independent_scope_approval_sha256='9' * 64)
        if independent_capture_pin is not None:
            outcome['independent_capture_manifest_sha256'] = independent_capture_pin
        outcomes.append(outcome)
    return {'solana': target}, outcomes[:1], outcomes[1:]


class SolanaCaptureScopes(unittest.TestCase):
    def test_capture_specific_approval_overrides_the_default(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            cpmm, clmm, orca = (root / protocol for protocol in ('cpmm', 'clmm', 'orca'))
            default = root / 'cpmm-pools.json'
            clmm_scope, orca_scope = (root / name for name in ('clmm-pools.json', 'orca-pools.json'))
            overrides = [(str(clmm), str(clmm_scope)), (str(orca), str(orca_scope))]
            self.assertEqual(solana_scope_inputs([cpmm, clmm, orca], overrides, default),
                             {cpmm: default, clmm: clmm_scope, orca: orca_scope})
            self.assertEqual(solana_scope_inputs([cpmm], [], None), {cpmm: None})

    def test_unregistered_capture_and_duplicate_mapping_fail(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            capture = root / 'capture'
            scope = root / 'scope.json'
            with self.assertRaisesRegex(ValueError, 'matching --solana-capture'):
                solana_scope_inputs([capture], [(root / 'other', scope)], None)
            with self.assertRaisesRegex(ValueError, 'one file per capture'):
                solana_scope_inputs([capture], [(capture, scope), (root / 'alias' / '..' / 'capture', scope)], None)

    def test_capture_cannot_supply_its_own_approved_pool_list(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            capture = root / 'capture'
            scope = capture / 'exported-pools.json'
            with self.assertRaisesRegex(ValueError, 'outside the capture directories'):
                solana_scope_inputs([capture], [], scope)
            with self.assertRaisesRegex(ValueError, 'outside the capture directories'):
                solana_scope_inputs([capture], [(capture, scope)], None)

    def test_handoff_approval_is_pinned_and_copied_from_outside_the_capture(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            capture, approval = root / 'capture', root / 'approval.json'
            data = b'{"before":["pool-a"],"after":["pool-a","pool-b"]}\n'
            digest = hashlib.sha256(data).hexdigest()
            approval.write_bytes(data)
            with self.assertRaisesRegex(ValueError, 'outside the capture directories'):
                solana_approval_inputs({capture / 'copied.json'}, {capture}, [])
            with self.assertRaisesRegex(ValueError, 'SHA-256 did not match'):
                solana_approval_inputs({approval}, {capture}, [(approval, 'a' * 64)])
            known, approved = solana_approval_inputs({approval}, {capture}, [(approval, digest)])
            staged = root / 'child-input.json'
            self.assertEqual(known, approved)
            self.assertEqual(stage_solana_approval(approval, known[approval], staged), data)
            approval.write_bytes(data.strip())
            with self.assertRaisesRegex(ValueError, 'SCOPE_INPUT_CHANGED'):
                stage_solana_approval(approval, known[approval], staged)
            self.assertEqual(staged.read_bytes(), data)

    def test_replayed_scope_must_equal_approved_pools(self):
        report, capture, target = replayed_scope_fixture()
        result = solana_window(report, capture, target, 'retained', ['pool-a'], None)
        self.assertTrue(result['independent_scope_list_verified'])
        with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_SOLANA_EXPECTED_SCOPE'):
            solana_window(report, capture, target, 'retained', ['pool-other'], None)

    def test_both_bank_audits_and_each_manifest_digest_are_required(self):
        report, capture, target = replayed_scope_fixture()
        predecessor = report['consecutive_predecessor']['verification']
        terminal = report['verification']
        predecessor['retained_rpc_responses_bound'] = True
        terminal['retained_rpc_responses_bound'] = True
        result = solana_window(report, capture, target, 'retained', ['pool-a'], None)
        self.assertFalse(result['retained_rpc_responses_bound'])

        capture['rpc_witness_response_sha256'] = retained_response_digests()
        for index, audit in enumerate((predecessor, terminal)):
            with self.subTest(bank=index):
                del audit['retained_rpc_responses_bound']
                result = solana_window(report, capture, target, 'retained', ['pool-a'], None)
                self.assertFalse(result['retained_rpc_responses_bound'])
                self.assertFalse(result['banks'][index]['retained_rpc_responses_bound'])
                self.assertTrue(result['banks'][1 - index]['retained_rpc_responses_bound'])
                audit['retained_rpc_responses_bound'] = True
        result = solana_window(report, capture, target, 'retained', ['pool-a'], None)
        self.assertTrue(result['retained_rpc_responses_bound'])
        capture['rpc_witness_response_sha256']['terminal']['block'] = 'malformed'
        result = solana_window(report, capture, target, 'retained', ['pool-a'], None)
        self.assertFalse(result['retained_rpc_responses_bound'])
        self.assertFalse(result['banks'][1]['retained_rpc_responses_bound'])

    def test_stage1_applies_retained_pins_without_changing_ordinary_coverage(self):
        pin = '6' * 64
        for mode, bound, independent_pin, qualifies in (
            ('retained', True, pin, True),
            ('retained', False, pin, False),
            ('retained', True, None, False),
            ('retained', True, '7' * 64, False),
            ('fresh', False, None, True),
        ):
            with self.subTest(mode=mode, bound=bound, independent_pin=independent_pin):
                targets, windows, supplemental = stage1_scope_evidence(
                    mode, bound=bound, capture_pin=pin, independent_capture_pin=independent_pin)
                matrix = planned_matrix(targets, windows)
                self.assertEqual(matrix[0]['window_status'], 'REPLAY_VERIFIED')
                self.assertEqual(windows[0]['retained_rpc_responses_bound'], mode == 'retained' and bound)
                gate = stage1_evidence(matrix, windows, supplemental, required=True)
                self.assertEqual(gate['checks']['solana_same_scope_pairs'], qualifies)
                self.assertEqual(gate['checks']['solana_scope_handoff'], qualifies)
                self.assertTrue(gate['checks']['all_windows_replayed'])

    def test_stage1_rejects_wrong_or_missing_approval_pins_and_unrelated_handoffs(self):
        pin = '6' * 64
        targets, (window,), (handoff,) = stage1_scope_evidence(
            'retained', bound=True, capture_pin=pin, independent_capture_pin=pin)
        for invalid_pin in (None, 'a' * 64):
            for scope_pin in (False, True):
                with self.subTest(invalid_pin=invalid_pin, scope_pin=scope_pin):
                    pair_outcome, handoff_outcome = dict(window), dict(handoff)
                    outcome, key = ((pair_outcome, 'independent_scope_approval_sha256') if scope_pin else
                                    (handoff_outcome, 'independent_handoff_approval_sha256'))
                    if invalid_pin is None:
                        del outcome[key]
                    else:
                        outcome[key] = invalid_pin
                    matrix = planned_matrix(targets, [pair_outcome])
                    gate = stage1_evidence(matrix, [pair_outcome], [handoff_outcome], required=True)
                    self.assertEqual(gate['checks']['solana_same_scope_pairs'], not scope_pin)
                    self.assertFalse(gate['checks']['solana_scope_handoff'])
                    self.assertTrue(gate['checks']['all_windows_replayed'])

        different_after = ['pool-a', 'pool-other']
        orphan_handoff = dict(handoff, after_pool_ids=different_after, after_scope_hash=canonical_json_digest(different_after))
        matrix = planned_matrix(targets, [window])
        gate = stage1_evidence(matrix, [window], [orphan_handoff], required=True)
        self.assertTrue(gate['checks']['solana_same_scope_pairs'])
        self.assertFalse(gate['checks']['solana_scope_handoff'])


if __name__ == '__main__':
    unittest.main()
