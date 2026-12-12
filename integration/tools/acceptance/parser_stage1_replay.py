"""Bind Stage 1 verification runs to a single independently pinned candidate."""

from base64 import b64decode
import json

from current_v2_evidence import canonical, pairs, sha
from parser_build_manifest import is_hex, validate_build_manifest
from parser_field_evidence import fields, require, uint


SOLANA = 'solana:mainnet-beta'
BASE = 'evm:8453'
FIXED_SLIPSTREAM = 'slipstream-swaps-follow'
BSC_OWNER_SCOPE = 'BSC_PARLIA_COMMITTED_OWNER_SAMPLE'
PARSER_HANDOFF_SCOPE = 'PARSER_ONLY_FROZEN_BANK_SCOPE_HANDOFF_WITH_FINALIZED_RPC_RECEIPT_WITNESSES'
PARSER_FAULT_SCOPE = 'PARSER_STATE_READINESS_AND_FENCING'
FAULT_ROLES = {'go-parser', 'rust-fixture-parser', 'dex-router'}
REPLAY_ROLES = FAULT_ROLES | {'go-parser-acceptance', 'go-source-evidence', 'rust-source-evidence'}
LOCAL_ROUTER_SCOPE = 'LOCAL_CONTROLLED_ROUTER_CONSUMPTION'
LOCAL_ROUTERS = ('router1', 'router2')
LOCAL_ROUTER_BODY_LIMIT = 1 << 20
UNREADY_ROUTER_PHASES = {('router1', 'cold_fenced_source')} | {
    (router, phase) for router in LOCAL_ROUTERS for phase in ('source_revoked', 'fork_revoked')
}


def local_router_body(wire):
    require(fields(wire, {'method', 'path', 'http_status', 'started_unix_ns', 'finished_unix_ns',
                          'body_sha256', 'body_base64', 'body'})
            and wire['method'] == 'GET' and wire['path'] == '/internal/chains/evm:31337/replica-evidence'
            and uint(wire['started_unix_ns'], 1) and uint(wire['finished_unix_ns'], wire['started_unix_ns'])
            and isinstance(wire['body_base64'], str)
            and len(wire['body_base64']) <= 4 * ((LOCAL_ROUTER_BODY_LIMIT + 2) // 3),
            'PARSER_WINDOW_FAULT_ROUTER_WIRE')
    raw = b64decode(wire['body_base64'], validate=True)
    body = json.loads(raw, object_pairs_hook=pairs)
    require(len(raw) <= LOCAL_ROUTER_BODY_LIMIT and sha(raw) == wire['body_sha256'] and isinstance(body, dict)
            and canonical(body) == canonical(wire['body']), 'PARSER_WINDOW_FAULT_ROUTER_WIRE')
    return body


def local_router_consumption(value, references):
    """Recheck private replica observations from the controlled Kafka fault run."""
    require(fields(value, {'scope', 'transport', 'private_listener', 'router_checks', 'observations',
                           'old_owner_checks', 'native_topic_id'})
            and value['scope'] == LOCAL_ROUTER_SCOPE and value['transport'] == 'kafka'
            and value['private_listener'] == 'LOCAL_MTLS' and is_hex(value['native_topic_id'], 32)
            and value['native_topic_id'] != '0' * 32, 'PARSER_WINDOW_FAULT_ROUTER_SCOPE')
    privacy = value['router_checks']
    require(fields(privacy, set(LOCAL_ROUTERS)) and all(
        isinstance(row, dict) and row.get('no_bearer_http_status') == row.get('wrong_bearer_http_status') == 401
        and row.get('public_http_status') == 404 and row.get('wrong_hostname_verify_code') in (62, 64)
        and row.get('missing_certificate_tls_reason') in (
            'TLSV13_ALERT_CERTIFICATE_REQUIRED', 'SSLV3_ALERT_BAD_CERTIFICATE', 'SSLV3_ALERT_HANDSHAKE_FAILURE')
        for row in privacy.values()), 'PARSER_WINDOW_FAULT_ROUTER_PRIVATE')

    ready = {(router, name): reference for router in LOCAL_ROUTERS for name, reference in references.items()}
    expected = ready.keys() | UNREADY_ROUTER_PHASES
    observations = value['observations']
    require(isinstance(observations, list) and len(observations) == len(expected), 'PARSER_WINDOW_FAULT_ROUTER_PHASE')
    seen, cursors = set(), {phase: set() for phase in references}
    for row in observations:
        require(fields(row, {'router', 'phase', 'wire'}) and isinstance(row['router'], str)
                and isinstance(row['phase'], str), 'PARSER_WINDOW_FAULT_ROUTER_PHASE')
        key = row['router'], row['phase']
        require(key in expected and key not in seen, 'PARSER_WINDOW_FAULT_ROUTER_PHASE')
        seen.add(key)
        wire = row['wire']
        body = local_router_body(wire)
        if key in UNREADY_ROUTER_PHASES:
            require(wire['http_status'] == 503 and body.get('error') == 'CHAIN_NOT_READY'
                    and {'reference', 'cursor', 'snapshot_ref'}.isdisjoint(body), 'PARSER_WINDOW_FAULT_ROUTER_REVOCATION')
            continue
        cursor = body.get('cursor')
        require(wire['http_status'] == 200 and body.get('ready') is True and uint(body.get('version'), 2, 2)
                and body.get('chain_key') == 'evm:31337' and body.get('readiness_scope') == 'LOCAL_QUOTE_SCOPE'
                and canonical(body.get('reference')) == canonical(ready[key])
                and body.get('topic_id') == value['native_topic_id'] and fields(cursor, {'topic', 'partition', 'offset'})
                and cursor['topic'] == 'canonical.evm-31337.v1'
                and uint(cursor['partition'], 0, 0) and uint(cursor['offset'], 1),
                'PARSER_WINDOW_FAULT_ROUTER_REFERENCE')
        cursors[row['phase']].add(cursor['offset'])

    bookends = (('before_fault',), ('same_disk_recovery',), ('promoted', 'old_resumed'),
                ('new_owner_advanced', 'cold_router_restart'), ('fork_replacement',))
    offsets = [set().union(*(cursors[phase] for phase in group)) for group in bookends]
    require(all(len(group) == 1 for group in offsets), 'PARSER_WINDOW_FAULT_ROUTER_CURSOR_MISMATCH')
    points = [next(iter(group)) for group in offsets]
    require(all(first < second for first, second in zip(points, points[1:])), 'PARSER_WINDOW_FAULT_ROUTER_CURSOR_ORDER')

    old = value['old_owner_checks']
    require(isinstance(old, list) and len(old) == 3 and all(
        isinstance(row, dict) and row.get('status_http_status') == 200 and isinstance(row.get('status'), dict)
        and row['status'].get('ready') is False and row['status'].get('readiness_scope') == 'PARSER_STATE_SCOPE'
        and row.get('baseline_http_status') == row.get('bootstrap_http_status') == 503
        and isinstance(row.get('baseline'), dict) and row['baseline'].get('error') == 'CHAIN_NOT_READY'
        for row in old) and [row.get('phase') for row in old] == ['old_resumed', 'new_owner_advanced', 'fork_replacement'],
        'PARSER_WINDOW_FAULT_ROUTER_OLD_OWNER')
    return dict(scope=LOCAL_ROUTER_SCOPE, sha256=sha(canonical(value).encode()), topic_id=value['native_topic_id'],
                ready_observations=len(ready), revoked_observations=len(UNREADY_ROUTER_PHASES),
                next_offsets={phase: next(iter(offset)) for phase, offset in cursors.items()})


def pinned_digest(record, observed, independent):
    value = record.get(observed)
    return is_hex(value) and value == record.get(independent)


def independently_pinned_capture(window):
    return pinned_digest(window, 'capture_manifest_sha256', 'independent_capture_manifest_sha256')


def reference_block(reference, chain, owner):
    if not isinstance(reference, dict) or reference.get('owner_service') != owner:
        return None
    block = reference.get('block')
    if not isinstance(block, dict) or block.get('chain_key') != chain:
        return None
    return block


def successful_run(runs, name):
    outcome = runs.get(name)
    if (outcome is not None and outcome.get('status') == 'PASSED'
            and is_hex(outcome.get('report_sha256'))):
        return outcome
    return None


def evm_run(window, chain, artifacts):
    if 'go-parser-acceptance' not in artifacts:
        return None, 'EVM_REPLAY_EXECUTABLE_UNVERIFIED'
    if window is None or window.get('chain_key') != chain or window.get('restart_replayed') is not True:
        return None, 'EVM_WINDOW_UNVERIFIED'
    if not independently_pinned_capture(window):
        return None, 'EVM_CAPTURE_NOT_INDEPENDENTLY_PINNED'
    proof = window.get('independent_pool_state', {})
    reference = proof.get('reference')
    block = reference_block(reference, chain, 'chain-parser-go')
    if proof.get('status') != 'PASSED' or block is None or block != window.get('last'):
        return None, 'EVM_STATE_WINDOW_UNBOUND'
    if not pinned_digest(proof, 'evidence_sha256', 'independent_evidence_sha256'):
        return None, 'EVM_STATE_WITNESS_NOT_INDEPENDENTLY_PINNED'
    return dict(run=window['run'], case=window['case'], reference=reference,
                report_sha256=window['report_sha256'], capture_manifest_sha256=window['capture_manifest_sha256'],
                state_evidence_sha256=proof['evidence_sha256']), None


def solana_run(window, manifest, manifest_sha256, artifacts, *, handoff=False):
    from parser_stage1_solana_retained_pair import SCOPE, native_topic_id
    from parser_stage1_solana_sources import RAW_KAFKA_PAYLOADS_UNVERIFIED

    if 'rust-source-evidence' not in artifacts:
        return None, 'SOLANA_REPLAY_EXECUTABLE_UNVERIFIED'
    if window is None or window.get('chain_key') != SOLANA:
        return None, 'SOLANA_WINDOW_UNVERIFIED'
    if not independently_pinned_capture(window):
        return None, 'SOLANA_CAPTURE_NOT_INDEPENDENTLY_PINNED'
    if 'owner_kafka_topic_id' in window and window.get('deployed_owner_socket_bound') is not True:
        return None, 'SOLANA_DEPLOYED_OWNER_SOCKET_UNBOUND'
    build = window.get('recorded_capture_owner_build') or {}
    if (window.get('recorded_capture_owner_binding') != 'PINNED_CAPTURE_METADATA_MATCHES'
            or build.get('manifest_sha256') != manifest_sha256
            or build.get('source_commit') != manifest['source']['commit']
            or build.get('rust_parser_sha256') != manifest['artifacts']['rust-parser']['sha256']
            or build.get('rust_source_evidence_sha256') != artifacts['rust-source-evidence']):
        return None, 'SOLANA_CAPTURE_CANDIDATE_UNBOUND'
    # A local Yellowstone store also supplies a synthetic cursor. Strict replay
    # qualifies independently pinned normal PostgreSQL/Kafka owner captures.
    if (window.get('owner_journal_transport') != 'kafka' or window.get('owner_kafka_publications_verified') is not True
            or any(not is_hex(window.get(key)) or window[key] == '0' * 64
                   for key in ('owner_kafka_topic_sha256', 'owner_transport_approval_sha256'))):
        return None, 'SOLANA_KAFKA_OWNER_PUBLICATIONS_UNPROVEN'
    method = 'committed_scope_handoff' if handoff else 'committed_native_bank_pair'
    if (window.get('journal_publications_verified') is not True or not is_hex(window.get('journal_sha256'))
            or window.get('publication_observation') != method):
        return None, 'SOLANA_COMMITTED_JOURNAL_UNVERIFIED'
    mode = window.get('rpc_witness_mode')
    if mode != 'fresh' and (mode != 'retained' or window.get('retained_rpc_responses_bound') is not True):
        return None, 'SOLANA_FINALIZED_WITNESS_UNBOUND'
    approval_kind = 'handoff' if handoff else 'scope'
    if not pinned_digest(window, f'expected_{approval_kind}_sha256', f'independent_{approval_kind}_approval_sha256'):
        return None, 'SOLANA_SCOPE_APPROVAL_UNBOUND'
    if handoff:
        if (window.get('evidence_scope') != PARSER_HANDOFF_SCOPE or window.get('scope_handoff_verified') is not True
                or window.get('exact_scope_set') is not True):
            return None, 'SOLANA_HANDOFF_UNVERIFIED'
        block_keys = ('before', 'after')
        scopes = (window.get('before_scope_hash'), window.get('after_scope_hash'))
        if scopes[0] == scopes[1]:
            return None, 'SOLANA_HANDOFF_SCOPE_UNBOUND'
    else:
        if (window.get('parent_account_state_verified') is not True
                or window.get('independent_scope_list_verified') is not True):
            return None, 'SOLANA_PAIR_UNVERIFIED'
        block_keys = ('first', 'last')
        scopes = (window.get('scope_hash'),) * 2
    refs = window.get('snapshot_refs')
    if not isinstance(refs, list) or len(refs) != 2 or not all(map(is_hex, scopes)):
        return None, 'SOLANA_JOURNAL_REFERENCES_UNBOUND'
    for ref, block_key, scope in zip(refs, block_keys, scopes, strict=True):
        block = reference_block(ref, SOLANA, 'chain-parser-rust')
        if block is None or block != window.get(block_key) or ref.get('scope_hash') != scope:
            return None, 'SOLANA_JOURNAL_REFERENCES_UNBOUND'
    pair = window.get('retained_kafka_pair')
    if (not isinstance(pair, dict) or pair.get('scope') != SCOPE or pair.get('verdict') != 'PASS'
            or not all(is_hex(pair.get(key)) for key in ('approval_sha256', 'observation_sha256'))
            or pair.get('topic_sha256') != window['owner_kafka_topic_sha256'] or not native_topic_id(pair.get('topic_id'))
            or window.get('owner_kafka_topic_id', pair['topic_id']) != pair['topic_id']
            or not isinstance(pair.get('units'), list) or len(pair['units']) != 2
            or any(not isinstance(unit, dict) or unit.get('reference') != ref or not is_hex(unit.get('unit_sha256'))
                   for unit, ref in zip(pair['units'], refs, strict=True))):
        return None, 'SOLANA_RETAINED_KAFKA_PAIR_UNBOUND'
    if (pair.get('raw_kafka_payloads_verified') is not True
            or any(unit.get('commit_payload_sha256') != unit['unit_sha256'] for unit in pair['units'])):
        return None, RAW_KAFKA_PAYLOADS_UNVERIFIED
    return dict(run=window['run'], snapshot_refs=refs, scope_hash=scopes[-1],
                rpc_witness_mode=mode, journal_sha256=window['journal_sha256'],
                owner_kafka_topic_sha256=window['owner_kafka_topic_sha256'],
                owner_transport_approval_sha256=window['owner_transport_approval_sha256'],
                retained_kafka_pair=pair,
                publication_observation=window['publication_observation'],
                scope_approval_sha256=window[f'expected_{approval_kind}_sha256'],
                report_sha256=window['report_sha256'], capture_manifest_sha256=window['capture_manifest_sha256']), None


def bsc_run(outcome, artifacts):
    if 'go-source-evidence' not in artifacts:
        return None, 'BSC_AUDIT_EXECUTABLE_UNVERIFIED'
    if (outcome is None or outcome.get('evidence_scope') != BSC_OWNER_SCOPE
            or outcome.get('owner_receipt_verified') is not True):
        return None, 'BSC_COMMITTED_OWNER_SAMPLE_UNVERIFIED'
    if not independently_pinned_capture(outcome):
        return None, 'BSC_OWNER_CAPTURE_NOT_INDEPENDENTLY_PINNED'
    reference = outcome.get('reference')
    root = outcome.get('trust_root')
    if (reference_block(reference, 'evm:56', 'chain-parser-go') is None
            or not isinstance(root, str) or not root.startswith('0x') or not is_hex(root[2:])
            or not all(is_hex(outcome.get(key)) for key in ('expected_commit_id', 'owner_receipt_sha256'))):
        return None, 'BSC_COMMITTED_OWNER_SAMPLE_UNBOUND'
    return dict(run=outcome['run'], reference=reference, trust_root=root, expected_commit_id=outcome['expected_commit_id'],
                report_sha256=outcome['report_sha256'], capture_manifest_sha256=outcome['capture_manifest_sha256'],
                owner_receipt_sha256=outcome['owner_receipt_sha256']), None


def fault_run(outcome, artifacts):
    if not FAULT_ROLES <= artifacts.keys():
        return None, 'LOCAL_FAULT_EXECUTABLES_UNVERIFIED'
    if (outcome is None or outcome.get('evidence_scope') != PARSER_FAULT_SCOPE
            or outcome.get('execution') != 'LIVE_LOCAL_CONTROLLED'
            or outcome.get('local_controlled_sources') is not True):
        return None, 'LOCAL_FAULT_RUN_NOT_FRESH'
    digests = outcome.get('process_binaries_sha256')
    expected = {artifacts[role] for role in FAULT_ROLES}
    if not isinstance(digests, dict) or len(digests) != len(expected) or set(digests.values()) != expected:
        return None, 'LOCAL_FAULT_EXECUTABLES_UNBOUND'
    reference = outcome.get('final_reference')
    if reference_block(reference, 'evm:31337', 'chain-parser-go') is None:
        return None, 'LOCAL_FAULT_FINAL_REFERENCE_UNBOUND'
    router = outcome.get('router_consumption')
    if (not isinstance(router, dict) or router.get('scope') != LOCAL_ROUTER_SCOPE
            or not is_hex(router.get('sha256')) or not is_hex(router.get('topic_id'), 32)
            or router['topic_id'] == '0' * 32):
        return None, 'LOCAL_FAULT_ROUTER_CONSUMPTION_UNVERIFIED'
    return dict(run=outcome['run'], reference=reference, report_sha256=outcome['report_sha256'],
                process_roles={role: artifacts[role] for role in sorted(FAULT_ROLES)}, router_consumption=router), None


def qualifying_runs(names, outcomes, verify):
    qualified, rejected = [], []
    for name in sorted(set(names)):
        result, reason = verify(successful_run(outcomes, name))
        if result is None:
            rejected.append(dict(run=name, reason=reason))
        else:
            qualified.append(result)
    return dict(qualifying_runs=qualified, rejected_runs=rejected)


def verify_stage1_replay(evidence_gate, windows, supplemental, candidate, manifest_sha256, execution_artifacts):
    """Evaluate fresh verifier outputs after the caller rechecks its pinned build and executables.

    The manifest pin is over the original file bytes. The launcher checks it
    before and after execution; this function verifies the resulting role digests.
    """
    try:
        manifest = validate_build_manifest(candidate) if is_hex(manifest_sha256) else None
    except ValueError:
        manifest = None
    artifacts = {}
    if manifest is not None:
        for role, digest in execution_artifacts.items():
            if role in manifest['artifacts'] and digest == manifest['artifacts'][role]['sha256']:
                artifacts[role] = digest
    window_runs = {row['run']: row for row in windows}
    supplemental_runs = {row['run']: row for row in supplemental}
    unique_runs = (len(window_runs) == len(windows) and len(supplemental_runs) == len(supplemental)
                   and window_runs.keys().isdisjoint(supplemental_runs))
    gate_checks = evidence_gate['checks']

    evm = [
        dict(chain_key=row['chain_key'], planned_protocol=row['planned_protocol'],
             **qualifying_runs(row['qualifying_runs'], window_runs,
                               lambda window: evm_run(window, row['chain_key'], artifacts)))
        for row in sorted(evidence_gate['evm_states'], key=lambda row: (row['chain_key'], row['planned_protocol']))
    ]
    fixed_gate = evidence_gate['fixed_slipstream_regression']
    fixed_runs = set(fixed_gate['qualifying_runs']) if fixed_gate.get('case') == FIXED_SLIPSTREAM else set()
    fixed = [entry for row in evm if row['chain_key'] == BASE and row['planned_protocol'] == 'Slipstream'
             for entry in row['qualifying_runs'] if entry['case'] == FIXED_SLIPSTREAM and entry['run'] in fixed_runs]
    pairs = [
        dict(chain_key=SOLANA, planned_protocol=row['planned_protocol'],
             **qualifying_runs((entry['run'] for entry in row['qualifying_runs']), window_runs,
                               lambda window: solana_run(window, manifest, manifest_sha256, artifacts)))
        for row in sorted(evidence_gate['solana_pairs'], key=lambda row: row['planned_protocol'])
    ]
    pair_runs = {entry['run']: entry for row in pairs for entry in row['qualifying_runs']}
    handoffs = {row['run']: row for row in evidence_gate['solana_handoff_runs']}

    def verify_handoff(outcome):
        result, error = solana_run(outcome, manifest, manifest_sha256, artifacts, handoff=True)
        if error is not None:
            return None, error
        gate_row = handoffs[result['run']]
        same_scope = {name for name in gate_row['matching_pair_runs']
                      if name in pair_runs and pair_runs[name]['scope_hash'] == result['scope_hash']}
        if not same_scope or gate_row['after_scope_hash'] != result['scope_hash']:
            return None, 'SOLANA_HANDOFF_NO_CANDIDATE_PAIR_FOR_NEW_SCOPE'
        handoff_pair = result['retained_kafka_pair']
        matching = sorted(name for name in same_scope
                          if all(pair_runs[name]['retained_kafka_pair'][key] == handoff_pair[key]
                                 for key in ('topic_id', 'topic_sha256')))
        if not matching:
            return None, 'SOLANA_HANDOFF_NO_PAIR_ON_SAME_TOPIC'
        return dict(result, matching_pair_runs=matching), None

    handoff_results = qualifying_runs(handoffs, supplemental_runs, verify_handoff)
    bsc = qualifying_runs(evidence_gate['bsc_owner_capture_runs'], supplemental_runs,
                          lambda outcome: bsc_run(outcome, artifacts))
    faults = qualifying_runs((row['run'] for row in evidence_gate['live_local_fault_runs']), supplemental_runs,
                             lambda outcome: fault_run(outcome, artifacts))
    checks = dict(
        candidate_manifest=manifest is not None,
        candidate_execution_artifacts=REPLAY_ROLES <= artifacts.keys() and artifacts == execution_artifacts,
        unique_runs=unique_runs,
        launch_matrix=gate_checks.get('launch_matrix') is True
        and len(evm) == len({(row['chain_key'], row['planned_protocol']) for row in evm}) == 13
        and len(pairs) == len({row['planned_protocol'] for row in pairs}) == 3,
        requested_runs_succeeded=gate_checks.get('requested_runs_succeeded') is True,
        evm_state_and_restart=all(row['qualifying_runs'] for row in evm) and len(evm) == 13,
        fixed_slipstream_regression=bool(fixed),
        solana_bank_pairs=all(row['qualifying_runs'] for row in pairs) and len(pairs) == 3,
        solana_scope_handoff=bool(handoff_results['qualifying_runs']),
        bsc_committed_owner_sample=bool(bsc['qualifying_runs']),
        live_local_faults=bool(faults['qualifying_runs']),
    )
    return dict(
        version=1, scope='PARSER_STAGE1_CANDIDATE_REPLAY',
        verdict='PASS' if all(checks.values()) else 'INCONCLUSIVE',
        candidate_manifest_sha256=manifest_sha256 if manifest is not None else None,
        candidate_source=manifest['source'] if manifest is not None else None,
        verified_execution_artifacts=dict(sorted(artifacts.items())),
        checks=checks, missing_checks=[name for name, passed in checks.items() if not passed],
        qualifying_runs=dict(evm=evm, fixed_slipstream=fixed, solana=pairs, solana_handoffs=handoff_results,
                             bsc=bsc, local_faults=faults),
    )
