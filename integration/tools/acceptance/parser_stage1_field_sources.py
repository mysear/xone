"""Reverify per-chain native source recovery against an independently pinned topology.

The stage plan references the existing native transition approvals plus an
independent facility and network inventory for the two observed endpoints.
Inventory IDs are canonical across providers/accounts and must be verified by
the approving operator from provider records for the observed time window.
An operator label, endpoint URL or previously generated PASS report cannot
substitute for an inventory or native transactional observations.
"""

from pathlib import Path

from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_router import approved_input
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_stage1_evm_body_sources import (RAW_JOURNAL_APPROVAL_VERSION, SCOPE as EVM_SCOPE,
                                           verify_stage1_evm_body_sources)
from parser_stage1_solana_sources import CHAIN as SOLANA, SCOPE as SOLANA_SCOPE, verify_stage1_solana_sources


PLAN_SCOPE = 'STAGE1_FIELD_SOURCE_EVIDENCE_APPROVAL'
SCOPE = 'STAGE1_FIELD_SOURCE_EVIDENCE'
TOPOLOGY_SCOPE = 'INDEPENDENT_CHAIN_SOURCE_TOPOLOGY'
DESIGN_SCOPE = 'independent_chain_source_failure_domains_and_recovery'
ROLES = ('primary', 'backup')
TIPS = ('primary', 'backup_first', 'backup_continued')
DOMAINS = ('control_plane_id', 'physical_zone_id', 'network_domain_id')


def read_topology(path, pin, chain):
    topology = pinned_json(path, pin, MAX_POLICY_BYTES)
    require(fields(topology, {'version', 'scope', 'chain_key', 'observation_unix_ms', 'sources'})
            and uint(topology['version'], 1, 1) and topology['scope'] == TOPOLOGY_SCOPE
            and topology['chain_key'] == chain and fields(topology['sources'], set(ROLES)),
            'STAGE1_FIELD_SOURCE_TOPOLOGY')
    start, end = interval(topology['observation_unix_ms'])
    require(start < end, 'STAGE1_FIELD_SOURCE_OBSERVATION_TIME')
    sources = topology['sources']
    for row in sources.values():
        require(fields(row, {'operator', 'endpoint_sha256', *DOMAINS})
                and digest(row['endpoint_sha256']) and row['endpoint_sha256'] != '0' * 64
                and all(matches(r'[a-z0-9][a-z0-9._:/-]{0,127}', row[key])
                        for key in ('operator', *DOMAINS)), 'STAGE1_FIELD_SOURCE_TOPOLOGY_ENDPOINT')
    require(all(sources['primary'][key] != sources['backup'][key] for key in sources['primary']),
            'STAGE1_FIELD_SOURCE_SHARED_DOMAIN')
    return sources, start, end


def interval(times):
    require(isinstance(times, list) and len(times) == 2 and uint(times[0], 1) and uint(times[1], times[0]),
            'STAGE1_FIELD_SOURCE_OBSERVATION_TIME')
    return times


def verify_source_chain(chain, entry, base, *, candidate, manifest_sha256, targets_sha256, targets, replay,
                        windows, evm_auditor, solana_auditor, output, timeout):
    require(fields(entry, {'transition', 'topology'}), 'STAGE1_FIELD_SOURCE_CHAIN_INPUTS')
    plan_path, plan_pin = approved_input(base, entry['transition'])
    plan = pinned_json(plan_path, plan_pin, MAX_POLICY_BYTES)
    topology_path, topology_pin = approved_input(base, entry['topology'])
    topology, opening, closing = read_topology(topology_path, topology_pin, chain)
    is_solana = chain == SOLANA
    scope, min_version, max_version = (SOLANA_SCOPE, 1, 1) if is_solana else (EVM_SCOPE, 2, RAW_JOURNAL_APPROVAL_VERSION)
    require(isinstance(plan, dict) and plan.get('scope') == scope and uint(plan.get('version'), min_version, max_version)
            and plan.get('chain_key') == chain and plan.get('manifest_sha256') == manifest_sha256
            and plan.get('targets_sha256') == targets_sha256 and fields(plan.get('sources'), set(ROLES)),
            'STAGE1_FIELD_SOURCE_TRANSITION_BINDING')
    endpoint_field = 'endpoint_sha256' if is_solana else 'provider_sha256'
    for role in ROLES:
        approved = plan['sources'][role]
        actual = topology[role]
        require(isinstance(approved, dict) and approved.get(endpoint_field) == actual['endpoint_sha256']
                and approved.get('operator') == actual['operator'], 'STAGE1_FIELD_SOURCE_TOPOLOGY_ENDPOINT')

    result = dict(transition_approval_sha256=plan_pin, topology_sha256=topology_pin)
    common = dict(candidate=candidate, manifest_sha256=manifest_sha256, targets_sha256=targets_sha256,
                  output=output, timeout=timeout)
    if is_solana:
        if solana_auditor is None:
            return dict(result, verdict='INCONCLUSIVE', reason='STAGE1_FIELD_SOURCE_SOLANA_AUDITOR_MISSING')
        transition = verify_stage1_solana_sources(plan_path, plan_pin, auditor=solana_auditor, replay=replay,
                                                  windows=windows, **common)
        build_bound = transition.get('manifest_sha256') == manifest_sha256
    else:
        if plan['version'] != RAW_JOURNAL_APPROVAL_VERSION:
            return dict(result, verdict='INCONCLUSIVE', reason='STAGE1_FIELD_SOURCE_EVM_RAW_JOURNAL_UNPROVEN')
        if evm_auditor is None:
            return dict(result, verdict='INCONCLUSIVE', reason='STAGE1_FIELD_SOURCE_EVM_AUDITOR_MISSING')
        transition = verify_stage1_evm_body_sources(plan_path, plan_pin, auditor=evm_auditor, targets=targets, **common)
        build_bound = (transition.get('recorded_owner_build_verified') is True
                       and transition.get('verifier_manifest_sha256') == manifest_sha256)
    if transition['verdict'] == 'INCONCLUSIVE':
        return dict(result, verdict='INCONCLUSIVE', reason=transition['reason'])
    require(transition['verdict'] == 'PASS' and transition['scope'] == scope and build_bound
            and transition['targets_sha256'] == targets_sha256 and transition['chain_key'] == chain,
            'STAGE1_FIELD_SOURCE_NATIVE_TRANSITION')
    if is_solana and transition.get('raw_kafka_payloads_verified') is not True:
        return dict(result, verdict='INCONCLUSIVE', reason='STAGE1_FIELD_SOURCE_SOLANA_RAW_JOURNAL_UNPROVEN')
    if not is_solana and transition.get('recorded_owner_accepted_sockets_verified') is not True:
        return dict(result, verdict='INCONCLUSIVE', reason='STAGE1_FIELD_SOURCE_EVM_OWNER_SOCKET_UNPROVEN')
    if not is_solana and (transition.get('raw_journal_units_verified') is not True
                          or not digest(transition.get('raw_journal_unit_verifier_sha256'))):
        return dict(result, verdict='INCONCLUSIVE', reason='STAGE1_FIELD_SOURCE_EVM_RAW_JOURNAL_UNPROVEN')
    tips = transition['checkpoints']
    for role in TIPS:
        expected = topology['primary' if role == 'primary' else 'backup']['endpoint_sha256']
        tip = tips[role]
        native = tip['endpoint_sha256'] if is_solana else tip['source']['provider_sha256']
        start, end = interval(tip['observation_unix_ms'])
        require(expected == native and opening <= start <= end <= closing,
                'STAGE1_FIELD_SOURCE_TOPOLOGY_CORRIDOR')
    return dict(result, verdict='PASS', topic_id=tips['primary']['topic_id'], native_transition=transition,
                source_endpoints=[{key: topology[role][key] for key in ('operator', 'endpoint_sha256')} for role in ROLES],
                journal_sequences=[tips[role]['reference']['journal_seq'] for role in TIPS],
                topology_observation_unix_ms=[opening, closing])


def verify_field_sources(approval_path, pin, *, candidate, manifest_sha256, targets_sha256, targets, replay, windows,
                         evm_auditor, solana_auditor, output, timeout):
    result = dict(version=1, scope=SCOPE, manifest_sha256=manifest_sha256, targets_sha256=targets_sha256,
                  approval_sha256=pin, missing_chains=sorted(targets))
    if approval_path is None:
        return dict(result, verdict='NOT_EVALUATED', chains={})
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, pin, MAX_POLICY_BYTES)
    require(fields(approval, {'version', 'scope', 'manifest_sha256', 'targets_sha256', 'chains'})
            and uint(approval['version'], 1, 1) and approval['scope'] == PLAN_SCOPE
            and approval['manifest_sha256'] == manifest_sha256 and approval['targets_sha256'] == targets_sha256
            and isinstance(approval['chains'], dict) and approval['chains']
            and approval['chains'].keys() <= targets.keys(), 'STAGE1_FIELD_SOURCE_APPROVAL')
    output.mkdir(mode=0o700)
    rows = {}
    for chain, entry in sorted(approval['chains'].items()):
        try:
            rows[chain] = verify_source_chain(chain, entry, approval_path.parent, candidate=candidate,
                                              manifest_sha256=manifest_sha256, targets_sha256=targets_sha256,
                                              targets=targets, replay=replay, windows=windows, evm_auditor=evm_auditor,
                                              solana_auditor=solana_auditor, output=output / chain.replace(':', '-'),
                                              timeout=timeout)
        except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
            reason = str(error)
            rows[chain] = dict(verdict='INVALID_ARTIFACT',
                               reason=reason if reason.startswith('STAGE1_FIELD_SOURCE_') else
                               'STAGE1_FIELD_SOURCE_CHAIN_EVIDENCE_REJECTED')
    missing = sorted(chain for chain in targets if chain not in rows or rows[chain]['verdict'] != 'PASS')
    verdict = 'INCONCLUSIVE' if missing else 'PASS'
    if any(row['verdict'] == 'INVALID_ARTIFACT' for row in rows.values()):
        verdict = 'INVALID_ARTIFACT'
    return dict(result, verdict=verdict, missing_chains=missing, chains=rows)
