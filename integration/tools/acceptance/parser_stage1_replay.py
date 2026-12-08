"""Bind Stage 1 verification runs to a single independently pinned candidate."""

from parser_build_manifest import is_hex, validate_build_manifest


SOLANA = 'solana:mainnet-beta'
BASE = 'evm:8453'
FIXED_SLIPSTREAM = 'slipstream-swaps-follow'
BSC_OWNER_SCOPE = 'BSC_PARLIA_COMMITTED_OWNER_SAMPLE'
PARSER_HANDOFF_SCOPE = 'PARSER_ONLY_FROZEN_BANK_SCOPE_HANDOFF_WITH_FINALIZED_RPC_RECEIPT_WITNESSES'
PARSER_FAULT_SCOPE = 'PARSER_STATE_READINESS_AND_FENCING'
FAULT_ROLES = {'go-parser', 'rust-fixture-parser', 'dex-router'}
REPLAY_ROLES = FAULT_ROLES | {'go-parser-acceptance', 'go-source-evidence', 'rust-source-evidence'}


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

    if 'rust-source-evidence' not in artifacts:
        return None, 'SOLANA_REPLAY_EXECUTABLE_UNVERIFIED'
    if window is None or window.get('chain_key') != SOLANA:
        return None, 'SOLANA_WINDOW_UNVERIFIED'
    if not independently_pinned_capture(window):
        return None, 'SOLANA_CAPTURE_NOT_INDEPENDENTLY_PINNED'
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
            or not isinstance(pair.get('units'), list) or len(pair['units']) != 2
            or any(not isinstance(unit, dict) or unit.get('reference') != ref or not is_hex(unit.get('unit_sha256'))
                   for unit, ref in zip(pair['units'], refs, strict=True))):
        return None, 'SOLANA_RETAINED_KAFKA_PAIR_UNBOUND'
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
    return dict(run=outcome['run'], reference=reference, report_sha256=outcome['report_sha256'],
                process_roles={role: artifacts[role] for role in sorted(FAULT_ROLES)}), None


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
    pair_scopes = {entry['run']: entry['scope_hash'] for row in pairs for entry in row['qualifying_runs']}
    handoffs = {row['run']: row for row in evidence_gate['solana_handoff_runs']}

    def verify_handoff(outcome):
        result, error = solana_run(outcome, manifest, manifest_sha256, artifacts, handoff=True)
        if error is not None:
            return None, error
        gate_row = handoffs[result['run']]
        matching = sorted({name for name in gate_row['matching_pair_runs']
                           if pair_scopes.get(name) == result['scope_hash']})
        if not matching or gate_row['after_scope_hash'] != result['scope_hash']:
            return None, 'SOLANA_HANDOFF_NO_CANDIDATE_PAIR_FOR_NEW_SCOPE'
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
