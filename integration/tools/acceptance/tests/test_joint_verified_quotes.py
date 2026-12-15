from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import joint_verified_quotes as joint


class JointVerifiedQuotesTest(unittest.TestCase):
    def test_selected_dag_deadline_changes_calldata_gas(self):
        sell, buy = '0x01', '0x02'
        edge = dict(pool_id='p', zero_for_one=True, to=buy)
        step = dict(amountIn='10', amountOut='8', edges=[edge])
        pools = {'p': dict(token0=sell, token1=buy)}

        def encode(deadline):
            e = dict(recipient='0x03', sellToken=sell, buyToken=buy, expiresAtMs=deadline,
                     maxSellAmount='11', minBuyAmount='8')
            quote = dict(kind='EXACT_OUT', routes=[step] * 5, executionBinding=e,
                         validity=dict(expiresAtMs=deadline))
            return joint.dag_calldata(quote, pools)[0]

        before, after = encode(0x6b21aa46 * 1000), encode(0x6b21ac00 * 1000)
        self.assertEqual(len(before), 932)
        self.assertEqual(before[:196] + before[228:], after[:196] + after[228:])
        self.assertEqual(after.count(0), before.count(0) + 1)
        edge['to'] = sell
        with self.assertRaisesRegex(ValueError, 'JOINT_DAG_EDGE'):
            encode(1000)

    def test_selected_dag_rejects_another_binding_or_incorrect_fee(self):
        run = dict(transaction_context=dict(gas_limit=20, gas_price='9', max_priority_fee_per_gas='2'),
                   execution_environment=dict(base_fee='3'))
        costs = dict(sourceEvidence=dict(bindingHash='winner'), bindingHash='winner', gasUnits='10',
                     gasPriceNativePerUnit='5', gasNative='50', payerNetNativeDebit='50')
        shared = dict(bindingHash='winner', feeAtoms='17')
        self.assertEqual(joint.dag_fee(costs, shared, 'winner', run, True), 17)
        with self.assertRaisesRegex(ValueError, 'JOINT_DAG_BINDING'):
            joint.dag_fee(costs, shared, 'ordered', run, True)
        with self.assertRaisesRegex(ValueError, 'JOINT_DAG_FEE'):
            joint.dag_fee(costs, shared, 'winner', run, False)
        shared['feeAtoms'] = '75'
        self.assertEqual(joint.dag_fee(costs, shared, 'winner', run, False), 75)
        with self.assertRaisesRegex(ValueError, 'JOINT_DAG_FEE'):
            joint.dag_fee(dict(costs, gasUnits='9'), shared, 'winner', run, False)

    def test_worker_file_requires_pinned_executable_sibling(self):
        with tempfile.TemporaryDirectory() as tmp:
            harness = Path(tmp) / 'router'
            worker = Path(tmp) / 'xone-evm-worker'
            pin = joint.digest(b'original')
            with self.assertRaisesRegex(ValueError, 'WORKER_FILE'):
                joint.check_worker_file(harness, pin)
            worker.write_bytes(b'original')
            worker.chmod(0o700)
            joint.check_worker_file(harness, pin)
            worker.write_bytes(b'changed')
            with self.assertRaisesRegex(ValueError, 'WORKER_FILE'):
                joint.check_worker_file(harness, pin)
            worker.unlink()
            harness.write_bytes(b'original')
            harness.chmod(0o700)
            worker.symlink_to(harness)
            with self.assertRaisesRegex(ValueError, 'WORKER_FILE'):
                joint.check_worker_file(harness, pin)

    def test_worker_hash_binds_costs_selection_and_candidates(self):
        pin = 'a' * 64
        selected, winner, other, cost, ordered, shared = records = [dict(workerHash=pin) for _ in range(6)]
        ranking = dict(selectedExecution=selected, selectedPlanHash='p',
                       candidateExecutions=dict(p=winner, q=other),
                       sharedDagComparison=dict(shared=dict(execution=shared)))
        quote = dict(planHash='p', costs=dict(sourceEvidence=cost),
                     quality=dict(costRanking=ranking, orderedExecution=dict(costs=dict(sourceEvidence=ordered))))
        joint.check_worker_quote(quote, pin)
        for record in records:
            record['workerHash'] = 'b' * 64
            with self.assertRaisesRegex(ValueError, 'JOINT_WORKER'):
                joint.check_worker_quote(quote, pin)
            record['workerHash'] = pin
        del ranking['candidateExecutions']['p']
        with self.assertRaisesRegex(ValueError, 'WORKER_SELECTION'):
            joint.check_worker_quote(quote, pin)

    def test_one_instant_or_one_engine_is_not_concurrency(self):
        timing = dict(evm=dict(start_ns=1, end_ns=10), solana=dict(start_ns=9, end_ns=15))
        self.assertEqual(joint.check_window(timing), 1)
        timing['solana']['start_ns'] = 10
        with self.assertRaisesRegex(ValueError, 'NO_HTTP_OVERLAP'):
            joint.check_window(timing)
        del timing['solana']
        with self.assertRaisesRegex(ValueError, 'ENGINES'):
            joint.check_window(timing)

    def test_verified_needs_attestation_and_conservation(self):
        req = dict(chainKey='evm:1', kind='EXACT_OUT', buyAmount='15', maxSellAmount='7')
        quote = dict(req, snapshotRef=dict(block=dict(chain_key='evm:1')), planHash='plan',
                     verification=dict(level='VERIFIED', success=True, planHash='plan', evidenceId='id'),
                     consumedIn='7', grossBuyAmount='15')
        joint.check_response(req, quote, 'VERIFIED')
        for change in [dict(verification=dict(level='INDICATIVE')), dict(grossBuyAmount='14'),
                       dict(consumedIn='8'), dict(planHash='other'), dict(chainKey='solana:mainnet-beta')]:
            with self.assertRaises(ValueError):
                joint.check_response(req, quote | change, 'VERIFIED')
        req.update(kind='EXACT_IN', sellAmount='9')
        with self.assertRaisesRegex(ValueError, 'JOINT_INPUT'):
            joint.check_response(req, quote | dict(kind='EXACT_IN'), 'VERIFIED')

    def test_sbf_requires_fresh_verified_execution_with_same_economics(self):
        from ordered_split_http import digest

        ref = dict(block=dict(hash='bank'))

        def solana(i):
            plan = str(i)
            selected = dict(snapshotRef=ref, planHash=plan, actualInput='7', actualOutput='15')
            ranking = dict(selectedExecution=selected, quoteCachePolicy='RESIMULATE_MESSAGE_AT_CURRENT_BANK',
                           simulationAttempts=1, selectedPlanHash=plan)
            return dict(snapshotRef=ref, planHash=plan, quality=dict(costRanking=ranking),
                        verification=dict(executionContextBlockHash='bank', evidenceId=digest(selected)),
                        consumedIn='7', grossBuyAmount='15', requestHash='same', quoteViewId='view',
                        feeAdjustedAmount='14', routes=[], routeSettlements=[], quoteId=plan,
                        validity=dict(expiresAtMs=i))

        cold, repeat = solana(1), solana(2)
        joint.check_sbf_pair(cold, repeat, ref)
        for change in [cold, dict(snapshotRef={}), dict(verification=cold['verification']),
                       dict(feeAdjustedAmount='13'), dict(consumedIn='6'), dict(quoteId=cold['quoteId'])]:
            with self.assertRaises(ValueError):
                joint.check_sbf_pair(cold, repeat | change, ref)
        cold['quality']['costRanking']['quoteCachePolicy'] = 'REUSE'
        with self.assertRaisesRegex(ValueError, 'SBF_POLICY'):
            joint.check_sbf_pair(cold, repeat, ref)

    def test_rpc_waves_reconcile_chains_modes_and_read_coverage(self):
        requests = {engine: dict(chainKey=f'{engine}:local') for engine in joint.ENGINES}
        evm = dict(calls=2, success=2, elapsed_us=40, accounts=2, found_accounts=2, storage_slots=3)
        solana = dict(calls=3, success=2, missing=1, elapsed_us=60, accounts=8, found_accounts=6)

        def sample(evm_counts=evm, solana_counts=solana, fast=False):
            lines = []
            for mode in ('VERIFIED', 'FAST', 'INVALID'):
                for field in joint.RPC_FIELDS:
                    total = 0
                    if mode == 'VERIFIED' or mode == 'FAST' and fast:
                        for engine, counts in [('evm', evm_counts), ('solana', solana_counts)]:
                            labels = f'chain="{engine}:local",verification="{mode}"'
                            n = counts.get(field, 0) if mode == 'VERIFIED' else 0
                            lines.append(f'xone_quote_chain_rpc_{field}_total{{{labels}}} {n}')
                            total += n
                    lines.append(f'xone_quote_rpc_{field}_total{{verification="{mode}"}} {total}')
            return '\n'.join(lines)

        cold, first = joint.rpc_delta(sample(), requests, 'cold', {})
        self.assertEqual(first['by_chain']['solana:local']['found_accounts'], 6)
        twice = {k: v * 2 for k, v in solana.items()}
        repeat, second = joint.rpc_delta(sample(solana_counts=twice), requests, 'repeat', cold)
        self.assertEqual(second['by_chain']['evm:local']['calls'], 0)
        self.assertEqual(second['by_chain']['solana:local']['calls'], 3)
        _, last = joint.rpc_delta(sample(solana_counts=twice, fast=True), requests, 'fast', repeat)
        self.assertEqual(last['verification'], 'FAST')
        self.assertEqual(last['by_chain']['solana:local']['calls'], 0)
        with self.assertRaisesRegex(ValueError, 'JOINT_RPC_MODE'):
            joint.rpc_delta(sample(fast=True), requests, 'fast', repeat)
        with self.assertRaisesRegex(ValueError, 'JOINT_RPC_REGRESSION'):
            joint.rpc_delta(sample(evm | dict(elapsed_us=39)), requests, 'repeat', cold)
        for change in [dict(calls=3), dict(success=1, failed=1), dict(success=1, cancelled=1),
                       dict(elapsed_us=-1), dict(found_accounts=3), dict(storage_slots=0)]:
            with self.assertRaises(ValueError):
                joint.rpc_delta(sample(evm | change), requests, 'cold', {})
        lines = sample().splitlines()
        for invalid in [lines[1:], lines + lines[:1], lines[:-1], lines[:2] + [lines[2]+'1'] + lines[3:]]:
            with self.assertRaises(ValueError):
                joint.rpc_delta('\n'.join(invalid), requests, 'cold', {})

    def test_per_mode_metrics_reject_missing_duplicate_and_wrong_engine(self):
        requests = {e: dict(chainKey=f'{e}:local', kind='EXACT_IN') for e in joint.ENGINES}
        lines = []
        for engine in requests:
            for mode, n in [('FAST', 1), ('VERIFIED', 2)]:
                key = f'chain="{engine}:local",verification="{mode}"'
                success = 0 if mode == 'FAST' else (2 if engine == 'solana' else 1)
                lines.extend([
                    f'xone_quote_chain_mode_requests_total{{{key}}} {n}',
                    f'xone_quote_chain_mode_results_total{{{key},result="success"}} {n}',
                    f'xone_quote_chain_mode_duration_seconds_count{{{key}}} {n}',
                    f'xone_quote_chain_quality_responses_total{{{key},kind="EXACT_IN"}} {n}',
                ])
                for measured in joint.ENGINES:
                    for result in ('success', 'rejected', 'unavailable', 'timeout', 'cancelled'):
                        value = success if measured == engine and result == 'success' else 0
                        labels = f'{key},engine="{measured}",result="{result}"'
                        lines.append(f'xone_quote_chain_final_verifications_total{{{labels}}} {value}')
        joint.check_metrics('\n'.join(lines), requests)
        for bad in [lines[1:], lines + [lines[1]], lines[:-1]]:
            with self.assertRaises(ValueError):
                joint.check_metrics('\n'.join(bad), requests)
        for i, line in enumerate(lines):
            if 'final_verifications_total' in line:
                label, value = line.rsplit(' ', 1)
                for changed in (int(value) + 1, int(value) - 1):
                    with self.assertRaisesRegex(ValueError, 'JOINT_FINAL_ENGINE'):
                        joint.check_metrics('\n'.join(lines[:i] + [f'{label} {changed}'] + lines[i+1:]), requests)
