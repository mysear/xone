import copy
from contextlib import ExitStack
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / 'verify_bank_rwx.py'


@unittest.skipUnless(sys.platform == 'linux', 'requires Linux mount and flock observations')
class BankRwxProbe(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        boot = Path('/proc/sys/kernel/random/boot_id').read_text().strip()
        self.plan = dict(version=1, scope='component', volumes={})
        for name in ('primary', 'backup'):
            manifests = self.root / name / 'manifests'
            probes = self.root / name / 'probes'
            for directory in (manifests, probes):
                directory.mkdir(parents=True)
                directory.chmod(0o2770)
            (manifests / 'old.bank').write_bytes(b'production sentinel')
            actor = dict(node='local', zone='local', boot_id=boot, uid=os.geteuid(),
                         command=[sys.executable, str(SCRIPT), 'peer'],
                         manifest_dir=str(manifests), probe_dir=str(probes))
            roles = ('parser-a', 'parser-b', 'exporter')
            self.plan['volumes'][name] = dict(volume_id=name, gid=os.getegid(),
                                              actors={role: copy.deepcopy(actor) for role in roles})

    def run_probe(self, expected_sha=None):
        raw = json.dumps(self.plan).encode()
        plan_path = self.root / 'plan.json'
        plan_path.write_bytes(raw)
        output = self.root / 'report.json'
        result = subprocess.run([sys.executable, str(SCRIPT), 'collect', '--plan', str(plan_path), '--plan-sha256',
                                 expected_sha or hashlib.sha256(raw).hexdigest(), '--output', str(output)],
                                capture_output=True, text=True, timeout=25)
        return result, json.loads(output.read_bytes()) if output.exists() else None

    def test_component_reciprocity_and_cleanup(self):
        result, report = self.run_probe()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(report['verdict'], 'PASS')
        self.assertFalse(report['independently_attested_topology'])
        for name, volume in report['volumes'].items():
            self.assertEqual(len(volume['pairs']), 12)
            self.assertTrue(all(not pair['cross_node'] for pair in volume['pairs']))
            self.assertTrue(volume['removed'])
            events = [(event['actor'], event['operation']) for event in volume['events']]
            roles = ('parser-a', 'parser-b', 'exporter')
            cleanup = events.index(('parser-a', 'cleanup'))
            self.assertEqual(events[cleanup - 3:cleanup], [(role, 'detach') for role in roles])
            # Preparing the backup revalidates the primary roots after cleanup.
            self.assertEqual(events[cleanup + 1:],
                             [(role, 'attest') for role in roles] if name == 'primary' else [])
            self.assertEqual(list((self.root / name / 'probes').iterdir()), [])
            self.assertEqual((self.root / name / 'manifests' / 'old.bank').read_bytes(), b'production sentinel')

    def test_site_requires_distinct_parser_nodes_and_zones(self):
        self.plan['scope'] = 'site'
        result, report = self.run_probe()
        self.assertEqual(result.returncode, 1)
        self.assertIn('distinct nodes and zones', result.stderr)
        self.assertIsNone(report)

    def test_reject_mismatched_plan_digest_without_writes(self):
        result, report = self.run_probe('0' * 64)
        self.assertEqual(result.returncode, 1)
        self.assertIn('plan digest', result.stderr)
        self.assertIsNone(report)
        self.assertEqual(list((self.root / 'primary' / 'probes').iterdir()), [])

    def test_wrong_live_identity_fails_before_attachment(self):
        actor = self.plan['volumes']['primary']['actors']['exporter']
        actor['uid'] = (os.geteuid() + 1) % 65536
        result, report = self.run_probe()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(report['verdict'], 'FAIL')
        self.assertIn('approved kernel and identity', report['error'])
        self.assertEqual(list((self.root / 'primary' / 'probes').iterdir()), [])

    def test_cross_volume_probe_to_manifest_alias_fails_before_any_attach(self):
        backup = self.plan['volumes']['backup']['actors']['exporter']
        backup['manifest_dir'] = str(self.root / 'primary' / 'probes')
        backup['probe_dir'] = str(self.root / 'primary' / 'manifests')
        result, report = self.run_probe()
        self.assertEqual(result.returncode, 1)
        self.assertIn('volumes alias on one kernel', report['error'])
        for name, volume in report['volumes'].items():
            self.assertEqual(len(volume['actor_observations']), 3)
            self.assertTrue(all(event['operation'] != 'attach' for event in volume['events']))
            self.assertEqual(list((self.root / name / 'probes').iterdir()), [])
            self.assertEqual(set(path.name for path in (self.root / name / 'manifests').iterdir()), {'old.bank'})

    def creator(self, stack):
        spec = importlib.util.spec_from_file_location('verify_bank_rwx', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        root = self.root / 'primary'
        peer = module.Peer(stack)
        name = '.xone-rwx-probe-' + '0' * 32
        peer.configure(str(root / 'manifests'), str(root / 'probes'), name, os.getegid())
        return peer, root / 'probes' / name

    def test_detach_closes_only_the_file_and_rejects_replacement(self):
        with ExitStack() as stack:
            peer, directory = self.creator(stack)
            original = peer.attach(create=True)
            fd = peer.file
            self.assertEqual(peer.detach(), original)
            with self.assertRaises(OSError):
                os.fstat(fd)
            self.assertEqual(os.fstat(peer.directory).st_ino, directory.stat().st_ino)
            lock = directory / 'lock'
            lock.rename(directory / 'retained')
            lock.write_bytes(b'other file')
            lock.chmod(0o660)
            with self.assertRaisesRegex(ValueError, 'cleanup probe file replaced'):
                peer.cleanup()
            self.assertEqual(lock.read_bytes(), b'other file')

    def test_cleanup_refuses_changed_directory_after_detach(self):
        with ExitStack() as stack:
            peer, directory = self.creator(stack)
            peer.attach(create=True)
            peer.detach()
            retained = directory.rename(directory.with_name('retained'))
            directory.mkdir()
            with self.assertRaisesRegex(ValueError, 'probe inode replaced'):
                peer.cleanup()
            self.assertTrue(directory.exists())
            self.assertTrue((retained / 'lock').is_file())

    def test_interrupted_holder_closes_before_unlink_and_rejects_extra_links(self):
        with ExitStack() as stack:
            peer, directory = self.creator(stack)
            peer.attach(create=True)
            peer.hold('exclusive', 'a' * 64)
            with self.assertRaisesRegex(ValueError, 'held probe'):
                peer.detach()
            os.link(directory / 'lock', self.root / 'alias')
            with self.assertRaisesRegex(ValueError, 'link count'):
                peer.cleanup()
            self.assertIsNone(peer.file)
            self.assertTrue((directory / 'lock').samefile(self.root / 'alias'))

    def test_interrupted_holder_cleanup_releases_file_before_unlink(self):
        with ExitStack() as stack:
            peer, directory = self.creator(stack)
            peer.attach(create=True)
            peer.hold('exclusive', 'a' * 64)
            fd = peer.file
            unlink = os.unlink

            def checked_unlink(*args, **kwargs):
                with self.assertRaises(OSError):
                    os.fstat(fd)
                return unlink(*args, **kwargs)

            with patch.object(os, 'unlink', side_effect=checked_unlink):
                self.assertEqual(peer.cleanup(), {'removed': True})
            self.assertFalse(directory.exists())

    def test_created_probe_cleanup_after_setgid_cleared_by_filesystem(self):
        chmod = os.fchmod
        with ExitStack() as stack:
            peer, directory = self.creator(stack)
            with patch.object(os, 'fchmod', side_effect=lambda fd, mode: chmod(fd, mode & ~0o2000)):
                with self.assertRaisesRegex(ValueError, 'invalid probe directory permissions'):
                    peer.attach(create=True)
            self.assertTrue(directory.is_dir())
            self.assertEqual(peer.cleanup(), {'removed': True})
            self.assertEqual(list(directory.parent.iterdir()), [])
