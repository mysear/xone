import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import candidate_cold_recovery as cold


def fixture(topic, binaries, native):
    before = dict(topic_id=topic, earliest=0, latest=8)
    after = dict(before, earliest=8)
    floor = dict(topic_id=topic, next_offset=7, reference=dict(journal_seq=2, writer_epoch=1))
    refs = [dict(journal_seq=i, writer_epoch=2, block=dict(number_or_slot=i, hash=str(i), parent_hash=str(i-1)))
            for i in (3, 4)]
    if native:
        units = [dict(reference=ref, unit_kind='ONLINE_BASELINE_COMMIT', begin_offset=8 + 4*i)
                 for i, ref in enumerate(refs)]
        receipt = dict(topic_id=topic, units=units)
        return dict(scope='SOLANA_LOCALNET_NATIVE_COLD_RECOVERY', passed=True, production=False,
                    mainnet_verified=False, independent_witness=False,
                    binaries=dict(parser=binaries['chain-parser-rust'], auditor=binaries['source-evidence'],
                                  router=binaries['dex-router'], bank_auditor=binaries['source-evidence-rust'],
                                  validator=binaries['validator'], plugin=binaries['plugin']),
                    retention=dict(before=before, after=after, expired=dict(floor=floor)),
                    first_commit=receipt, kafka=receipt, withdrawal=dict(withdrawn=16),
                    banks=[dict(slot=i, blockhash=str(i)) for i in (3, 4)],
                    quotes=[dict(rows=[dict(snapshot_ref=ref, tokens=list(range(n)), deltas=['0'] * n)
                                       for n in [2] * 12 + [3] * 4]) for ref in refs])
    router = dict(binary=binaries['dex-router'], replica=dict(native_topic_id=topic),
                  before_owner=dict(quotes=[dict(response=dict(http_status=503))] * 4))
    for label, ref in zip(('recovered', 'continued'), refs):
        router[label] = dict(quotes=[dict(response=dict(http_status=200, body=dict(snapshotRef=ref)))] * 4)
    return dict(scope='LOCAL_CONTROLLED_GO_OWNER_PROJECTED_COLD_RECOVERY', verdict='PASS',
                pair_identity=dict(synthetic_reserves=True), parser_binary=binaries['chain-parser-go'],
                auditor_binary=binaries['source-evidence'], router=router, before_retention=before,
                after_retention=after, expired_projection=floor,
                recovered=dict(topic_id=topic, reference=refs[0], kind='ONLINE_BASELINE_COMMIT', next_offset=11),
                continued=dict(topic_id=topic, reference=refs[1], kind='BLOCK_COMMIT', next_offset=15))


class CandidateRecoveryTests(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / 'bin').mkdir()
        (root / 'bin/kafka-storage.sh').touch()
        self.args = SimpleNamespace(bin_dir=root, template=root, validator=root / 'validator',
                                    plugin=root / 'plugin', output=root / 'run')
        self.binaries = {}
        for name in (*cold.PROGRAMS, 'validator', 'plugin'):
            (root / name).write_text(name)
            self.binaries[name] = cold.file_identity(root / name)
        self.enterContext(patch.object(cold, 'KAFKA', root))
        self.enterContext(patch.object(subprocess, 'check_output', return_value='4.2.0'))
        self.launch = self.enterContext(patch.object(subprocess, 'run', side_effect=self.simulate))
        self.summary = self.args.output / 'summary.json'

    def simulate(self, command, *, env, check, cwd):
        self.assertTrue(check)
        native = '--output' in command
        dest = Path(command[-1] if native else env['XONE_KAFKA_COLD_ARTIFACTS'])
        dest.mkdir()
        topic = {'go42': 'a', 'go39': 'b', 'native42': 'c'}[dest.name] * 32
        cold.atomic_json(dest / ('report.json' if native else 'summary.json'), fixture(topic, self.binaries, native))

    def test_one_frozen_candidate_and_distinct_brokers(self):
        cold.run(self.args)
        report = json.loads(self.summary.read_bytes())
        self.assertFalse(report['production'])
        self.assertEqual(report['binaries'], self.binaries)
        self.assertEqual(sum(row['quotes'] for row in report['cases'].values()), 48)
        envs = [call.kwargs['env'] for call in self.launch.call_args_list]
        local_home = str(self.args.bin_dir.resolve())
        self.assertEqual([env['XONE_AUTHORITY_KAFKA_HOME'] for env in envs],
                         [local_home, cold.os.devnull, local_home])
        self.assertEqual(envs[1]['XONE_AUTHORITY_KAFKA_IMAGE'], 'apache/kafka:3.9.1')
        with self.assertRaises(FileExistsError):
            cold.run(self.args)

    def test_changed_binary_never_publishes_success(self):
        def replace(*args, **kwargs):
            self.simulate(*args, **kwargs)
            self.args.plugin.write_text('changed')
        self.launch.side_effect = replace
        with self.assertRaisesRegex(ValueError, 'candidate changed'):
            cold.run(self.args)
        self.assertFalse(self.summary.exists())

    def test_skipped_scenario_never_publishes_success(self):
        self.launch.side_effect = None
        with self.assertRaises(FileNotFoundError):
            cold.run(self.args)
        self.assertFalse(self.summary.exists())

    def test_reject_failed_run_even_with_success_report(self):
        def fail(*args, **kwargs):
            self.simulate(*args, **kwargs)
            raise subprocess.CalledProcessError(1, args[0])
        self.launch.side_effect = fail
        with self.assertRaises(subprocess.CalledProcessError):
            cold.run(self.args)
        self.assertFalse(self.summary.exists())

    def test_reject_wrong_topic_candidate_cursor_or_quote(self):
        for native, path, value in (
            (False, ('router', 'binary'), {}),
            (False, ('after_retention', 'topic_id'), 'b' * 32),
            (False, ('continued', 'next_offset'), 10),
            (False, ('router', 'continued', 'quotes', 1, 'response', 'body', 'snapshotRef'), {}),
            (True, ('passed',), False),
            (True, ('binaries', 'auditor'), {}),
            (True, ('first_commit', 'units', 0, 'begin_offset'), 12),
            (True, ('quotes', 1, 'rows', -1, 'deltas'), ['0', '0', '1']),
            (True, ('banks', 0, 'slot'), 5),
        ):
            with self.subTest(path=path), self.assertRaises(ValueError):
                obj = report = fixture('a' * 32, self.binaries, native)
                for key in path[:-1]:
                    obj = obj[key]
                obj[path[-1]] = value
                (cold.native_result if native else cold.go_result)(report, self.binaries)
