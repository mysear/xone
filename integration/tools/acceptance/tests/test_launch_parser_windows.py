from pathlib import Path
import sys
import tempfile
from threading import Barrier
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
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


if __name__ == '__main__':
    unittest.main()
