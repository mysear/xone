from base64 import b64encode
from hashlib import sha256
import json
from pathlib import Path
import sys
import unittest


sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import parser_stage1_replay as replay
from test_parser_build_manifest import manifest


TARGETS = Path(__file__).resolve().parents[3] / 'config/chain-targets.json'
PIN = 'a' * 64
STATE_PIN = 'b' * 64
REPORT = 'c' * 64
APPROVAL = 'd' * 64
JOURNAL = 'e' * 64
SCOPE = 'f' * 64
TOPIC = '1' * 32


def reference(chain, number, *, scope=SCOPE):
    owner = 'chain-parser-rust' if chain == replay.SOLANA else 'chain-parser-go'
    return dict(owner_service=owner, scope_hash=scope, journal_seq=number,
                block=dict(chain_key=chain, number_or_slot=number))


class Stage1CandidateReplayTests(unittest.TestCase):
    def setUp(self):
        self.candidate = manifest()
        self.artifacts = {role: self.candidate['artifacts'][role]['sha256'] for role in replay.REPLAY_ROLES}
        self.gate = dict(checks=dict(launch_matrix=True, requested_runs_succeeded=True),
                         evm_states=[], solana_pairs=[], solana_handoff_runs=[], bsc_owner_capture_runs=['bsc'],
                         live_local_fault_runs=[dict(run='fault')])
        self.windows = []
        targets = json.loads(TARGETS.read_text())['targets']
        for target in targets.values():
            chain = target['chain_key']
            for protocol in target['planned_protocols']:
                run = f'{chain}-{protocol}'
                row = dict(chain_key=chain, planned_protocol=protocol)
                if chain == replay.SOLANA:
                    self.gate['solana_pairs'].append(dict(row, qualifying_runs=[dict(run=run)]))
                    self.windows.append(self.solana(run))
                else:
                    fixed = chain == replay.BASE and protocol == 'Slipstream'
                    self.gate['evm_states'].append(dict(row, qualifying_runs=[run]))
                    self.windows.append(self.evm(run, chain, replay.FIXED_SLIPSTREAM if fixed else protocol))
                    if fixed:
                        self.gate['fixed_slipstream_regression'] = dict(
                            case=replay.FIXED_SLIPSTREAM, qualifying_runs=[run])
        handoff = self.solana('handoff', handoff=True)
        self.gate['solana_handoff_runs'].append(dict(run='handoff', after_scope_hash=SCOPE, matching_pair_runs=[
            self.gate['solana_pairs'][0]['qualifying_runs'][0]['run'],
        ]))
        self.supplemental = [
            handoff,
            dict(run='bsc', status='PASSED', evidence_scope=replay.BSC_OWNER_SCOPE, owner_receipt_verified=True,
                 reference=reference('evm:56', 200), trust_root='0x' + STATE_PIN,
                 expected_commit_id=APPROVAL, report_sha256=REPORT, capture_manifest_sha256=STATE_PIN,
                 independent_capture_manifest_sha256=STATE_PIN, owner_receipt_sha256=JOURNAL),
            dict(run='fault', status='PASSED', evidence_scope=replay.PARSER_FAULT_SCOPE,
                 execution='LIVE_LOCAL_CONTROLLED', local_controlled_sources=True,
                 report_sha256=REPORT, final_reference=reference('evm:31337', 108),
                 router_consumption=dict(scope=replay.LOCAL_ROUTER_SCOPE, sha256=STATE_PIN, topic_id=TOPIC),
                 process_binaries_sha256={f'/isolated/{role}': self.artifacts[role] for role in replay.FAULT_ROLES}),
        ]

    def evm(self, run, chain, case):
        ref = reference(chain, 200)
        return dict(run=run, chain_key=chain, status='PASSED', case=case, last=ref['block'], restart_replayed=True,
                    report_sha256=REPORT, capture_manifest_sha256=PIN, independent_capture_manifest_sha256=PIN,
                    independent_pool_state=dict(status='PASSED', reference=ref, evidence_sha256=STATE_PIN,
                                                independent_evidence_sha256=STATE_PIN))

    def solana(self, run, *, handoff=False):
        first_scope = STATE_PIN if handoff else SCOPE
        first, last = reference(replay.SOLANA, 200, scope=first_scope), reference(replay.SOLANA, 201)
        record = dict(
            run=run, chain_key=replay.SOLANA, status='PASSED', report_sha256=REPORT, capture_manifest_sha256=PIN,
            independent_capture_manifest_sha256=PIN, journal_publications_verified=True, journal_sha256=JOURNAL,
            owner_journal_transport='kafka', owner_kafka_publications_verified=True,
            owner_kafka_topic_sha256=JOURNAL, owner_transport_approval_sha256=APPROVAL,
            retained_kafka_pair=dict(verdict='PASS', scope='STAGE1_SOLANA_KAFKA_PAIR', approval_sha256=APPROVAL,
                                     observation_sha256=REPORT, topic_id='1' * 32, topic_sha256=JOURNAL,
                                     raw_kafka_payloads_verified=True, units=[
                                         dict(reference=ref, unit_sha256=JOURNAL, commit_payload_sha256=JOURNAL)
                                         for ref in (first, last)]),
            rpc_witness_mode='retained', retained_rpc_responses_bound=True, snapshot_refs=[first, last],
            recorded_capture_owner_binding='PINNED_CAPTURE_METADATA_MATCHES',
            recorded_capture_owner_build=dict(
                manifest_sha256=PIN, source_commit=self.candidate['source']['commit'],
                rust_parser_sha256=self.candidate['artifacts']['rust-parser']['sha256'],
                rust_source_evidence_sha256=self.artifacts['rust-source-evidence']),
        )
        if handoff:
            return dict(record, evidence_scope=replay.PARSER_HANDOFF_SCOPE, scope_handoff_verified=True,
                        exact_scope_set=True, before=first['block'], after=last['block'],
                        before_scope_hash=first_scope, after_scope_hash=SCOPE,
                        publication_observation='committed_scope_handoff',
                        expected_handoff_sha256=APPROVAL, independent_handoff_approval_sha256=APPROVAL)
        return dict(record, parent_account_state_verified=True, independent_scope_list_verified=True,
                    first=first['block'], last=last['block'], scope_hash=SCOPE,
                    publication_observation='committed_native_bank_pair',
                    expected_scope_sha256=APPROVAL, independent_scope_approval_sha256=APPROVAL)

    def report(self):
        return replay.verify_stage1_replay(self.gate, self.windows, self.supplemental,
                                           self.candidate, PIN, self.artifacts)

    def test_all_qualified_rows_keep_their_exact_inputs(self):
        result = self.report()
        self.assertEqual(result['verdict'], 'PASS')
        self.assertEqual(result['missing_checks'], [])
        runs = result['qualifying_runs']
        self.assertEqual(len(runs['evm']), 13)
        self.assertEqual(len(runs['solana']), 3)
        self.assertEqual(runs['fixed_slipstream'][0]['case'], replay.FIXED_SLIPSTREAM)
        handoff, = runs['solana_handoffs']['qualifying_runs']
        self.assertEqual(handoff['journal_sha256'], JOURNAL)
        self.assertEqual(handoff['snapshot_refs'], self.supplemental[0]['snapshot_refs'])
        self.assertEqual(handoff['matching_pair_runs'], self.gate['solana_handoff_runs'][0]['matching_pair_runs'])
        self.assertEqual(runs['bsc']['qualifying_runs'][0]['expected_commit_id'], APPROVAL)
        self.assertEqual(runs['local_faults']['qualifying_runs'][0]['process_roles'],
                         {role: self.artifacts[role] for role in replay.FAULT_ROLES})

    def test_active_slipstream_cannot_replace_missing_fixed_capture_pin(self):
        fixed = next(row for row in self.windows if row.get('case') == replay.FIXED_SLIPSTREAM)
        fixed.pop('independent_capture_manifest_sha256')
        active = self.evm('active', replay.BASE, 'slipstream-active-history-follow')
        self.windows.append(active)
        row = next(row for row in self.gate['evm_states'] if row['planned_protocol'] == 'Slipstream')
        row['qualifying_runs'].append(active['run'])
        result = self.report()
        self.assertEqual(result['missing_checks'], ['fixed_slipstream_regression'])
        self.assertTrue(result['checks']['evm_state_and_restart'])
        self.assertEqual(result['qualifying_runs']['fixed_slipstream'], [])

    def test_independent_evm_state_pin_is_required(self):
        row = next(row for row in self.windows if row['chain_key'] == 'evm:1')
        row['independent_pool_state']['independent_evidence_sha256'] = '0' * 64
        result = self.report()
        self.assertFalse(result['checks']['evm_state_and_restart'])
        rejected = [entry for row in result['qualifying_runs']['evm'] for entry in row['rejected_runs']]
        self.assertEqual(rejected, [dict(run=row['run'], reason='EVM_STATE_WITNESS_NOT_INDEPENDENTLY_PINNED')])

    def test_solana_candidate_label_cannot_override_a_different_digest(self):
        pair_run = self.gate['solana_handoff_runs'][0]['matching_pair_runs'][0]
        pair = next(window for window in self.windows if window['run'] == pair_run)
        pair['recorded_capture_owner_build']['rust_parser_sha256'] = JOURNAL
        result = self.report()
        self.assertFalse(result['checks']['solana_bank_pairs'])
        self.assertEqual(result['qualifying_runs']['solana_handoffs']['rejected_runs'],
                         [dict(run='handoff', reason='SOLANA_HANDOFF_NO_CANDIDATE_PAIR_FOR_NEW_SCOPE')])
        rejected = [entry for row in result['qualifying_runs']['solana'] for entry in row['rejected_runs']]
        self.assertEqual(rejected, [dict(run=pair_run, reason='SOLANA_CAPTURE_CANDIDATE_UNBOUND')])

    def test_deployed_owner_requires_the_accepted_socket_binding(self):
        run = self.gate['solana_handoff_runs'][0]['matching_pair_runs'][0]
        pair = next(window for window in self.windows if window['run'] == run)
        pair['owner_kafka_topic_id'] = pair['retained_kafka_pair']['topic_id']
        pair['deployed_owner_socket_bound'] = False
        result = self.report()
        rejected = [entry for row in result['qualifying_runs']['solana'] for entry in row['rejected_runs']]
        self.assertEqual(rejected, [dict(run=run, reason='SOLANA_DEPLOYED_OWNER_SOCKET_UNBOUND')])
        pair['deployed_owner_socket_bound'] = True
        self.assertEqual(self.report()['verdict'], 'PASS')

    def test_deployed_owner_topic_must_match_retained_units(self):
        handoff = self.supplemental[0]
        handoff.update(deployed_owner_socket_bound=True, owner_kafka_topic_id='2' * 32)
        result = self.report()
        self.assertEqual(result['missing_checks'], ['solana_scope_handoff'])
        self.assertEqual(result['qualifying_runs']['solana_handoffs']['rejected_runs'],
                         [dict(run='handoff', reason='SOLANA_RETAINED_KAFKA_PAIR_UNBOUND')])

    def test_handoff_rejects_recreated_topic_or_changed_topic_name(self):
        for topic_id, topic_sha256 in [('2' * 32, JOURNAL), (TOPIC, REPORT)]:
            with self.subTest(topic_id=topic_id, topic_sha256=topic_sha256):
                handoff = self.supplemental[0]
                handoff['owner_kafka_topic_sha256'] = topic_sha256
                handoff['retained_kafka_pair'].update(topic_id=topic_id, topic_sha256=topic_sha256)
                result = self.report()
                self.assertEqual(result['missing_checks'], ['solana_scope_handoff'])
                self.assertEqual(result['qualifying_runs']['solana_handoffs']['rejected_runs'],
                                 [dict(run='handoff', reason='SOLANA_HANDOFF_NO_PAIR_ON_SAME_TOPIC')])

    def test_handoff_only_keeps_candidates_on_same_topic(self):
        matching = self.gate['solana_handoff_runs'][0]['matching_pair_runs']
        original, = matching
        other = self.solana('recreated')
        other['retained_kafka_pair']['topic_id'] = '2' * 32
        self.windows.append(other)
        self.gate['solana_pairs'][0]['qualifying_runs'].append(dict(run=other['run']))
        matching.append(other['run'])
        result = self.report()
        self.assertEqual(result['verdict'], 'PASS')
        handoff, = result['qualifying_runs']['solana_handoffs']['qualifying_runs']
        self.assertEqual(handoff['matching_pair_runs'], [original])

    def test_strict_handoff_requires_the_committed_route_and_raw_journal_digest(self):
        handoff = self.supplemental[0]
        handoff['publication_observation'] = 'live_baseline'
        self.assertFalse(self.report()['checks']['solana_scope_handoff'])
        handoff['publication_observation'] = 'committed_scope_handoff'
        handoff['journal_sha256'] = None
        result = self.report()
        self.assertFalse(result['checks']['solana_scope_handoff'])
        self.assertEqual(result['qualifying_runs']['solana_handoffs']['rejected_runs'],
                         [dict(run='handoff', reason='SOLANA_COMMITTED_JOURNAL_UNVERIFIED')])

    def test_owner_report_alone_cannot_pass_strict_replay(self):
        self.supplemental[0].pop('retained_kafka_pair')
        result = self.report()
        self.assertFalse(result['checks']['solana_scope_handoff'])
        self.assertEqual(result['qualifying_runs']['solana_handoffs']['rejected_runs'],
                         [dict(run='handoff', reason='SOLANA_RETAINED_KAFKA_PAIR_UNBOUND')])

    def test_legacy_pair_and_handoff_without_exact_commit_payload_cannot_seal(self):
        reason = 'SOLANA_RETAINED_KAFKA_PAYLOADS_UNVERIFIED'
        run = self.gate['solana_handoff_runs'][0]['matching_pair_runs'][0]
        pair = next(window['retained_kafka_pair'] for window in self.windows if window['run'] == run)
        pair['raw_kafka_payloads_verified'] = False
        result = self.report()
        self.assertFalse(result['checks']['solana_bank_pairs'])
        self.assertEqual([entry for row in result['qualifying_runs']['solana'] for entry in row['rejected_runs']],
                         [dict(run=run, reason=reason)])

        pair['raw_kafka_payloads_verified'] = True
        self.supplemental[0]['retained_kafka_pair']['units'][-1]['commit_payload_sha256'] = '9' * 64
        result = self.report()
        self.assertFalse(result['checks']['solana_scope_handoff'])
        self.assertEqual(result['qualifying_runs']['solana_handoffs']['rejected_runs'],
                         [dict(run='handoff', reason=reason)])

    def test_local_owner_cursor_and_unpinned_topic_cannot_promote_a_verified_archive(self):
        run = self.gate['solana_handoff_runs'][0]['matching_pair_runs'][0]
        pair = next(window for window in self.windows if window['run'] == run)
        positives = {key: pair[key] for key in ('owner_journal_transport', 'owner_kafka_topic_sha256',
                                                'owner_transport_approval_sha256', 'owner_kafka_publications_verified')}
        for key, value in (('owner_journal_transport', 'http-development'), ('owner_kafka_topic_sha256', None),
                           ('owner_transport_approval_sha256', '0' * 64), ('owner_kafka_publications_verified', False)):
            with self.subTest(key=key):
                pair.update(positives, **{key: value})
                result = self.report()
                self.assertFalse(result['checks']['solana_bank_pairs'])
                rejected = [entry for row in result['qualifying_runs']['solana'] for entry in row['rejected_runs']]
                self.assertEqual(rejected, [dict(run=run, reason='SOLANA_KAFKA_OWNER_PUBLICATIONS_UNPROVEN')])

    def test_retained_fault_and_bare_bsc_signature_cannot_qualify(self):
        self.supplemental[1]['evidence_scope'] = 'OFFLINE_PARLIA_OWNER_FINALITY'
        self.supplemental[2]['execution'] = 'NOT_RUN'
        result = self.report()
        self.assertFalse(result['checks']['bsc_committed_owner_sample'])
        self.assertFalse(result['checks']['live_local_faults'])

    def test_local_fault_requires_verified_router_consumption(self):
        self.supplemental[2].pop('router_consumption')
        result = self.report()
        self.assertFalse(result['checks']['live_local_faults'])
        self.assertEqual(result['qualifying_runs']['local_faults']['rejected_runs'],
                         [dict(run='fault', reason='LOCAL_FAULT_ROUTER_CONSUMPTION_UNVERIFIED')])

    def test_bsc_roots_do_not_replace_an_independent_capture_pin(self):
        self.supplemental[1].pop('independent_capture_manifest_sha256')
        result = self.report()
        self.assertFalse(result['checks']['bsc_committed_owner_sample'])
        self.assertEqual(result['qualifying_runs']['bsc']['rejected_runs'],
                         [dict(run='bsc', reason='BSC_OWNER_CAPTURE_NOT_INDEPENDENTLY_PINNED')])

    def test_executable_digest_from_another_run_cannot_qualify(self):
        self.artifacts['go-parser'] = JOURNAL
        result = self.report()
        self.assertFalse(result['checks']['candidate_execution_artifacts'])
        self.assertFalse(result['checks']['live_local_faults'])
        self.assertNotIn('go-parser', result['verified_execution_artifacts'])


class LocalFaultRouterEvidenceTests(unittest.TestCase):
    @staticmethod
    def observation(router, phase, body, status=200):
        raw = json.dumps(body).encode()
        return dict(router=router, phase=phase,
                    wire=dict(method='GET', path='/internal/chains/evm:31337/replica-evidence', http_status=status,
                              started_unix_ns=10, finished_unix_ns=20, body_sha256=sha256(raw).hexdigest(),
                              body_base64=b64encode(raw).decode(), body=body))

    def setUp(self):
        heights = dict(before_fault=102, same_disk_recovery=106, promoted=107, old_resumed=107,
                       new_owner_advanced=108, cold_router_restart=108, fork_replacement=109)
        self.references = {phase: reference('evm:31337', height) for phase, height in heights.items()}
        observations = []
        privacy = {}
        for router in ('router1', 'router2'):
            for phase, ref in self.references.items():
                observations.append(self.observation(router, phase,
                    dict(version=2, chain_key='evm:31337', ready=True, readiness_scope='LOCAL_QUOTE_SCOPE',
                         reference=ref, topic_id=TOPIC, cursor=dict(topic='canonical.evm-31337.v1',
                                                                     partition=0, offset=heights[phase]))))
            privacy[router] = dict(no_bearer_http_status=401, wrong_bearer_http_status=401, public_http_status=404,
                                   wrong_hostname_verify_code=62, missing_certificate_tls_reason='TLSV13_ALERT_CERTIFICATE_REQUIRED')
        for router, phase in (('router1', 'cold_fenced_source'), ('router1', 'source_revoked'),
                              ('router2', 'source_revoked'), ('router1', 'fork_revoked'), ('router2', 'fork_revoked')):
            observations.append(self.observation(router, phase, dict(error='CHAIN_NOT_READY'), 503))
        self.evidence = dict(scope=replay.LOCAL_ROUTER_SCOPE, transport='kafka', private_listener='LOCAL_MTLS',
                             native_topic_id=TOPIC, router_checks=privacy, observations=observations,
                             old_owner_checks=[dict(phase=phase, status_http_status=200,
                                                    status=dict(ready=False, readiness_scope='PARSER_STATE_SCOPE'),
                                                    baseline_http_status=503, baseline=dict(error='CHAIN_NOT_READY'),
                                                    bootstrap_http_status=503)
                                               for phase in ('old_resumed', 'new_owner_advanced', 'fork_replacement')])

    def test_verifies_private_cold_start_and_both_replica_positions(self):
        result = replay.local_router_consumption(self.evidence, self.references)
        self.assertEqual(result['ready_observations'], 14)
        self.assertEqual(result['revoked_observations'], 5)
        self.assertEqual(result['next_offsets']['cold_router_restart'], 108)
        index = next(i for i, item in enumerate(self.evidence['observations'])
                     if item['router'] == 'router2' and item['phase'] == 'cold_router_restart')
        body = self.evidence['observations'][index]['wire']['body']
        body['cursor']['offset'] += 1
        self.evidence['observations'][index] = self.observation('router2', 'cold_router_restart', body)
        with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_FAULT_ROUTER_CURSOR_MISMATCH'):
            replay.local_router_consumption(self.evidence, self.references)

    def test_rejects_modified_raw_observations(self):
        wire = self.evidence['observations'][0]['wire']
        wire['body']['cursor']['offset'] += 1
        with self.assertRaisesRegex(ValueError, 'PARSER_WINDOW_FAULT_ROUTER_WIRE'):
            replay.local_router_consumption(self.evidence, self.references)
