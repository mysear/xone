//! Compare complete, funded paths on the same pinned request before pruning.
//! The optimizer still decides the final allocation and performs its own replay.
use super::*;
use xone_optimizer::{exact_out::ExactOutAllocation, AllocatedRoute, Allocation};
use xone_routing::{exact_out::ExactOutPathQuote, PathQuote};

const GROSS: &str = "GROSS_AMOUNT";
pub(crate) const FEE_PROBE_PLAN_DIVISOR: usize = 2;
pub(crate) const FEE_PROBE_TIME_DIVISOR: u32 = 4;

pub(crate) struct Pruning {
    comparable: bool,
    reason: &'static str,
    paths: usize,
    attempts: usize,
    retryable: bool,
    fees: Vec<(String, Amount)>,
}

impl Default for Pruning {
    fn default() -> Self {
        Self {
            comparable: false,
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
    (max / FEE_PROBE_PLAN_DIVISOR).min(max.saturating_sub(shared + 1))
}

impl Pruning {
    pub(crate) fn single_route_order(max: usize, splits: usize) -> &'static str {
        if capacity(max, splits) >= 2 {
            "ALL_FULL_PATHS_PRICED_NET_LEADER_FIRST_ELSE_GROSS_THEN_FUNDABLE_DIRECT"
        } else {
            "BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER"
        }
    }

    pub(crate) fn for_model(model: Option<&Model>) -> Self {
        Self {
            comparable: model.is_some_and(|m| {
                m.backend.is_some() && m.solana_api.is_none() && m.op_fee_reserves.is_none()
            }),
            ..Self::default()
        }
    }

    // Routing may skip the pricing callback entirely. Only a comparable model
    // would have spent simulation budget or benefited from retrying a timeout.
    pub(crate) fn observe_search_limits(&mut self, path_limit_hit: bool, deadline_hit: bool) {
        if path_limit_hit {
            self.paths = xone_routing::MAX_FEE_PROBE_PATHS + 1;
        }
        if path_limit_hit || deadline_hit {
            self.reason = if !self.comparable {
                "NO_COMPARABLE_EXECUTION_MODEL"
            } else if path_limit_hit {
                "PROBE_PATH_LIMIT"
            } else {
                "PROBE_DEADLINE"
            };
        }
    }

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
            "pathsLowerBound":self.paths > xone_routing::MAX_FEE_PROBE_PATHS,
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
        let Some(model) = model.filter(|_| self.comparable) else {
            return Ok(None);
        };
        if paths.len() < 2
            || paths.len() > capacity(model.plan_limit(), splits).saturating_sub(model.attempts)
        {
            self.reason = "PROBE_PLAN_LIMIT";
            return Ok(None);
        }
        let now = Instant::now();
        let until = now
            + cutoff.min(model.deadline).saturating_duration_since(now) / FEE_PROBE_TIME_DIVISOR;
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
    fn skipped_fee_probes_distinguish_budget_cuts_from_ineligible_models() {
        for exact_out in [false, true] {
            for (comparable, limit, deadline, reason, budgets, retryable) in [
                (
                    true,
                    true,
                    false,
                    "PROBE_PATH_LIMIT",
                    json!(["FEE_PROBE_PATH_LIMIT"]),
                    false,
                ),
                (
                    true,
                    false,
                    true,
                    "PROBE_DEADLINE",
                    json!(["SIMULATION_DEADLINE"]),
                    true,
                ),
                (
                    false,
                    true,
                    false,
                    "NO_COMPARABLE_EXECUTION_MODEL",
                    json!([]),
                    false,
                ),
                (
                    false,
                    false,
                    true,
                    "NO_COMPARABLE_EXECUTION_MODEL",
                    json!([]),
                    false,
                ),
                (true, false, false, "NOT_PROBED", json!([]), false),
                (false, false, false, "NOT_PROBED", json!([]), false),
            ] {
                let mut pruning = Pruning {
                    comparable,
                    ..Pruning::default()
                };
                pruning.observe_search_limits(limit, deadline);
                let disclosure = pruning.disclosure(exact_out);
                assert_eq!(disclosure["reason"], reason);
                assert_eq!(disclosure["paths"], if limit { 33 } else { 0 });
                assert_eq!(disclosure["pathsLowerBound"], limit);
                assert_eq!(disclosure["simulationAttempts"], 0);
                assert_eq!(disclosure["observations"], json!([]));
                assert_eq!(disclosure["objective"], GROSS);
                assert_eq!(disclosure["retryable"], retryable);
                let mut quote = json!({"quality":{
                    "candidateSearch":{"executionFeePruning":disclosure}
                }});
                crate::quote_budget::publish(&mut quote["quality"]);
                assert_eq!(quote["quality"]["budgetReasons"], budgets);
                assert_eq!(
                    quote["quality"]["budgetExhausted"],
                    comparable && (limit || deadline)
                );
                assert_eq!(crate::state_policy::can_reuse_quote(&quote), !retryable);
            }
        }
    }

    // Coverage map for §13.1/§15.3/§15.4. Each row is one of the fifteen
    // path/case cells. Existing tests are named explicitly so a later change
    // cannot silently turn this into a JSON-only matrix.
    //
    // | path             | all priced | partial Unavailable | all Unavailable | deadline | 33 paths |
    // | ExactIn address  | selected_candidate_cost_disclosure_reuses_audited_fees_without_claiming_complete_net | busy_does_not_mask_an_unavailable_price_or_remove_a_shared_basis | sbf_busy_cannot_hide_an_unpriced_candidate | fee_probe_limit_matrix_uses_pruning_disclosure_for_both_directions | fee_probe_limit_matrix_uses_pruning_disclosure_for_both_directions |
    // | ExactOut address | selected_candidate_cost_disclosure_reuses_audited_fees_without_claiming_complete_net | busy_does_not_mask_an_unavailable_price_or_remove_a_shared_basis | sbf_busy_cannot_hide_an_unpriced_candidate | fee_probe_limit_matrix_uses_pruning_disclosure_for_both_directions | fee_probe_limit_matrix_uses_pruning_disclosure_for_both_directions |
    // | Addressless estimate (both directions) | addressless_estimate_disclosure_comes_from_real_quote_response | addressless_estimate_disclosure_comes_from_real_quote_response | addressless_estimate_disclosure_comes_from_real_quote_response | addressless_estimate_disclosure_comes_from_real_quote_response (NOT_PROBED) | addressless_estimate_disclosure_comes_from_real_quote_response (NOT_PROBED) |
    //
    // The addressless row is deliberately marked NOT_PROBED. The real
    // estimate path never starts fee probing, so a fee timeout or fee-probe
    // path limit cannot be induced there. The real API assertions below still
    // require NOT_PROBED, GROSS_AMOUNT, AMOUNT_ESTIMATE_ONLY, and empty fee
    // budget reasons for both amount directions.
    #[test]
    fn fee_probe_limit_matrix_uses_pruning_disclosure_for_both_directions() {
        for exact_out in [false, true] {
            for (path_limit, deadline, reason, budget_reason) in [
                (true, false, "PROBE_PATH_LIMIT", "FEE_PROBE_PATH_LIMIT"),
                (false, true, "PROBE_DEADLINE", "SIMULATION_DEADLINE"),
            ] {
                let mut pruning = Pruning {
                    comparable: true,
                    ..Pruning::default()
                };
                pruning.observe_search_limits(path_limit, deadline);
                let disclosure = pruning.disclosure(exact_out);
                assert_eq!(disclosure["reason"], reason);
                assert_eq!(disclosure["objective"], GROSS);
                let mut quote =
                    json!({"quality":{"candidateSearch":{"executionFeePruning":disclosure}}});
                crate::quote_budget::publish(&mut quote["quality"]);
                assert_eq!(quote["quality"]["budgetReasons"], json!([budget_reason]));
                assert_eq!(quote["quality"]["budgetExhausted"], true);
            }
        }
    }

    #[tokio::test]
    async fn addressless_estimate_disclosure_comes_from_real_quote_response() {
        let (config, snapshot, request) = crate::cache_gc::tests::direct_v2_fixture();
        let api =
            crate::Api::with_quote_view_budget(config, crate::QuoteViewBudget::default()).unwrap();
        api.replica.install_baseline(snapshot).unwrap();
        let mut exact_out = request.clone();
        exact_out["caller"] = "".into();
        exact_out["recipient"] = "".into();
        let exact_out_response = api
            .quote_exact_out(serde_json::from_value(exact_out).unwrap())
            .await
            .unwrap();
        assert_eq!(exact_out_response["estimateOnly"], true);
        assert_eq!(
            exact_out_response["unavailableReason"],
            "AMOUNT_ESTIMATE_ONLY"
        );
        assert!(exact_out_response["netSellAmountEstimate"].is_null());
        assert_eq!(
            exact_out_response["quality"]["candidateSearch"]["executionFeePruning"]["reason"],
            "NOT_PROBED"
        );
        assert_eq!(
            exact_out_response["quality"]["candidateSearch"]["executionFeePruning"]["objective"],
            GROSS
        );
        assert_eq!(exact_out_response["quality"]["budgetExhausted"], false);
        assert_eq!(exact_out_response["quality"]["budgetReasons"], json!([]));

        let mut exact_in = request;
        exact_in["kind"] = "EXACT_IN".into();
        exact_in["sellAmount"] = exact_in["maxSellAmount"].clone();
        exact_in.as_object_mut().unwrap().remove("buyAmount");
        exact_in.as_object_mut().unwrap().remove("maxSellAmount");
        exact_in["caller"] = "".into();
        exact_in["recipient"] = "".into();
        let response = api
            .quote(serde_json::from_value(exact_in).unwrap())
            .await
            .unwrap();
        assert_eq!(response["estimateOnly"], true);
        assert_eq!(response["unavailableReason"], "AMOUNT_ESTIMATE_ONLY");
        assert!(response["netBuyAmountEstimate"].is_null());
        assert_eq!(
            response["quality"]["candidateSearch"]["executionFeePruning"]["reason"],
            "NOT_PROBED"
        );
        assert_eq!(
            response["quality"]["candidateSearch"]["executionFeePruning"]["objective"],
            GROSS
        );
        assert_eq!(response["quality"]["budgetExhausted"], false);
        assert_eq!(response["quality"]["budgetReasons"], json!([]));
    }

    #[test]
    fn absent_model_leaves_full_paths_in_gross_order() {
        let mut pruning = Pruning::for_model(None);
        assert!(pruning
            .prices(None, &[&1, &2], 1, Instant::now(), |_| unreachable!())
            .unwrap()
            .is_none());
        assert_eq!(pruning.disclosure(false)["objective"], GROSS);
        assert_eq!(
            pruning.disclosure(false)["reason"],
            "NO_COMPARABLE_EXECUTION_MODEL"
        );
        assert_eq!(pruning.disclosure(false)["pathsLowerBound"], false);
        assert_eq!(pruning.disclosure(true)["simulationAttempts"], 0);
    }
}
