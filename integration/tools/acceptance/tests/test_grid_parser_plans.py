"""Unit checks for the process transcript after independent MPT verification."""
from copy import deepcopy
from hashlib import sha256
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from grid_parser_plans import check_factory, check_process_quote, check_supplement, process_probes
import grid_parser_process as process
import grid_parity
from test_grid_commitment import rehash


class ProbeInventoryTest(unittest.TestCase):
    def test_live_probe_cannot_use_an_older_split_order_with_the_same_outer_policy(self):
        limits = dict(policyVersion='quote-search-policy/219',
                      splitEvaluationPolicy='RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39')
        row = dict(response=dict(searchPolicyLimits=limits))
        for split in ('RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38', None):
            old = dict(policyVersion=limits['policyVersion'])
            if split:
                old['splitEvaluationPolicy'] = split
            probe = dict(reply=dict(body=dict(searchPolicyLimits=old)))
            with self.subTest(split=split), self.assertRaisesRegex(ValueError, 'policy'):
                check_process_quote(probe, row, dict(archive_id='case'), {}, set())

    def test_only_explicit_partial_reports_can_omit_exact_out(self):
        report = dict(quote_request='request', quote='reply', process_reverse_exact_in={'side': 'reverse'})
        first = dict(request='request', reply='reply')
        self.assertEqual(process_probes(report, True), (first, None, report['process_reverse_exact_in'], None))
        with self.assertRaisesRegex(ValueError, 'ExactOut'):
            process_probes(report, False)
        for bad in ([], [{}], [{}, {}, {}], [None, None], {'0': {}, '1': {}}):
            with self.subTest(bad=bad), self.assertRaisesRegex(ValueError, 'ExactOut'):
                process_probes(dict(report, process_exact_out=bad), False)
        a, b = dict(side='out-forward'), dict(side='out-reverse')
        report['process_exact_out'] = [a, b]
        self.assertEqual(process_probes(report, False), (first, a, report['process_reverse_exact_in'], b))
        with self.assertRaisesRegex(ValueError, 'incomplete baseline'):
            process_probes(report, True)
        del report['process_reverse_exact_in']
        with self.assertRaisesRegex(ValueError, 'reverse ExactIn'):
            process_probes(report, False)


@unittest.skipUnless(os.environ.get('XONE_GRID_REPORTS') and os.environ.get('XONE_GRID_CASE_DIR'),
                     'requires fixed EVM process reports and VM replay')
class LiveQuoteTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        grid = Path(os.environ['XONE_GRID_CASE_DIR'])
        archives = Path(os.environ['XONE_GRID_REPORTS'])
        cap, _ = grid_parity.read(grid / 'fixed_evm_capability_grid.json')
        vm, _ = grid_parity.read(grid / 'plan-vm.json')
        cls.probes = []
        for i, (row, case) in enumerate(zip(cap['rows'], vm['rows'], strict=True)):
            name = case['archive_id']
            if i % 4 == 0:
                report, _ = grid_parity.read(archives / name / 'report.json')
                probes = process_probes(report, name in process.CAPTURES)
            probe = probes[i % 4]
            if probe is not None:
                cls.probes.append((probe, row, case, report))

    def test_original_complete_and_exact_in_only_bindings(self):
        self.assertEqual(len(self.probes), 46)
        seen = set()
        for probe, row, case, report in self.probes:
            with self.subTest(archive=case['archive_id'], kind=case['kind'], side=case['zero_for_one']):
                live = probe['reply']['body']
                actual = check_process_quote(probe, row, case, report, seen)
                self.assertEqual(actual, dict(process_execution_binding_hash=live['executionBindingHash'],
                                              process_quote_id=live['quoteId'], process_plan_hash=live['planHash'],
                                              process_policy_version=live['searchPolicyLimits']['policyVersion']))
                with self.assertRaisesRegex(ValueError, 'duplicate process'):
                    check_process_quote(probe, row, case, report, seen)
                altered = deepcopy(probe)
                quote = altered['reply']['body']
                quote['executionBinding']['caller'] = ''
                rehash(quote)
                with self.assertRaisesRegex(ValueError, 'execution binding'):
                    check_process_quote(altered, row, case, report, set())

    def test_mixed_policy_swapped_direction_and_in_memory_quote(self):
        for kind in ('EXACT_IN', 'EXACT_OUT'):
            forward, reverse = [p for p in self.probes if p[2]['kind'] == kind][:2]
            probe, row, case, report = forward
            altered = deepcopy(probe)
            altered['reply']['body']['searchPolicyLimits']['policyVersion'] = 'quote-search-policy/0'
            with self.assertRaisesRegex(ValueError, 'mixed process search policy'):
                check_process_quote(altered, row, case, report, set())
            with self.assertRaisesRegex(ValueError, 'process quote mismatch'):
                check_process_quote(reverse[0], row, case, report, set())
            # Even replacing the forward response itself cannot turn an
            # independently generated test-grid quote into an HTTP transcript.
            offline = dict(request=row['request'], reply=dict(status=200, body=row['response']))
            with self.assertRaisesRegex(ValueError, 'fixed search limits'):
                check_process_quote(offline, row, case, dict(report, quote=offline['reply']), set())


class OriginalReportTest(unittest.TestCase):
    def test_fresh_diagnostics_preserve_the_fixed_inputs_not_the_whole_file_digest(self):
        name = 'base-aerodrome-v2'
        deployment = next(d for d in process.DEPLOYMENTS if d.name == name)
        capture = process.NORMAL / deployment.normal / 'capture.json'
        block = dict(hash='0x' + 'ab' * 32, number_or_slot=deployment.height)
        body = dict(reference=dict(block=block), pools=[dict(pool_id='example')])
        report = dict(id=name, parser_baseline=dict(body=body), quote_request=dict(amount='42'),
                      original_VM_recipient_delta=deployment.amount, normal_parser_router_quote_observed=True,
                      pool_gross_equals_original_VM_recipient_delta=True, network_requests_during_process_replay=0,
                      unrecorded_rpc_requests=[], fixed_H=dict(hash=block['hash'], height=deployment.height),
                      capture=dict(path=str(capture.relative_to(process.ROOT)), sha256=process.CAPTURES[name]))
        raw = [body['reference'], body['pools'], report['quote_request'], deployment.amount]
        pin = sha256(json.dumps(raw, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
        with TemporaryDirectory() as tmp, patch.dict(grid_parity.PINS, {name: pin}), \
                patch.object(process, 'CAPTURES', {name: process.CAPTURES[name]}):
            path = Path(tmp) / name / 'report.json'
            path.parent.mkdir()
            path.write_text(json.dumps(report))
            first = process.original_reports(Path(tmp))[name][1]
            path.write_text(json.dumps(dict(report, elapsed_ms=14)))
            self.assertNotEqual(process.original_reports(Path(tmp))[name][1], first)
            for change in (dict(quote_request=dict(amount='43')), dict(network_requests_during_process_replay=1),
                           dict(capture=dict(report['capture'], sha256='0' * 64)),
                           dict(normal_parser_router_quote_observed=False)):
                path.write_text(json.dumps(dict(report, **change)))
                with self.subTest(change=change), self.assertRaises(ValueError):
                    process.original_reports(Path(tmp))


class FactoryTranscriptTest(unittest.TestCase):
    def setUp(self):
        self.factory = '0x' + 'aa' * 20
        self.pair = '0x' + 'bb' * 20
        self.pool = dict(pool_id=self.pair, v2={'factory': self.factory},
                         token0='0x' + '11' * 20, token1='0x' + '22' * 20)
        self.anchor = {'blockHash': '0x' + 'ee' * 32, 'requireCanonical': True}
        self.keys = ['0x' + c * 64 for c in '12']
        self.request = [self.factory, self.keys, self.anchor]
        self.entries = [dict(key=key, value=self.pair, proof=['0xab']) for key in self.keys]
        self.proof = dict(address=self.factory, storageProof=self.entries[::-1])
        self.fields = dict(factory_request=dict(method='eth_getProof', params=self.request),
                           factory_proof=self.proof, proofs=[self.proof])

    def check(self, calls):
        check_factory(self.pool, self.fields, calls, self.anchor)

    def test_get_pair_requires_both_directions_at_the_same_anchor(self):
        self.pool['protocol'] = 'uniswap-v2-complete'
        response = sha256(json.dumps('0x' + self.pair[2:].zfill(64)).encode()).hexdigest()
        calls = []
        for a, b in [('1', '2'), ('2', '1')]:
            data = '0xe6a43905' + (a * 40).zfill(64) + (b * 40).zfill(64)
            calls.append(dict(method='eth_call', params=[dict(to=self.factory, data=data), self.anchor],
                              result_sha256=response, error=None))
        self.check(calls)
        for bad in [calls[:1], calls[1:], [calls[0], calls[0]], calls + [dict(calls[1], result_sha256='wrong')]]:
            with self.assertRaises(ValueError):
                self.check(bad)
        changed = deepcopy(calls)
        changed[1]['params'][1]['requireCanonical'] = False
        with self.assertRaises(ValueError):
            self.check(changed)

    def test_native_factory_reply_matches_requested_slots_and_wire_order(self):
        self.pool['protocol'] = 'pancake-v2'
        result = dict(self.proof, storageProof=self.entries)
        response = sha256(json.dumps(result, sort_keys=True).encode()).hexdigest()
        call = dict(method='eth_getProof', params=self.request, result_sha256=response, error=None)
        self.check([call])
        for keys in (self.keys[:1], self.keys[::-1], self.keys[1:] * 2):
            with self.assertRaises(ValueError):
                self.check([dict(call, params=[self.factory, keys, self.anchor])])
        for bad in (dict(call, result_sha256='wrong'), dict(call, error='failed'),
                    dict(call, params=[self.factory, self.keys, 'latest'])):
            with self.assertRaises(ValueError):
                self.check([bad])
        self.entries[1]['value'] = '0x0'
        with self.assertRaisesRegex(ValueError, 'bidirectional factory proof'):
            self.check([call])

    def test_supplement_is_required_for_supplied_factory_fields(self):
        with self.assertRaisesRegex(ValueError, 'original supplement'):
            check_supplement(None, {'case': self.fields}, None, None)
