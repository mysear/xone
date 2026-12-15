//! Compare complete, funded paths on the same pinned request before pruning.
//! The optimizer still decides the final allocation and performs its own replay.
use super::*;
use xone_optimizer::{exact_out::ExactOutAllocation, AllocatedRoute, Allocation};
use xone_routing::{exact_out::ExactOutPathQuote, PathQuote};

const GROSS: &str = "GROSS_AMOUNT";

pub(crate) struct Pruning {
    reason: &'static str,
    paths: usize,
    attempts: usize,
    retryable: bool,
    fees: Vec<(String, Amount)>,
}

impl Default for Pruning {
    fn default() -> Self {
        Self {
            reason: "NOT_PROBED",
            paths: 0,
            attempts: 0,
            retryable: false,
            fees: Vec::new(),
        }
    }
}

fn capacity(max: usize, splits: usize) -> usize {
    // The shared topology is not known until pruning finishes. Protect its
    // maximum possible reservation and at least one fresh ordinary attempt.
    let shared = if splits > 1 && max >= SHARED_FEE_RESERVE_DIVISOR {
        max.div_ceil(SHARED_FEE_RESERVE_DIVISOR)
            .min(max.saturating_sub(MIN_ORDINARY_FEE_PLANS))
            .min(xone_optimizer::MAX_SPLIT_REFINEMENT_STARTS)
    } else {
        0
    };
    (max / 2).min(max.saturating_sub(shared + 1))
}

impl Pruning {
    fn observe_failure(&mut self, reason: &str) {
        self.retryable |=
            retryable_worker_absence(reason) || reason == "SIMULATION_DEADLINE_EXHAUSTED";
    }

    pub(crate) fn disclosure(&self, exact_out: bool) -> Value {
        let applied = self.reason == "ALL_FULL_PATHS_PRICED";
        let objective = if !applied {
            GROSS
        } else if exact_out {
            "MIN_INPUT_PLUS_EXECUTION_FEE"
        } else {
            "MAX_OUTPUT_MINUS_EXECUTION_FEE"
        };
        json!({
            "scope":"FULL_ORDER_PATHS_BEFORE_PRUNING", "objective":objective,
            "reason":self.reason, "paths":self.paths, "simulationAttempts":self.attempts,
            "retryable":self.retryable || self.reason == "PROBE_DEADLINE",
            "feeUnit":if exact_out { "SELL_TOKEN_ATOMS" } else { "BUY_TOKEN_ATOMS" },
            "observations": self.fees.iter().map(|(hash, fee)|
                json!({"planHash":hash,"fee":fee})).collect::<Vec<_>>()
        })
    }

    pub(crate) fn prices<Q>(
        &mut self,
        model: Option<&mut Model>,
        paths: &[&Q],
        splits: usize,
        cutoff: Instant,
        mut prepare: impl FnMut(&Q) -> Result<Option<Selection>>,
    ) -> Result<Option<Vec<Amount>>> {
        self.paths = paths.len();
        self.reason = "NO_COMPARABLE_EXECUTION_MODEL";
        let Some(model) = model.filter(|m| {
            m.backend.is_some() && m.solana_api.is_none() && m.op_fee_reserves.is_none()
        }) else {
            return Ok(None);
        };
        if paths.len() < 2
            || paths.len() > capacity(model.max_plans, splits).saturating_sub(model.attempts)
        {
            self.reason = "PROBE_PLAN_LIMIT";
            return Ok(None);
        }
        let now = Instant::now();
        let until = now + cutoff.min(model.deadline).saturating_duration_since(now) / 4;
        let mut fees = Vec::with_capacity(paths.len());
        for path in paths {
            model.check_request()?;
            if Instant::now() >= until {
                self.reason = "PROBE_DEADLINE";
                return Ok(None);
            }
            let Some(selection) = prepare(path)? else {
                self.reason = "PATH_NOT_EXECUTABLE";
                return Ok(None);
            };
            let hash = selection.plan_hash().to_owned();
            let before = model.attempts;
            let result = model.probe_fee(selection, until, self);
            self.attempts += model.attempts - before;
            let fee = result?;
            if Instant::now() >= until {
                self.reason = "PROBE_DEADLINE";
                return Ok(None);
            }
            let Some(fee) = fee else {
                self.reason = "FEE_UNAVAILABLE";
                return Ok(None);
            };
            self.fees.push((hash, fee.clone()));
            fees.push(fee);
        }
        self.reason = "ALL_FULL_PATHS_PRICED";
        Ok(Some(fees))
    }

    // A single fully quoted path already includes funded execution amounts.
    // Do not replay ticks or clone the entire pool graph for a search hint.
    pub(crate) fn exact_in(path: &PathQuote, amount: &Amount) -> Option<Allocation> {
        if path.amount_in != *amount
            || path
                .edges
                .iter()
                .any(|e| e.protocol == xone_domain::trident::PROFILE)
        {
            return None;
        }
        Some(Allocation {
            sell_amount: amount.clone(),
            gross_buy_amount: path.amount_out.clone(),
            net_buy_amount: path.amount_out.clone(),
            refund: Amount::zero(),
            routes: vec![AllocatedRoute {
                path: path.clone(),
                amount_in: amount.clone(),
                amount_out: path.amount_out.clone(),
            }],
            route_amounts: Vec::new(),
        })
    }

    pub(crate) fn exact_out(
        path: &ExactOutPathQuote,
        target: &Amount,
        limit: &Amount,
    ) -> Option<ExactOutAllocation> {
        if path.output_target() != target || path.amount_out < *target || path.amount_in > *limit {
            return None;
        }
        Some(ExactOutAllocation {
            required_input: path.amount_in.clone(),
            target_output: target.clone(),
            gross_buy_amount: (path.amount_out != *target).then(|| path.amount_out.clone()),
            input_budget: limit.clone(),
            unused_input_budget: Amount(&limit.0 - &path.amount_in.0),
            routes: vec![path.clone()],
        })
    }
}

impl Model {
    fn probe_fee(
        &mut self,
        selection: Selection,
        until: Instant,
        pruning: &mut Pruning,
    ) -> Result<Option<Amount>> {
        let hash = selection.plan_hash().to_owned();
        if let Some((fee, _)) = self.pruning_fees.get(&hash) {
            return Ok(Some(fee.clone()));
        }
        let (input, output, exact_out) = match &selection {
            Selection::ExactIn(c) => {
                let a = &c.plan.allocation;
                (a.sell_amount.clone(), a.gross_buy_amount.clone(), false)
            }
            Selection::ExactOut(c) => {
                let a = &c.plan.allocation;
                (a.required_input.clone(), a.gross_output().clone(), true)
            }
        };
        // Share attempts, execution deadlines and cancellation with the main
        // model, without making dropped paths incumbents or pricing failures
        // of the later allocation search.
        let saved_cutoff = std::mem::replace(&mut self.fee_cutoff, until);
        let saved_reason = self.ordinary_fee_cutoff_reason.take();
        let saved_unavailable = std::mem::take(&mut self.unavailable);
        let assessment = self.evaluate_plan(selection, &hash, &input, &output, exact_out);
        // A successful optimization of the surviving routes cannot establish
        // that the same routes would survive a retry with a healthy worker.
        for reason in self.unavailable.keys() {
            pruning.observe_failure(reason);
        }
        self.fee_cutoff = saved_cutoff;
        self.ordinary_fee_cutoff_reason = saved_reason;
        self.unavailable = saved_unavailable;
        let evidence = self.evidence.remove(&hash);
        if let CandidateCost::Priced(fee) = assessment? {
            let execution = evidence.ok_or_else(|| err("CANDIDATE_EXECUTION_EVIDENCE_MISSING"))?;
            self.pruning_fees.insert(hash, (fee.clone(), execution));
            return Ok(Some(fee));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_path_probes_reserve_ordinary_and_shared_attempts() {
        assert_eq!(capacity(1, 1), 0);
        assert_eq!(capacity(4, 1), 2);
        for max in 3usize..=16 {
            let shared = max
                .div_ceil(SHARED_FEE_RESERVE_DIVISOR)
                .min(max - MIN_ORDINARY_FEE_PLANS)
                .min(xone_optimizer::MAX_SPLIT_REFINEMENT_STARTS);
            assert!(capacity(max, 2) + shared < max);
        }
    }

    #[test]
    fn pruning_matches_funded_optimizer_commitments_in_both_directions() {
        let (config, snapshot, request) = crate::cache_gc::tests::direct_v2_fixture();
        let req: crate::exact_out::ExactOutRequest = serde_json::from_value(request).unwrap();
        let graph = xone_routing::Graph::build(&snapshot.pools).unwrap();
        let edge = graph
            .edges_between(&req.sell_token, &req.buy_token)
            .next()
            .unwrap()
            .clone();
        let ctx = Context {
            chain_key: req.chain_key,
            caller: req.caller,
            recipient: req.recipient,
            sell_token: req.sell_token,
            buy_token: req.buy_token,
            slippage_bps: req.slippage_bps,
            deadline_ms: snapshot.reference.block.timestamp_ms + 5000,
        };
        let funds = xone_routing::Funds {
            sender: &ctx.caller,
            recipient: &ctx.recipient,
        };
        let out = xone_optimizer::exact_out::evaluate_allocation(
            &snapshot.pools,
            &[xone_optimizer::exact_out::ExactOutProposal {
                edges: vec![edge.clone()],
                amount_out: req.buy_amount.clone(),
            }],
            &req.buy_amount,
            &req.max_sell_amount,
            funds,
        )
        .unwrap();
        let hinted =
            Pruning::exact_out(&out.routes[0], &req.buy_amount, &req.max_sell_amount).unwrap();
        let commit = |a| {
            xone_execution_plan::exact_out::build(
                &ctx,
                a,
                &snapshot.reference,
                &config.economic_hash,
            )
            .unwrap()
            .plan_hash
        };
        assert_eq!(commit(&out), commit(&hinted));
        assert!(Pruning::exact_out(&out.routes[0], &req.buy_amount, &Amount::zero()).is_none());
        let path = PathQuote {
            edges: vec![edge],
            tokens: vec![ctx.sell_token.clone(), ctx.buy_token.clone()],
            amount_in: out.required_input.clone(),
            amount_out: Amount::zero(),
        };
        let input = xone_optimizer::evaluate_allocation_with_funds(
            &snapshot.pools,
            &[AllocatedRoute {
                amount_in: path.amount_in.clone(),
                amount_out: Amount::zero(),
                path,
            }],
            &Amount::zero(),
            funds,
        )
        .unwrap();
        let hinted = Pruning::exact_in(&input.routes[0].path, &input.sell_amount).unwrap();
        let commit = |a| {
            xone_execution_plan::build(&ctx, a, &snapshot.reference, &config.economic_hash)
                .unwrap()
                .plan_hash
        };
        assert_eq!(commit(&input), commit(&hinted));
        assert!(Pruning::exact_in(&input.routes[0].path, &Amount::zero()).is_none());
    }

    #[test]
    fn transient_pruning_fallback_prevents_reuse_after_successful_optimization() {
        for exact_out in [false, true] {
            for (reason, worker, retryable) in [
                ("FEE_UNAVAILABLE", "SIMULATION_BUSY", true),
                ("FEE_UNAVAILABLE", "SIMULATION_WORKER_IO", true),
                ("FEE_UNAVAILABLE", "SIMULATION_ATTEMPT_DEADLINE", true),
                ("PROBE_DEADLINE", "", true),
                ("FEE_UNAVAILABLE", "LOCAL_SOURCE_MISMATCH", false),
                ("PROBE_PLAN_LIMIT", "", false),
            ] {
                let mut pruning = Pruning {
                    reason,
                    ..Pruning::default()
                };
                pruning.observe_failure(worker);
                let mut quote = json!({"quality":{
                    "candidateSearch":{"executionFeePruning":pruning.disclosure(exact_out)},
                    "costRanking":{"simulationRetryable":false,"costAdjustmentApplied":true}
                }});
                crate::quote_budget::publish(&mut quote["quality"]);
                assert_eq!(
                    quote["quality"]["candidateSearch"]["executionFeePruning"]["retryable"],
                    retryable
                );
                assert_eq!(crate::state_policy::can_reuse_quote(&quote), !retryable);
                assert_eq!(
                    quote["quality"]["budgetExhausted"],
                    matches!(reason, "PROBE_DEADLINE" | "PROBE_PLAN_LIMIT")
                );
            }
        }
    }

    #[test]
    fn absent_model_leaves_full_paths_in_gross_order() {
        let mut pruning = Pruning::default();
        assert!(pruning
            .prices(None, &[&1, &2], 1, Instant::now(), |_| unreachable!())
            .unwrap()
            .is_none());
        assert_eq!(pruning.disclosure(false)["objective"], GROSS);
        assert_eq!(pruning.disclosure(true)["simulationAttempts"], 0);
    }
}
