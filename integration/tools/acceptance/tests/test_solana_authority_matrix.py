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
    def test_writer_names_and_isolated_topic_sets(self):
        self.assertEqual(len(matrix.WRITER_TOPICS), 8)
        topics = [t for group in matrix.WRITER_TOPICS.values() for t in group]
        self.assertEqual(len(topics), 11)
        self.assertEqual(len(set(topics)), len(topics))
        with TemporaryDirectory() as tmp, patch.object(matrix, 'Infrastructure') as factory, \
                patch.object(matrix.subprocess, 'run') as run:
            infra = factory.return_value.__enter__.return_value
            infra.broker, infra.dsnfile, infra.pg_container = 'local', 'dsn', None
            run.return_value.returncode = 1
            for test, topics in matrix.WRITER_TOPICS.items():
                row = matrix.scenario(test, dict(writer_binary='writer'), Path(tmp))
                self.assertFalse(row['passed'])
                factory.assert_called_with(topics=topics)
                self.assertEqual(run.call_args.args[0][:4], ['writer', '--exact', test, '--include-ignored'])
                self.assertNotIn('XONE_GO_SOURCE_EVIDENCE', run.call_args.kwargs['env'])
            self.assertEqual(factory.call_count, len(matrix.WRITER_TOPICS))

    def test_final_gate_receipt_requires_unchanged_reopen_and_progress(self):
        row = dict(scope='LOCAL_CONTROLLED_FINAL_GATE_LEASE_LOSS', topic='test.rust-final-gate-fence',
                   before_seq=3, reopened_seq=3, continued_seq=5)
        text = json.dumps(row) + '\n' + result(matrix.FINAL_GATE)
        self.assertEqual(matrix.check_log(matrix.FINAL_GATE, text)['continued_seq'], 5)
        for key, value in (('scope', 'other'), ('topic', 'other'), ('before_seq', True),
                           ('reopened_seq', 4), ('continued_seq', 3)):
            with self.subTest(key=key), self.assertRaises(ValueError):
                invalid = json.dumps(dict(row, **{key: value})) + '\n' + result(matrix.FINAL_GATE)
                matrix.check_log(matrix.FINAL_GATE, invalid)

    def test_missing_wrong_or_duplicate_writer_receipts_fail(self):
        for test in (matrix.LEDGER, matrix.CAPACITY, matrix.EXPIRED, matrix.TAKEOVER, matrix.FINAL_GATE):
            with self.assertRaises(ValueError):
                matrix.check_log(test, result(test))
        row = dict(scope='LOCAL_CONTROLLED_BASELINE_PAYLOAD_CAPACITY', max_bytes=1000,
                   unchanged_seq=1, unchanged_generation=3, next_seq=2, next_generation=4)
        text = json.dumps(row) + '\n' + result(matrix.CAPACITY)
        self.assertEqual(matrix.check_log(matrix.CAPACITY, text)['next_seq'], 2)
        for invalid in (text.replace('1 passed', '0 passed'), text.replace('0 ignored', '1 ignored'),
                        text.replace(matrix.WRITER, ''), json.dumps(row) + '\n' + text,
                        text.replace('BASELINE_PAYLOAD_CAPACITY', 'OTHER'),
                        text.replace('"next_seq": 2', '"next_seq": 3')):
            with self.assertRaises(ValueError):
                matrix.check_log(matrix.CAPACITY, invalid)

    def test_writer_ledger_cannot_hide_missing_online_repair(self):
        row = dict(scope='LOCAL_CONTROLLED_COMMITTED_SOLANA_HISTORY_GAP_LEDGER',
                   topic_id='1' * 32, prepared_only_excluded=True, same_disk_reopen_verified=True,
                   partial_archive_hidden=True, altered_page_rejected=True, cold_owner_recovered_exact_pin=True,
                   next_gap_extends_restored_pin=True, incomplete_seal_kept_inline_gaps=True,
                   unavailable_archive_kept_owner_ready=True, unavailable_archive_pending_survived_reopen=True,
                   pending_archival_inputs_replayed_once=True, online_page_retry_verified=True)
        with self.assertRaisesRegex(ValueError, 'Incomplete history recovery'):
            matrix.check_log(matrix.LEDGER, json.dumps(row) + '\n' + result(matrix.LEDGER))

        def ref(slot, seq, writer):
            return dict(block=dict(number_or_slot=slot), journal_seq=seq, writer_epoch=writer)

        def pin(n):
            return dict(ordinal=n, sha256=str(n) * 64)

        records = [dict(**pin(i), reference=ref(103 + 3*i, i, 1), gap=matrix.gap(101 + 3*i),
                        cursor=dict(topic=matrix.WRITER_TOPICS[matrix.LEDGER][0])) for i in (1, 2, 3)]
        row.update(online_archive_restored_without_revocation=True,
                   latest_page=dict(records=records, pending=False, next_after=None, pin=pin(3)),
                   older_pin=pin(2), extended_pin=pin(5), repaired_archive_tail=pin(6),
                   continued_archive_tail=pin(7), sealed_archive=dict(through=3, sha256=pin(3)['sha256']),
                   sealed_inline_gaps=[matrix.gap(113)], cold_continued_inline_gaps=[matrix.gap(113), matrix.gap(116)],
                   sealed_reference=ref(115, 11, 4), cold_continued_reference=ref(118, 14, 5),
                   pending_recovery_reference=ref(121, 19, 7), online_repair_reference=ref(121, 21, 8),
                   continued_after_online_repair=ref(124, 22, 8))
        self.assertEqual(matrix.check_ledger(row)['archive_ordinals'], [2, 3, 5, 6, 7])
        for invalid in (ref(121, 20, 8), ref(121, 21, 7), ref(121, 21, 9), ref(120, 21, 8)):
            with patch.dict(row, online_repair_reference=invalid), self.assertRaisesRegex(ValueError, 'sequence'):
                matrix.check_ledger(row)

    def test_expiry_requires_successor_and_both_gaps(self):
        row = dict(topic_id='a' * 32, expired_through=12,
                   previous=dict(block=dict(number_or_slot=106), journal_seq=3, writer_epoch=1),
                   resumed=dict(block=dict(number_or_slot=109), journal_seq=4, writer_epoch=2),
                   history_gaps=[matrix.gap(104), matrix.gap(107, 'HEAD_FIRST_HISTORY_DECOUPLED')])

        def check():
            return matrix.check_log(matrix.EXPIRED, json.dumps(row) + '\n' + result(matrix.EXPIRED))

        self.assertEqual(check()['resumed_seq'], 4)
        for obj, changes in ((row, dict(topic_id='0' * 32)), (row, dict(history_gaps=[matrix.gap(104)])),
                             (row['resumed'], dict(journal_seq=5)), (row['resumed'], dict(writer_epoch=1))):
            with patch.dict(obj, changes), self.assertRaises(ValueError):
                check()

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
