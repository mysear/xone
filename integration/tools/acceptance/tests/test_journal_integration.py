import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import journal_integration as journal


class JournalIntegrationTests(unittest.TestCase):
    def test_service_writer_must_run_and_pass_even_when_go_exits_successfully(self):
        infra = SimpleNamespace(dsnfile='test-dsn-file', broker='localhost:9092')
        writer = 'TestWriterRechecksScopeBeforeKafkaCommit'
        for outcome in ('pass', 'skip', 'missing', 'wrong_package'):
            with self.subTest(outcome=outcome), tempfile.TemporaryDirectory() as tmp:
                events = []
                for name in journal.SERVICE_TESTS:
                    event = dict(Package='xone/chain-parser-go/internal/service', Test=name, Action='pass')
                    if name == writer:
                        if outcome == 'missing':
                            continue
                        if outcome == 'wrong_package':
                            event['Package'] = 'xone/chain-parser-go/internal/control'
                        else:
                            event['Action'] = outcome
                    events.append(json.dumps(event))
                proc = SimpleNamespace(returncode=0, stdout='\n'.join(events), stderr='')
                with patch.object(journal.subprocess, 'run', return_value=proc) as run, patch('builtins.print'):
                    report = journal.run_suites(infra, Path(tmp))
                self.assertEqual(report['passed'], outcome == 'pass')
                self.assertEqual([row['package'] for row in report['commands']],
                                 ['control', 'journal', 'reducer', 'service'])
                self.assertEqual(run.call_args.args[0][-4:], [
                    '--control-test-dsn-file', infra.dsnfile, '--kafka-test-broker', infra.broker])
                self.assertEqual(report['commands'][-1]['tests'][writer],
                                 'missing' if outcome == 'wrong_package' else outcome)
