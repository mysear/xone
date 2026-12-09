#!/usr/bin/env python3
"""Build a local Parser acceptance candidate from a clean, pinned checkout."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[3]
BUILDER = 'integration/tools/acceptance/parser_build_manifest.py'
SCOPE = 'LOCAL_CONTROLLED_PARSER_BUILD'
SOURCE_CHECK = 'CLEAN_ISOLATED_CHECKOUT_BEFORE_AND_AFTER'
RUST_TOOLCHAIN = '1.90.0'
DEFAULT_JOBS = 2
MAX_MANIFEST_BYTES = 64 << 10
GO_TARGETS = {
    'go-parser': './cmd/chain-parser',
    'go-parser-acceptance': './test/cmd/chain-parser-acceptance',
    'go-source-evidence': './cmd/source-evidence',
}
RUST_TARGETS = {
    'rust-parser': 'chain-parser-rust',
    'dex-router': 'dex-router',
    'rust-source-evidence': 'source-evidence-rust',
    'rust-fixture-parser': 'fixture-parser-rust',
}
TARGETS = {**GO_TARGETS, **RUST_TARGETS}
LOCKFILES = (
    'chain-parser-go/go.mod', 'chain-parser-go/go.sum',
    'common/protoc/golang/go.mod', 'common/protoc/golang/go.sum',
    'chain-parser-rust/Cargo.lock', 'chain-parser-rust/rust-toolchain.toml',
    'dex-router/Cargo.lock', 'dex-router/rust-toolchain.toml',
)


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def is_hex(value, size=64):
    return isinstance(value, str) and len(value) == size and re.fullmatch('[0-9a-f]+', value) is not None


def stream_identity(stream):
    digest = hashlib.sha256()
    size = 0
    for chunk in iter(lambda: stream.read(1 << 20), b''):
        digest.update(chunk)
        size += len(chunk)
    return {'size_bytes': size, 'sha256': digest.hexdigest()}


def file_identity(path):
    with Path(path).open('rb') as stream:
        return stream_identity(stream)


def unique_object(pairs):
    values = {}
    for key, value in pairs:
        require(key not in values, 'duplicate build manifest key')
        values[key] = value
    return values


def validate_build_manifest(manifest):
    require(isinstance(manifest, dict) and set(manifest) == {'version', 'scope', 'source', 'build', 'artifacts'}
            and type(manifest['version']) is int and manifest['version'] == 1 and manifest['scope'] == SCOPE,
            'invalid local build manifest')
    source = manifest['source']
    require(isinstance(source, dict) and set(source) == {'commit', 'tree', 'object_format'}
            and source['object_format'] in ('sha1', 'sha256'), 'invalid source identity')
    object_length = 40 if source['object_format'] == 'sha1' else 64
    require(all(is_hex(source[field], object_length) for field in ('commit', 'tree')), 'invalid source object ID')
    build = manifest['build']
    require(isinstance(build, dict)
            and set(build) == {'rust_profile', 'jobs', 'platform', 'toolchains', 'lockfiles', 'builder_sha256', 'source_verification'}
            and build['rust_profile'] in ('dev', 'release') and build['source_verification'] == SOURCE_CHECK
            and type(build['jobs']) is int and build['jobs'] > 0 and is_hex(build['builder_sha256']), 'invalid build metadata')
    host = build['platform']
    require(isinstance(host, dict) and set(host) == {'system', 'machine', 'macos_sdk'}
            and all(isinstance(host[field], str) and host[field] for field in ('system', 'machine')), 'invalid build platform')
    sdk = host['macos_sdk']
    require((host['system'] != 'darwin' and sdk is None) or
            (host['system'] == 'darwin' and isinstance(sdk, dict) and set(sdk) == {'path', 'version'}
             and isinstance(sdk['path'], str) and Path(sdk['path']).is_absolute()
             and isinstance(sdk['version'], str) and re.fullmatch(r'\d+(?:\.\d+){1,2}', sdk['version'])),
            'invalid build SDK')
    locks = build['lockfiles']
    require(isinstance(locks, dict) and set(locks) == set(LOCKFILES) and all(map(is_hex, locks.values())),
            'invalid dependency locks')
    toolchains = build['toolchains']
    require(isinstance(toolchains, dict) and set(toolchains) == {'go', 'cargo', 'rustc'}, 'invalid toolchains')
    for name, tool in toolchains.items():
        require(isinstance(tool, dict) and set(tool) == {'version', 'sha256'} and is_hex(tool['sha256'])
                and isinstance(tool['version'], str) and 0 < len(tool['version']) <= 2048, 'invalid toolchain identity')
        prefix = 'go version go' if name == 'go' else f'{name} {RUST_TOOLCHAIN} '
        require(tool['version'].startswith(prefix), 'unexpected toolchain version')
    artifacts = manifest['artifacts']
    require(isinstance(artifacts, dict) and set(artifacts) == set(TARGETS), 'invalid build roles')
    for role, artifact in artifacts.items():
        is_go = role in GO_TARGETS
        keys = {'path', 'sha256', 'size_bytes', 'build_target', 'source_verification'}
        if is_go:
            keys.add('vcs_revision')
        require(isinstance(artifact, dict) and set(artifact) == keys and artifact['path'] == f'bin/{role}'
                and artifact['build_target'] == TARGETS[role]
                and is_hex(artifact['sha256']) and type(artifact['size_bytes']) is int and artifact['size_bytes'] > 0,
                f'invalid artifact for {role}')
        require(artifact['source_verification'] == ('GO_VCS_REVISION' if is_go else 'CONTROLLED_RUST_BUILD')
                and (not is_go or artifact['vcs_revision'] == source['commit']), f'invalid source verification for {role}')
    require(len({artifact['sha256'] for artifact in artifacts.values()}) == len(TARGETS), 'duplicate build artifacts')
    return manifest


def read_build_manifest(path: Path, expected_sha256: str) -> dict:
    """Pin metadata independently of whether the archived binaries are available."""
    require(is_hex(expected_sha256), 'expected build manifest SHA-256 is required')
    with Path(path).open('rb') as stream:
        raw = stream.read(MAX_MANIFEST_BYTES + 1)
    require(len(raw) <= MAX_MANIFEST_BYTES and hashlib.sha256(raw).hexdigest() == expected_sha256,
            'build manifest SHA-256 did not match')
    return validate_build_manifest(json.loads(raw, object_pairs_hook=unique_object))


def verify_build_artifact(manifest: dict, role: str, path: Path) -> str:
    """Verify the actual executable selected by the caller for one role."""
    require(role in TARGETS, 'unknown build artifact role')
    artifact = manifest['artifacts'][role]
    require(Path(path).is_file() and os.access(path, os.X_OK), f'missing executable for {role}')
    identity = file_identity(path)
    require(all(artifact[field] == value for field, value in identity.items()), f'build artifact mismatch for {role}')
    return identity['sha256']


def output_of(args, cwd, env):
    return subprocess.run(args, cwd=cwd, env=env, check=True, stdout=subprocess.PIPE,
                          text=True, timeout=60).stdout.strip()


def clean_source(checkout, commit, env, *, isolated=False):
    def git(*args):
        return output_of(['git', *args], checkout, env)

    object_format = git('rev-parse', '--show-object-format')
    require(object_format in ('sha1', 'sha256') and is_hex(commit, 40 if object_format == 'sha1' else 64),
            'expected the full commit object ID')
    require(git('rev-parse', '--verify', 'HEAD') == commit, 'checkout is not at the expected commit')
    status = ['status', '--porcelain=v1', '--untracked-files=all', '--ignore-submodules=none']
    if isolated:
        status.append('--ignored=matching')
    require(not git(*status), 'candidate checkout is dirty')
    return {'commit': commit, 'tree': git('rev-parse', '--verify', 'HEAD^{tree}'), 'object_format': object_format}


def checked_go_revision(build_info, role, commit):
    rows = [line.split('\t') for line in build_info.splitlines() if line.startswith('\t')]
    package = 'xone/chain-parser-go/' + GO_TARGETS[role].removeprefix('./')
    require([row[2] for row in rows if len(row) == 3 and row[1] == 'path'] == [package],
            f'wrong Go main package for {role}')
    builds = [row[2].partition('=') for row in rows if len(row) == 3 and row[1] == 'build']
    expected = {'vcs': 'git', 'vcs.revision': commit, 'vcs.modified': 'false'}
    for key, value in expected.items():
        require([found for name, separator, found in builds if name == key and separator] == [value],
                f'unexpected Go {key} for {role}')
    return commit


def build_environment():
    # Clear inherited compiler overrides and Git exit/status behavior.
    env = {name: os.environ[name]
           for name in ('PATH', 'HOME', 'TMPDIR', 'SYSTEMROOT', 'RUSTUP_HOME') if name in os.environ}
    env.update(GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull, GIT_OPTIONAL_LOCKS='0',
               GOENV='off', GOTOOLCHAIN='local', GOWORK='off', GOPROXY='off', CGO_ENABLED='0')
    return env


def resolve_tools(checkout, env):
    go = shutil.which('go', path=env.get('PATH'))
    rustup = shutil.which('rustup', path=env.get('PATH'))
    require(go is not None and rustup is not None, 'Go and rustup must be installed')
    tools = {'go': str(Path(go).resolve(strict=True))}
    for name in ('cargo', 'rustc'):
        selected = output_of([rustup, 'which', '--toolchain', RUST_TOOLCHAIN, name], checkout, env)
        tools[name] = str(Path(selected).resolve(strict=True))
    return tools


def toolchain_identities(tools, checkout, env):
    return {name: {'version': output_of([tool, 'version' if name == 'go' else '--version'], checkout, env),
                   'sha256': file_identity(tool)['sha256']} for name, tool in tools.items()}


def check_go_version(version, checkout):
    def release_tuple(value):
        parts = value.split('.')
        return tuple(int(part) for part in (parts + ['0'] * (3 - len(parts))))

    installed = re.match(r'go version go(\d+\.\d+(?:\.\d+)?) ', version)
    require(installed is not None, 'select a locally installed Go release in PATH')
    required = []
    for path in ('chain-parser-go/go.mod', 'common/protoc/golang/go.mod'):
        directives = re.findall(r'^go[ \t]+(\d+\.\d+(?:\.\d+)?)[ \t]*(?://[^\n]*)?$',
                               (checkout / path).read_text(encoding='utf-8'), re.MULTILINE)
        require(len(directives) == 1, f'expected one Go version in {path}')
        required.append(release_tuple(directives[0]))
    minimum = max(required)
    require(release_tuple(installed[1]) >= minimum,
            f"found Go {installed[1]}; select a locally installed Go {'.'.join(map(str, minimum))} or newer in PATH")


def native_build_environment(checkout, env):
    host = {'system': sys.platform, 'machine': platform.machine(), 'macos_sdk': None}
    flags = {}
    if sys.platform == 'linux':
        # The locked librdkafka CMake build includes curl headers even with WITH_CURL disabled.
        compiler = subprocess.run(
            ['cc', '-fsyntax-only', '-x', 'c', '-'], cwd=checkout, env=env, timeout=30,
            input=b'#include <openssl/ssl.h>\n#include <curl/curl.h>\n',
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False,
        )
        require(compiler.returncode == 0, 'Linux candidate requires C compiler, OpenSSL and libcurl headers')
    elif sys.platform == 'darwin':
        xcrun = ['/usr/bin/xcrun', '--sdk', 'macosx']
        sdk = Path(output_of([*xcrun, '--show-sdk-path'], checkout, env)).resolve(strict=True)
        version = output_of([*xcrun, '--show-sdk-version'], checkout, env)
        includes = sdk / 'usr/include/c++/v1'
        require((includes / 'iostream').is_file(), 'selected macOS SDK lacks libc++ headers')
        sysroot = ['-isysroot', str(sdk)]
        flags.update(SDKROOT=str(sdk), CXXFLAGS=shlex.join([*sysroot, '-isystem', str(includes)]),
                     BINDGEN_EXTRA_CLANG_ARGS=shlex.join(sysroot), CC_SHELL_ESCAPED_FLAGS='1')
        host['macos_sdk'] = {'path': str(sdk), 'version': version}
    return host, flags


def build_artifacts(checkout, workspace, output, tools, env, native_env, profile, commit, jobs):
    bin_dir = output / 'bin'
    bin_dir.mkdir()
    revisions = {}
    go_dir = checkout / 'chain-parser-go'
    go_env = dict(env, GOCACHE=str(workspace / 'go-cache'), GOMAXPROCS=str(jobs))
    if os.environ.get('GOMODCACHE'):
        go_env['GOMODCACHE'] = str(Path(os.environ['GOMODCACHE']).resolve(strict=True))
    for role, target in GO_TARGETS.items():
        binary = bin_dir / role
        subprocess.run([tools['go'], 'build', '-p', str(jobs), '-trimpath', '-buildvcs=true', '-mod=readonly', '-o', str(binary), target],
                       cwd=go_dir, env=go_env, check=True)
        revisions[role] = checked_go_revision(output_of([tools['go'], 'version', '-m', str(binary)], go_dir, go_env), role, commit)

    # Reuse downloads without inheriting user Cargo configuration or target caches.
    shared_cargo = Path(os.environ.get('CARGO_HOME', Path.home() / '.cargo')).resolve(strict=True)
    cargo_home = workspace / 'cargo-home'
    cargo_home.mkdir()
    for directory in ('registry', 'git'):
        if (shared_cargo / directory).is_dir():
            (cargo_home / directory).symlink_to(shared_cargo / directory, target_is_directory=True)
    rust_env = dict(env, **native_env, CARGO_HOME=str(cargo_home), RUSTC=tools['rustc'])
    cargo = [tools['cargo'], 'build', '--locked', '--offline', '--jobs', str(jobs), '--profile', profile]
    directory_name = 'debug' if profile == 'dev' else 'release'
    target_dir = workspace / 'rust-target'

    def build_rust(project, roles, extra=()):
        targets = [arg for role in roles for arg in ('--bin', RUST_TARGETS[role])]
        subprocess.run([*cargo, '--target-dir', str(target_dir), *extra, *targets],
                       cwd=checkout / project, env=rust_env, check=True)
        for role in roles:
            shutil.copy2(target_dir / directory_name / RUST_TARGETS[role], bin_dir / role)

    build_rust('chain-parser-rust', ('rust-parser', 'rust-source-evidence'))
    build_rust('chain-parser-rust', ('rust-fixture-parser',), ('--features', 'debug-fixtures'))
    build_rust('dex-router', ('dex-router',))

    artifacts = {}
    for role, target in TARGETS.items():
        binary = bin_dir / role
        require(binary.is_file() and not binary.is_symlink() and os.access(binary, os.X_OK), f'missing fresh artifact for {role}')
        artifacts[role] = dict(path=f'bin/{role}', build_target=target, **file_identity(binary),
                               source_verification='GO_VCS_REVISION' if role in revisions else 'CONTROLLED_RUST_BUILD')
        if role in revisions:
            artifacts[role]['vcs_revision'] = revisions[role]
    return artifacts


def build_candidate(root, commit, output, profile, jobs=DEFAULT_JOBS):
    root, output = Path(root).resolve(strict=True), Path(output).absolute()
    require(output.parent.is_dir() and not os.path.lexists(output), 'expected a new output directory under an existing parent')
    require(type(jobs) is int and jobs > 0, 'jobs must be positive')
    env = build_environment()
    source = clean_source(root, commit, env)
    builder_sha256 = file_identity(Path(__file__))['sha256']
    tools = resolve_tools(root, env)
    identities = toolchain_identities(tools, root, env)
    check_go_version(identities['go']['version'], root)
    host, native_env = native_build_environment(root, env)

    with tempfile.TemporaryDirectory(prefix='xone-parser-build-') as temp:
        workspace = Path(temp)
        checkout, staged = workspace / 'source', workspace / 'candidate'
        subprocess.run(['git', '-c', 'init.templateDir=', 'clone', '--shared', '--no-checkout', '--quiet',
                        '--', str(root), str(checkout)], cwd=root, env=env, check=True, timeout=120)
        subprocess.run(['git', 'checkout', '--detach', '--quiet', commit], cwd=checkout, env=env, check=True, timeout=120)
        require(clean_source(checkout, commit, env, isolated=True) == source, 'isolated checkout source mismatch')
        require(file_identity(checkout / BUILDER)['sha256'] == builder_sha256, 'builder does not match the pinned source')
        locks = {name: file_identity(checkout / name)['sha256'] for name in LOCKFILES}
        staged.mkdir(mode=0o700)
        artifacts = build_artifacts(checkout, workspace, staged, tools, env, native_env, profile, commit, jobs)
        require(clean_source(checkout, commit, env, isolated=True) == source and clean_source(root, commit, env) == source,
                'candidate source changed during build')
        require(all(file_identity(checkout / name)['sha256'] == expected for name, expected in locks.items()),
                'dependency locks changed during build')
        require(toolchain_identities(tools, checkout, env) == identities, 'toolchains changed during build')
        require(native_build_environment(checkout, env) == (host, native_env), 'build platform changed during build')

        manifest = validate_build_manifest(dict(version=1, scope=SCOPE, source=source, artifacts=artifacts,
            build=dict(rust_profile=profile, jobs=jobs, platform=host, toolchains=identities,
                       lockfiles=locks, builder_sha256=builder_sha256,
                       source_verification=SOURCE_CHECK)))
        raw = (json.dumps(manifest, indent=2, sort_keys=True) + '\n').encode()
        require(len(raw) <= MAX_MANIFEST_BYTES, 'build manifest exceeds its byte budget')
        (staged / 'manifest.json').write_bytes(raw)
        # Put the completed payload on the output filesystem before publishing it.
        with tempfile.TemporaryDirectory(prefix='.parser-candidate-', dir=output.parent) as publish:
            payload = Path(publish) / 'candidate'
            shutil.move(staged, payload)
            require(not os.path.lexists(output), 'build output already exists')
            payload.rename(output)
    return hashlib.sha256(raw).hexdigest()


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--commit', required=True, help='full commit ID of the clean checked-out source')
    cli.add_argument('--output', type=Path, required=True, help='new directory for manifest.json and seven executables')
    cli.add_argument('--profile', choices=('dev', 'release'), default='release', help='Rust build profile')
    cli.add_argument('--jobs', type=int, default=DEFAULT_JOBS, help='maximum Go and Cargo build jobs (default: %(default)s)')
    args = cli.parse_args()
    try:
        digest = build_candidate(ROOT, args.commit, args.output, args.profile, args.jobs)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps({'manifest': str(args.output / 'manifest.json'), 'sha256': digest, 'scope': SCOPE}))
    return 0


if __name__ == '__main__':
    sys.exit(main())
