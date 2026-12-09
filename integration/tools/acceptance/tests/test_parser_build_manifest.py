import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import parser_build_manifest as builder


COMMIT = 'a' * 40
SOURCE = {'commit': COMMIT, 'tree': 'b' * 40, 'object_format': 'sha1'}
TOOLCHAINS = {
    'go': {'version': 'go version go1.26.0 darwin/amd64', 'sha256': '1' * 64},
    'cargo': {'version': 'cargo 1.90.0 (hash date)', 'sha256': '2' * 64},
    'rustc': {'version': 'rustc 1.90.0 (hash date)', 'sha256': '3' * 64},
}
PLATFORM = {'system': 'linux', 'machine': 'x86_64', 'macos_sdk': None}


def artifact_rows(commit):
    return {role: dict(path=f'bin/{role}', sha256=hashlib.sha256(role.encode()).hexdigest(),
                       size_bytes=len(role), build_target=target,
                       source_verification='GO_VCS_REVISION' if role in builder.GO_TARGETS else 'CONTROLLED_RUST_BUILD',
                       **({'vcs_revision': commit} if role in builder.GO_TARGETS else {}))
            for role, target in builder.TARGETS.items()}


def manifest():
    return dict(version=1, scope=builder.SCOPE, source=SOURCE.copy(), artifacts=artifact_rows(COMMIT),
                build=dict(rust_profile='dev', jobs=2, platform=PLATFORM, toolchains=TOOLCHAINS,
                           lockfiles={name: '4' * 64 for name in builder.LOCKFILES},
                           builder_sha256='5' * 64, source_verification=builder.SOURCE_CHECK))


class ManifestTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)

    def write_manifest(self, raw):
        path = self.directory / 'manifest.json'
        path.write_bytes(raw)
        return path, hashlib.sha256(raw).hexdigest()

    def test_read_metadata_and_verify_only_the_selected_executable(self):
        expected = manifest()
        path, digest = self.write_manifest(json.dumps(expected).encode())
        actual = builder.read_build_manifest(path, digest)
        self.assertEqual(actual, expected)
        executable = self.directory / 'another-name'
        executable.write_bytes(b'rust-parser')
        executable.chmod(0o700)
        self.assertEqual(builder.verify_build_artifact(actual, 'rust-parser', executable),
                         expected['artifacts']['rust-parser']['sha256'])
        with self.assertRaisesRegex(ValueError, 'artifact mismatch'):
            builder.verify_build_artifact(actual, 'go-parser', executable)
        executable.write_bytes(b'fake-parser')
        with self.assertRaisesRegex(ValueError, 'artifact mismatch'):
            builder.verify_build_artifact(actual, 'rust-parser', executable)
        with self.assertRaisesRegex(ValueError, 'SHA-256 did not match'):
            builder.read_build_manifest(path, '9' * 64)

    def test_reject_wrong_role_provenance_and_duplicate_keys(self):
        data = manifest()
        data['artifacts']['go-source-evidence']['vcs_revision'] = 'e' * 40
        path, digest = self.write_manifest(json.dumps(data).encode())
        with self.assertRaisesRegex(ValueError, 'invalid source verification'):
            builder.read_build_manifest(path, digest)
        path, digest = self.write_manifest(b'{"version":1,"version":1}')
        with self.assertRaisesRegex(ValueError, 'duplicate build manifest key'):
            builder.read_build_manifest(path, digest)

    def test_verify_go_main_package_revision_and_dirty_flag(self):
        build_info = ('binary: go1.26.0\n\tpath\txone/chain-parser-go/cmd/chain-parser\n'
                      f'\tbuild\tvcs=git\n\tbuild\tvcs.revision={COMMIT}\n\tbuild\tvcs.modified=false\n')
        self.assertEqual(builder.checked_go_revision(build_info, 'go-parser', COMMIT), COMMIT)
        with self.assertRaisesRegex(ValueError, 'wrong Go main package'):
            builder.checked_go_revision(build_info, 'go-source-evidence', COMMIT)
        with self.assertRaisesRegex(ValueError, 'unexpected Go vcs.modified'):
            builder.checked_go_revision(build_info.replace('modified=false', 'modified=true'), 'go-parser', COMMIT)
        with self.assertRaisesRegex(ValueError, 'unexpected Go vcs.revision'):
            builder.checked_go_revision(build_info, 'go-parser', 'b' * 40)

    def test_requires_a_suitable_local_go_release(self):
        root, _ = self.make_checkout()
        with self.assertRaisesRegex(ValueError, r'found Go 1\.25\.7; select a locally installed Go 1\.26\.0'):
            builder.check_go_version('go version go1.25.7 darwin/amd64', root)
        builder.check_go_version('go version go1.26.1 darwin/amd64', root)

    def test_container_toolchain_location_is_preserved_without_compiler_overrides(self):
        with patch.dict(os.environ, {'RUSTUP_HOME': '/usr/local/rustup', 'RUSTFLAGS': '--cfg local_override',
                                     'RUSTC': '/tmp/unpinned-rustc'}, clear=True):
            environment = builder.build_environment()
        self.assertEqual(environment['RUSTUP_HOME'], '/usr/local/rustup')
        self.assertNotIn('RUSTFLAGS', environment)
        self.assertNotIn('RUSTC', environment)

    def test_linux_rejects_missing_native_headers_before_build(self):
        with patch.object(builder.sys, 'platform', 'linux'), \
                patch.object(builder.subprocess, 'run', return_value=subprocess.CompletedProcess([], 1)) as command:
            with self.assertRaisesRegex(ValueError, 'requires C compiler, OpenSSL and libcurl headers'):
                builder.native_build_environment(self.directory, {})
        self.assertIn(b'#include <curl/curl.h>', command.call_args.kwargs['input'])

    def test_mac_build_uses_xcrun_sdk_for_cpp_and_bindgen(self):
        sdk = self.directory / 'macOS SDK'
        includes = sdk / 'usr/include/c++/v1'
        includes.mkdir(parents=True)
        (includes / 'iostream').touch()
        with patch.object(builder.sys, 'platform', 'darwin'), patch.object(builder, 'output_of',
                                                                         side_effect=[str(sdk), '26.5']) as command:
            host, flags = builder.native_build_environment(self.directory, {})
        self.assertEqual([call.args[0] for call in command.call_args_list], [
            ['/usr/bin/xcrun', '--sdk', 'macosx', '--show-sdk-path'],
            ['/usr/bin/xcrun', '--sdk', 'macosx', '--show-sdk-version'],
        ])
        self.assertEqual(host['macos_sdk'], {'path': str(sdk.resolve()), 'version': '26.5'})
        self.assertEqual(flags['SDKROOT'], str(sdk.resolve()))
        self.assertEqual(shlex.split(flags['CXXFLAGS']), ['-isysroot', str(sdk.resolve()), '-isystem', str(includes.resolve())])
        self.assertEqual(shlex.split(flags['BINDGEN_EXTRA_CLANG_ARGS']), ['-isysroot', str(sdk.resolve())])

    def make_checkout(self):
        root = self.directory / 'repo'
        root.mkdir()

        def git(*args):
            return subprocess.check_output(['git', *args], cwd=root, text=True).strip()

        git('init', '--quiet')
        for name in [*builder.LOCKFILES, builder.BUILDER]:
            fixture = root / name
            fixture.parent.mkdir(parents=True, exist_ok=True)
            if name == builder.BUILDER:
                shutil.copyfile(builder.__file__, fixture)
            elif name.endswith('/go.mod'):
                fixture.write_text('module example.invalid/parser\n\ngo 1.26.0\n')
            else:
                fixture.write_text(name + '\n')
        (root / '.gitignore').write_text('ignored-local-input\n')
        git('add', '.')
        git('-c', 'user.name=Candidate Test', '-c', 'user.email=candidate@example.invalid', 'commit', '--quiet', '-m', 'sample')
        return root, git('rev-parse', 'HEAD')

    def test_bound_checkouts_reject_dirty_and_wrong_head(self):
        root, commit = self.make_checkout()
        (root / 'dirty').touch()
        with self.assertRaisesRegex(ValueError, 'candidate checkout is dirty'):
            builder.build_candidate(root, commit, self.directory / 'candidate', 'dev')
        (root / 'dirty').unlink()
        with self.assertRaisesRegex(ValueError, 'not at the expected commit'):
            builder.build_candidate(root, 'e' * len(commit), self.directory / 'candidate', 'dev')

    def test_publish_only_after_controlled_build_and_final_source_check(self):
        root, commit = self.make_checkout()
        (root / 'ignored-local-input').touch()
        candidate = root / 'candidate'

        def build(checkout, _workspace, staged, _tools, _env, _native_env, _profile, revision, jobs):
            self.assertNotEqual(checkout, root)
            self.assertFalse((checkout / 'ignored-local-input').exists())
            self.assertEqual(revision, commit)
            self.assertEqual(jobs, 3)
            target = staged / 'bin'
            target.mkdir()
            for role in builder.TARGETS:
                executable = target / role
                executable.write_bytes(role.encode())
                executable.chmod(0o700)
            return artifact_rows(revision)

        def changed_source(*args):
            artifacts = build(*args)
            (args[0] / builder.LOCKFILES[0]).write_text('different source')
            return artifacts

        with patch.object(builder, 'resolve_tools'), patch.object(builder, 'toolchain_identities', return_value=TOOLCHAINS), \
                patch.object(builder, 'native_build_environment', return_value=(PLATFORM, {})):
            with patch.object(builder, 'build_artifacts', side_effect=changed_source):
                with self.assertRaisesRegex(ValueError, 'candidate checkout is dirty'):
                    builder.build_candidate(root, commit, candidate, 'dev', 3)
                self.assertFalse(candidate.exists())
            with patch.object(builder, 'build_artifacts', side_effect=build):
                digest = builder.build_candidate(root, commit, candidate, 'dev', 3)
        result = builder.read_build_manifest(candidate / 'manifest.json', digest)
        self.assertEqual(result['source']['commit'], commit)
        self.assertEqual(result['build']['jobs'], 3)
        for role in builder.TARGETS:
            builder.verify_build_artifact(result, role, candidate / 'bin' / role)


if __name__ == '__main__':
    unittest.main()
