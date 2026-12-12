from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import infrastructure


class InfrastructureCleanup(unittest.TestCase):
    def test_postgres_data_volume_is_owned_and_removed_by_docker(self):
        with tempfile.TemporaryDirectory() as base, patch.object(infrastructure, "BASE", Path(base)):
            infra = infrastructure.Infrastructure()
            infra.prepare_image = Mock(return_value="sha256:postgres")
            infra.wait_port = Mock()
            infra.docker = Mock()
            infra.start_postgres_docker()

            launch = infra.docker.call_args_list[0].args[0]
            self.assertIn("--rm", launch)
            self.assertEqual(launch[launch.index("-v") + 1], "/var/lib/postgresql/data")
            self.assertFalse((infra.path / "pgdata").exists())
            infra.close()
            infra.docker.assert_called_with(["rm", "-f", "-v", infra.pg_container])
            self.assertFalse(infra.path.exists())

    def test_close_removes_docker_resources_when_workspace_is_gone(self):
        with tempfile.TemporaryDirectory() as base, patch.object(infrastructure, "BASE", Path(base)):
            infra = infrastructure.Infrastructure()
            infra.pg_container = "round-postgres"
            infra.kafka_container = "round-kafka"
            infra.pulled_images["example:kafka"] = "sha256:new"
            infra.docker = Mock(side_effect=["", "", "sha256:new", "", ""])
            shutil.rmtree(infra.path)

            infra.close()
            infra.close()

            self.assertEqual(infra.docker.call_args_list, [
                call(["rm", "-f", "-v", "round-kafka"]),
                call(["rm", "-f", "-v", "round-postgres"]),
                call(["image", "inspect", "example:kafka", "--format", "{{.Id}}"]),
                call(["ps", "-aq", "--filter", "ancestor=sha256:new"]),
                call(["image", "rm", "example:kafka"]),
            ])

    def test_close_can_retry_failed_image_removal(self):
        with tempfile.TemporaryDirectory() as base, patch.object(infrastructure, "BASE", Path(base)):
            infra = infrastructure.Infrastructure()
            infra.pulled_images["example:kafka"] = "sha256:new"
            remove_error = subprocess.CalledProcessError(1, ["docker", "image", "rm"])
            infra.docker = Mock(side_effect=["sha256:new", "", remove_error, "sha256:new", "", ""])

            with self.assertRaises(subprocess.CalledProcessError):
                infra.close()
            self.assertTrue(infra.path.is_dir())

            infra.close()
            self.assertFalse(infra.path.exists())
