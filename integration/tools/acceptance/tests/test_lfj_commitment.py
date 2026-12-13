"""Rehashed mutations of the archived LFJ HTTP builds."""
from copy import deepcopy
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

TOOLS = Path(__file__).resolve().parents[1]
REPORT = Path('avalanche-lfj-v21/report.json')
sys.path.insert(0, str(TOOLS))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from grid_commitment import _hash, verify_grid_commitment
from grid_parity import PINS
from lfj_commitment import REPORT_SHA, verify_lfj
from test_grid_commitment import rehash


@unittest.skipUnless(os.getenv('XONE_LFJ_GRID') and os.getenv('XONE_GRID_REPORTS'), 'requires LFJ grid and reports')
class LfjCommitment(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.raw = Path(os.environ['XONE_LFJ_GRID']).read_bytes()
        cls.grid = json.loads(cls.raw)
        cls.directory = Path(os.environ['XONE_GRID_REPORTS'])
        cls.report = (cls.directory / REPORT).read_bytes()
        cls.fixed = os.getenv('XONE_LFJ_FIXED_INPUTS') == '1'
        cls.source = verify_lfj(cls.grid, cls.directory, fixed_inputs=cls.fixed)

    def test_cli_provenance_and_strict_default(self):
        command = [sys.executable, str(TOOLS / 'lfj_commitment.py'), str(self.directory)]
        flags = ['--fixed-inputs'] if self.fixed else []
        result = subprocess.run(command + flags, input=self.raw, capture_output=True, check=True)
        self.assertEqual(json.loads(result.stdout), dict(self.source, grid_sha256=sha256(self.raw).hexdigest()))
        self.assertEqual(self.source['report_sha256'], sha256(self.report).hexdigest())
        self.assertEqual(self.source['mode'], 'fixed-inputs' if self.fixed else 'original-report')
        self.assertIs(self.source['original_report'], self.source['report_sha256'] == REPORT_SHA)
        self.assertEqual(self.source['fixed_inputs_sha256'], PINS['avalanche-lfj-v21'])
        self.assertEqual(self.source['snapshot_sha256'], _hash(self.grid['snapshot']))
        if not self.source['original_report']:
            rejected = subprocess.run(command, input=self.raw, capture_output=True)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn(b'LFJ report', rejected.stderr)
        # Matching the parsed grid after silently overriding a key is insufficient.
        bad = b'{"rows":[],' + self.raw.lstrip()[1:]
        rejected = subprocess.run(command + flags, input=bad, capture_output=True)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn(b'duplicate JSON field', rejected.stderr)

    def test_report_identity_and_fixed_projection(self):
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / REPORT
            path.parent.mkdir()
            report = json.loads(self.report)
            report['normal_process_errors'] = ['different run']
            changed = json.dumps(report).encode()
            path.write_bytes(changed)
            with self.assertRaisesRegex(ValueError, 'LFJ report'):
                verify_lfj(self.grid, tmp)
            source = verify_lfj(self.grid, tmp, fixed_inputs=True)
            self.assertIs(source['original_report'], False)
            self.assertEqual(source['report_sha256'], sha256(changed).hexdigest())
            self.assertEqual(source['fixed_inputs_sha256'], self.source['fixed_inputs_sha256'])
            for prefix, error in [(b'{"chain":"other",', 'duplicate JSON field'),
                                  (b'{"extra":NaN,', 'non-finite JSON number')]:
                path.write_bytes(prefix + changed[1:])
                with self.assertRaisesRegex(ValueError, error):
                    verify_lfj(self.grid, tmp, fixed_inputs=True)
            body = report['parser_baseline']['body']
            for obj, key, value in [
                (report, 'chain', 'base'), (report, 'id', 'avalanche-uniswap-v3'),
                (report['fixed_H'], 'height', 101598758),
                (body, 'source', 'OTHER'), (body, 'history_gaps', []),
                (body['reference']['block'], 'chain_key', 'evm:1'),
                (body['pools'][0]['lfj'], 'raw_reserve0', '1'),
                (report['quote_request'], 'slippageBps', 49),
                (report, 'original_VM_recipient_delta', '135'),
            ]:
                with self.subTest(field=key):
                    old, obj[key] = obj[key], value
                    path.write_text(json.dumps(report))
                    # Even replacing BOTH snapshots must not bypass the source pins.
                    with self.assertRaises(ValueError):
                        verify_lfj(dict(self.grid, snapshot=body), tmp, fixed_inputs=True)
                    obj[key] = old

    def test_surplus_only_in_lfj_harness(self):
        for row in self.grid['rows'][:-1]:
            verify_grid_commitment(row['request'], row['response'], row['execution_plan'])
        last = self.grid['rows'][-1]
        with self.assertRaisesRegex(ValueError, 'unexpected output surplus'):
            verify_grid_commitment(last['request'], last['response'], last['execution_plan'])

    def test_rehashed_pool_and_request_substitutions(self):
        for field in ['pool', 'snapshot', 'request']:
            grid = deepcopy(self.grid)
            row = grid['rows'][0]
            build = row['build']
            binding = build['binding']
            pool, = grid['snapshot']['pools']
            if field == 'snapshot':
                pool['lfj']['raw_reserve0'] = '1'
            if field == 'request':
                row['request']['slippageBps'] = 49
            else:
                binding['pool_state_hashes'][pool['pool_id']] = '0'*64 if field == 'pool' else _hash(pool)
                build['bindingHash'] = binding['binding_hash'] = _hash(['lfj-single/1', dict(binding, binding_hash='')])
            with self.assertRaisesRegex(ValueError, 'LFJ ' + field):
                verify_lfj(grid, self.directory, fixed_inputs=self.fixed)

    def test_rehashed_plan_context(self):
        for index in (0, 5):
            grid = deepcopy(self.grid)
            row = grid['rows'][index]
            plan, q, build = row['execution_plan'], row['response'], row['build']
            plan['context']['recipient'] = plan['context']['caller']
            del plan['plan_hash']
            plan['plan_hash'] = q['planHash'] = q['executionBinding']['planHash'] = _hash(plan)
            rehash(q)
            for k in ['planHash', 'executionBindingHash', 'quoteId', 'routeSettlementHash']:
                build[k] = q.get(k)
            binding = build['binding']
            binding['plan_hash'] = q['planHash']
            build['bindingHash'] = binding['binding_hash'] = _hash(['lfj-single/1', dict(binding, binding_hash='')])
            with self.assertRaisesRegex(ValueError, 'plan hash'):
                verify_lfj(grid, self.directory, fixed_inputs=self.fixed)

    @unittest.skipUnless(os.getenv('XONE_LFJ_VM'), 'requires the fresh LFJ VM output')
    def test_vm_matches_all_six_builds(self):
        vm = json.loads(Path(os.environ['XONE_LFJ_VM']).read_bytes())
        self.assertEqual(vm['provenance'], dict(self.source, grid_sha256=sha256(self.raw).hexdigest()))
        for key in ['report_sha256', 'grid_sha256']:
            self.assertEqual(vm[key], vm['provenance'][key])
        self.assertEqual(vm['block_hash'], self.grid['snapshot']['reference']['block']['hash'])
        self.assertEqual(len(vm['rows']), 6)
        for row, execution in zip(self.grid['rows'], vm['rows'], strict=True):
            request, q, build = row['request'], row['response'], row['build']
            budget = request.get('maxSellAmount', request.get('sellAmount'))
            self.assertEqual(execution['quote_id'], q['quoteId'])
            self.assertEqual(execution['plan_hash'], q['planHash'])
            self.assertEqual(execution['execution_binding_hash'], q['executionBindingHash'])
            self.assertEqual(execution['binding_hash'], build['bindingHash'])
            self.assertEqual(execution['call_data'], build['transaction']['data'])
            self.assertEqual(execution['input_budget'], budget)
            self.assertEqual(execution['spent'], q['consumedIn'])
            self.assertEqual(execution['received'], q['grossBuyAmount'])
            self.assertEqual(execution['output_surplus'], q.get('outputSurplus', '0'))
            self.assertEqual(execution['refund'], q['refund'])
            self.assertEqual(execution['refund'], '0')
            for name in ('funding', 'simulation', 'latest'):
                if name in row.get('rpc', {}):
                    self.assertEqual(execution['rpc'][name + '_hash'], row['rpc'][name]['buildHash'])
            if 'latest' in row.get('rpc', {}):
                self.assertIs(execution['rpc']['latest_writes_matched'], True)
                latest = row['rpc']['latest']
                # The latest build hash binds the estimate, not a mined gas charge.
                fees = latest['lfjFees']
                estimate = latest['lfjSimulation']['gasEstimate']
                gas = estimate['gasUnits']
                base = int(estimate['baseFeePerGas'])
                cap = int(fees['maxFeePerGas'])
                tip = min(int(fees['maxPriorityFeePerGas']), cap - base)
                self.assertGreaterEqual(tip, 0)
                self.assertEqual(fees['status'], 'ESTIMATED')
                self.assertEqual(fees['baseFee'], str(gas * base))
                self.assertEqual(fees['priorityFee'], str(gas * tip))
                self.assertEqual(fees['totalFee'], str(gas * (base + tip)))
                self.assertEqual(fees['maximumFunding'], str(int(fees['gasLimit']) * cap))
                self.assertIs(fees['nativeBalanceCoversMaximum'], True)
                self.assertGreaterEqual(int(latest['callerNativeBalance']), int(fees['maximumFunding']))
            else:
                self.assertNotIn('latest_writes_matched', execution.get('rpc', {}))
            self.assertEqual(int(execution['unspent']), int(budget) - int(q['consumedIn']))
            self.assertEqual(execution['allowance_before'], q['consumedIn'])
            self.assertEqual(execution['allowance_after'], '0')
            self.assertCountEqual(execution['rejected'], [
                'allowance', 'expired', 'caller', 'recipient', 'donated_input', 'donated_output',
                'input_changed' if request['kind'] == 'EXACT_OUT' else 'output_limit',
            ])

    @unittest.skipUnless(os.getenv('XONE_LFJ_VM'), 'requires Node and local VM dependencies')
    def test_vm_rejects_replaced_archive_and_changed_approval(self):
        # Simulate a different report between Python verification and VM startup.
        probe = """
            const {withLfjArchive} = require('./grid_lfj.cjs');
            require('node:assert/strict').rejects(
                withLfjArchive(process.argv[1], () => {}, '0'.repeat(64)),
                /LFJ report changed/
            ).catch(() => {process.exitCode = 1;});
        """
        subprocess.run(['node', '-e', probe, str(self.directory.resolve())],
                       cwd=TOOLS, capture_output=True, check=True)
        with TemporaryDirectory() as tmp:
            path, out = Path(tmp) / 'grid.json', Path(tmp) / 'vm.json'
            grid = deepcopy(self.grid)
            row = grid['rows'][0]
            row['build']['callerApproval']['owner'] = row['request']['recipient']
            path.write_text(json.dumps(grid))
            command = ['node', str(TOOLS / 'lfj_execution.cjs'), str(path), str(self.directory), str(out)]
            if self.fixed:
                command.append('--fixed-inputs')
            rejected = subprocess.run(command, capture_output=True)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn(b'owner', rejected.stderr)
            self.assertFalse(out.exists())


if __name__ == '__main__':
    unittest.main()
