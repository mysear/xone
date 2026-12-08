from hashlib import sha256
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_postgres import STATE_FIELDS
from parser_field_postgres_collect import collect, connection_environment, write_observation


class PostgresCollectorTests(unittest.TestCase):
    def setUp(self):
        self.temporary = TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.dsn = self.root / 'dsn'
        self.dsn.write_text('postgresql://observer:test-only@Primary.Example.:6432/postgres?sslmode=verify-full')

    def test_endpoint_and_tls_settings_are_bound_to_the_supplied_dsn(self):
        with patch.dict(os.environ, {'PGHOSTADDR': '192.0.2.100', 'PGSERVICE': 'other'}):
            env, endpoint = connection_environment(self.dsn, 8000)
        self.assertEqual(endpoint, sha256(b'primary.example:6432').hexdigest())
        self.assertEqual((env['PGHOST'], env['PGPORT'], env['PGSSLMODE']), ('primary.example', '6432', 'verify-full'))
        self.assertNotIn('PGHOSTADDR', env)
        self.assertNotIn('PGSERVICE', env)
        for suffix in ('sslmode=require', 'sslmode=verify-full&hostaddr=192.0.2.1', 'sslmode=verify-full&sslmode=verify-full'):
            self.dsn.write_text(f'postgresql://observer@primary.example/postgres?{suffix}')
            with self.assertRaisesRegex(ValueError, 'FIELD_POSTGRES_COLLECT_TLS'):
                connection_environment(self.dsn, 8000)

    def test_native_statement_is_bounded_and_keeps_dsn_out_of_arguments(self):
        def native(command, *, env, input, stdout, **kwargs):
            self.assertEqual(command, ['psql', '-XAtwq', '-v', 'ON_ERROR_STOP=1', '-v', 'chain=evm:1'])
            self.assertEqual(env['PGPASSWORD'], 'test-only')
            self.assertIn(b"WHERE l.chain_key=:'chain'", input)
            self.assertIn(b'pg_control_checkpoint()', input)
            stdout.write(b'{' + b','.join(f'"{key}":null'.encode() for key in STATE_FIELDS) + b'}\n')
            return SimpleNamespace(returncode=0)

        with patch('parser_field_postgres_collect.subprocess.run', side_effect=native):
            report = collect(self.dsn, 'evm:1', 'fault-1', 'a' * 32, 8000)
        output = self.root / 'observation.json'
        write_observation(output, report)
        self.assertNotIn('test-only', output.read_text())
        with self.assertRaises(FileExistsError):
            write_observation(output, report)


if __name__ == '__main__':
    unittest.main()
