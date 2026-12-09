"""Exercise the failure and uncertainty boundaries of Parser field observations."""

import base64
import copy
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import sys
import threading
import time
from types import SimpleNamespace
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_evidence import report_capture, validate_policy
from parser_field_sampler import Sampler, SOL_FINALIZED, SOL_HEADER, collect, endpoint


def evm_hash(digit):
    return '0x' + digit * 64


def evm_block(number, block_id, parent, timestamp):
    return dict(number=hex(number), hash=evm_hash(block_id), parentHash=evm_hash(parent), timestamp=hex(timestamp))


def rpc_reply(value):
    return {'jsonrpc': '2.0', 'id': 1, 'result': value}


class EvidenceFixture:
    def __init__(self, *, solana=False):
        chain = 'solana:localnet' if solana else 'evm:8453'
        self.solana = solana
        self.wall_ms, self.offset = 1_760_000_001_000, 0
        self.policy_pin = 'a' * 64
        self.policy = dict(version=1, scope='LOCAL_CONTROLLED', chain_key=chain,
                           genesis_hash='5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d' if solana else evm_hash('0'),
                           confirmation_tag='finalized', parser_url_sha256='1' * 64, witness_url_sha256='2' * 64,
                           config_public_hash='3' * 64, config_release='test', assignment_version=2,
                           scope_hash='4' * 64, adapter_set_hash='5' * 64, sample_count=1, interval_ms=100,
                           max_sample_ms=1000, max_state_age_ms=5000, max_head_age_ms=5000, max_block_lag=2,
                           max_future_skew_ms=100, clock_uncertainty_ms=5, min_qualified_samples=1)
        self.status_path = {'path': f'/internal/chains/{chain}/status'}
        self.timestamp = self.wall_ms // 1000 - 1
        self.slot = 100
        self.reference = dict(block=dict(chain_key=chain, number_or_slot=self.slot,
                                         hash='11111111111111111111111111111111' if solana else evm_hash('1'),
                                         parent_hash=self.policy['genesis_hash'] if solana else evm_hash('2'),
                                         timestamp_ms=self.timestamp * 1000),
                              scope_hash=self.policy['scope_hash'], adapter_set_hash=self.policy['adapter_set_hash'],
                              owner_service='chain-parser-rust' if solana else 'chain-parser-go',
                              owner_assignment_version=2, canonical_epoch=1, online_generation=1,
                              journal_seq=1, writer_epoch=2, schema_version=1)

    def wire(self, call, body, status=200):
        record = dict(request=call, started_ms=self.offset, finished_ms=self.offset + 2,
                      started_unix_ms=self.wall_ms + self.offset, unix_ms=self.wall_ms + self.offset + 2,
                      status=status, failure=None)
        self.offset += 3
        return self.set_body(record, body)

    @staticmethod
    def set_body(record, body):
        record['body_base64'] = base64.b64encode(json.dumps(body).encode()).decode('ascii')
        return record

    def rpc(self, method, params, value):
        return self.wire(dict(method=method, params=params), rpc_reply(value))

    def bracket(self):
        expected = self.policy
        config = self.wire({'path': '/internal/config'},
                           dict(public_hash=expected['config_public_hash'], release=expected['config_release']))
        if self.solana:
            return dict(config=config, source_evidence=None, chain_id=None,
                        genesis=self.rpc('getGenesisHash', [], expected['genesis_hash']))
        source = self.wire({'path': self.status_path['path'].removesuffix('/status') + '/source-evidence'},
                           dict(confirmation_tag=expected['confirmation_tag'], confirmation_policy='CONFIGURED_PROVIDER_TAG'))
        chain = self.rpc('eth_chainId', [], '0x2105')
        genesis = self.rpc('eth_getBlockByNumber', ['0x0', False], evm_block(0, '0', '0', 1))
        return dict(config=config, source_evidence=source, chain_id=chain, genesis=genesis)

    def ready(self, reference=None):
        return dict(ready=True, readiness_scope='PARSER_STATE_SCOPE',
                    snapshot_ref=self.reference if reference is None else reference, history_gaps=[])

    def capture(self):
        opening = self.bracket()
        status = self.wire(self.status_path, self.ready())
        if self.solana:
            head_slot = self.rpc('getSlot', [SOL_FINALIZED], 150)
            block = self.reference['block']
            head = self.rpc('getBlock', [150, SOL_HEADER], dict(blockHeight=28, parentSlot=100,
                            blockhash=self.policy['genesis_hash'], previousBlockhash=block['hash'],
                            blockTime=self.timestamp + 1))
            anchor = self.rpc('getBlock', [100, SOL_HEADER], dict(blockHeight=27, parentSlot=99,
                              blockhash=block['hash'], previousBlockhash=block['parent_hash'],
                              blockTime=self.timestamp))
        else:
            head_slot = None
            head = self.rpc('eth_getBlockByNumber', [self.policy['confirmation_tag'], False],
                            evm_block(102, '4', '3', self.timestamp + 1))
            anchor = self.rpc('eth_getBlockByNumber', ['0x64', False], evm_block(100, '1', '2', self.timestamp))
        status_after = self.wire(self.status_path, self.ready())
        head_recheck = None
        if self.policy['confirmation_tag'] in ('latest', 'safe'):
            head_recheck = self.rpc('eth_getBlockByNumber', ['0x66', False], evm_block(102, '4', '3', self.timestamp + 1))
        return dict(version=1, policy_sha256=self.policy_pin, opening=opening,
                    samples=[dict(status=status, head_slot=head_slot, head=head, anchor=anchor, status_after=status_after,
                                  head_recheck=head_recheck)],
                    closing=self.bracket())

    def report(self, capture):
        return report_capture(self.policy, capture, self.policy_pin)

    def capture_ready_snapshots(self, *later_references):
        capture = self.capture()
        for reference in later_references:
            self.offset += self.policy['interval_ms']
            later = self.capture()
            second = later['samples'][0]
            for key in ('status', 'status_after'):
                self.set_body(second[key], self.ready(reference))
            capture['samples'].append(second)
            capture['closing'] = later['closing']
        self.policy['sample_count'] = len(capture['samples'])
        return capture


class ParserFieldEvidenceTests(unittest.TestCase):
    def test_solana_slots_and_block_height_are_distinct(self):
        fixture = EvidenceFixture(solana=True)
        report = fixture.report(fixture.capture())
        self.assertEqual(report['verdict'], 'PASS')
        self.assertEqual(report['samples'][0]['block_lag'], 1)
        self.assertEqual(report['samples'][0]['slot_lag'], 50)

    def test_solana_anchor_cannot_be_a_slot_skipped_by_its_head(self):
        fixture = EvidenceFixture(solana=True)
        capture = fixture.capture()
        block = fixture.reference['block']
        fixture.set_body(capture['samples'][0]['head'], rpc_reply(dict(blockHeight=28, parentSlot=99,
                         blockhash=fixture.policy['genesis_hash'], previousBlockhash=block['parent_hash'],
                         blockTime=fixture.timestamp + 1)))
        self.assertEqual(fixture.report(capture)['verdict'], 'INCONCLUSIVE')

    def test_conflicting_distant_finalized_anchor_requires_a_second_matching_ready_observation(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        sample = capture['samples'][0]
        fixture.set_body(sample['anchor'], rpc_reply(evm_block(100, '9', '2', fixture.timestamp)))
        self.assertEqual(fixture.report(capture)['counts']['FALSE_READY'], 1)
        newer = copy.deepcopy(fixture.reference)
        newer['journal_seq'] += 1
        newer['block']['number_or_slot'] += 1
        fixture.set_body(sample['status_after'], fixture.ready(newer))
        self.assertEqual(fixture.report(capture)['verdict'], 'INCONCLUSIVE')

    def test_wrong_finalized_parent_fails_even_after_the_owner_returns_a_good_successor(self):
        fixture = EvidenceFixture()
        later = dict(fixture.reference, journal_seq=2)
        capture = fixture.capture_ready_snapshots(later)
        accepted, sample = capture['samples']
        for observed in (accepted, sample):
            fixture.set_body(observed['anchor'], rpc_reply(evm_block(100, '9', '2', fixture.timestamp)))
            fixture.set_body(observed['head'], rpc_reply(evm_block(101, '4', '9', fixture.timestamp + 1)))
        valid = dict(fixture.reference, block=dict(fixture.reference['block'], hash=evm_hash('9')))
        for key in ('status', 'status_after'):
            fixture.set_body(accepted[key], fixture.ready(valid))
        successor = dict(later, journal_seq=3, block=dict(later['block'], number_or_slot=101,
                         hash=evm_hash('4'), parent_hash=evm_hash('9'), timestamp_ms=(fixture.timestamp + 1) * 1000))
        fixture.set_body(sample['status_after'], fixture.ready(successor))
        report = fixture.report(capture)
        self.assertEqual(report['counts']['QUALIFIED'], fixture.policy['min_qualified_samples'])
        self.assertEqual(report['counts']['FALSE_READY'], 1)
        self.assertEqual(report['samples'][1]['reason'], 'STATE_ANCHOR_CONFLICT')
        self.assertEqual(report['verdict'], 'FAIL')

    def test_wrong_solana_finalized_parent_fails_even_if_the_followup_is_unready(self):
        fixture = EvidenceFixture(solana=True)
        capture = fixture.capture()
        sample = capture['samples'][0]
        witness_parent = 'So11111111111111111111111111111111111111112'
        fixture.set_body(sample['anchor'], rpc_reply(dict(blockHeight=27, parentSlot=99, blockhash=witness_parent,
                         previousBlockhash=fixture.policy['genesis_hash'], blockTime=fixture.timestamp)))
        fixture.set_body(sample['head'], rpc_reply(dict(blockHeight=28, parentSlot=100,
                         blockhash=fixture.policy['genesis_hash'], previousBlockhash=witness_parent,
                         blockTime=fixture.timestamp + 1)))
        sample['status_after']['status'] = 503
        fixture.set_body(sample['status_after'], {'error': 'CHAIN_NOT_READY'})
        report = fixture.report(capture)
        self.assertFalse(report['samples'][0]['ready_after'])
        self.assertEqual(report['samples'][0]['reason'], 'STATE_ANCHOR_CONFLICT')
        self.assertEqual(report['verdict'], 'FAIL')

    def test_latest_or_safe_can_reorganize_before_the_confirming_read(self):
        for confirmation in ('latest', 'safe'):
            with self.subTest(confirmation=confirmation):
                fixture = EvidenceFixture()
                fixture.policy['confirmation_tag'] = confirmation
                capture = fixture.capture()
                sample = capture['samples'][0]
                head = evm_block(101, '4', '9', fixture.timestamp + 1)
                fixture.set_body(sample['anchor'], rpc_reply(evm_block(100, '9', '2', fixture.timestamp)))
                fixture.set_body(sample['head'], rpc_reply(head))
                sample['head_recheck']['request']['params'][0] = '0x65'
                fixture.set_body(sample['head_recheck'], rpc_reply(head))
                successor = dict(fixture.reference, journal_seq=2, block=dict(fixture.reference['block'],
                                 number_or_slot=101, hash=evm_hash('4'), parent_hash=evm_hash('9'),
                                 timestamp_ms=(fixture.timestamp + 1) * 1000))
                fixture.set_body(sample['status_after'], fixture.ready(successor))
                report = fixture.report(capture)
                self.assertEqual(report['counts']['FALSE_READY'], 0)
                self.assertEqual(report['samples'][0]['reason'], 'OWNER_REFERENCE_CHANGED')

    def test_wrong_assignment_ready_and_unready_are_distinguished(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        fixture.policy['assignment_version'] += 1
        self.assertEqual(fixture.report(capture)['counts']['FALSE_READY'], 1)
        sample = capture['samples'][0]
        fixture.set_body(sample['status'], {'ready': False, 'readiness_scope': 'PARSER_STATE_SCOPE'})
        sample['anchor'] = sample['status_after'] = None
        self.assertEqual(fixture.report(capture)['counts']['NOT_READY'], 1)

    def test_ready_recheck_cannot_regress_even_when_the_witness_is_unavailable(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        first = capture['samples'][0]
        fixture.set_body(first['anchor'], rpc_reply(None))
        earlier = copy.deepcopy(fixture.reference)
        earlier['writer_epoch'] -= 1
        fixture.set_body(first['status_after'], fixture.ready(earlier))
        report = fixture.report(capture)
        self.assertEqual(report['counts']['FALSE_READY'], 1)
        self.assertEqual(report['samples'][0]['fence_regression_observation'], 'status_after')

    def test_ready_recheck_same_height_must_match_independent_anchor(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        after = copy.deepcopy(fixture.reference)
        after['journal_seq'] += 1
        after['block']['hash'] = evm_hash('9')
        fixture.set_body(capture['samples'][0]['status_after'], fixture.ready(after))
        report = fixture.report(capture)
        self.assertEqual(report['verdict'], 'FAIL')
        self.assertEqual(report['samples'][0]['reason'], 'OWNER_RECHECK_ANCHOR_CONFLICT')

    def test_conflicting_full_reference_at_same_sequence_fails_across_samples(self):
        for next_writer in (2, 3):
            with self.subTest(next_writer=next_writer):
                fixture = EvidenceFixture()
                updated = dict(fixture.reference, writer_epoch=next_writer, online_generation=2)
                report = fixture.report(fixture.capture_ready_snapshots(updated))
                self.assertEqual(report['counts']['QUALIFIED'], 1)
                self.assertEqual(report['counts']['FALSE_READY'], 1)
                self.assertEqual(report['samples'][1]['reason'], 'WRITER_JOURNAL_REFERENCE_CONFLICT')
                self.assertEqual(report['samples'][1]['fence_regression_observation'], 'status')

    def test_new_writer_and_new_sequence_cannot_hide_durable_era_regression(self):
        for changes, reason in (({'canonical_epoch': 2}, 'CANONICAL_EPOCH_REGRESSION'),
                                ({'online_generation': 3, 'canonical_epoch': 4}, 'ONLINE_GENERATION_REGRESSION')):
            with self.subTest(changes=changes):
                fixture = EvidenceFixture()
                fixture.reference.update(canonical_epoch=3, online_generation=4)
                updated = dict(fixture.reference, writer_epoch=3, journal_seq=2)
                updated.update(changes)
                report = fixture.report(fixture.capture_ready_snapshots(updated))
                self.assertEqual(report['counts']['FALSE_READY'], 1)
                self.assertEqual(report['samples'][1]['reason'], reason)

    def test_reorg_can_keep_generation_and_following_writer_can_advance_it(self):
        fixture = EvidenceFixture()
        reorg = dict(fixture.reference, canonical_epoch=2, journal_seq=4)
        restarted = dict(reorg, writer_epoch=3, online_generation=2, journal_seq=7)
        capture = fixture.capture_ready_snapshots(reorg, restarted)
        fixture.policy['min_qualified_samples'] = 3
        report = fixture.report(capture)
        self.assertEqual(report['counts']['QUALIFIED'], 3)
        self.assertEqual(report['verdict'], 'PASS')

    def test_same_sequence_conflict_is_detected_without_a_witness(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        sample = capture['samples'][0]
        after = copy.deepcopy(fixture.reference)
        after['block']['hash'] = evm_hash('9')
        fixture.set_body(sample['status_after'], fixture.ready(after))
        fixture.set_body(sample['anchor'], rpc_reply(None))
        report = fixture.report(capture)
        self.assertEqual(report['verdict'], 'FAIL')
        self.assertEqual(report['samples'][0]['reason'], 'WRITER_JOURNAL_REFERENCE_CONFLICT')

    def test_progress_to_an_independently_observed_head_stays_qualified(self):
        fixture = EvidenceFixture()
        fixture.policy['confirmation_tag'] = 'safe'
        capture = fixture.capture()
        sample = capture['samples'][0]
        after = copy.deepcopy(fixture.reference)
        after['journal_seq'] += 1
        after['block'].update(number_or_slot=102, hash=evm_hash('4'), parent_hash=evm_hash('3'),
                              timestamp_ms=(fixture.timestamp + 1) * 1000)
        fixture.set_body(sample['status_after'], fixture.ready(after))
        self.assertEqual(fixture.report(capture)['verdict'], 'PASS')
        after['block']['parent_hash'] = evm_hash('8')
        fixture.set_body(sample['status_after'], fixture.ready(after))
        self.assertEqual(fixture.report(capture)['samples'][0]['reason'], 'OWNER_RECHECK_ANCHOR_CONFLICT')

    def test_progress_to_an_intermediate_height_requires_exact_additive_anchor(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        sample = capture['samples'][0]
        after = copy.deepcopy(fixture.reference)
        after['journal_seq'] += 1
        after['block'].update(number_or_slot=101, hash=evm_hash('3'), parent_hash=evm_hash('1'),
                              timestamp_ms=(fixture.timestamp + 1) * 1000)
        fixture.set_body(sample['status_after'], fixture.ready(after))
        self.assertEqual(fixture.report(capture)['samples'][0]['reason'], 'OWNER_RECHECK_ANCHOR_UNAVAILABLE')
        fixture.offset = sample['status_after']['finished_ms'] + 1
        sample['anchor_after'] = fixture.rpc('eth_getBlockByNumber', ['0x65', False],
                                              evm_block(101, '3', '1', fixture.timestamp + 1))
        capture['closing'] = fixture.bracket()
        self.assertEqual(fixture.report(capture)['verdict'], 'PASS')
        fixture.set_body(sample['anchor_after'], rpc_reply(evm_block(101, '3', '9', fixture.timestamp + 1)))
        self.assertEqual(fixture.report(capture)['samples'][0]['reason'], 'OWNER_RECHECK_WITNESS_CHAIN_CONFLICT')
        sample['anchor_after']['request']['params'][0] = '0x64'
        with self.assertRaisesRegex(ValueError, 'FIELD_WIRE_REQUEST'):
            fixture.report(capture)

    def test_clock_uncertainty_and_exact_on_chain_time(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        sample = capture['samples'][0]
        fixture.policy['clock_uncertainty_ms'] = 20
        fixture.policy['max_state_age_ms'] = sample['status']['unix_ms'] - fixture.timestamp * 1000
        self.assertEqual(fixture.report(capture)['verdict'], 'INCONCLUSIVE')
        ref = copy.deepcopy(fixture.reference)
        ref['block']['timestamp_ms'] += 1
        fixture.set_body(sample['status'], fixture.ready(ref))
        self.assertEqual(fixture.report(capture)['verdict'], 'FAIL')

    def test_second_ready_response_is_checked_for_staleness(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        sample = capture['samples'][0]
        fixture.policy['clock_uncertainty_ms'] = 0
        fixture.policy['max_state_age_ms'] = sample['status']['unix_ms'] - fixture.timestamp * 1000
        report = fixture.report(capture)
        self.assertEqual(report['samples'][0]['reason'], 'OWNER_RECHECK_STATE_STALE')

    def test_moving_evm_tag_requires_same_witness_head_after_anchor(self):
        fixture = EvidenceFixture()
        fixture.policy['confirmation_tag'] = 'safe'
        capture = fixture.capture()
        self.assertEqual(fixture.report(capture)['verdict'], 'PASS')
        sample = capture['samples'][0]
        fixture.set_body(sample['head_recheck'], rpc_reply(evm_block(102, '9', '3', fixture.timestamp + 1)))
        self.assertEqual(fixture.report(capture)['verdict'], 'INCONCLUSIVE')

    def test_exact_request_and_before_after_identity_are_required(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        fixture.set_body(capture['closing']['chain_id'], rpc_reply('0x1'))
        self.assertEqual(fixture.report(capture)['verdict'], 'INCONCLUSIVE')
        capture['samples'][0]['anchor']['request']['params'][0] = '0x65'
        with self.assertRaisesRegex(ValueError, 'FIELD_WIRE_REQUEST'):
            fixture.report(capture)

    def test_rpc_head_behind_and_disagreeing_witness_at_same_height_are_inconclusive(self):
        fixture = EvidenceFixture()
        capture = fixture.capture()
        sample = capture['samples'][0]
        fixture.set_body(sample['head'], rpc_reply(evm_block(100, '9', '2', fixture.timestamp)))
        self.assertEqual(fixture.report(capture)['verdict'], 'INCONCLUSIVE')
        fixture.set_body(sample['head'], rpc_reply(evm_block(99, '2', '3', fixture.timestamp)))
        sample['anchor'] = sample['status_after'] = None
        self.assertEqual(fixture.report(capture)['verdict'], 'INCONCLUSIVE')

    def test_out_of_bounds_collection_schedule_is_rejected(self):
        policy = EvidenceFixture().policy
        policy.update(sample_count=1000, interval_ms=60_000)
        with self.assertRaises(ValueError):
            validate_policy(policy)


class ParserFieldTransportTests(unittest.TestCase):
    def test_refuses_unpinned_url_and_embedded_credentials(self):
        url = 'https://user:password@independent.test'
        with self.assertRaises(ValueError):
            endpoint(url, sha256(url.encode()).hexdigest())
        with self.assertRaises(ValueError):
            endpoint('https://independent.test', '0' * 64)

    def test_field_policy_refuses_owner_operator_and_known_host_alias(self):
        policy = EvidenceFixture().policy
        policy['scope'] = 'FIELD'
        approval = dict(owner=['operator-a'], owner_hosts=['rollup.blastapi.io'], witness='operator-a')
        policy['source_operators'] = approval
        with self.assertRaisesRegex(ValueError, 'FIELD_SOURCE_OPERATOR_APPROVAL'):
            validate_policy(policy)
        approval['witness'] = 'operator-b'
        parser_url, witness_url = 'https://parser.test', 'https://rollup.alchemy.com/rpc'
        policy['parser_url_sha256'] = sha256(parser_url.encode()).hexdigest()
        policy['witness_url_sha256'] = sha256(witness_url.encode()).hexdigest()
        validate_policy(policy)
        with self.assertRaisesRegex(ValueError, 'separate from the approved owner sources'):
            collect(SimpleNamespace(parser_url=parser_url, parser_token_file=None, witness_url=witness_url), policy)

    def test_redirect_stops_at_origin_and_slow_response_has_a_deadline(self):
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, _format, *_args):
                pass

            def do_GET(self):
                if self.path == '/slow':
                    time.sleep(0.2)
                self.send_response(302)
                self.send_header('Location', '/never-requested')
                self.end_headers()

        with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
            origin = f'http://127.0.0.1:{server.server_port}'
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                fixture = EvidenceFixture()
                sampler = Sampler(fixture.policy, origin, origin, None)
                record, _ = sampler.owner_read('/redirect', time.monotonic() + 1)
                self.assertEqual(record['status'], 302)
                record, _ = sampler.owner_read('/slow', time.monotonic() + 0.025)
                self.assertEqual(record['failure'], 'IO')
                self.assertIsNone(record['status'])
            finally:
                server.shutdown()
                thread.join()
