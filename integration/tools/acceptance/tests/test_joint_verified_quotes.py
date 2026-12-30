from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import joint_verified_quotes as joint


class JointVerifiedQuotesTest(unittest.TestCase):
    def test_deferred_paths_are_excluded_from_independent_exact_out_grid(self):
        from joint_quote_window import retained_path_binding

        edge = dict(pool_id='pool-a', protocol='uniswap-v2', zero_for_one=True, to='B')
        deferred = dict(pool_id='pool-b', protocol='uniswap-v2', zero_for_one=True, to='B')
        paths = [[edge], [deferred]]
        block = dict(chain_key='evm:1', number_or_slot=1, hash='block', timestamp_ms=1)
        quote = dict(kind='EXACT_OUT', buyAmount='2', snapshotRef=dict(block=block),
                     quality=dict(candidateSearch=dict(maxHops=3, maxCandidates=1,
                                                       maxExpansions=1, probeParts=1),
                                  retainedAllocationPaths=paths,
                                  retainedAllocationScope=dict(version=1,
                                      pathOrderSha256=retained_path_binding(paths),
                                      pathCount=2, deferredPathCount=1, maxSplits=2, gridParts=2,
                                      maxEvaluations=4, rounding='CUMULATIVE_FLOOR_ATOMIC_UNITS',
                                      eachCandidateAtMostOnce=True, gridPlanCountExact=True,
                                      gridPlanCountLowerBound=4)))
        self.assertIsNone(joint.exact_out_grid(quote, dict(buyAmount='2'), dict(block=block, pools=[])))

    def test_exact_out_pruning_preserves_both_orders_and_strict_fee_bound(self):
        grid = {115: ((0,), [115]), 120: ((1,), [120]),
                110: ((0, 1), [54, 56]), 100: ((1, 0), [49, 51])}
        allocation = dict(exhaustiveWithinGrid=True, gridPlanCountExact=True, singleRouteEvaluations=2,
                          gridRefinementEvaluations=2, gridPlanCountLowerBound=4, evaluations=4)
        routes = [dict(edges=k, amount_in=n, amount_out='40') for k, n in [('b', '49'), ('a', '51')]]
        ordered = dict(planHash='100', requiredSellAmount='100', consumedIn='100', routes=routes,
                       costs=dict(payerNetNativeDebit='15'))

        def audit(priced, fast=True, fee=5, version=39, **changes):
            rows = {}
            for n in priced:
                rows[str(n)] = dict(outcome=dict(actual_input_consumed=str(n), actual_buy_amount='80'),
                                    costs=dict(transactionEconomics=dict(sellTokenFee=str(fee))))
                if len(grid[n][0]) == 2:
                    rows[str(n)]['splitExecutor'] = {}
            optimizer = dict(evaluated_candidates=4, priced_candidates=len(rows), unavailable_candidates=0,
                             interrupted_candidates=0, execution_rejected_candidates=0,
                             selected_cost_token_units=str(fee), signed_objective_token_units=str(100 + fee),
                             zero_fee_dominated_candidates=4 - len(rows))
            ranking = dict(optimizer=optimizer | changes, simulationAttempts=len(rows), candidateExecutions=rows,
                           simulationBudgetExhausted=False, unavailableReasons={}, selectedPlanHash='100')
            quality = dict(allocationSearch=allocation, costRanking=ranking, retainedAllocationPaths=['a', 'b'],
                           orderedExecution=dict(ordered, costs=dict(payerNetNativeDebit=str(fee * 3))))
            limits = dict(splitEvaluationPolicy=f'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V{version}')
            quote = dict(quality=quality, planHash='100', buyAmount='80', searchPolicyLimits=limits)
            return joint.check_ordered_pruning(quote, grid, fast)

        self.assertEqual(audit(grid, fast=False)['zero_fee_dominated'], 0)
        self.assertEqual(audit(grid, fast=False, version=38)['zero_fee_dominated'], 0)
        self.assertEqual(audit([115, 110, 100], version=38)['zero_fee_dominated'], 1)
        self.assertEqual(audit([115, 100])['zero_fee_dominated'], 2)
        with self.assertRaisesRegex(ValueError, 'JOINT_ORDERED_POLICY'):
            audit([115, 100], version=0)
        with self.assertRaisesRegex(ValueError, 'JOINT_ORDERED_ACCOUNTING'):
            audit([115, 110, 100])
        with self.assertRaisesRegex(ValueError, 'JOINT_ORDERED_ACCOUNTING'):
            audit([115, 100], version=38)
        for kwargs in (dict(fast=False), dict(zero_fee_dominated_candidates=1), dict(interrupted_candidates=1)):
            with self.assertRaisesRegex(ValueError, 'JOINT_ORDERED_ACCOUNTING'):
                audit([115, 100], **kwargs)
        with self.assertRaisesRegex(ValueError, 'JOINT_ORDERED_BOUND'):
            audit([115, 100], fee=10)
        with self.assertRaisesRegex(ValueError, 'JOINT_ORDERED_EXECUTIONS'):
            audit([120, 100])
        routes.reverse()
        with self.assertRaisesRegex(ValueError, 'JOINT_ORDERED_WINNER'):
            audit([115, 100])

    def test_joint_requires_effective_evm_concurrency(self):
        for n in (1, 2):
            self.assertEqual(joint.check_concurrency(dict(evmConcurrency=n), n), n)
            for info in ({}, dict(evmConcurrency=3-n), dict(evmConcurrency=True)):
                with self.assertRaisesRegex(ValueError, 'JOINT_EVM_CONCURRENCY'):
                    joint.check_concurrency(info, n)

    def test_equal_gross_pair_requires_two_distinct_simulations_and_best_objective(self):
        from ordered_split_http import digest as commitment

        for kind in joint.KINDS:
            def entry(key):
                candidate = dict(sellAmount='100', buyAmount='80', steps=[key])
                return dict(candidateHash=commitment(['xone-shared-v2-dag/5', key * 64, candidate]),
                            basisPlanHash=key * 64, executionSupported=True, candidate=candidate)

            def row(source, binding, fee, applied):
                objective = 100 + fee if kind == 'EXACT_OUT' else 80 - fee
                return dict(candidateHash=source['candidateHash'], sharedBasisPlanHash=source['basisPlanHash'],
                            status='COMPARED', attempts=1, appliedToQuote=applied,
                            shared=dict(input='100', output='80', feeAtoms=str(fee), bindingHash=binding * 64,
                                        objectiveAtoms=str(objective), execution={'private': True}))

            primary, alternative = entry('a'), dict(entry('b'), flow='sharedDag')
            a, b = row(primary, 'c', 3, False), dict(row(alternative, 'd', 2, True), flow='sharedDag')
            skipped = dict(status='SHARED_PREFIX_EXECUTOR_UNAVAILABLE', attempts=0)
            ranking = dict(simulationAttempts=14, sharedSimulationAttempts=2, maxSimulationPlans=16,
                           sharedDagComparison=a, sharedAlternativeComparisons=[b, skipped],
                           sharedPrefixComparison=skipped, sharedSuffixComparison=skipped)

            def audit(**changes):
                return joint.check_dag_pair(dict(kind=kind, consumedIn='100', grossBuyAmount='80',
                                                 searchPolicyLimits=dict(policyVersion='quote-search-policy/192'),
                                                 quality=dict(costRanking=ranking | changes, sharedDag=primary,
                                                              sharedExecutionCandidates=[dict(flow='sharedPrefix'),
                                                                                         alternative])))

            observed = audit()
            self.assertEqual(observed['total_attempts'], 16)
            self.assertEqual(observed['candidates'][1], dict(candidate_hash=b['candidateHash'], fee_atoms='2',
                                                             binding_hash='d' * 64,
                                                             objective_atoms=b['shared']['objectiveAtoms'],
                                                             applied=True))
            for change in (dict(simulationAttempts=15), dict(sharedSimulationAttempts=1),
                           dict(maxSimulationPlans=17), dict(simulationAttempts=True),
                           dict(sharedAlternativeComparisons=[skipped]),
                           dict(sharedPrefixComparison=dict(skipped, attempts=1)),
                           dict(sharedDagComparison=dict(a, attempts=0)),
                           dict(sharedDagComparison=dict(a, candidateHash=b['candidateHash'])),
                           dict(sharedAlternativeComparisons=[dict(b, candidateHash='e' * 64)]),
                           dict(sharedDagComparison=dict(a, shared=dict(a['shared'], bindingHash='d' * 64))),
                           dict(sharedDagComparison=dict(a, shared=dict(a['shared'], feeAtoms='2',
                                                                        objectiveAtoms=b['shared']['objectiveAtoms']))),
                           dict(sharedDagComparison=dict(a, shared=dict(a['shared'], objectiveAtoms='0'))),
                           dict(sharedDagComparison=dict(a, shared=dict(a['shared'], output='81'))),
                           dict(sharedDagComparison=dict(a, appliedToQuote=True),
                                sharedAlternativeComparisons=[dict(b, appliedToQuote=False)])):
                with self.subTest(kind=kind, change=change), self.assertRaises(ValueError):
                    audit(**change)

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
