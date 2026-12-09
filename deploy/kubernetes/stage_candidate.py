#!/usr/bin/env python3
"""Stage runtime image contexts from the exact Linux acceptance artifacts."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile

from render import GO_PARSER, IMAGE, ROUTER, RUST_PARSER


ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "integration/tools/acceptance"))
from parser_build_manifest import read_build_manifest, require, verify_build_artifact


LAUNCHER = "deploy/kubernetes/start-workload.sh"
WORKLOADS = {
    GO_PARSER: ("go-parser", "ca-certificates curl"),
    RUST_PARSER: ("rust-parser", "ca-certificates curl libssl3 libstdc++6"),
    ROUTER: ("dex-router", "ca-certificates libssl3 libstdc++6"),
}
PLATFORMS = {
    "x86_64": ("linux/amd64", 62, "/lib64/ld-linux-x86-64.so.2"),
    "aarch64": ("linux/arm64", 183, "/lib/ld-linux-aarch64.so.1"),
}
PROGRAM_HEADER = struct.Struct("<IIQQQQQQ")
PT_INTERP = 3


def git_bytes(*args):
    return subprocess.run(
        ["git", *args], cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True, timeout=30,
    ).stdout


def verify_elf(path, machine, loader):
    with path.open("rb") as stream:
        header = stream.read(64)
        require(len(header) == 64 and header[:7] == b"\x7fELF\x02\x01\x01",
                "candidate workload must be a 64-bit little-endian ELF executable")
        kind, actual_machine, version, entry, table = struct.unpack_from("<HHIQQ", header, 16)
        require(kind in (2, 3) and actual_machine == machine and version == 1 and entry != 0,
                "candidate executable does not match the release platform")
        size, count = struct.unpack_from("<HH", header, 54)
        file_size = os.fstat(stream.fileno()).st_size
        require(size == PROGRAM_HEADER.size and 1 <= count <= 128
                and 64 <= table <= file_size - size * count, "invalid ELF program header table")
        stream.seek(table)
        headers = stream.read(size * count)
        interpreters = [(offset, length) for segment, _, offset, _, _, length, _, _
                        in PROGRAM_HEADER.iter_unpack(headers) if segment == PT_INTERP]
        if not interpreters:
            return None
        require(len(interpreters) == 1, "invalid ELF interpreter segments")
        offset, length = interpreters[0]
        expected = loader.encode("ascii") + b"\0"
        require(length == len(expected) and offset <= file_size - length, "incompatible ELF interpreter")
        stream.seek(offset)
        require(stream.read(length) == expected, "incompatible ELF interpreter")
        return loader


def stage_candidate(manifest_path, manifest_sha256, base_image, output):
    manifest = read_build_manifest(manifest_path, manifest_sha256)
    build = manifest["build"]
    host = build["platform"]
    require(host["system"] == "linux" and host["machine"] in PLATFORMS and build["rust_profile"] == "release",
            "workload images require a supported Linux release candidate")
    require(len(base_image) <= 384 and IMAGE.fullmatch(base_image) is not None,
            "the approved Debian Bookworm runtime base requires a SHA-256 image digest")
    require(output.parent.is_dir() and not os.path.lexists(output), "expected a new output directory")
    platform_name, machine, loader = PLATFORMS[host["machine"]]
    commit = manifest["source"]["commit"]
    tree = git_bytes("rev-parse", "--verify", f"{commit}^{{tree}}").decode("ascii").strip()
    require(tree == manifest["source"]["tree"], "candidate source tree does not match the pinned commit")
    launcher = git_bytes("show", f"{commit}:{LAUNCHER}")
    require(launcher.startswith(b"#!/bin/sh\n"), "candidate Kubernetes launcher is missing")
    launcher_sha256 = hashlib.sha256(launcher).hexdigest()
    release = {
        "version": 1,
        "scope": "PARSER_KUBERNETES_IMAGE_CONTEXTS",
        "source_commit": commit,
        "manifest_sha256": manifest_sha256,
        "platform": platform_name,
        "base_image": base_image,
        "launcher_sha256": launcher_sha256,
        "workloads": {},
    }

    with tempfile.TemporaryDirectory(prefix=".xone-image-contexts-", dir=output.parent) as temp:
        staged = Path(temp) / "contexts"
        staged.mkdir(mode=0o700)
        for service, (role, packages) in WORKLOADS.items():
            metadata = manifest["artifacts"][role]
            source = manifest_path.parent / metadata["path"]
            verify_build_artifact(manifest, role, source)
            context = staged / service
            context.mkdir()
            executable = context / service
            shutil.copyfile(source, executable)
            executable.chmod(0o755)
            digest = verify_build_artifact(manifest, role, executable)
            interpreter = verify_elf(executable, machine, loader)
            binary_path = f"/usr/local/bin/{service}"
            loader_check = f"RUN {json.dumps([interpreter, '--list', binary_path])}\n" if interpreter else ""
            (context / "start-workload.sh").write_bytes(launcher)
            (context / "Dockerfile").write_text(
                f"FROM {base_image}\n"
                "ARG TARGETPLATFORM\n"
                f"LABEL org.opencontainers.image.revision={commit} io.xone.candidate.sha256={manifest_sha256}\n"
                f'RUN test "$TARGETPLATFORM" = {platform_name} && apt-get update '
                f"&& apt-get install -y --no-install-recommends {packages} "
                "&& rm -rf /var/lib/apt/lists/* && mkdir -p /usr/share/xone "
                "&& LC_ALL=C dpkg-query -W -f='${binary:Package}\\t${Version}\\n' > /usr/share/xone/runtime-packages.tsv\n"
                "WORKDIR /app\n"
                f"COPY --chmod=0755 {service} {binary_path}\n"
                "COPY --chmod=0755 start-workload.sh /usr/local/bin/xone-kubernetes-start\n"
                f"RUN printf '%s\\n' '{digest}  {binary_path}' "
                f"'{launcher_sha256}  /usr/local/bin/xone-kubernetes-start' | sha256sum --check --strict\n"
                f"{loader_check}"
                'ENTRYPOINT ["/usr/local/bin/xone-kubernetes-start"]\n',
                encoding="ascii",
            )
            release["workloads"][service] = {
                "role": role, "context": service, "sha256": digest, "size_bytes": metadata["size_bytes"],
                "elf_interpreter": interpreter,
            }

        (staged / "contexts.json").write_text(json.dumps(release, indent=2) + "\n", encoding="ascii")
        require(not os.path.lexists(output), "image contexts output already exists")
        staged.rename(output)
    return release


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--manifest-sha256", required=True)
    parser.add_argument("--base-image", required=True, help="approved Debian Bookworm runtime image by digest")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        stage_candidate(args.manifest, args.manifest_sha256, args.base_image, args.output)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(2, f"Candidate image contexts rejected: {error}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
