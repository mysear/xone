//! Price every candidate using its own Router02 or OrderedV2Split receipt.
//! Rates are synthetic quote-token atoms per wei, never a live valuation.
use super::ordered::{self, Fixture};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};
use xone_domain::{Amount, Result};
use xone_execution_plan::{
    self as plan,
    ordered_v2::{self, SplitPlan},
    Context,
};
use xone_optimizer::{
    exact_out, optimize_with_costs_and_refinement, OptimizationExecution, OptimizationLimits,
    RefinementExecution,
};
use xone_routing::{Budget, Funds, Graph, SearchExecution};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receipt {
    id: usize,
    gas_used: Amount,
    effective_gas_price: Amount,
}

fn measure(candidate: Value, rate: Option<u32>) -> Result<Option<Amount>> {
    // Keep the protocol separate from the Rust test runner's progress line.
    println!("\nXONE_FEE {candidate}");
    io::stdout().flush().unwrap();
    let mut line = String::new();
    io::stdin().read_line(&mut line).unwrap();
    let receipt: Receipt = serde_json::from_str(&line).expect("one receipt per candidate");
    assert_eq!(candidate["id"], receipt.id);
    assert!(receipt.gas_used > Amount::zero());
    assert!(receipt.effective_gas_price > Amount::zero());
    let wei = receipt.gas_used.0 * receipt.effective_gas_price.0;
    // Unknown value still requires successful execution and the raw fee.
    rate.map(|r| Amount::checked(wei * r)).transpose()
}

fn compare(
    f: &Fixture,
    graph: &Graph,
    case: usize,
    scenario: &str,
    rate: Option<u32>,
    next_id: &mut usize,
) -> Result<Value> {
    let pools = &f.snapshot.pools;
    let reference = &f.snapshot.reference;
    let policy = &f.config.economic_hash;
    let routing = &f.config.config.routing;
    let (sell, buy) = if case < 2 { (0, 3) } else { (3, 0) };
    let context = Context {
        chain_key: reference.block.chain_key.clone(),
        caller: f.caller.clone(),
        recipient: f.recipient.clone(),
        sell_token: f.tokens[sell].clone(),
        buy_token: f.tokens[buy].clone(),
        slippage_bps: 50,
        deadline_ms: reference.block.timestamp_ms + routing.quote_ttl_ms,
    };
    let funds = Some(Funds {
        sender: &context.caller,
        recipient: &context.recipient,
    });
    let budget = Budget {
        split_parts: routing.split_parts,
        max_hops: routing.max_hops,
        max_candidates: routing.max_candidates,
        max_expansions: routing.max_expansions,
    };
    let search = SearchExecution {
        max_pools_per_hop: routing.max_pools_per_hop,
        control: None,
        funds,
    };
    let limits = OptimizationLimits {
        parts: routing.split_parts,
        max_splits: routing.max_splits,
        max_evaluations: routing.allocation_evaluation_limit(),
    };
    let refinement = RefinementExecution {
        execution: OptimizationExecution {
            budget: None,
            funds,
        },
        // Offline wall-time guard for the synchronous execution driver.
        refine_until: Instant::now() + Duration::from_secs(120),
    };
    let mut measured = Vec::new();
    let mut evaluate = |split: SplitPlan| {
        let router = &f.executor.router;
        let transaction = match &split {
            SplitPlan::ExactIn(p) if p.allocation.routes.len() == 1 => {
                plan::bind_v2_execution(p, pools, router, &f.allowed)?.transaction
            }
            SplitPlan::ExactOut(p) if p.allocation.routes.len() == 1 => {
                plan::bind_v2_exact_out_execution(p, pools, router, &f.allowed)?.transaction
            }
            _ => ordered_v2::bind(&split, pools, &f.executor, &f.allowed)?.transaction,
        };
        let p = match split {
            SplitPlan::ExactIn(p) => json!(p),
            SplitPlan::ExactOut(p) => json!(p),
        };
        let id = *next_id;
        *next_id += 1;
        measured.push((id, p["plan_hash"].clone()));
        measure(
            json!({
                "id":id, "case":case, "scenario":scenario, "rate":rate.map(|n| n.to_string()),
                "plan":p, "transaction":transaction,
            }),
            rate,
        )
    };
    let total: Amount = ordered::AMOUNT.parse()?;
    let sell = &context.sell_token;
    let buy = &context.buy_token;
    let (winner, ranking, evaluations, budget_exhausted) = if case % 2 == 1 {
        let paths =
            xone_routing::exact_out::search(graph, pools, sell, buy, &total, budget, search)?;
        let build = |a: &exact_out::ExactOutAllocation| {
            plan::exact_out::build(&context, a, reference, policy)
        };
        let result = exact_out::optimize_with_costs_and_refinement(
            pools,
            &paths.candidates,
            &total,
            &ordered::CAP.parse()?,
            limits,
            refinement,
            &mut |a| evaluate(SplitPlan::ExactOut(build(a)?)),
        )?;
        let o = result.optimization;
        (
            build(&o.allocation)?.plan_hash,
            result.ranking,
            o.evaluations,
            o.budget_exhausted,
        )
    } else {
        let paths = xone_routing::search_bounded_with_funds(
            graph, pools, sell, buy, &total, budget, search,
        )?;
        let build = |a: &xone_optimizer::Allocation| plan::build(&context, a, reference, policy);
        let result = optimize_with_costs_and_refinement(
            pools,
            &paths.candidates,
            &total,
            limits,
            refinement,
            &mut |a| evaluate(SplitPlan::ExactIn(build(a)?)),
        )?;
        let o = result.optimization;
        (
            build(&o.allocation)?.plan_hash,
            result.ranking,
            o.evaluations,
            o.budget_exhausted,
        )
    };
    let selected = measured
        .iter()
        .find(|(_, hash)| hash == &winner)
        .expect("winner must have an execution receipt")
        .0;
    assert_eq!(measured.len(), ranking.evaluated_candidates);
    assert!(evaluations <= limits.max_evaluations);
    assert_eq!(ranking.cost_adjustment_applied, rate.is_some());
    Ok(json!({
        "case":case, "scenario":scenario, "rate":rate.map(|n| n.to_string()),
        "selected":selected, "evaluations":evaluations,
        "budget_exhausted":budget_exhausted, "ranking":ranking,
    }))
}

pub(super) fn replay() {
    let f = ordered::fixture().unwrap();
    let graph = Graph::build(&f.snapshot.pools).unwrap();
    let mut next_id = 0;
    let mut rows = Vec::new();
    for case in 0..4 {
        for (scenario, rate) in [
            ("low", Some(1)),
            ("high", Some(1_000_000)),
            ("unknown", None),
        ] {
            rows.push(compare(&f, &graph, case, scenario, rate, &mut next_id).unwrap());
        }
    }
    ordered::write_report(&json!({
        "offline":true, "production":false, "freshness_claimed":false, "parser_output":false,
        "economic_policy":f.economic_policy, "snapshot":f.snapshot, "rows":rows,
    }))
    .unwrap();
}
