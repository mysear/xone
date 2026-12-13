#!/usr/bin/env python3
"""Finite fixed-RPC/API/browser acceptance, independent execution stays false."""
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import time
import uuid
import validate_cache_reclamation as shared

ROOT = Path(__file__).resolve().parents[3]
BASE = ROOT / 'integration/artifacts/local/evm-rpc-preparation-check'
KINDS = ('EXACT_IN', 'EXACT_OUT')


def validate_browser(directory):
    browser = json.loads((directory / 'report.json').read_bytes())
    if (browser.get('passed') is not True
            or browser.get('scope') != 'RETAINED_ORIGINAL_STATE_LOOPBACK_RPC_BROWSER'
            or browser.get('publicTransactionsSubmitted') is not False
            or browser.get('production_ready') is not False):
        raise ValueError('Browser qualification is incomplete or exceeds local scope')
    required = {
        'explicit_router_url_and_restored_hop_limit_after_refresh',
        'evm_fees_and_account_controls_are_chain_specific',
        'exact_out_flip_requotes_previous_output_as_fixed_reverse_input',
        'unquoted_exact_out_flip_clears_both_amounts',
        'unquoted_exact_in_flip_clears_old_amount',
        'exact_in_flip_requotes_previous_output_as_reverse_input',
    }
    for kind in KINDS:
        required.update(f'{kind}_{scenario}' for scenario in (
            'manual_estimate_omits_accounts_and_uses_selected_hops',
            'enter_estimate_omits_accounts_and_uses_selected_hops',
            'automatic_estimate_omits_accounts_and_uses_selected_hops',
            'estimate_survives_address_changes_and_has_no_quote_id',
            'rpc_preparation_matches_current_quote',
            'independent_and_wallet_boundaries_stay_closed',
            'download_preserves_rpc_and_unsigned_commitments',
            'prepared_signature_wrong_signer_valid_signer_and_invalidation',
            'rehashed_unsigned_wire_rejected',
            'verified_retracts_fast_quote_and_never_falls_back',
            'changed_fee_parameters_invalidate_old_wire_and_reject_bad_budget',
        ))
    checks = browser.get('checks')
    if (not isinstance(checks, list) or not all(isinstance(c, str) and c for c in checks)
            or len(set(checks)) != len(checks)):
        raise ValueError('Malformed or duplicate browser checks')
    missing = required.difference(checks)
    if missing:
        raise ValueError(f'Missing required browser checks: {sorted(missing)}')
    for kind in KINDS:
        preparation = json.loads((directory / f'{kind}-preparation.json').read_bytes())
        if (preparation['ready'] is not True or preparation['quoteKind'] != kind
                or preparation['signed'] is not False or preparation['submitted'] is not False
                or preparation['independentExecutionVerified'] is not False
                or preparation['chainFeesComplete'] is not False or preparation['productionReady'] is not False):
            raise ValueError('Invalid actual browser/API preparation')
    return checks


def main():
    out = BASE / 'runs' / uuid.uuid4().hex
    out.mkdir(parents=True, exist_ok=False)
    env = dict(os.environ, PATH=str(Path.home() / '.cargo/bin') + os.pathsep + os.environ['PATH'])
    env.setdefault('CARGO_BUILD_JOBS', '1')
    env.setdefault('RUST_TEST_THREADS', '1')
    env.setdefault('XONE_SOLANA_PYTHON_PATH', str(ROOT / 'integration/artifacts/local/r01-solana-rebuild/python'))
    playwright = Path.home() / '.cache/codex-runtimes/codex-primary-runtime/dependencies/node/node_modules/playwright'
    if playwright.exists():
        env.setdefault('PLAYWRIGHT_MODULE', str(playwright))
    env['XONE_EVM_RPC_BROWSER_OUTPUT'] = str(out / 'browser')
    cargo = ['cargo', '+1.90.0']
    manifest = ['--locked', '--manifest-path', 'dex-router/Cargo.toml']
    py = [sys.executable]
    checks = [
        ('format', cargo + ['fmt', '--all', '--check', '--manifest-path', 'dex-router/Cargo.toml']),
        ('contracts', py + ['integration/tools/ci/contracts.py']),
        ('progress', py + ['-m', 'unittest', 'discover', '-s', 'integration/tools/ci/tests', '-p', 'test_progress_document.py']),
        ('progress-optimized', py + ['-OO', '-m', 'unittest', 'discover', '-s', 'integration/tools/ci/tests', '-p', 'test_progress_document.py']),
        ('config', cargo + ['test'] + manifest + ['-p', 'xone-config', '--test', 'evm_preparation', '--test', 'config']),
        ('strict-json', cargo + ['test'] + manifest + ['-p', 'xone-execution-preparation', '--lib', 'evm_rpc_json']),
        ('rpc', cargo + ['test'] + manifest + ['-p', 'xone-execution-preparation', '--test', 'evm_rpc']),
        ('evm-api', cargo + ['test'] + manifest + ['-p', 'xone-quote-api', '--test', 'evm_preparation']),
        ('component-regression', cargo + ['test'] + manifest + ['-p', 'xone-execution-preparation', '--test', 'evm_preparation', '--test', 'evm_exact_out']),
        ('api-regression', cargo + ['test'] + manifest + ['-p', 'xone-quote-api', '--test', 'api', '--test', 'exact_out', '--test', 'execution_preparation']),
        ('frontend-check', ['npm', '--prefix', 'frontend', 'run', 'check']),
        ('frontend-unit', ['npm', '--prefix', 'frontend', 'test']),
        ('lint', cargo + ['clippy'] + manifest + ['-p', 'xone-config', '-p', 'xone-execution-preparation', '-p', 'xone-quote-api', '--all-targets', '--', '-D', 'warnings']),
        ('browser-build', cargo + ['build'] + manifest + ['-p', 'xone-quote-api', '--example', 'evm_preparation_frontend_harness']),
        ('browser', ['node', 'frontend/test/evm-preparation-browser.mjs']),
    ]
    required = {
        'strict-json': ['evm_rpc_json::tests::duplicate_members_and_trailing_data_are_rejected'],
        'rpc': ['fixed_original_state_is_checked_and_rpc_commitment_is_bound',
                'identity_state_nonce_and_envelope_faults_never_emit_transactions',
                'insufficient_funding_is_captured_without_unsigned_wire', 'budgets_and_deadlines_fail_closed'],
        'evm-api': ['explicit_evm_preparation_binds_quote_view_and_downloadable_wire',
                    'verify_prepared_envelope_requires_current_template_and_caller_without_rpc',
                    'evm_prepare_auth_unknown_context_and_reorg_do_not_call_rpc',
                    'evm_rpc_rejection_and_funding_blockers_preserve_api_semantics',
                    'exact_output_preparation_uses_its_own_target_and_maximum_input'],
    }
    report = dict(passed=False, state='RUNNING', source_tree_sha256=shared.fingerprint(),
                  test_inputs={}, runtime_inputs={}, checks=[], started_ms=int(time.time() * 1000),
                  run_directory=str(out.relative_to(ROOT)), publicTransactionsSubmitted=False,
                  independentExecutionVerified=False, chainFeesComplete=False,
                  production_ready=False, all_requested_features_complete=False,
                  verification_scope='RETAINED_ORIGINAL_STATE_FIXED_RPC_API_BROWSER_LOCAL')

    def save():
        text = json.dumps(report, indent=2) + '\n'
        (out / 'report.json').write_text(text)
        temp = BASE / 'report.tmp'
        temp.write_text(text)
        temp.replace(BASE / 'report.json')

    def interrupted(signum, frame):
        raise KeyboardInterrupt(f'Interrupted by signal {signum}')

    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGINT, interrupted)
    save()
    try:
        report['test_inputs'] = shared.test_inputs()
        report['runtime_inputs'] = shared.runtime_inputs()
        save()
        for name, args in checks:
            print('Running ' + name, flush=True)
            with (out / (name + '.log')).open('wb') as log:
                child = subprocess.Popen(args, cwd=ROOT, env=env, stdout=log,
                                         stderr=subprocess.STDOUT, start_new_session=True)
                try:
                    code = child.wait()
                finally:
                    if child.poll() is None:
                        os.killpg(child.pid, signal.SIGTERM)
                        try:
                            child.wait(timeout=2)
                        except subprocess.TimeoutExpired:
                            os.killpg(child.pid, signal.SIGKILL)
                            child.wait()
            raw = (out / (name + '.log')).read_bytes()
            text = raw.decode(errors='replace')
            if b'\0' in raw:
                code = 1
            count = sum(int(n) for n in re.findall(r'test result: ok\. (\d+) passed;', text))
            found = set(re.findall(r'^test ([A-Za-z0-9_:]+) \.\.\. ok$', text, re.M))
            missing = [test for test in required.get(name, []) if test not in found]
            if missing:
                code = 1
            report['checks'].append(dict(name=name, exit_code=code, rust_test_executions=count,
                                        missing_required_tests=missing, log_sha256=hashlib.sha256(raw).hexdigest()))
            save()
            if code:
                raise RuntimeError(f'{name} failed: {out / (name + ".log")}')
            if name == 'browser-build':
                target = Path(env.get('CARGO_TARGET_DIR', str(ROOT / 'dex-router/target')))
                binary = target / 'debug/examples/evm_preparation_frontend_harness'
                report['browser_binary_sha256'] = shared.sha_file(binary)
                retained = out / 'binaries'
                retained.mkdir()
                import shutil
                shutil.copy2(binary, retained / binary.name)
                if shared.sha_file(retained / binary.name) != report['browser_binary_sha256']:
                    raise ValueError('Retained browser executable differs')
                save()
        browser_checks = validate_browser(out / 'browser')
        if (shared.fingerprint() != report['source_tree_sha256']
                or shared.test_inputs() != report['test_inputs']
                or shared.runtime_inputs() != report['runtime_inputs']):
            raise ValueError('Source or test inputs changed during validation')
        artifacts = {str(path.relative_to(ROOT)): shared.sha_file(path)
                     for path in out.rglob('*') if path.is_file() and path.name != 'report.json'}
        report.update(passed=True, state='LOCAL_SCOPE_VERIFIED', browser_checks=len(browser_checks),
                      browser_scenarios=browser_checks,
                      rust_test_executions=sum(c['rust_test_executions'] for c in report['checks']), artifacts=artifacts)
    except KeyboardInterrupt:
        report.update(state='CANCELLED', error='INTERRUPTED')
        raise
    except Exception as error:
        report.update(state='FAILED', error=str(error))
        raise
    finally:
        report['finished_ms'] = int(time.time() * 1000)
        save()
    print(json.dumps({k: report[k] for k in ['state', 'rust_test_executions', 'browser_checks', 'run_directory']}))


if __name__ == '__main__':
    main()
