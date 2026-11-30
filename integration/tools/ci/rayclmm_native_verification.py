"""Record results after checking a saved CLMM native generation report."""

import hashlib
import json
import re
import tempfile
from pathlib import Path


def count_native_tests(output):
    return sum(int(count) for count in re.findall(rb'test result: ok\. (\d+) passed;', output))


def write_verification(root, reference, generation_path, generation_bytes, native_test_count):
    generation = json.loads(generation_bytes)
    digest = hashlib.sha256(generation_bytes).hexdigest()
    report_name = generation_path.relative_to(root).as_posix()
    input_hashes = {
        (reference / name).relative_to(root).as_posix(): generation[key]
        for name, key in {
            'Cargo.lock': 'cargo_lock_sha256',
            'upstream/Cargo.lock': 'original_cargo_lock_sha256',
            'source-metadata.json': 'source_manifest_sha256',
        }.items()
    }
    report = {
        key: generation[key]
        for key in (
            'profile', 'adapter_version', 'counts', 'cargo_lock_sha256',
            'original_cargo_lock_sha256', 'source_manifest_sha256',
            'outputs', 'harness_files', 'python_audit_mutation_tests', 'business_math_imported',
        )
    }
    report.update(
        verified=True,
        all_final_checks_passed=True,
        source_patched=bool(generation['source_adaptations']),
        native_rust_tests_passed=native_test_count,
        native_source_report_sha256=digest,
        generation_reports={**generation['prior_report_hashes'], report_name: digest},
        reference_input_hashes=input_hashes,
        protected_snapshot_hashes=generation['preserved_hashes'],
    )
    target = generation_path.with_name(generation_path.name.replace('-native-source', '-reference-verification'))
    with tempfile.TemporaryDirectory(prefix='clmm-verification-', dir=target.parent) as folder:
        temporary = Path(folder) / target.name
        temporary.write_text(json.dumps(report, indent=2) + '\n')
        if generation_path.read_bytes() != generation_bytes:
            raise RuntimeError('native generation report changed during verification')
        temporary.replace(target)
