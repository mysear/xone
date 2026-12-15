import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import solana_authority_matrix as matrix


def result(test):
    return (f'test {test} ... ok\n'
            'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 1s\n')


class AuthorityMatrixTests(unittest.TestCase):
    def test_bank_identity_and_pool_digest_come_from_independent_archives(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / 'primary-100/bank-manifest.json'
            path.parent.mkdir()
            sealed = root / 'sealed-wal/segment/NATIVE_MANIFESTS/session-100-200.json'
            sealed.parent.mkdir(parents=True)
            identity = dict(slot=100, bank_id=200)
            metadata = dict(source_id='public-geyser', session_id='session', catalog_identity='a' * 64)
            manifest = dict(**metadata, version=5, chain_key='solana:localnet', timestamp_ms=1,
                            bank=dict(identity, blockhash='hash'))
            raw = json.dumps(manifest).encode()
            path.write_bytes(raw)
            sealed.write_bytes(raw)
            owner = dict(**metadata, bank_id=200, proto_commit='proto', wal_generation=1, wal_cursor=2,
                         wal_record_sha256='b' * 64, manifest_bytes=len(raw), catalog_revision=1,
                         manifest_sha256=matrix.canonical_json_digest(manifest),
                         bank_account_state=dict(scope_sha256='1' * 64, state_sha256='2' * 64),
                         finalized_witness=dict(source_sha256='3' * 64, slot=100, blockhash='hash',
                                                parent_slot=99, previous_blockhash='parent'))
            ref = dict(scope_hash='scope', adapter_set_hash='adapter', block=dict(
                chain_key='solana:localnet', number_or_slot=100, hash='hash', timestamp_ms=1))
            selected = dict(**ref, bank=identity, source_id='public-geyser', session_id='session',
                            wal_generation=1, cursor=dict(record_sha256='b' * 64, sequence=2),
                            manifest_sha256=owner['manifest_sha256'], pools=[dict(pool_id='pool', reserve=1)])
            pin = dict(source_id='public-geyser', endpoint_sha256='f' * 64)

            def lineage():
                return matrix.bank_lineage(path, 100, pin, dict(owner_source=owner, snapshot_ref=ref),
                                           dict(bank_evidence=dict(selected=selected), bank_account_boundary={}))

            original = lineage()
            with patch.dict(selected['pools'][0], reserve=2):
                self.assertNotEqual(original['pool_state_sha256'], lineage()['pool_state_sha256'])
            for data, changes in ((identity, dict(slot=101)), (selected, dict(block=dict(ref['block'], hash='other'))),
                                  (selected, dict(manifest_sha256='0' * 64)), (owner, dict(source_id='other'))):
                with patch.dict(data, changes), self.assertRaises(ValueError):
                    lineage()
            sealed.write_bytes(raw + b' ')
            with self.assertRaisesRegex(ValueError, 'manifest mismatch'):
                lineage()

    def test_only_exactly_one_requested_case_counts(self):
        text = result(matrix.FAILOVER)
        self.assertEqual(matrix.check_log(matrix.FAILOVER, text), {})
        for invalid in (text.replace(matrix.FAILOVER, matrix.RECOVERY), text + text,
                        text.replace('0 ignored', '1 ignored'), text.replace('1 passed', '0 passed')):
            with self.assertRaises(ValueError):
                matrix.check_log(matrix.FAILOVER, invalid)

    def test_recovery_requires_head_first_and_empty_owner(self):
        slot = 130
        records = []
        for index, hours in enumerate((1, 24, 720, 720)):
            slot += hours * 9000
            records.append(dict(equivalent_offline_hours=hours, empty_owner_kv=index == 3,
                                current_slot=slot, online_generation=index + 1, source_frames_sent=2,
                                resume_from_slot=None, wallclock_downtime_simulated=False,
                                first_qualified_scope_ms=100))

        def log():
            return ''.join(json.dumps(dict(recovery_case=row)) + '\n' for row in records) + result(matrix.RECOVERY)

        self.assertEqual(len(matrix.check_log(matrix.RECOVERY, log())['recovery_cases']), 4)
        for field, value in (('empty_owner_kv', False), ('resume_from_slot', 1), ('online_generation', 3)):
            with patch.dict(records[-1], {field: value}), self.assertRaises(ValueError):
                matrix.check_log(matrix.RECOVERY, log())

    def test_each_test_uses_its_own_topic_and_only_disposable_container(self):
        binaries = dict(binary='test', go_evidence='go', rust_evidence='rust')
        with TemporaryDirectory() as tmp, patch.object(matrix, 'Infrastructure') as factory, \
                patch.object(matrix.subprocess, 'run') as run, \
                patch.dict(matrix.os.environ, XONE_AUTHORITY_TEST_PG_CONTAINER='inherited',
                           XONE_FAILOVER_EVIDENCE_OUTPUT='inherited'):
            infra = factory.return_value.__enter__.return_value
            infra.broker = 'local'
            infra.dsnfile = 'private-dsn'
            run.return_value.returncode = 1
            for test, topic in matrix.TOPICS.items():
                infra.pg_container = 'disposable' if test == matrix.FAILOVER else None
                row = matrix.scenario(test, binaries, Path(tmp))
                factory.assert_called_with(topics=[topic])
                self.assertFalse(row['passed'])
                self.assertNotIn('private-dsn', json.dumps(row))
                self.assertIn('process.log', row['artifacts'])
                env = run.call_args.kwargs['env']
                self.assertEqual(env.get('XONE_AUTHORITY_TEST_PG_CONTAINER'), infra.pg_container)
                self.assertEqual(env.get('XONE_FAILOVER_EVIDENCE_OUTPUT'),
                                 str(Path(tmp) / test / 'evidence') if test == matrix.FAILOVER else None)
            self.assertEqual(factory.call_count, 5)
