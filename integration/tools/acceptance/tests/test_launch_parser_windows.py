import json
from pathlib import Path
import sys
import tempfile
from threading import Barrier
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import launch_parser_windows as launcher
from launch_parser_windows import run_evm_tasks, run_tasks


class OfflineReplayScheduling(unittest.TestCase):
    def test_evm_windows_overlap_with_isolated_paths_and_ordered_results(self):
        both_running = Barrier(2)

        def replay(name, directory, timeout, *, stop_event):
            (directory / 'fixture').write_text(name)
            both_running.wait(timeout)
            if name == 'invalid':
                raise ValueError('witness rejected')
            return dict(status='PASSED')

        def solana(directory, timeout):
            return dict(status='PASSED')

        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary)
            names = ['valid', 'invalid']
            outcomes = run_evm_tasks([(name, replay, (name,)) for name in names], output, 5, 2)
            outcomes.extend(run_tasks([('solana', solana, ())], output, 5, first=len(names) + 1))
            self.assertEqual(outcomes, [
                dict(run='01-valid', status='PASSED'),
                dict(run='02-invalid', status='INVALID_ARTIFACT', error='witness rejected'),
                dict(run='03-solana', status='PASSED'),
            ])
            self.assertEqual((output / '01-valid/fixture').read_text(), 'valid')
            self.assertEqual((output / '02-invalid/fixture').read_text(), 'invalid')


class LiveFaultBinaryBinding(unittest.TestCase):
    def test_fault_report_rejects_process_binary_modified_after_scenario(self):
        paths = [
            'chain-parser-go/bin/chain-parser-go',
            'chain-parser-rust/target/debug/fixture-parser-rust',
            'dex-router/target/debug/dex-router',
        ]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for name in paths:
                path = root / name
                path.parent.mkdir(parents=True)
                path.write_bytes(name.encode())
            binaries = {name: launcher.file_sha256(root / name) for name in paths}

            def run(command, _log_path, _timeout):
                report_path = Path(command[command.index('--output') + 1])
                report_path.write_text(json.dumps(dict(
                    tool_sha256=launcher.file_sha256(launcher.TOOLS / 'reorg_smoke.py'),
                    measured_at_unix_ms=time.time_ns() // 1_000_000,
                    process_binaries_sha256=binaries,
                )))
                (root / paths[-1]).write_bytes(b'replaced')
                return dict(status='PASSED')

            with patch.object(launcher, 'ROOT', root), patch.object(launcher, 'run_fault_command', run):
                with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_FAULT_PROCESS_BINARIES'):
                    launcher.run_local_faults(root, 5)


if __name__ == '__main__':
    unittest.main()
