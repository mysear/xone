#!/usr/bin/env python3
"""Recheck the local quote-to-plan handoff from its original inputs."""
import argparse
import json
from pathlib import Path
import subprocess

import fixed_quote_matrix
import grid_base_split
from base_split_commitment import verify_base_budget
from enriched_grid_test import DERIVATIVES, canonical, proof_path
from grid_parity import INVALID, PINS, digest, read, require
from grid_parser_plans import policy_key
from handoff_costs import verify_costs
from handoff_shared import verify_shared
import multihop_commitment


POLICY = 'quote-search-policy/219'
POLICIES = (POLICY, *(f'quote-search-policy/{revision}' for revision in range(218, 206, -1)))


def write(path, data):
    with path.open('x') as stream:
        json.dump(data, stream, indent=2, allow_nan=False)
        stream.write('\n')


def check_builds(extra, router, harness):
    hashes = {}
    for name, path in [('router', router), ('harness', harness)]:
        data = path.read_bytes()
        hashes[name] = digest(data)
        require(data and (extra / f'{name}.sha256').read_text().strip() == hashes[name],
                f'recorded {name} binary mismatch')
    require(hashes['router'] != hashes['harness'], 'router and Geth harness must be distinct')
    return hashes


def check_budget(grid, cap):
    # The per-row verifier accepts both profiles. Keep the two experiments
    # distinct, on the same fixed Base view and the same four requests.
    require(len(grid['rows']) == 4, 'Base coverage')
    for row in grid['rows']:
        q = row['response']
        require(q['searchPolicyLimits']['maxAllocationEvaluations'] == cap,
                'wrong Base budget profile')
        require(len(q['routes']) == 2, 'Base grid coverage or split')
        verify_base_budget(row)


def check_process_build(pins, router):
    routers = [(Path(path).parent.name, pin) for path, pin in pins.items() if Path(path).name == 'router-binary']
    require(len(routers) == len(PINS) and dict(routers) == dict.fromkeys(PINS, router),
            'EVM process router binary mismatch')


def check_process_rows(process, plans, router):
    # Matrix assembly groups by family. Restore the VM request order without
    # conflating the two Ethereum V2 deployments, then recompute the counts.
    pins = process['inputs_sha256']
    check_process_build(pins, router)
    reports = [(Path(path).parent.name, pin) for path, pin in pins.items() if Path(path).name == 'report.json']
    hashes = dict(reports)
    require(len(reports) == len(PINS) and hashes.keys() == PINS.keys(), 'wrong process report inventory')
    cells = {(p['case'], p['kind'], p['direction']): p for p in plans if p['chainKey'].startswith('evm:')}
    ordered = []
    for request in process['requests']:
        case = request['archive_id']
        key = case, request['kind'], request['direction']
        require(key in cells and hashes.get(case) == request['report_sha256'], 'unbound process HTTP request')
        plan = cells.pop(key)
        require(plan.get('process_evidence') == fixed_quote_matrix.process_evidence(request),
                'process HTTP identity or report mismatch')
        ordered.append(plan)
    require(not cells and canonical(fixed_quote_matrix.process_summary(ordered, process)) == canonical(process),
            'inconsistent process HTTP coverage')


def verify_matrix(matrix, router, require_evm_process=False, *, policy=POLICY):
    require(policy in POLICIES, 'unsupported handoff policy')
    if require_evm_process:
        require(fixed_quote_matrix.process_complete(matrix.get('evm_process', {})),
                'incomplete EVM process coverage')
    require(matrix['passed'] is True and not matrix['errors'] and not matrix['missing']
            and matrix['matched_cells'] == matrix['expected_cells'] == len(matrix['cells']) == 64
            and matrix['checked_plans'] == 68 and matrix['policy_versions'] == [policy],
            f"fixed matrix coverage or version: {matrix['errors'][:2]}")
    solana = matrix['sources']['solana']
    require(solana['binaries']['router'] == router, 'Solana router binary mismatch')
    require(solana['fresh_original_SBF_execution'] is True and solana['bound_cells'] == 12,
            'missing bound original-program replay')
    plans = [p for cell in matrix['cells'] for p in cell['plans']]
    require(len(plans) == 68 and all(p['policyVersion'] == policy for p in plans),
            'fixed plan policy mismatch')
    # Archived matrices did not export the split policy. A newly replayed
    # matrix must carry it on every plan, including the Solana cells.
    if any('splitEvaluationPolicy' in plan for plan in plans):
        require(len({policy_key(plan) for plan in plans}) == 1, 'mixed fixed split evaluation policy')
    process = matrix.get('evm_process')
    if process is not None and process != dict(status='NOT_CHECKED', full_grid_complete=False):
        try:
            check_process_rows(process, plans, router)
        except (KeyError, TypeError, AttributeError) as exc:
            raise ValueError('invalid EVM process evidence') from exc
    else:
        require(all('process_evidence' not in plan for plan in plans), 'missing EVM process summary')
    return plans


def check_identities(groups):
    rows = [q for group in groups.values() for q in group]
    for key in ('planHash', 'quoteId', 'executionBindingHash'):
        ids = [q[key] for q in rows]
        require(all(isinstance(value, str) and value for value in ids)
                and len(set(ids)) == len(ids), 'missing or duplicate ' + key)
    return {name: [{k: q[k] for k in ('planHash', 'quoteId', 'executionBindingHash')}
                   for q in group] for name, group in groups.items()}


def check_shared(dag, quotes, shared, costs, *, policy=POLICY):
    require(policy in POLICIES and shared['policy'] == policy, 'shared policy mismatch')
    for mode in ('exact-in', 'exact-out'):
        for level, filename in [('FAST', 'quote.json'), ('VERIFIED', 'verified-quote.json')]:
            q = quotes[dag / mode / filename]
            score = costs[mode][level]
            require(all(q[k] == score[k] for k in ('quoteId', 'planHash')), 'cost comparison plan mismatch')
            if level == 'VERIFIED':
                proof = shared['modes'][mode]
                require(all(q[k] == proof[k] for k in ('quoteId', 'planHash', 'executionBindingHash')),
                        'verified execution plan mismatch')


def check_group_policies(groups, expected):
    for name, group in groups.items():
        require(all(policy_key(q['searchPolicyLimits']) == expected for q in group),
                'mixed search policy: ' + name)


def run(args, folder):
    policy = getattr(args, 'policy', POLICY)
    require(policy in POLICIES, 'unsupported handoff policy')
    grid, extra = args.grid_dir, args.supplement_dir
    dag = extra / 'dag'
    builds = check_builds(extra, args.router, args.harness)
    files = {}
    process_pins = fixed_quote_matrix.process_inputs(args)
    if process_pins:
        check_process_build(process_pins, builds['router'])

    def load(path):
        data, files[path] = read(path)
        return data

    # Capture source bytes before any replay. No supplied matrix, VM results
    # or producer pass flags are used as a substitute for the references.
    cap = load(grid / 'fixed_evm_capability_grid.json')
    addressed = load(grid / 'fixed_enriched_plan_grid.json')
    for name in PINS:
        load(args.evm_reports / name / 'report.json')
    if canonical({r['archive_id']: r for r in addressed['derived_snapshots']}) != DERIVATIVES:
        for kind in ('pair', 'balance'):
            load(proof_path(args.evm_reports, kind))
    for name in ('summary.json', 'cpmm/result.json', 'clmm/result.json', 'orca/result.json'):
        load(grid / 'bound' / name)
    load(args.catalog)
    hop_path = grid / 'fixed_eth_multihop_grid.json'
    hops = load(hop_path)
    base = load(grid / 'base-grid.json')
    limited = load(extra / 'limited.json')
    check_budget(base, 1000)
    check_budget(limited, 12)
    quotes = {p: load(p) for mode in ('exact-in', 'exact-out')
              for p in (dag / mode / 'quote.json', dag / mode / 'verified-quote.json')}
    groups = dict(ethereum=[r['response'] for r in hops['rows'] + hops['protection_rows']],
                  base=[r['response'] for r in base['rows']],
                  base_limited=[r['response'] for r in limited['rows']], shared=list(quotes.values()))
    expected = policy_key(addressed['rows'][0]['response']['searchPolicyLimits'])
    require(expected[0] == policy and all(policy_key(row['response']['searchPolicyLimits']) == expected
                                          for row in cap['rows'] + addressed['rows']), 'mixed EVM policy')
    check_group_policies(groups, expected)
    for mode in ('exact-in', 'exact-out'):
        for name in ('ready.json', 'alternative-1.json', 'verified-alternative-1.json',
                     'verified-simulation.json'):
            load(dag / mode / name)
    shared = verify_shared(dag, policy)
    costs = verify_costs(dag, policy)
    check_shared(dag, quotes, shared, costs, policy=policy)
    for name, sha in shared['files'].items():
        require(files.setdefault(dag / name, sha) == sha, 'shared input changed during replay')

    matrix_path = folder / 'matrix.json'
    matrix_args = argparse.Namespace(**vars(args))
    matrix_args.evm_grid_dir = grid
    matrix_args.solana_bound = grid / 'bound'
    matrix_args.output = matrix_path
    matrix = fixed_quote_matrix.run(matrix_args)
    write(matrix_path, matrix)
    groups['single_pool'] = verify_matrix(matrix, builds['router'], getattr(args, 'require_evm_process', False),
                                          policy=policy)
    require(all(policy_key(p) == expected for p in groups['single_pool']), 'mixed fixed matrix policy')
    process = matrix['evm_process']
    require(process.get('inputs_sha256', {}) == process_pins, 'process inputs changed during matrix replay')
    identities = check_identities(groups)
    vm_path = folder / 'multihop-vm.json'
    with (folder / 'multihop.log').open('xb') as log:
        subprocess.run(['node', Path(__file__).with_name('grid_v2_multihop.cjs'), hop_path,
                        args.evm_reports, vm_path, '--require-protection'],
                       check=True, stdout=log, stderr=subprocess.STDOUT, timeout=600)
    require(multihop_commitment.verify(hops, files[hop_path], read(vm_path)[0],
                                      require_protection=True, reports=args.evm_reports) == 10, 'Ethereum coverage')
    for data, filename in [(base, 'base-vm.json'), (limited, 'limited-vm.json')]:
        result = grid_base_split.verify_grid(data, args.evm_reports)
        require(result['matched_cells'] == 4 and all(
            r['split_legs_verified'] and r['single_routes_verified'] for r in result['rows']),
            'missing Base split or full-size reference')
        write(folder / filename, result)
    require(check_builds(extra, args.router, args.harness) == builds, 'binary changed during replay')
    require(fixed_quote_matrix.process_inputs(args) == process_pins, 'process inputs changed during handoff')
    for path, sha in files.items():
        require(digest(path.read_bytes()) == sha, f'input changed during replay: {path}')
    return dict(policy=policy, router_sha256=builds['router'], harness_sha256=builds['harness'],
                binary_scope=dict(router='SOLANA_BOUND_GRID_ARCHIVED_PROCESS',
                                  evm_process='ROUTER_HTTP_FIXED_REPLAY' if process_pins else 'NOT_CHECKED',
                                  harness='SHARED_GETH_DAG_CAPTURE_DIGEST',
                                  evm_grids='RUST_TEST_FIXTURES_POLICY_ONLY'),
                checked_quotes=sum(map(len, identities.values())),
                fixed_cells=matrix['matched_cells'], evm_process=process, identities=identities, shared=shared, costs=costs,
                base_evaluation_caps=[1000, 12], base_synthetic_callback_and_tokens=True,
                solana_separate_slots=True, original_bank_verified=False,
                inputs_sha256={str(path): sha for path, sha in files.items()} | process_pins,
                evidence_sha256={str(p.relative_to(folder)): digest(p.read_bytes())
                                 for p in sorted(folder.rglob('*.json'))})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    fixed_quote_matrix.add_process_args(parser)
    parser.add_argument('--policy', choices=POLICIES, default=POLICY, help='require a single policy across all groups')
    for name in ('grid-dir', 'supplement-dir', 'evm-reports', 'catalog', 'bank-directory',
                 'router', 'harness', 'output'):
        parser.add_argument('--' + name, required=True, type=Path)
    args = parser.parse_args()
    folder = args.output.with_name(args.output.name + '.evidence')
    if args.output.exists() or folder.exists():
        parser.error('use a new output path')
    folder.mkdir()
    report = dict(scope='LOCAL_QUOTE_PLAN_HANDOFF', production=False, field_admission=False,
                  live_execution_authorized=False, freshness_claimed=False, passed=False, errors=[])
    try:
        report.update(run(args, folder))
        report['passed'] = True
    except (*INVALID, subprocess.SubprocessError, RuntimeError) as exc:
        report['errors'].append(str(exc)[:800])
    write(args.output, report)
    print(json.dumps({k: report[k] for k in ('scope', 'policy', 'fixed_cells', 'checked_quotes',
                                            'passed', 'errors') if k in report}))
    return 0 if report['passed'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
