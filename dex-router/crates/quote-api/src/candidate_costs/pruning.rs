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
    rank_applied: bool,
    path_limit_hit: bool,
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
            rank_applied: false,
            path_limit_hit: false,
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
            self.path_limit_hit = true;
            self.rank_applied |= self.reason == "ALL_FULL_PATHS_PRICED";
            self.paths = self.paths.max(xone_routing::MAX_FEE_PROBE_PATHS + 1);
        }
        if deadline_hit {
            if self.comparable {
                self.reason = "PROBE_DEADLINE";
            } else if self.reason == "NOT_PROBED" {
                self.reason = "NO_COMPARABLE_EXECUTION_MODEL";
            }
        } else if path_limit_hit && matches!(self.reason, "ALL_FULL_PATHS_PRICED" | "NOT_PROBED") {
            self.reason = if !self.comparable {
                "NO_COMPARABLE_EXECUTION_MODEL"
            } else {
                "PROBE_PATH_LIMIT"
            };
        }
    }

    fn observe_failure(&mut self, reason: &str) {
        self.retryable |=
            retryable_worker_absence(reason) || reason == "SIMULATION_DEADLINE_EXHAUSTED";
    }

    pub(crate) fn disclosure(&self, exact_out: bool) -> Value {
        let applied = self.rank_applied || self.reason == "ALL_FULL_PATHS_PRICED";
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
            "pathLimitHit":self.path_limit_hit,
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
        let available = capacity(model.plan_limit(), splits).saturating_sub(model.attempts);
        let probe_count = paths.len().min(available);
        if probe_count < 2 {
            self.reason = "PROBE_PLAN_LIMIT";
            return Ok(None);
        }
        let now = Instant::now();
        let until = now
            + cutoff.min(model.deadline).saturating_duration_since(now) / FEE_PROBE_TIME_DIVISOR;
        let mut fees = Vec::with_capacity(probe_count);
        for path in &paths[..probe_count] {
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
        self.rank_applied = true;
        self.reason = if probe_count < paths.len() {
            "PROBE_PLAN_LIMIT"
        } else {
            "ALL_FULL_PATHS_PRICED"
        };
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

    #[tokio::test]
    async fn prices_uses_a_real_model_capacity_prefix_and_keeps_total_paths() {
        let (config, snapshot, request) = crate::cache_gc::tests::direct_v2_fixture();
        let policy = config.economic_hash.clone();
        let api = crate::Api::new(config).unwrap();
        api.replica.install_baseline(snapshot.clone()).unwrap();
        let req: crate::exact_out::ExactOutRequest = serde_json::from_value(request).unwrap();
        let graph = xone_routing::Graph::build(&snapshot.pools).unwrap();
        let edge = graph
            .edges_between(&req.sell_token, &req.buy_token)
            .next()
            .unwrap()
            .clone();
        let funds = xone_routing::Funds {
            sender: &req.caller,
            recipient: &req.recipient,
        };
        let out = xone_optimizer::exact_out::evaluate_allocation(
            &snapshot.pools,
            &[xone_optimizer::exact_out::ExactOutProposal {
                edges: vec![edge],
                amount_out: req.buy_amount.clone(),
            }],
            &req.buy_amount,
            &req.max_sell_amount,
            funds,
        )
        .unwrap();
        let allocation =
            Pruning::exact_out(&out.routes[0], &req.buy_amount, &req.max_sell_amount).unwrap();
        let context = Context {
            chain_key: req.chain_key,
            caller: req.caller,
            recipient: req.recipient,
            sell_token: req.sell_token,
            buy_token: req.buy_token,
            slippage_bps: req.slippage_bps,
            deadline_ms: snapshot.reference.block.timestamp_ms + 5000,
        };
        let plan = xone_execution_plan::exact_out::build(
            &context,
            &allocation,
            &snapshot.reference,
            &policy,
        )
        .unwrap();
        let view = api.replica.quote_view("evm:31337").unwrap();
        let selection = ordered_exact_out(view.clone(), plan);
        for max in [16usize, 8, 4, 2] {
            for splits in [1usize, 2] {
                for count in [2usize, 8, 9, 32, 33, 64] {
                    let cutoff = Instant::now() + std::time::Duration::from_secs(10);
                    let mut model = Model::new(
                        &api,
                        None,
                        view.clone(),
                        Arc::new(AtomicBool::new(false)),
                        cutoff,
                        false,
                    );
                    model.max_plans = max;
                    model.pruning_fees.insert(
                        selection.plan_hash().to_owned(),
                        (Amount(7u64.into()), json!({})),
                    );
                    let mut pruning = Pruning {
                        comparable: true,
                        ..Pruning::default()
                    };
                    let paths: Vec<_> = (0..count).collect();
                    let path_refs: Vec<_> = paths.iter().collect();
                    let result = pruning
                        .prices(Some(&mut model), &path_refs, splits, cutoff, |_| {
                            Ok(Some(selection.clone()))
                        })
                        .unwrap();
                    let available = capacity(max, splits);
                    let billed = count.min(available);
                    assert_eq!(
                        result.as_ref().map(Vec::len),
                        (billed >= 2).then_some(billed)
                    );
                    assert!(model.attempts <= available);
                    assert!(pruning.attempts <= available);
                    let disclosure = pruning.disclosure(true);
                    assert_eq!(disclosure["paths"], count);
                    assert_eq!(
                        disclosure["observations"].as_array().unwrap().len(),
                        if billed >= 2 { billed } else { 0 }
                    );
                    assert_eq!(
                        disclosure["reason"],
                        if billed < 2 {
                            "PROBE_PLAN_LIMIT"
                        } else if billed < count {
                            "PROBE_PLAN_LIMIT"
                        } else {
                            "ALL_FULL_PATHS_PRICED"
                        }
                    );
                    assert_eq!(
                        disclosure["objective"],
                        if billed >= 2 {
                            "MIN_INPUT_PLUS_EXECUTION_FEE"
                        } else {
                            GROSS
                        }
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn search_with_candidate_costs_uses_real_model_prefix_for_direct_v2_pools() {
        async fn run(exact_out: bool, pool_count: usize, scenario: u8) {
            let (mut config, mut snapshot, request) = crate::cache_gc::tests::direct_v2_fixture();
            config.config.routing.max_hops = 1;
            config.config.routing.max_splits = 1;
            config.config.routing.max_candidates = 1;
            config.config.routing.max_expansions = 4096;
            config.config.routing.max_pools_per_hop = None;
            let api = crate::Api::new(config).unwrap();
            let req: crate::exact_out::ExactOutRequest = serde_json::from_value(request).unwrap();
            let template = snapshot
                .pools
                .iter()
                .find(|pool| {
                    pool.token0 == req.sell_token
                        && pool.token1 == req.buy_token
                        && pool.protocol == xone_domain::v2_swap::PROFILE
                })
                .cloned()
                .expect("direct V2 fixture pool");
            let reserve0 = Amount((1_000_000_000_000_000_000_000_000u128).into());
            snapshot.pools = (0..pool_count)
                .map(|i| {
                    let mut pool = template.clone();
                    pool.pool_id = format!("0x{:040x}", 0x1000 + i);
                    pool.reserve0 = reserve0.clone();
                    pool.reserve1 = Amount(
                        (1_000_000_000_000_000_000_000_000u128
                            + (i as u128) * 10_000_000_000_000_000_000_000u128)
                            .into(),
                    );
                    let (raw0, raw1) = (pool.reserve0.clone(), pool.reserve1.clone());
                    let swap = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
                    swap.raw_balance0 = raw0;
                    swap.raw_balance1 = raw1;
                    pool
                })
                .collect();
            snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
            api.replica.install_baseline(snapshot.clone()).unwrap();
            let view = api.replica.quote_view("evm:31337").unwrap();
            let policy = api.config.economic_hash.clone();
            let input = Amount((1_000_000_000_000_000_000_000u128).into());
            let target = Amount((1_000_000_000_000_000_000_000u128).into());
            let max_sell = Amount((2_000_000_000_000_000_000_000u128).into());
            let context = Context {
                chain_key: req.chain_key.clone(),
                caller: req.caller.clone(),
                recipient: req.recipient.clone(),
                sell_token: req.sell_token.clone(),
                buy_token: req.buy_token.clone(),
                slippage_bps: req.slippage_bps,
                deadline_ms: snapshot.reference.block.timestamp_ms + 60_000,
            };
            let mut gross = snapshot
                .pools
                .iter()
                .map(|pool| {
                    let value = if exact_out {
                        xone_protocol_math::quote_exact_out(pool, &target, true)
                            .unwrap()
                            .amount_in
                    } else {
                        xone_protocol_math::quote_exact_in(pool, &input, true)
                            .unwrap()
                            .amount_out
                    };
                    (pool.pool_id.clone(), value)
                })
                .collect::<Vec<_>>();
            gross.sort_by(|left, right| {
                if exact_out {
                    left.1.cmp(&right.1)
                } else {
                    right.1.cmp(&left.1)
                }
                .then_with(|| left.0.cmp(&right.0))
            });
            for pair in gross.windows(2) {
                assert_ne!(pair[0].1, pair[1].1, "gross amounts must be distinct");
            }
            let first = gross[0].1.clone();
            let second = gross[1].1.clone();
            let large_fee = Amount((100_000_000_000_000_000_000_000u128).into());
            let gap = if first >= second {
                &first.0 - &second.0
            } else {
                &second.0 - &first.0
            };
            assert!(large_fee.0 > gap);
            let fee_by_pool = gross
                .iter()
                .enumerate()
                .map(|(rank, (pool_id, _))| {
                    let fee = match scenario {
                        0 => Amount::zero(),
                        1 if rank == 0 => large_fee.clone(),
                        2 if rank < 7 => large_fee.clone(),
                        3 if rank < 8 => large_fee.clone(),
                        _ => Amount::zero(),
                    };
                    (pool_id.clone(), fee)
                })
                .collect::<BTreeMap<_, _>>();
            let expected_pool = match scenario {
                0 => gross[0].0.clone(),
                1 => gross[1].0.clone(),
                2 => gross[7].0.clone(),
                3 => gross[0].0.clone(),
                _ => unreachable!(),
            };
            let expected_prefix = gross
                .iter()
                .take(8)
                .map(|(pool_id, _)| pool_id.clone())
                .collect::<Vec<_>>();
            let cancelled = Arc::new(AtomicBool::new(false));
            let cutoff = Instant::now() + Duration::from_secs(10);
            let mut model = Model::new(&api, None, view.clone(), cancelled.clone(), cutoff, false);
            model.max_plans = 16;
            let mut pruning = Pruning {
                comparable: true,
                ..Pruning::default()
            };
            let mut callback_ids = Vec::new();
            let mut callback_calls = 0;
            let mut plan_hash_by_pool = BTreeMap::new();
            let (selected_pool, path_limit_hit, deadline_hit) = if exact_out {
                let mut costs = |paths: &[&ExactOutPathQuote]| -> Result<Option<Vec<Amount>>> {
                    callback_calls += 1;
                    let mut prepared = BTreeMap::new();
                    for path in paths {
                        let allocation = Pruning::exact_out(path, &target, &max_sell).unwrap();
                        let plan = xone_execution_plan::exact_out::build(
                            &context,
                            &allocation,
                            &snapshot.reference,
                            &policy,
                        )
                        .unwrap();
                        plan_hash_by_pool
                            .insert(path.edges[0].pool_id.clone(), plan.plan_hash.clone());
                        let fee = fee_by_pool[&path.edges[0].pool_id].clone();
                        model
                            .pruning_fees
                            .insert(plan.plan_hash.clone(), (fee, json!({"test":true})));
                        prepared.insert(
                            path.edges.clone(),
                            crate::candidate_costs::ordered_exact_out(view.clone(), plan),
                        );
                    }
                    pruning.prices(Some(&mut model), paths, 1, cutoff, |path| {
                        callback_ids.push(path.edges[0].pool_id.clone());
                        Ok(prepared.remove(&path.edges))
                    })
                };
                let result = xone_routing::exact_out::search_with_candidate_costs(
                    &view.graph,
                    &view.pools,
                    (&req.sell_token, &req.buy_token),
                    (&target, &max_sell),
                    xone_routing::Budget {
                        split_parts: 1,
                        max_hops: 1,
                        max_candidates: 1,
                        max_expansions: 4096,
                    },
                    xone_routing::SearchExecution {
                        max_pools_per_hop: None,
                        control: Some(xone_routing::SearchControl {
                            cancel: &cancelled,
                            deadline: cutoff,
                        }),
                        funds: Some(xone_routing::Funds {
                            sender: &req.caller,
                            recipient: &req.recipient,
                        }),
                    },
                    xone_routing::SplitRefinement {
                        cutoff,
                        max_splits: 1,
                    },
                    |_| None,
                    &mut costs,
                )
                .unwrap();
                (
                    result.candidates[0].edges[0].pool_id.clone(),
                    result.fee_probe_path_limit_hit,
                    result.fee_probe_deadline_hit,
                )
            } else {
                let mut costs = |paths: &[&PathQuote]| -> Result<Option<Vec<Amount>>> {
                    callback_calls += 1;
                    let mut prepared = BTreeMap::new();
                    for path in paths {
                        let allocation = Pruning::exact_in(path, &input).unwrap();
                        let plan = xone_execution_plan::build(
                            &context,
                            &allocation,
                            &snapshot.reference,
                            &policy,
                        )
                        .unwrap();
                        plan_hash_by_pool
                            .insert(path.edges[0].pool_id.clone(), plan.plan_hash.clone());
                        let fee = fee_by_pool[&path.edges[0].pool_id].clone();
                        model
                            .pruning_fees
                            .insert(plan.plan_hash.clone(), (fee, json!({"test":true})));
                        prepared.insert(
                            path.edges.clone(),
                            crate::candidate_costs::ordered_exact_in(view.clone(), plan),
                        );
                    }
                    pruning.prices(Some(&mut model), paths, 1, cutoff, |path| {
                        callback_ids.push(path.edges[0].pool_id.clone());
                        Ok(prepared.remove(&path.edges))
                    })
                };
                let result = xone_routing::search_with_candidate_costs(
                    &view.graph,
                    &view.pools,
                    (&req.sell_token, &req.buy_token),
                    &input,
                    xone_routing::Budget {
                        split_parts: 1,
                        max_hops: 1,
                        max_candidates: 1,
                        max_expansions: 4096,
                    },
                    xone_routing::SearchExecution {
                        max_pools_per_hop: None,
                        control: Some(xone_routing::SearchControl {
                            cancel: &cancelled,
                            deadline: cutoff,
                        }),
                        funds: Some(xone_routing::Funds {
                            sender: &req.caller,
                            recipient: &req.recipient,
                        }),
                    },
                    xone_routing::SplitRefinement {
                        cutoff,
                        max_splits: 1,
                    },
                    |_| None,
                    &mut costs,
                )
                .unwrap();
                (
                    result.candidates[0].edges[0].pool_id.clone(),
                    result.fee_probe_path_limit_hit,
                    result.fee_probe_deadline_hit,
                )
            };
            pruning.observe_search_limits(path_limit_hit, deadline_hit);
            assert_eq!(callback_calls, 1);
            assert_eq!(callback_ids, expected_prefix);
            assert!(callback_ids
                .iter()
                .all(|pool_id| gross.iter().take(8).any(|(id, _)| id == pool_id)));
            assert!(gross
                .iter()
                .skip(8)
                .all(|(pool_id, _)| !callback_ids.contains(pool_id)));
            let observations = pruning.disclosure(exact_out)["observations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["planHash"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            assert_eq!(
                observations,
                expected_prefix
                    .iter()
                    .map(|pool_id| plan_hash_by_pool[pool_id].clone())
                    .collect::<Vec<_>>()
            );
            let disclosure = pruning.disclosure(exact_out);
            assert_eq!(disclosure["reason"], "PROBE_PLAN_LIMIT");
            assert_eq!(
                disclosure["objective"],
                if exact_out {
                    "MIN_INPUT_PLUS_EXECUTION_FEE"
                } else {
                    "MAX_OUTPUT_MINUS_EXECUTION_FEE"
                }
            );
            assert_eq!(disclosure["pathLimitHit"], pool_count == 40);
            assert_eq!(disclosure["paths"], if pool_count == 40 { 33 } else { 12 });
            assert_eq!(selected_pool, expected_pool);
        }

        for exact_out in [false, true] {
            for pool_count in [12, 40] {
                for scenario in 0..4 {
                    run(exact_out, pool_count, scenario).await;
                }
            }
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

    #[test]
    fn bounded_fee_ranking_keeps_net_objective_while_disclosing_path_limit() {
        for exact_out in [false, true] {
            let mut pruning = Pruning {
                comparable: true,
                reason: "ALL_FULL_PATHS_PRICED",
                ..Pruning::default()
            };
            pruning.observe_search_limits(true, false);
            let disclosure = pruning.disclosure(exact_out);
            assert_eq!(disclosure["reason"], "PROBE_PATH_LIMIT");
            assert_eq!(disclosure["pathsLowerBound"], true);
            assert_eq!(
                disclosure["objective"],
                if exact_out {
                    "MIN_INPUT_PLUS_EXECUTION_FEE"
                } else {
                    "MAX_OUTPUT_MINUS_EXECUTION_FEE"
                }
            );
        }
    }

    #[test]
    fn path_limit_does_not_mask_a_probe_deadline() {
        let mut pruning = Pruning {
            comparable: true,
            reason: "PROBE_DEADLINE",
            ..Pruning::default()
        };
        pruning.observe_search_limits(true, false);
        let disclosure = pruning.disclosure(false);
        assert_eq!(disclosure["reason"], "PROBE_DEADLINE");
        assert_eq!(disclosure["pathLimitHit"], true);
        assert_eq!(disclosure["retryable"], true);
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
