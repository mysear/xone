from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from launch_parser_windows import PARSER_BANK_SCOPE, solana_scope_inputs, solana_window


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

    def test_replayed_scope_must_equal_approved_pools(self):
        target = dict(chain_key='solana:mainnet-beta', genesis_hash='fixture-genesis')

        def bank(slot):
            block = dict(chain_key=target['chain_key'], number_or_slot=slot,
                         hash=f'bank-{slot}', parent_hash=f'bank-{slot - 1}')
            pin = dict(chain=target['chain_key'], slot=slot, blockhash=block['hash'], archive_checksum='archive')
            reference = dict(block=block, scope_hash='pool-scope', adapter_set_hash='adapter-set')
            digest = '1' * 64
            selected = dict(block=block, scope_hash='pool-scope', adapter_set_hash='adapter-set',
                            native_transactions=dict(ordered_receipt_details_sha256=digest),
                            pools=[dict(pool_id='pool-a', protocol='raydium-cpmm')])
            verification = dict(**pin, scope=PARSER_BANK_SCOPE, rpc_witness_mode='retained',
                                verified=True, evidence_only=True, offline_archive_verified=True,
                                transaction_metadata_verified=True, parent_account_state_verified=True,
                                bank_evidence_sha256=digest, ordered_receipt_details_sha256=digest,
                                scope_hash='pool-scope', exact_scope_set=True, pool_ids=['pool-a'], pools=1)
            audit = dict(checksum=pin['archive_checksum'], bank_evidence_sha256=digest,
                         bank_evidence=dict(genesis_hash=target['genesis_hash'], selected=selected))
            return pin, dict(snapshot_ref=reference), dict(verification=verification, owner_replay=audit)

        first_pin, before, first = bank(10)
        last_pin, after, report = bank(11)
        capture = dict(**last_pin, predecessor=first_pin, published_banks=[before, after])
        report.update(capture=capture, consecutive_predecessor=first)
        result = solana_window(report, capture, target, 'retained', ['pool-a'], None)
        self.assertTrue(result['independent_scope_list_verified'])
        with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_SOLANA_EXPECTED_SCOPE'):
            solana_window(report, capture, target, 'retained', ['pool-other'], None)


if __name__ == '__main__':
    unittest.main()
