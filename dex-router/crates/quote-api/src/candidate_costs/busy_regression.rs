//! Preserve the best priced allocation when worker admission fails, with
//! or without a preceding timeout. No timers or background workers.
use super::*;
use xone_domain::{protocols::V2State, Snapshot};
use xone_optimizer::{OptimizationExecution, OptimizationLimits, RefinementExecution};
use xone_routing::{Budget, Graph, SearchExecution};

fn model(verified: bool, solana: bool) -> Model {
    let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    let api = crate::Api::new(config).unwrap();
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let mut model = Model::new(
        &api,
        None,
        api.replica.quote_view("evm:31337").unwrap(),
        Arc::new(AtomicBool::new(false)),
        Instant::now() + Duration::from_secs(30),
        verified,
    );
    if solana {
        // Use the same deterministic V2 amounts to isolate SBF worker
        // admission and ranking from program execution and Bank loading.
        model.solana_api = Some(api);
        model.retain_ordered = false;
        model.require_solana_execution = verified;
    }
    model.max_plans = 16;
    model
}

fn amount(n: u64) -> Amount {
    Amount(n.into())
}

#[tokio::test]
async fn busy_does_not_mask_an_unavailable_price_or_remove_a_shared_basis() {
    let mut first = model(false, false);
    assert!(matches!(
        first
            .worker_failure(err("SIMULATION_BUSY"), first.deadline)
            .unwrap(),
        CandidateCost::Unavailable
    ));
    for missing in [true, false] {
        let mut m = model(false, false);
        m.shared_candidates_available = true;
        m.ordinary_fee_bounds
            .as_mut()
            .unwrap()
            .record(&amount(100), &amount(1), false, true);
        if missing {
            m.missing("SIMULATION_OBSERVATION_UNAVAILABLE").unwrap();
        }
        let result = m
            .worker_failure(err("SIMULATION_BUSY"), m.deadline)
            .unwrap();
        if missing {
            assert!(matches!(result, CandidateCost::Unavailable));
        } else {
            assert!(matches!(result, CandidateCost::SharedBasisAfterFeeBudget));
        }
    }
}

#[tokio::test]
async fn busy_cutoff_excludes_verified_and_mismatched_workers() {
    for (verified, solana, code) in [
        (true, false, "SIMULATION_BUSY"),
        (true, true, "SBF_SIMULATION_BUSY"),
        (false, true, "SIMULATION_BUSY"),
        (false, false, "SBF_SIMULATION_BUSY"),
    ] {
        let mut m = model(verified, solana);
        if let Some(bounds) = m.ordinary_fee_bounds.as_mut() {
            bounds.record(&amount(100), &amount(1), false, true);
        }
        assert!(matches!(
            m.worker_failure(err(code), m.deadline).unwrap(),
            CandidateCost::Unavailable
        ));
        assert!(m.ordinary_fee_cutoff_reason.is_none());
    }
}

#[tokio::test]
async fn sbf_busy_cannot_hide_an_unpriced_candidate() {
    for first_busy in [false, true] {
        let mut m = model(false, true);
        if first_busy {
            assert!(matches!(
                m.worker_failure(err("SBF_SIMULATION_BUSY"), m.deadline)
                    .unwrap(),
                CandidateCost::Unavailable
            ));
            assert!(m.ordinary_fee_cutoff_reason.is_none());
        }
        m.ordinary_fee_bounds
            .as_mut()
            .unwrap()
            .record(&amount(100), &amount(1), false, true);
        if !first_busy {
            m.missing("SOLANA_CANDIDATE_BANK_UNAVAILABLE").unwrap();
        }
        assert!(matches!(
            m.worker_failure(err("SBF_SIMULATION_BUSY"), m.deadline)
                .unwrap(),
            CandidateCost::Unavailable
        ));
        assert!(m.ordinary_fee_cutoff_reason.is_none());
    }
}

#[tokio::test]
async fn busy_after_pricing_preserves_the_better_net_order_and_stops_work() {
    check_priced_order(false, true, false);
}

#[tokio::test]
async fn sbf_busy_after_pricing_preserves_net_order_with_or_without_timeout() {
    check_priced_order(true, false, false);
    check_priced_order(true, true, false);
}

#[tokio::test]
async fn refreshed_fee_limit_preserves_priced_order() {
    for solana in [false, true] {
        check_priced_order(solana, false, true);
    }
}

fn check_priced_order(solana: bool, timeout: bool, refreshed: bool) {
    let (busy, timed_out) = if solana {
        ("SBF_SIMULATION_BUSY", "SBF_SIMULATION_TIMEOUT")
    } else {
        ("SIMULATION_BUSY", "SIMULATION_TIMEOUT")
    };
    for exact_out in [false, true] {
        let mut model = model(false, solana);
        if refreshed {
            for _ in 0..model.max_plans - 2 {
                assert!(model.request_attempts.claim_simulation(model.max_plans));
            }
            model.previous_attempts = model.request_attempts.snapshot().0;
            assert_eq!(model.ordinary_plan_budget(), 2);
        }
        // Reproduce the two competing gross amounts with direct constant
        // product quotes. With 3M in, the net input equals reserve0. With
        // 3M out, the required input is floor(reserve0 / 997) + 1.
        let gross = if exact_out {
            [3_008_993, 3_010_534, 3_010_535, 3_010_536, 3_010_537]
        } else {
            [2_991_050, 2_989_535, 2_989_534, 2_989_533, 2_989_532]
        };
        let sell = format!("0x{:040x}", 11);
        let buy = format!("0x{:040x}", 22);
        let pools: Vec<_> = gross
            .iter()
            .enumerate()
            .map(|(i, &value)| {
                let mut p = model.view.pools[0].clone();
                p.pool_id = format!("0x{:040x}", i + 1);
                p.token0 = sell.clone();
                p.token1 = buy.clone();
                p.v2 = Some(V2State {
                    swap: None,
                    factory: format!("0x{}", "44".repeat(20)),
                    code_sha256: "aa".repeat(32),
                });
                (p.reserve0, p.reserve1) = if exact_out {
                    (amount((value - 1) * 997 + 1), amount(3_003_000_000))
                } else {
                    (amount(2_991_000), amount(2 * value))
                };
                p
            })
            .collect();
        let graph = Graph::build(&pools).unwrap();
        let budget = Budget {
            split_parts: 1,
            max_hops: 1,
            max_candidates: 5,
            max_expansions: 64,
        };
        let limits = OptimizationLimits {
            parts: 1,
            max_splits: 1,
            max_evaluations: 64,
        };
        let refinement = RefinementExecution {
            execution: OptimizationExecution {
                budget: None,
                funds: None,
            },
            refine_until: model.deadline,
        };
        let mut check = |value: &Amount| {
            let i = model.attempts;
            if !model.charge_execution() {
                return model.budget_exhausted("MAX_SIMULATION_PLANS");
            }
            assert_eq!(value, &amount(gross[i]));
            match i {
                0 | 1 => {
                    let fee = amount(if i == 0 { 2844 } else { 276 });
                    model
                        .ordinary_fee_bounds
                        .as_mut()
                        .unwrap()
                        .record(value, &fee, exact_out, true);
                    Ok(CandidateCost::Priced(fee))
                }
                2 if timeout => model.worker_failure(err(timed_out), Instant::now()),
                i if i == 2 + usize::from(timeout) => {
                    model.worker_failure(err(busy), model.deadline)
                }
                _ => panic!("worker was retried after admission failed"),
            }
        };
        let order = amount(3_000_000);
        let (selected, ranking) = if exact_out {
            let paths = xone_routing::exact_out::search(
                &graph,
                &pools,
                &sell,
                &buy,
                &order,
                budget,
                SearchExecution {
                    max_pools_per_hop: None,
                    control: None,
                    funds: None,
                },
            )
            .unwrap();
            let result = xone_optimizer::exact_out::optimize_with_candidate_checks(
                &pools,
                &paths.candidates,
                &order,
                &amount(4_000_000),
                limits,
                refinement,
                &mut |plan| check(&plan.required_input),
            )
            .unwrap();
            (
                result.optimization.allocation.required_input,
                result.ranking,
            )
        } else {
            let paths = xone_routing::search(&graph, &pools, &sell, &buy, &order, budget).unwrap();
            let result = xone_optimizer::optimize_with_candidate_checks(
                &pools,
                &paths.candidates,
                &order,
                limits,
                refinement,
                &mut |plan| check(&plan.gross_buy_amount),
            )
            .unwrap();
            (
                result.optimization.allocation.gross_buy_amount,
                result.ranking,
            )
        };
        assert_eq!(selected, amount(gross[1]));
        assert_eq!(model.attempts, if refreshed { 2 } else { 3 + usize::from(timeout) });
        assert!(ranking.cost_adjustment_applied);
        assert_eq!(ranking.priced_candidates, 2);
        assert_eq!(ranking.interrupted_candidates, 1 + usize::from(timeout));
        assert_eq!(ranking.unavailable_candidates, 0);
        assert_eq!(
            ranking.signed_objective_token_units.as_deref(),
            Some(if exact_out { "3010810" } else { "2989259" })
        );
        let (cost, _) = model.finish(&ranking, "selected");
        assert_eq!(cost["simulationBusyCutoff"] == true, !refreshed);
        assert_eq!(cost["simulationBudgetExhausted"], true);
        assert_eq!(cost["simulationRetryable"], true);
        let mut unavailable = if refreshed { json!({"MAX_SIMULATION_PLANS":1}) } else { json!({(busy):1}) };
        let mut reasons = vec![if refreshed { "SIMULATION_LIMIT" } else { busy }, "PRICING_INTERRUPTED"];
        if timeout {
            unavailable["SIMULATION_ATTEMPT_DEADLINE"] = 1.into();
            reasons.insert(0, "SIMULATION_ATTEMPT_DEADLINE");
        }
        assert_eq!(cost["unavailableReasons"], unavailable);
        let mut response = json!({"quality":{"costRanking":cost}});
        crate::quote_budget::publish(&mut response["quality"]);
        assert_eq!(response["quality"]["budgetReasons"], json!(reasons));
        assert!(!crate::state_policy::can_reuse_quote(&response));
    }
}
