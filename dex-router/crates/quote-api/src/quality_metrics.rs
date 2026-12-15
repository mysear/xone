//! Quality of responses delivered to callers, not worker occupancy. Reused
//! quotes carry their original search evidence, including candidate work.
use num_bigint::BigInt;
use num_traits::{Signed, Zero};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Mutex,
    },
};

const MAX_PROTOCOLS: usize = 512;
const RANGES: [&str; 10] = [
    "lt_-100",
    "-100_to_-10",
    "-10_to_-1",
    "-1_to_0",
    "zero",
    "0_to_1",
    "1_to_10",
    "10_to_100",
    "100_to_1000",
    "ge_1000",
];

// Do not cast token amounts or signed objectives to floating point. Even
// sub-basis-point changes must remain distinct from ties.
#[derive(Default)]
struct Distribution([AtomicU64; RANGES.len()]);

impl Distribution {
    fn record(&self, chain: &Self, change: BigInt, base: BigInt) {
        if base.is_zero() {
            return;
        }
        let magnitude = base.abs();
        let scaled = change * 10_000i32;
        let index = if scaled.is_zero() {
            4
        } else if scaled.is_negative() {
            [-100i32, -10, -1]
                .into_iter()
                .take_while(|&n| scaled >= &magnitude * n)
                .count()
        } else {
            5 + [1i32, 10, 100, 1000]
                .into_iter()
                .take_while(|&n| scaled >= &magnitude * n)
                .count()
        };
        self.0[index].fetch_add(1, Relaxed);
        chain.0[index].fetch_add(1, Relaxed);
    }
}

#[derive(Default)]
struct Direction {
    responses: AtomicU64,
    budget_exhausted: AtomicU64,
    retained_paths: AtomicU64,
    selected_pools: AtomicU64,
    traversal_samples: AtomicU64,
    traversal_steps: AtomicU64,
    simulation_samples: AtomicU64,
    simulation_attempts: AtomicU64,
    evaluated_candidates: AtomicU64,
    execution_rejections: AtomicU64,
    input_checks: AtomicU64,
    input_violations: AtomicU64,
    gross: Distribution,
    net: Distribution,
    fee: Distribution,
}

fn atoms(value: &Value) -> Option<BigInt> {
    value.as_str()?.parse().ok()
}

fn conserved(q: &Value, out: bool) -> Option<bool> {
    if out {
        let required = atoms(&q["requiredSellAmount"])?;
        // An indicative ExactOut estimate has no payer debit. Its input
        // budget still has to equal the required amount plus the remainder.
        let debit_matches = if q["estimateOnly"] == true && q.get("consumedIn").is_none() {
            true
        } else {
            atoms(&q["consumedIn"])? == required
        };
        Some(
            debit_matches
                && required + atoms(&q["unusedInputBudget"])? == atoms(&q["inputBudget"])?,
        )
    } else {
        Some(atoms(&q["consumedIn"])? + atoms(&q["refund"])? == atoms(&q["sellAmount"])?)
    }
}

fn selected_pools(q: &Value, out: bool) -> u64 {
    if let Some(pools) = q["executionBinding"]["touchedPoolIds"].as_array() {
        return pools.len() as u64;
    }
    // Addressless estimates do not have an execution binding. Deduplicate
    // physical IDs across routes; never export any of these as labels.
    let mut ids = BTreeSet::new();
    if let Some(routes) = q["routes"].as_array() {
        for route in routes {
            let path = if out { route } else { &route["path"] };
            if let Some(edges) = path["edges"].as_array() {
                ids.extend(edges.iter().filter_map(|edge| edge["pool_id"].as_str()));
            }
        }
    }
    ids.len() as u64
}

impl Direction {
    fn observe(&self, chain: &Self, q: &Value, out: bool) {
        // Decode each response once, including the pool set and full-width
        // token arithmetic. Both series must count the same evidence.
        let add = |counter: fn(&Self) -> &AtomicU64, n| {
            counter(self).fetch_add(n, Relaxed);
            counter(chain).fetch_add(n, Relaxed);
        };
        let quality = &q["quality"];
        add(|d| &d.responses, 1);
        if quality["budgetExhausted"] == true {
            add(|d| &d.budget_exhausted, 1);
        }
        if let Some(n) = quality["candidateSearch"]["retainedPaths"].as_u64() {
            add(|d| &d.retained_paths, n);
        }
        add(|d| &d.selected_pools, selected_pools(q, out));
        // Top-level traversal already includes the candidate phase and prior
        // retries. An inactive budget has no sample, even for a V2-only path.
        if let Some(n) = quality["traversalBudget"]["consumedSteps"].as_u64() {
            add(|d| &d.traversal_samples, 1);
            add(|d| &d.traversal_steps, n);
        }
        let ranking = &quality["costRanking"];
        let ordinary = ranking["simulationAttempts"].as_u64();
        let shared = ranking["sharedSimulationAttempts"].as_u64();
        let cumulative = ranking["requestAttempts"]["simulationPlans"].as_u64();
        if cumulative.is_some() || ordinary.is_some() || shared.is_some() {
            add(|d| &d.simulation_samples, 1);
            add(
                |d| &d.simulation_attempts,
                cumulative.unwrap_or_else(|| ordinary.unwrap_or(0) + shared.unwrap_or(0)),
            );
        }
        let optimizer = &ranking["optimizer"];
        if let (Some(n), Some(rejected)) = (
            optimizer["evaluated_candidates"].as_u64(),
            optimizer["execution_rejected_candidates"].as_u64(),
        ) {
            add(|d| &d.evaluated_candidates, n);
            add(|d| &d.execution_rejections, rejected);
        }
        if let Some(ok) = conserved(q, out) {
            add(|d| &d.input_checks, 1);
            if !ok {
                add(|d| &d.input_violations, 1);
            }
        }

        let amount = if out {
            "requiredSellAmount"
        } else {
            "grossBuyAmount"
        };
        let baseline = &quality["singleRouteBaseline"];
        if let (Some(selected), Some(single)) = (atoms(&q[amount]), atoms(&baseline[amount])) {
            let gain = if out {
                &single - selected
            } else {
                selected - &single
            };
            self.gross.record(&chain.gross, gain, single);
        }
        // Use the actual selected plan's cost. A late shared execution may
        // replace the optimizer's preferred ordered allocation.
        let objective = &q["costs"]["rankingObjective"];
        if let (Some(fee), Some(gross)) = (atoms(&objective["feeAtoms"]), atoms(&q[amount])) {
            self.fee.record(&chain.fee, fee, gross);
        }
        if ranking["costAdjustmentApplied"] == true && optimizer["cost_adjustment_applied"] == true
        {
            if let (Some(selected), Some(single)) = (
                atoms(&objective["signedAmountAtoms"]),
                atoms(&optimizer["best_single_route"]["signed_objective_token_units"]),
            ) {
                let gain = if out {
                    &single - selected
                } else {
                    selected - &single
                };
                self.net.record(&chain.net, gain, single);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Quality {
    total: ChainQuality,
    protocols: Mutex<BTreeMap<(String, String), u64>>,
    omitted_protocols: AtomicU64,
}

#[derive(Default)]
pub(super) struct ChainQuality {
    directions: [Direction; 2],
    conservation_errors: AtomicU64,
    amount_mismatches: AtomicU64,
}

impl Quality {
    pub(super) fn observe_with_chain(&self, q: &Value, chain: &ChainQuality) {
        let out = match q["kind"].as_str() {
            Some("EXACT_IN") => false,
            Some("EXACT_OUT") => true,
            _ => return,
        };
        self.total.directions[out as usize].observe(&chain.directions[out as usize], q, out);
        let (Some(chain), Some(versions)) =
            (q["chainKey"].as_str(), q["protocolViewIds"].as_object())
        else {
            return;
        };
        // Keys are from the validated QuoteView, never from user constraints.
        let mut map = self.protocols.lock().unwrap_or_else(|e| e.into_inner());
        for adapter in versions.keys() {
            let key = (chain.to_owned(), adapter.clone());
            if let Some(value) = map.get_mut(&key) {
                *value += 1;
            } else if map.len() < MAX_PROTOCOLS {
                map.insert(key, 1);
            } else {
                self.omitted_protocols.fetch_add(1, Relaxed);
            }
        }
    }

    pub(super) fn failure(&self, code: &str) {
        self.total.failure(code);
    }
}

impl ChainQuality {
    pub(super) fn failure(&self, code: &str) {
        let counter = match code {
            "INPUT_CONSERVATION" | "EXACT_OUT_TARGET_NOT_CONSERVED" => &self.conservation_errors,
            "SBF_AMOUNT_MISMATCH" | "PREPARATION_SIMULATION_AMOUNT_MISMATCH" => {
                &self.amount_mismatches
            }
            _ => return,
        };
        counter.fetch_add(1, Relaxed);
    }

    pub(super) fn publish(&self, text: &mut String, key: &str) {
        self.publish_series(
            text,
            "xone_quote_chain",
            &format!("{key},"),
            &format!("{{{key}}}"),
        );
    }

    fn publish_series(&self, text: &mut String, prefix: &str, labels: &str, scope: &str) {
        for (kind, d) in ["EXACT_IN", "EXACT_OUT"].into_iter().zip(&self.directions) {
            for (key, counter) in [
                ("responses", &d.responses),
                ("budget_exhausted", &d.budget_exhausted),
                ("retained_paths", &d.retained_paths),
                ("selected_pools", &d.selected_pools),
                ("traversal_samples", &d.traversal_samples),
                ("traversal_steps", &d.traversal_steps),
                ("simulation_samples", &d.simulation_samples),
                ("simulation_attempts", &d.simulation_attempts),
                ("evaluated_candidates", &d.evaluated_candidates),
                ("execution_rejections", &d.execution_rejections),
                ("input_checks", &d.input_checks),
                ("input_violations", &d.input_violations),
            ] {
                let _ = writeln!(
                    text,
                    "{prefix}_quality_{key}_total{{{labels}kind={kind:?}}} {}",
                    counter.load(Relaxed)
                );
            }
            for (comparison, dist) in [("gross", &d.gross), ("net", &d.net), ("fee", &d.fee)] {
                for (range, count) in RANGES.into_iter().zip(&dist.0) {
                    let _ = writeln!(text, "{prefix}_comparison_total{{{labels}kind={kind:?},comparison={comparison:?},range_bps={range:?}}} {}", count.load(Relaxed));
                }
            }
        }
        for (key, count) in [
            ("conservation_errors", &self.conservation_errors),
            ("amount_mismatches", &self.amount_mismatches),
        ] {
            let _ = writeln!(
                text,
                "{prefix}_quality_{key}_total{scope} {}",
                count.load(Relaxed)
            );
        }
    }
}

impl Quality {
    pub(super) fn prometheus(&self) -> String {
        let mut text = String::new();
        self.total.publish_series(&mut text, "xone_quote", "", "");
        let _ = writeln!(
            text,
            "xone_quote_quality_omitted_protocols_total {}",
            self.omitted_protocols.load(Relaxed)
        );
        let protocols = self
            .protocols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for ((chain, adapter), count) in protocols {
            let _ = writeln!(
                text,
                "xone_quote_protocol_total{{chain={chain:?},adapter={adapter:?}}} {count}"
            );
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn direction_and_full_width_signed_comparisons() {
        let quality = Quality::default();
        let fast = ChainQuality::default();
        let verified = ChainQuality::default();
        let mut q = json!({
            "kind":"EXACT_IN","chainKey":"evm:1",
            "protocolViewIds":{"pool-v1@v1":"view"},
            "sellAmount":"10","consumedIn":"8","refund":"2",
            "grossBuyAmount":"99","executionBinding":{"touchedPoolIds":["secret-pool"]},
            "quality":{
                "budgetExhausted":true,
                "candidateSearch":{"retainedPaths":4,"traversalBudget":{"consumedSteps":15}},
                "traversalBudget":{"consumedSteps":20},
                "singleRouteBaseline":{"grossBuyAmount":"100"},
                "costRanking":{"costAdjustmentApplied":true,"simulationAttempts":3,
                    "sharedSimulationAttempts":2,"optimizer":{
                        "evaluated_candidates":7,"execution_rejected_candidates":2,
                        "cost_adjustment_applied":true,
                        "best_single_route":{"signed_objective_token_units":"-10"}
                    }}
            },
            "costs":{"rankingObjective":{"feeAtoms":"108","signedAmountAtoms":"-9"}}
        });
        quality.observe_with_chain(&q, &fast);
        let d = &quality.total.directions[0];
        assert_eq!(d.gross.0[1].load(Relaxed), 1);
        assert_eq!(d.net.0[9].load(Relaxed), 1);
        assert_eq!(d.fee.0[9].load(Relaxed), 1);
        assert_eq!(d.traversal_steps.load(Relaxed), 20);
        assert_eq!(d.execution_rejections.load(Relaxed), 2);
        assert_eq!(d.simulation_attempts.load(Relaxed), 5);
        assert_eq!(d.input_checks.load(Relaxed), 1);
        assert_eq!(d.input_violations.load(Relaxed), 0);
        assert_eq!(d.budget_exhausted.load(Relaxed), 1);

        let large = BigInt::from(1u32) << 254usize;
        q["kind"] = "EXACT_OUT".into();
        q["inputBudget"] = (&large + 1u32).to_string().into();
        q["requiredSellAmount"] = large.to_string().into();
        q["consumedIn"] = large.to_string().into();
        q["unusedInputBudget"] = "2".into();
        q["quality"]["singleRouteBaseline"]["requiredSellAmount"] =
            (&large + 1u32).to_string().into();
        q["costs"]["rankingObjective"] =
            json!({"feeAtoms":"1","signedAmountAtoms":(&large+1u32).to_string()});
        q["quality"]["costRanking"]["optimizer"]["best_single_route"]
            ["signed_objective_token_units"] = large.to_string().into();
        quality.observe_with_chain(&q, &verified);
        let d = &quality.total.directions[1];
        assert_eq!(d.gross.0[5].load(Relaxed), 1);
        assert_eq!(d.net.0[3].load(Relaxed), 1);
        assert_eq!(d.input_violations.load(Relaxed), 1);
        let text = quality.prometheus();
        assert!(text.contains(r#"xone_quote_protocol_total{chain="evm:1",adapter="pool-v1@v1"} 2"#));
        assert!(!text.contains("secret-pool"));
        assert!(text.contains(r#"xone_quote_quality_responses_total{kind="EXACT_IN"} 1"#));
        assert!(text.contains(r#"xone_quote_quality_responses_total{kind="EXACT_OUT"} 1"#));
        assert_eq!(fast.directions[0].gross.0[1].load(Relaxed), 1);
        assert_eq!(fast.directions[0].fee.0[9].load(Relaxed), 1);
        assert_eq!(fast.directions[0].budget_exhausted.load(Relaxed), 1);
        assert_eq!(fast.directions[1].responses.load(Relaxed), 0);
        assert_eq!(verified.directions[0].responses.load(Relaxed), 0);
        assert_eq!(verified.directions[1].input_violations.load(Relaxed), 1);
        verified.failure("SBF_AMOUNT_MISMATCH");
        let mut series = String::new();
        verified.publish(&mut series, r#"chain="evm:1",verification="VERIFIED""#);
        assert!(series.contains(r#"xone_quote_chain_comparison_total{chain="evm:1",verification="VERIFIED",kind="EXACT_OUT",comparison="net",range_bps="-1_to_0"} 1"#));
        assert!(series.contains(r#"xone_quote_chain_quality_amount_mismatches_total{chain="evm:1",verification="VERIFIED"} 1"#));
        assert!(!series.contains("secret-pool"));
        assert!(!series.contains("pool-v1"));
    }

    #[test]
    fn refreshed_quote_counts_request_work_instead_of_cached_evidence() {
        let quality = Quality::default();
        let chain = ChainQuality::default();
        quality.observe_with_chain(&json!({
            "kind":"EXACT_IN", "chainKey":"evm:1",
            "quality":{"costRanking":{
                "simulationAttempts":3,"sharedSimulationAttempts":1,
                "requestAttempts":{"previousSimulationPlans":2,"simulationPlans":2,"reused":true}
            }}
        }), &chain);
        assert_eq!(
            quality.total.directions[0]
                .simulation_attempts
                .load(Relaxed),
            2
        );
        assert_eq!(chain.directions[0].simulation_attempts.load(Relaxed), 2);
    }

    #[test]
    fn estimates_without_evidence_are_not_counted_as_zero_cost_or_zero_work() {
        let quality = Quality::default();
        let chain = ChainQuality::default();
        quality.observe_with_chain(
            &json!({
                "kind":"EXACT_OUT", "estimateOnly":true, "requiredSellAmount":"4",
                "inputBudget":"10", "unusedInputBudget":"6",
                "routes":[{"edges":[{"pool_id":"a"},{"pool_id":"b"}]},{"edges":[{"pool_id":"b"}]}],
                "quality":{"singleRouteBaseline":{"requiredSellAmount":"0"}}
            }),
            &chain,
        );
        let d = &quality.total.directions[1];
        assert_eq!(d.selected_pools.load(Relaxed), 2);
        assert_eq!(d.traversal_samples.load(Relaxed), 0);
        assert_eq!(d.simulation_samples.load(Relaxed), 0);
        assert_eq!(d.input_checks.load(Relaxed), 1);
        assert_eq!(d.input_violations.load(Relaxed), 0);
        quality.observe_with_chain(
            &json!({"kind":"EXACT_OUT", "estimateOnly":true, "requiredSellAmount":"4",
            "inputBudget":"10", "unusedInputBudget":"5"}),
            &chain,
        );
        assert_eq!(d.input_violations.load(Relaxed), 1);
        for distribution in [&d.fee, &d.gross, &d.net] {
            assert!(distribution
                .0
                .iter()
                .all(|bucket| bucket.load(Relaxed) == 0));
        }
        quality.failure("INPUT_CONSERVATION");
        quality.failure("SBF_AMOUNT_MISMATCH");
        quality.failure("NO_ROUTE");
        assert_eq!(quality.total.conservation_errors.load(Relaxed), 1);
        assert_eq!(quality.total.amount_mismatches.load(Relaxed), 1);
    }
}
