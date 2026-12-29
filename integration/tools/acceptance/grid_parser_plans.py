#!/usr/bin/env python3
"""Check fixed parser plan replay against the original 56 requests and offline VM."""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from configuration import ROOT
from enriched_grid_test import canonical, fill, verify as verify_reference
from grid_commitment import verify_grid_commitment
from grid_parity import PINS, digest, read, require


# ProtocolQuoteView hashes for the five complete V2 baselines. Reconstructed
# from the original reference with the complete adapter set, the fixed pool
# state, graph version 1 and chain-specific capabilities/43. The process
# baseline does not increment online generation as the local derivative does.
PROCESS_VIEWS = {
    'base-aerodrome-v2': '5ea5315798e7b7d7b1fa0c72f6a4c63f4a821044def627c7c56d9aaf7dd0d769',
    'bsc-pancake-v2': '4d548b358eb2ae524cf92bfa2ce55fb5abb03f097e0fc0845f86cff69e0c1e12',
    'ethereum-uniswap-v2-dai-weth': '8623e41598018794666c84694cab1774bd61cbdc0a640d68c45437abdb7fc0b0',
    'ethereum-uniswap-v2': 'b3fe00ee25eb61000287c889505c18756702b864bf7a2d358c0921316227bbf4',
    'optimism-velodrome-v2': 'd5a46839b2a2ec618ce488e409de6fb4e7df73e6412b216b98984eabde6263f4',
}


def check_supplement(archives, evidence, fields_sha, supplement):
    supplied = {name for name, row in evidence.items()
                if 'factory_proof' in row or 'supplement_sha256' in row}
    if supplement is None:
        require(not supplied, 'factory proofs require the original supplement')
        return
    data, sha = read(supplement)
    rows = {r['archive_id']: r for r in data['rows']}
    require(supplied and supplied == set(rows) and len(rows) == len(data['rows']),
            'wrong supplement inventory')
    for name, row in rows.items():
        field = evidence[name]
        require(field['supplement_sha256'] == sha and field['factory_proof'] == row['proof']
                and field['block_hash'] == row['block_hash'], 'factory supplement mismatch')
    # Re-run trie verification against the pinned archive headers, then compare
    # all field bytes including account proofs, getter traces and merged slots.
    with TemporaryDirectory() as tmp:
        rebuilt = Path(tmp) / 'fields.json'
        subprocess.run(['node', Path(__file__).with_name('grid_parser_fields.cjs'),
                        archives, rebuilt, supplement], check=True, timeout=300)
        require(digest(rebuilt.read_bytes()) == fields_sha, 'unreproducible parser fields')


def check_factory(pool, field, trace, anchor):
    factory = pool['v2']['factory']
    pair = pool['pool_id']
    # The field generator independently derived the mapping keys from both
    # token orders and reverified each supplemented path against stateRoot.
    request = field['factory_request']
    keys = request['params'][1]
    require(request == {'method': 'eth_getProof', 'params': [factory, keys, anchor]}
            and len(keys) == 2 and keys[0] != keys[1], 'invalid factory request')
    proof = field.get('factory_proof')
    require(isinstance(proof, dict), 'missing original bidirectional factory proof')
    slots = {int(row['key'], 16): row for row in proof['storageProof']}
    require(proof['address'].lower() == factory and len(proof['storageProof']) == len(slots) == 2
            and set(slots) == {int(key, 16) for key in keys}
            and all(int(row['value'], 16) == int(pair, 16) for row in slots.values()),
            'invalid bidirectional factory proof')
    if pool['protocol'] == 'uniswap-v2-complete':
        for a, b in [('token0', 'token1'), ('token1', 'token0')]:
            calldata = '0xe6a43905' + pool[a][2:].zfill(64) + pool[b][2:].zfill(64)
            params = [{'to': factory, 'data': calldata}, anchor]
            calls = [r for r in trace if r['method'] == 'eth_call'
                     and r['params'][0].get('to') == factory and r['params'][0].get('data') == calldata]
            require(calls and all(r['params'] == params and not r['error']
                                  and r['result_sha256'] == canonical('0x' + pair[2:].zfill(64))
                                  for r in calls), 'missing or inconsistent getPair')
        return
    require(pool['protocol'] == 'pancake-v2', 'unsupported factory profile')
    # The Go native reader requests forward then reverse, while the provider
    # may have originally returned the two proof entries in either order.
    factory_proofs = [p for p in field['proofs'] if p['address'].lower() == factory]
    require(len(factory_proofs) == 1, 'missing factory account')
    merged = factory_proofs[0]
    selected = [slots[int(key, 16)] for key in keys]
    require(all(row in merged['storageProof'] for row in selected), 'merged factory slots changed')
    result = dict(merged, storageProof=selected)
    # FixedRPC hashes the exact json.dumps wire convention, including spaces.
    result_sha = digest(json.dumps(result, sort_keys=True).encode())
    calls = [r for r in trace if r['method'] == 'eth_getProof' and r['params'][0] == factory]
    require(calls and all(r['params'] == request['params'] and not r['error']
                          and r['result_sha256'] == result_sha for r in calls),
            'wrong factory proof response or anchor')


def check_process_run(directory, name, report, builds):
    """Check the process that supplied this baseline, including original ExactIn fallbacks."""
    require(report['id'] == name and report['process_exit_codes'] == [0, 0]
            and all(type(code) is int for code in report['process_exit_codes'])
            and set(report['binary_source_changed']) == set(report['binaries']) == {'parser', 'router'}
            and all(value is False for value in report['binary_source_changed'].values())
            and report['normal_parser_router_quote_observed'] is True
            and report['pool_gross_equals_original_VM_recipient_delta'] is True
            and type(report['network_requests_during_process_replay']) is int
            and report['network_requests_during_process_replay'] == 0
            and report['production_build_executed'] is False and report['current_quote_freshness_claimed'] is False
            and not report.get('error') and report['unrecorded_rpc_requests'] == [] and report['rpc_trace']
            and all(r['error'] is None for r in report['rpc_trace']),
            f'{name}: invalid process evidence')
    for service in ('parser', 'router'):
        binary = report['binaries'][service]
        path = directory / (service + '-binary')
        require(path.is_file() and not path.is_symlink() and path.stat().st_size > 0
                and binary['pinned'] == str(path.resolve().relative_to(ROOT)),
                f'{name}: wrong pinned binary')
        with path.open('rb') as stream:
            require(hashlib.file_digest(stream, 'sha256').hexdigest() == binary['sha256'],
                    f'{name}: changed binary')
        source = (ROOT / binary['source']).resolve()
        require(binary['source'] == str(source.relative_to(ROOT)) and source != path.resolve(),
                f'{name}: wrong binary source')
        if service not in builds:
            require(source.is_file(), f'{name}: missing binary source')
            with source.open('rb') as stream:
                builds[service] = (source, hashlib.file_digest(stream, 'sha256').hexdigest())
        require(builds[service] == (source, binary['sha256']), f'{name}: mixed or changed {service} build')
    snapshot = report['parser_baseline']['body']
    ref = snapshot['reference']
    require(report['parser_baseline']['status'] == 200 and snapshot['source'] == 'CURRENT_CHAIN_STATE'
            and report['profile'] == snapshot['pools'][0]['protocol']
            and report['quote']['status'] == 200 and report['quote']['body']['snapshotRef'] == ref
            and report['quote']['body']['grossBuyAmount'] == report['original_VM_recipient_delta']
            and all(report[key]['status'] == 200 and report[key]['body']['ready'] is True
                    and report[key]['body']['snapshot_ref'] == ref for key in ('parser_status', 'router_status')),
            f'{name}: process state mismatch')


def process_report(directory, case, fields_sha, original, original_sha, expected, field, builds):
    name = case['id']
    report, sha = read(directory / 'report.json')
    require(sha == case['report_sha256'] and report['original_report_sha256'] == original_sha
            and report['parser_fields_sha256'] == fields_sha
            and all(report[k] == original[k] for k in
                    ('fixed_H', 'chain', 'quote_request', 'original_VM_recipient_delta', 'capture', 'original_VM_reference')),
            f'{name}: invalid process evidence')
    check_process_run(directory, name, report, builds)
    # Use the *observed* baseline for every plan. The independently pinned
    # same-block derivative is a state oracle only, never a source of quotes.
    old = original['parser_baseline']['body']
    snapshot = report['parser_baseline']['body']
    ref = dict(old['reference'], adapter_set_hash=expected['reference']['adapter_set_hash'])
    require(snapshot == dict(old, pools=expected['pools'], reference=ref), f'{name}: process state mismatch')
    pool, = snapshot['pools']
    anchor = {'blockHash': ref['block']['hash'], 'requireCanonical': True}
    if 'stable' in pool:
        for side in ('0', '1'):
            call = {'from': pool['pool_id'], 'to': pool['token' + side],
                    'data': '0x70a08231' + pool['pool_id'][2:].zfill(64)}
            result = canonical('0x' + format(int(pool['stable']['raw_balance' + side]), '064x'))
            require(any(r['method'] == 'eth_call' and r['params'] == [call, anchor]
                        and r['result_sha256'] == result for r in report['rpc_trace']),
                    f'{name}: missing anchored pair-context balance')
    else:
        check_factory(pool, field, report['rpc_trace'], anchor)
    return report, sha


def check_plan(row, case, snapshot, template):
    q, plan = row['response'], row['execution_plan']
    req = row['request']
    ref = snapshot['reference']
    pool, = snapshot['pools']
    require(req == template['request'] and fill(row, case, ref, pool) == pool['protocol'],
            'wrong direction, amount or protocol')
    fixed = template['response']
    expected_views = fixed['protocolViewIds']
    if ref != fixed['snapshotRef']:
        expected_views = {pool['protocol'] + '@' + pool['adapter_version']: PROCESS_VIEWS[case['archive_id']]}
    require(canonical(q['routes']) == canonical(fixed['routes']) and q['protocolViewIds'] == expected_views
            and canonical(q['graphVersion']) == canonical(fixed['graphVersion']), 'process route or view changed')
    context, alloc = plan['context'], plan['allocation']
    require(q.get('estimateOnly') is not True and q['quoteId'] and plan['snapshot'] == ref
            and context == dict(template['execution_plan']['context'], deadline_ms=q['validity']['expiresAtMs'])
            and plan['economic_policy_hash'] == q['economicPolicyHash'] == template['response']['economicPolicyHash']
            and alloc['routes'] == q['routes'] and plan['min_buy_amount'] == q['minBuyAmount']
            and q['consumedIn'] == case['reference_amount_in'] and q['grossBuyAmount'] == case['reference_amount_out'],
            'invalid executable plan')
    if case['kind'] == 'EXACT_IN':
        require(alloc['sell_amount'] == req['sellAmount'] == case['reference_amount_in']
                and alloc['gross_buy_amount'] == case['reference_amount_out'], 'wrong ExactIn plan')
    else:
        require(alloc['required_input'] == q['requiredSellAmount'] == case['reference_amount_in']
                and alloc['target_output'] == req['buyAmount'] == q['buyAmount'] == case['reference_amount_out']
                and alloc['input_budget'] == req['maxSellAmount'] == q['inputBudget']
                and plan['max_sell_amount'] == q['maxSellAmount'], 'wrong ExactOut plan')
    key = canonical({k: v for k, v in plan.items() if k != 'plan_hash'})
    require(key == plan['plan_hash'] == q['planHash'], 'invalid plan commitment')
    verify_grid_commitment(req, q, plan)
    return key


def process_probes(report, partial):
    """Match the pinned VM order, including the two explicit gaps on a reserve-only pool."""
    forward = dict(request=report['quote_request'], reply=report['quote'])
    reverse = report.get('process_reverse_exact_in')
    require(isinstance(reverse, dict), 'missing reverse ExactIn probe')
    if partial:
        require('process_exact_out' not in report, 'unexpected ExactOut on incomplete baseline')
        return forward, None, reverse, None
    out = report.get('process_exact_out')
    require(isinstance(out, list) and len(out) == 2 and all(isinstance(p, dict) for p in out),
            'expected two ExactOut probes')
    return forward, out[0], reverse, out[1]


def policy_key(limits):
    # The V39 pricing order shares its outer revision with archived V38.
    # Full limits still differ between the grid and process configurations.
    version = limits['policyVersion']
    split = limits.get('splitEvaluationPolicy')
    if version in ('quote-search-policy/221', 'quote-search-policy/220', 'quote-search-policy/219'):
        require(split in ('RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38',
                          'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39'), 'invalid split evaluation policy')
    return version, split


def check_process_quote(probe, row, case, report, seen):
    """Rebuild the live binding from the independent allocation and the process deadline."""
    name = case['archive_id']
    live = probe['reply']
    expected, q = row['response'], live['body']
    policy = q['searchPolicyLimits']['policyVersion']
    require(policy_key(q['searchPolicyLimits']) == policy_key(expected['searchPolicyLimits'])
            and q['searchPolicyHash'] == report['quote']['body']['searchPolicyHash'],
            f'{name}: mixed process search policy')
    require(type(live['status']) is int and live['status'] == 200
            and canonical(probe['request']) == canonical(row['request'])
            and canonical(q['snapshotRef']) == canonical(report['parser_baseline']['body']['reference'])
            and q['quoteViewId'] == expected['quoteViewId']
            and q['protocolViewIds'] == expected['protocolViewIds']
            and canonical(q['graphVersion']) == canonical(expected['graphVersion'])
            and q['kind'] == case['kind'] and q['consumedIn'] == case['reference_amount_in']
            and q['grossBuyAmount'] == case['reference_amount_out']
            and canonical(q['routes']) == canonical(expected['routes']), f'{name}: process quote mismatch')
    # Process and in-memory grids use different limits and economic policy hashes.
    plan = row['execution_plan']
    context = dict(plan['context'], deadline_ms=q['validity']['expiresAtMs'])
    live_plan = dict(plan, context=context, economic_policy_hash=q['economicPolicyHash'], plan_hash=q['planHash'])
    verify_grid_commitment(probe['request'], q, live_plan, process=True)
    for field in ('quoteId', 'planHash', 'executionBindingHash'):
        identity = (field, q[field])
        require(identity not in seen, f'{name}: duplicate process {field}')
        seen.add(identity)
    return dict(process_execution_binding_hash=q['executionBindingHash'], process_quote_id=q['quoteId'],
                process_plan_hash=q['planHash'], process_policy_version=policy)


def verify(grid, root, archives, cap, cap_sha, enriched, vm, supplement=None):
    verify_reference(enriched, cap, cap_sha, vm, archives=archives)
    derived = {r['archive_id']: r['snapshot'] for r in enriched['derived_snapshots']}
    oracles = {r['archive_id']: r.get('pair_evidence') or r['balance_evidence']
               for r in enriched['derived_snapshots']}
    manifest, manifest_sha = read(root / 'manifest.json')
    fields, fields_sha = read(root / 'parser-fields.json')
    evidence = {r['archive_id']: r for r in fields['rows']}
    cases = {r['id']: r for r in manifest['cases']}
    require(manifest['schema_version'] == 1 and manifest['parser_fields_sha256'] == fields_sha
            and set(cases) == set(evidence) == set(derived)
            and len(fields['rows']) == len(manifest['cases']) == 5
            and all(type(c['passed']) is bool for c in cases.values()), 'wrong process inventory')
    check_supplement(archives, evidence, fields_sha, supplement)
    # The launch grid follows the pinned VM request order, including the
    # DAI/WETH deployment before the shorter Ethereum archive identifier.
    missing = list(dict.fromkeys(r['archive_id'] for r in vm['rows']
                                 if r['archive_id'] in cases and not cases[r['archive_id']]['passed']))
    require(len(missing) < 5 and manifest['passed'] is (not missing)
            and grid['missing_process_reports'] == missing
            and grid['full_grid_complete'] is (not missing)
            and grid['source'] == 'FIXED_EVM_PROCESS_PLAN_REPLAY' and 'derived_snapshots' not in grid
            and grid['plan_replay'] is True and grid['offline'] is True
            and grid['production'] is False and grid['freshness_claimed'] is False
            and grid['errors'] == [] and grid['mixed_routes'] == 0 and grid['expected_requests'] == 56
            and len(grid['rows']) == grid['execution_plan_rows'] == grid['single_pool_cells'] == 56 - 4 * len(missing),
            'inconsistent process plan coverage')
    reports, builds = {}, {}
    for name in PINS:
        original, sha = read(archives / name / 'report.json')
        report_hashes = {r['report_sha256'] for r in vm['rows'] if r['archive_id'] == name}
        require({sha} == report_hashes, f'{name}: archive changed')
        if name in cases:
            proof = evidence[name]
            require(proof['report_sha256'] == sha and proof['block_hash'] == original['fixed_H']['hash']
                    and all(proof[k] == v for k, v in oracles[name].items() if k != 'traces'),
                    f'{name}: wrong field source')
            if name not in missing:
                require(proof['missing'] == [] and not cases[name].get('error'), f'{name}: incomplete evidence')
                reports[name] = process_report(root / name, cases[name], fields_sha, original, sha,
                                               derived[name], proof, builds)
                continue
            require('factory_proof' not in proof
                    and 'v2' in derived[name]['pools'][0]
                    and proof['missing'] == ['MISSING_FACTORY_PAIR_FORWARD_PROOF', 'MISSING_FACTORY_PAIR_REVERSE_PROOF']
                    and cases[name]['error'] == 'GRID_PROCESS_MISSING:' + json.dumps(proof['missing'])
                    and cases[name]['report_sha256'] is None and not (root / name / 'report.json').exists(),
                    f'{name}: only explicit evidence gaps can be skipped')
        check_process_run(archives / name, name, original, builds)
        reports[name] = original, sha
    policies = {policy_key(row['response']['searchPolicyLimits'])
                for data in (cap, enriched, grid) for row in data['rows']}
    require(len(policies) == 1, 'mixed search policies across parser and reference grids')
    probes = {name: process_probes(report, name in missing) for name, (report, _) in reports.items()}
    rows = iter(grid['rows'])
    summary, commitments, live_ids = [], set(), set()
    views = {}
    for i, case in enumerate(vm['rows']):
        name = case['archive_id']
        report, sha = reports[name]
        snapshot = report['parser_baseline']['body']
        entry = {'index': i, 'archive_id': name, 'report_sha256': sha, 'kind': case['kind'],
                 'zero_for_one': case['zero_for_one'], 'block_hash': snapshot['reference']['block']['hash']}
        summary.append(entry)
        if name in missing:
            if case['kind'] == 'EXACT_OUT':
                entry.update(source='MISSING', error=cases[name]['error'])
                continue
            # Keep the original ExactIn plan, not the independently enriched plan.
            row = cap['rows'][i]
            entry.update(source='ORIGINAL_EXACT_IN_ONLY')
        else:
            row = next(rows)
            require(row['report_sha256'] == sha and row['archive_id'] == name, 'wrong report binding')
            entry.update(source='PROCESS_REPLAY' if name in cases else 'ORIGINAL_COMPLETE')
        template = cap['rows'][i] if name in missing else enriched['rows'][i]
        key = check_plan(row, case, snapshot, template)
        require(views.setdefault(name, row['response']['protocolViewIds']) == row['response']['protocolViewIds'],
                f'{name}: inconsistent protocol view')
        require(key not in commitments, 'duplicate plan hash')
        commitments.add(key)
        entry.update(plan_hash=key, sold=case['reference_amount_in'], bought=case['reference_amount_out'])
        entry.update(check_process_quote(probes[name][i % 4], row, case, report, live_ids))
    return {'full_grid_complete': not missing, 'process_manifest_sha256': manifest_sha,
            'expected_requests': 56, 'matched_plans': len(commitments),
            'sources': dict(Counter(e['source'] for e in summary)), 'missing_process_reports': missing,
            'production': False, 'freshness_claimed': False, 'requests': summary}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('grid', 'process_root', 'original_root', 'capability', 'enriched', 'vm'):
        parser.add_argument(name, type=Path)
    parser.add_argument('--partial', action='store_true', help='allow verified incomplete coverage')
    parser.add_argument('--supplement', type=Path, help='same original proof file used in the process replay')
    args = parser.parse_args()
    grid, grid_sha = read(args.grid)
    cap, cap_sha = read(args.capability)
    enriched, enriched_sha = read(args.enriched)
    vm, vm_sha = read(args.vm)
    result = verify(grid, args.process_root, args.original_root, cap, cap_sha, enriched, vm, args.supplement)
    result.update(grid_sha256=grid_sha, capability_sha256=cap_sha, enriched_sha256=enriched_sha, vm_sha256=vm_sha)
    print(json.dumps(result, indent=2))
    if not result['full_grid_complete'] and not args.partial:
        raise SystemExit('missing complete parser reports')


if __name__ == '__main__':
    main()
