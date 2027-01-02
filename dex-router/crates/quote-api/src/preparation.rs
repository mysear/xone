//! HTTP/cache boundary. Dynamic account resolution lives in execution-preparation.
use super::*;
use num_traits::ToPrimitive;
use xone_domain::{meteora as m, Pool};
use xone_execution_preparation::{SolanaQuote, SolanaRouteLeg, SolanaRouteQuote, SolanaRpcConfig};
use xone_optimizer::AllocatedRoute;
use xone_routing::exact_out::ExactOutPathQuote;
pub(super) type Request = xone_execution_preparation::SolanaRequest;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct OrcaRewardRequest {
    claim: xone_execution_preparation::orca_reward::ClaimRequest,
    #[serde(default)]
    simulate: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RayclmmRewardRequest {
    claim: xone_execution_preparation::rayclmm_reward::ClaimRequest,
    #[serde(default)]
    simulate: bool,
}

pub(super) async fn prepare_rayclmm_reward(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((chain_key, pool_id)): Path<(String, String)>,
    Json(request): Json<RayclmmRewardRequest>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit_admin(&headers, crate::Bucket::Quote)?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    let view = api.acquire_quote_view(&chain_key).map_err(failure)?;
    api.check_view(&view).map_err(failure)?;
    let pool = view
        .pools
        .iter()
        .find(|pool| {
            pool.pool_id == pool_id && xone_domain::raydium_clmm::supports_rewards(&pool.protocol)
        })
        .ok_or_else(|| failure(err("EXECUTION_ADAPTER_UNSUPPORTED")))?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == chain_key)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?;
    let config = SolanaRpcConfig {
        url: chain
            .rpc_urls
            .first()
            .cloned()
            .ok_or_else(|| failure(err("PREPARATION_RPC_NOT_CONFIGURED")))?,
        genesis_hash: chain.genesis_hash.clone(),
    };
    let deadline = Duration::from_millis(api.config.config.api.quote_timeout_ms.clamp(1000, 15000));
    let prepared = tokio::time::timeout(
        deadline,
        xone_execution_preparation::rayclmm_reward::prepare(&config, pool, &request.claim),
    )
    .await
    .map_err(|_| failure(err("PREPARATION_RPC_TIMEOUT")))?
    .map_err(failure)?;
    let mut result = prepared.result;
    result["snapshotRef"] = serde_json::to_value(&view.reference).map_err(|_| failure(bad()))?;
    result["quoteViewId"] = view.view_id.clone().into();
    result
        .as_object_mut()
        .ok_or_else(|| failure(bad()))?
        .remove("preparationHash");
    result["preparationHash"] = hash(&result).map_err(failure)?.into();
    let simulation = if request.simulate {
        let engine = api
            .solana_sbf
            .as_ref()
            .filter(|engine| {
                engine.uses_rpc_capture() && engine.available(pool, &config.genesis_hash)
            })
            .ok_or_else(|| failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")))?;
        let capture = serde_json::to_value(prepared.accounts.ok_or_else(|| failure(bad()))?)
            .map_err(|_| failure(bad()))?;
        engine
            .simulate_captured(
                pool,
                &request.claim.authority,
                &request.claim.recipient,
                &pool.token0,
                &pool.token1,
                &result,
                &capture,
            )
            .await
            .map_err(failure)?
    } else {
        Value::Null
    };
    api.check_view(&view).map_err(failure)?;
    if api.replica.view(&chain_key).map_err(failure)?.view_id != view.view_id {
        return Err(failure(err("QUOTE_STATE_CHANGED")));
    }
    Ok(Json(
        json!({"preparation":result,"independentSimulation":simulation}),
    ))
}

pub(super) async fn prepare_orca_reward(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((chain_key, pool_id)): Path<(String, String)>,
    Json(request): Json<OrcaRewardRequest>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit_admin(&headers, crate::Bucket::Quote)?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    let view = api.acquire_quote_view(&chain_key).map_err(failure)?;
    api.check_view(&view).map_err(failure)?;
    let pool = view
        .pools
        .iter()
        .find(|pool| pool.pool_id == pool_id && pool.orca_whirlpool.is_some())
        .ok_or_else(|| failure(err("EXECUTION_ADAPTER_UNSUPPORTED")))?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == chain_key)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?;
    let config = SolanaRpcConfig {
        url: chain
            .rpc_urls
            .first()
            .cloned()
            .ok_or_else(|| failure(err("PREPARATION_RPC_NOT_CONFIGURED")))?,
        genesis_hash: chain.genesis_hash.clone(),
    };
    let deadline = Duration::from_millis(api.config.config.api.quote_timeout_ms.clamp(1000, 15000));
    let prepared = tokio::time::timeout(
        deadline,
        xone_execution_preparation::orca_reward::prepare(&config, pool, &request.claim),
    )
    .await
    .map_err(|_| failure(err("PREPARATION_RPC_TIMEOUT")))?
    .map_err(failure)?;
    let mut result = prepared.result;
    result["snapshotRef"] = serde_json::to_value(&view.reference).map_err(|_| failure(bad()))?;
    result["quoteViewId"] = view.view_id.clone().into();
    result
        .as_object_mut()
        .ok_or_else(|| failure(bad()))?
        .remove("preparationHash");
    result["preparationHash"] = hash(&result).map_err(failure)?.into();
    let simulation = if request.simulate {
        let engine = api
            .solana_sbf
            .as_ref()
            .filter(|engine| {
                engine.uses_rpc_capture() && engine.available(pool, &config.genesis_hash)
            })
            .ok_or_else(|| failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")))?;
        let snapshot = serde_json::to_value(prepared.accounts.ok_or_else(|| failure(bad()))?)
            .map_err(|_| failure(bad()))?;
        let mint = result["rewardMint"]
            .as_str()
            .ok_or_else(|| failure(bad()))?;
        engine
            .simulate_captured(
                pool,
                &request.claim.authority,
                &request.claim.recipient,
                mint,
                mint,
                &result,
                &snapshot,
            )
            .await
            .map_err(failure)?
    } else {
        Value::Null
    };
    api.check_view(&view).map_err(failure)?;
    if api.replica.view(&chain_key).map_err(failure)?.view_id != view.view_id {
        return Err(failure(err("QUOTE_STATE_CHANGED")));
    }
    Ok(Json(
        json!({"preparation":result,"independentSimulation":simulation}),
    ))
}
#[derive(Clone)]
struct Selection {
    view: Arc<QuoteView>,
    context: Context,
    pool: Pool,
    plan_hash: String,
    zero: bool,
    exact: bool,
    amount: u64,
    limit: u64,
    expected_input: u64,
    expected_output: u64,
}
fn bad() -> xone_domain::Error {
    err("PREPARATION_ACCOUNT_INVALID")
}
pub(super) fn select(api: &Api, id: &str) -> Result<local_simulation::Selection> {
    if let Some(c) = api
        .cache
        .lock()
        .map_err(|_| err("CACHE_LOCK"))?
        .get(id)
        .cloned()
    {
        return Ok(local_simulation::Selection::ExactIn(c));
    }
    let c = api
        .exact_out_cache
        .lock()
        .map_err(|_| err("CACHE_LOCK"))?
        .get(id)
        .cloned()
        .ok_or_else(|| err("UNKNOWN_QUOTE"))?;
    Ok(local_simulation::Selection::ExactOut(c))
}

// These adapters prepare the ordered plan only. A selected shared execution
// can retain that plan as a comparison basis with different amounts/limits.
pub(super) fn check_ordered_quote(
    api: &Api,
    id: &str,
    cached: &local_simulation::Selection,
) -> Result<()> {
    let q = cached.response();
    if q.get("executionSelectionHash").is_some()
        || q["quality"]["orderedExecutionAvailable"] == false
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    if cached.expires() <= now_ms() {
        return Err(err("QUOTE_EXPIRED"));
    }
    let (snapshot, request_hash, amounts_match) = match cached {
        local_simulation::Selection::ExactIn(c) => {
            let a = &c.plan.allocation;
            (
                &c.plan.snapshot,
                &c.request_hash,
                q["kind"] == "EXACT_IN"
                    && c.plan.economic_policy_hash == api.config.economic_hash
                    && q["sellAmount"] == (&a.sell_amount.0 + &a.refund.0).to_string()
                    && q["consumedIn"] == a.sell_amount.to_string()
                    && q["refund"] == a.refund.to_string()
                    && q["grossBuyAmount"] == a.gross_buy_amount.to_string()
                    && q["minBuyAmount"] == c.plan.min_buy_amount.to_string(),
            )
        }
        local_simulation::Selection::ExactOut(c) => {
            let a = &c.plan.allocation;
            (
                &c.plan.snapshot,
                &c.request_hash,
                q["kind"] == "EXACT_OUT"
                    && c.plan.economic_policy_hash == api.config.economic_hash
                    && q["requiredSellAmount"] == a.required_input.to_string()
                    && q["consumedIn"] == a.required_input.to_string()
                    && q["inputBudget"] == a.input_budget.to_string()
                    && q["unusedInputBudget"] == a.unused_input_budget.to_string()
                    && q["refund"] == "0"
                    && q["maxSellAmount"] == c.plan.max_sell_amount.to_string()
                    && q["buyAmount"] == a.target_output.to_string()
                    && q["grossBuyAmount"] == a.gross_output().to_string()
                    && q["minBuyAmount"] == c.plan.min_buy_amount.to_string(),
            )
        }
    };
    if !amounts_match
        || q["quoteId"] != id
        || q["requestHash"] != request_hash.as_str()
        || q["planHash"] != cached.plan_hash()
        || q["chainKey"] != cached.context().chain_key
        || q["quoteViewId"] != cached.view().view_id
        || q["snapshotRef"] != json!(snapshot)
        || snapshot != &cached.view().reference
        || q["validity"]["expiresAtMs"] != cached.expires()
        || cached.expires() != cached.context().deadline_ms
        || q["economicPolicyHash"] != api.config.economic_hash
        || q["searchPolicyHash"] != api.search_policy_hash()?
    {
        return Err(err("QUOTE_EXECUTION_BINDING_MISMATCH"));
    }
    super::execution_binding::verify(id, cached.view(), cached.context(), cached.plan_hash(), q)?;
    api.check_quote_prices(q)
}

#[tokio::test]
async fn ordered_preparation_rejects_changed_quote_and_shared_selection() {
    use xone_domain::{protocols::V2State, v2_swap};
    let mut cfg = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    cfg.token = "ordered-preparation-binding-test".into();
    let api = Api::new(cfg).unwrap();
    let mut snapshot: xone_domain::Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools.truncate(1);
    let address = |n: u64| format!("0x{n:040x}");
    // Funded ExactOut requires the complete pair state, not a reserve-only estimate.
    let pool = &mut snapshot.pools[0];
    pool.token0 = address(10);
    pool.token1 = address(11);
    pool.protocol = v2_swap::PROFILE.into();
    pool.adapter_version = v2_swap::ADAPTER.into();
    let block = &snapshot.reference.block;
    pool.v2 = Some(V2State {
        factory: address(14),
        code_sha256: v2_swap::PAIR_CODE_SHA256.into(),
        swap: Some(v2_swap::V2SwapState {
            raw_balance0: pool.reserve0.clone(),
            raw_balance1: pool.reserve1.clone(),
            block_timestamp_last: (block.timestamp_ms / 1000) as u32,
            price0_cumulative_last: Amount::zero(),
            price1_cumulative_last: Amount::zero(),
            unlocked: true,
            factory_code_sha256: v2_swap::FACTORY_CODE_SHA256.into(),
            bank_block_number: block.number_or_slot,
            bank_block_hash: block.hash.clone(),
            bank_unix_timestamp: block.timestamp_ms / 1000,
        }),
    });
    snapshot.reference.adapter_set_hash = xone_domain::hash(&[v2_swap::ADAPTER]).unwrap();
    snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    for exact in [false, true] {
        let mut request = json!({
            "chainKey":"evm:31337","sellToken":address(10),"buyToken":address(11),
            "caller":address(12),"recipient":address(13),"slippageBps":50,"verification":"FAST"
        });
        let quote = if exact {
            request["kind"] = "EXACT_OUT".into();
            request["buyAmount"] = "100".into();
            request["maxSellAmount"] = "1000".into();
            api.quote_exact_out(serde_json::from_value(request).unwrap())
                .await
                .unwrap()
        } else {
            request["kind"] = "EXACT_IN".into();
            request["sellAmount"] = "100".into();
            api.quote(serde_json::from_value(request).unwrap())
                .await
                .unwrap()
        };
        let id = quote["quoteId"].as_str().unwrap();
        let selected = select(&api, id).unwrap();
        check_ordered_quote(&api, id, &selected).unwrap();
        // A locally self-consistent manifest still cannot replace the one
        // committed by the original quote ID.
        let mut resealed = selected.clone();
        let response = match &mut resealed {
            local_simulation::Selection::ExactIn(c) => Arc::make_mut(&mut c.response),
            local_simulation::Selection::ExactOut(c) => Arc::make_mut(&mut c.response),
        };
        response["costs"]["gasNative"] = "123456".into();
        super::execution_binding::publish(selected.view(), selected.context(), response).unwrap();
        assert_ne!(response["executionBindingHash"], quote["executionBindingHash"]);
        assert_eq!(
            check_ordered_quote(&api, id, &resealed).unwrap_err().0,
            "QUOTE_EXECUTION_BINDING_MISMATCH"
        );
        let mut stale = selected.clone();
        match &mut stale {
            local_simulation::Selection::ExactIn(c) => c.plan.economic_policy_hash.clear(),
            local_simulation::Selection::ExactOut(c) => c.plan.economic_policy_hash.clear(),
        }
        assert_eq!(
            check_ordered_quote(&api, id, &stale).unwrap_err().0,
            "QUOTE_EXECUTION_BINDING_MISMATCH"
        );
        for field in [
            "quoteViewId",
            "executionBinding",
            "executionBindingHash",
            "protocolViewIds",
            "routes",
            "snapshotRef",
            "requestHash",
            "planHash",
            "economicPolicyHash",
            "searchPolicyHash",
            "validity",
            "grossBuyAmount",
            "minBuyAmount",
            if exact {
                "unusedInputBudget"
            } else {
                "sellAmount"
            },
            if exact { "maxSellAmount" } else { "consumedIn" },
            "executionSelectionHash",
        ] {
            let mut changed = selected.clone();
            let response = match &mut changed {
                local_simulation::Selection::ExactIn(c) => Arc::make_mut(&mut c.response),
                local_simulation::Selection::ExactOut(c) => Arc::make_mut(&mut c.response),
            };
            response[field] = "changed".into();
            let expected = if field == "executionSelectionHash" {
                "EXECUTION_ADAPTER_UNSUPPORTED"
            } else {
                "QUOTE_EXECUTION_BINDING_MISMATCH"
            };
            assert_eq!(
                check_ordered_quote(&api, id, &changed).unwrap_err().0,
                expected,
                "{field}"
            );
        }
    }
}

fn select_exact_in(c: &Cached) -> Result<Selection> {
    xone_execution_plan::verify_plan_hash(&c.plan)?;
    if c.expires <= now_ms() {
        return Err(err("QUOTE_EXPIRED"));
    }
    let [route] = c.plan.allocation.routes.as_slice() else {
        return Err(err("PREPARATION_SINGLE_POOL_ONLY"));
    };
    let [edge] = route.path.edges.as_slice() else {
        return Err(err("PREPARATION_SINGLE_POOL_ONLY"));
    };
    let mut selection = selected(
        c.view.clone(),
        c.plan.context.clone(),
        c.plan.plan_hash.clone(),
        edge,
        false,
        &route.amount_in,
        &c.plan.min_buy_amount,
    )?;
    selection.expected_input = route.amount_in.0.to_u64().ok_or_else(bad)?;
    selection.expected_output = route.amount_out.0.to_u64().ok_or_else(bad)?;
    Ok(selection)
}

fn select_exact_out(c: &exact_out::ExactOutCached) -> Result<Selection> {
    xone_execution_plan::exact_out::verify(&c.plan)?;
    if c.expires <= now_ms() {
        return Err(err("QUOTE_EXPIRED"));
    }
    let [route] = c.plan.allocation.routes.as_slice() else {
        return Err(err("PREPARATION_SINGLE_POOL_ONLY"));
    };
    let [edge] = route.edges.as_slice() else {
        return Err(err("PREPARATION_SINGLE_POOL_ONLY"));
    };
    let exact_instruction = !(edge.protocol == xone_domain::meteora::ORDERS_PROFILE
        && route.target_output.is_some());
    let mut selection = selected(
        c.view.clone(),
        c.plan.context.clone(),
        c.plan.plan_hash.clone(),
        edge,
        exact_instruction,
        if exact_instruction {
            route.output_target()
        } else {
            &route.amount_in
        },
        if exact_instruction {
            &c.plan.max_sell_amount
        } else {
            &route.amount_out
        },
    )?;
    selection.expected_input = route.amount_in.0.to_u64().ok_or_else(bad)?;
    selection.expected_output = route.amount_out.0.to_u64().ok_or_else(bad)?;
    Ok(selection)
}

pub(super) async fn candidate_preparation(
    api: &Api,
    candidate: &local_simulation::Selection,
    deadline: Instant,
    before_capture: impl FnOnce(&Pool) -> Result<()>,
) -> Result<(Pool, xone_execution_preparation::SolanaPreparation)> {
    let selection = match candidate {
        local_simulation::Selection::ExactIn(c) => select_exact_in(c)?,
        local_simulation::Selection::ExactOut(c) => select_exact_out(c)?,
    };
    current(api, &selection)?;
    before_capture(&selection.pool)?;
    let preparation = prepare_inner(api, &selection, Request::default(), deadline).await?;
    current(api, &selection)?;
    Ok((selection.pool, preparation))
}

/// Build the ordered classic SPL paths from the committed allocation.
/// The preparation crate independently verifies each amount against its pool.
pub(super) fn candidate_route(
    candidate: &local_simulation::Selection,
) -> Result<Option<SolanaRouteQuote>> {
    let view = candidate.view();
    let (plan_hash, limit, quoted_input, quoted_output, allocation) = match candidate {
        local_simulation::Selection::ExactIn(c) => {
            let allocation = &c.plan.allocation;
            (
                &c.plan.plan_hash,
                &c.plan.min_buy_amount,
                &allocation.sell_amount,
                &allocation.gross_buy_amount,
                SolanaAllocation::ExactIn(&allocation.routes),
            )
        }
        local_simulation::Selection::ExactOut(c) => {
            let allocation = &c.plan.allocation;
            (
                &c.plan.plan_hash,
                &c.plan.max_sell_amount,
                &allocation.required_input,
                &allocation.target_output,
                SolanaAllocation::ExactOut(&allocation.routes),
            )
        }
    };
    if allocation.leg_count() <= 1 {
        return Ok(None);
    }
    allocation.check_size()?;
    match candidate {
        local_simulation::Selection::ExactIn(c) => xone_execution_plan::verify_plan_hash(&c.plan)?,
        local_simulation::Selection::ExactOut(c) => {
            xone_execution_plan::exact_out::verify(&c.plan)?;
            if c.plan.allocation.gross_output() != &c.plan.allocation.target_output {
                return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
            }
        }
    }
    allocation
        .into_route(
            view,
            candidate.context().clone(),
            plan_hash.clone(),
            limit,
            quoted_input,
            quoted_output,
        )
        .map(Some)
}

pub(super) fn admits_solana_swap_packet(candidate: &local_simulation::Selection) -> Result<bool> {
    admits_priced_solana_swap_packet(candidate, 0)
}

pub(super) fn admits_priced_solana_swap_packet(
    candidate: &local_simulation::Selection,
    price: u64,
) -> Result<bool> {
    let check = candidate_route(candidate).and_then(|route| match route {
        Some(route) => route.validate_swap_packet_with_price(price),
        None if price > 0 => {
            // A swap whose adapter cannot encode the published price must
            // not consume an execution attempt or abort the other paths.
            let edge = match candidate {
                local_simulation::Selection::ExactIn(c) => c.plan.allocation.routes.first()
                    .and_then(|route| route.path.edges.first()),
                local_simulation::Selection::ExactOut(c) => c.plan.allocation.routes.first()
                    .and_then(|route| route.edges.first()),
            };
            edge.and_then(|edge| xone_domain::protocols::solana_atomic_swap_program(&edge.protocol))
                .map(|_| ())
                .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))
        }
        None => Ok(()),
    });
    match check {
        Ok(()) => Ok(true),
        Err(error) if matches!(
            error.0.as_str(),
            "EXECUTION_ADAPTER_UNSUPPORTED" | "PREPARATION_TRANSACTION_TOO_LARGE"
                | "SOLANA_UNSIGNED_SIGNER_OFF_CURVE"
        ) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) enum SolanaAllocation<'a> {
    ExactIn(&'a [AllocatedRoute]),
    ExactOut(&'a [ExactOutPathQuote]),
}

impl SolanaAllocation<'_> {
    fn leg_count(&self) -> usize {
        match self {
            Self::ExactIn(routes) => routes.iter().map(|route| route.path.edges.len()).sum(),
            Self::ExactOut(routes) => routes.iter().map(|route| route.edges.len()).sum(),
        }
    }

    fn check_size(&self) -> Result<()> {
        if self.leg_count() > xone_execution_plan::solana_unsigned::MAX_INSTRUCTIONS {
            return Err(err("PREPARATION_TRANSACTION_TOO_LARGE"));
        }
        Ok(())
    }

    pub(super) fn into_route(
        self,
        view: &QuoteView,
        context: Context,
        plan_hash: String,
        limit: &Amount,
        quoted_input: &Amount,
        quoted_output: &Amount,
    ) -> Result<SolanaRouteQuote> {
        self.check_size()?;
        let find_pool = |edge: &xone_routing::Edge| -> Result<&Pool> {
            if edge.from_token.is_some()
                || xone_domain::protocols::solana_atomic_swap_program(&edge.protocol).is_none()
            {
                return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
            }
            view.pools
                .iter()
                .find(|pool| pool.pool_id == edge.pool_id && pool.protocol == edge.protocol)
                .ok_or_else(bad)
        };
        let number = |amount: &Amount| amount.0.to_u64().ok_or_else(bad);
        let mut legs = Vec::new();
        let mut path_ends = Vec::new();
        let mut orca_two_hop_starts = Vec::new();
        let mut push = |pool: &Pool,
                        edge: &xone_routing::Edge,
                        input: &Amount,
                        output: &Amount|
         -> Result<()> {
            if edge.orca_two_hop {
                orca_two_hop_starts.push(legs.len());
            }
            legs.push(SolanaRouteLeg {
                pool: pool.clone(),
                zero_for_one: edge.zero_for_one,
                input: number(input)?,
                output: number(output)?,
            });
            Ok(())
        };
        let exact_out = matches!(self, Self::ExactOut(_));
        let path_lengths = match self {
            Self::ExactIn(routes) => {
                let mut overrides = std::collections::BTreeMap::new();
                for route in routes {
                    let mut input = route.amount_in.clone();
                    let mut native_second = None;
                    for (index, edge) in route.path.edges.iter().enumerate() {
                        let pool = find_pool(edge)?;
                        let before = overrides.get(&pool.pool_id).unwrap_or(pool);
                        let swap = if let Some(second) = native_second.take() {
                            second
                        } else if edge.orca_two_hop {
                            let next_edge = route.path.edges.get(index + 1).ok_or_else(bad)?;
                            let next = find_pool(next_edge)?;
                            let next = overrides.get(&next.pool_id).unwrap_or(next);
                            let mut pair = xone_protocol_math::orca_two_hop::quote_exact_in(
                                (before, edge.zero_for_one),
                                (next, next_edge.zero_for_one),
                                &input,
                            )?;
                            native_second = Some(pair.second);
                            pair.first.amount_out = Amount(pair.intermediate_gross.into());
                            pair.first
                        } else {
                            xone_protocol_math::quote_exact_in(before, &input, edge.zero_for_one)?
                        };
                        push(pool, edge, &input, &swap.amount_out)?;
                        overrides.insert(pool.pool_id.clone(), swap.next_pool);
                        input = swap.amount_out;
                    }
                    if input != route.amount_out {
                        return Err(bad());
                    }
                }
                routes
                    .iter()
                    .map(|route| route.path.edges.len())
                    .collect::<Vec<_>>()
            }
            Self::ExactOut(routes) => {
                for route in routes {
                    if route.target_output.is_some() || !route.intermediate_surplus.is_empty() {
                        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
                    }
                    if route.amounts.len() != route.edges.len() + 1
                        || route.amounts.first() != Some(&route.amount_in)
                        || route.amounts.last() != Some(&route.amount_out)
                    {
                        return Err(bad());
                    }
                    for (edge, amount) in route.edges.iter().zip(route.amounts.windows(2)) {
                        push(find_pool(edge)?, edge, &amount[0], &amount[1])?;
                    }
                }
                routes
                    .iter()
                    .map(|route| route.edges.len())
                    .collect::<Vec<_>>()
            }
        };
        let mut end = 0;
        for len in path_lengths {
            end += len;
            path_ends.push(end);
        }
        Ok(SolanaRouteQuote {
            context,
            plan_hash,
            quote_view_id: view.view_id.clone(),
            snapshot: view.reference.clone(),
            exact_out,
            limit: number(limit)?,
            quoted_input: number(quoted_input)?,
            quoted_output: number(quoted_output)?,
            legs,
            path_ends,
            orca_two_hop_starts,
        })
    }
}
fn selected(
    view: Arc<QuoteView>,
    context: Context,
    plan_hash: String,
    edge: &xone_routing::Edge,
    exact: bool,
    amount: &Amount,
    limit: &Amount,
) -> Result<Selection> {
    let pool = view
        .pools
        .iter()
        .find(|p| p.pool_id == edge.pool_id)
        .cloned()
        .ok_or_else(bad)?;
    if !(m::supports_profile(&pool.protocol)
        || xone_domain::orca::supports_swap_profile(&pool.protocol)
        || xone_domain::raydium_clmm::supports_classic_profile(&pool.protocol)
        || pool.protocol == xone_domain::raydium::PROFILE
        || xone_domain::pump_amm::supports_profile(&pool.protocol)
        || pool.protocol == xone_domain::pump::PROFILE)
        || edge.from_token.is_some()
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    pool.validate()?;
    Ok(Selection {
        view,
        context,
        pool,
        plan_hash,
        zero: edge.zero_for_one,
        exact,
        amount: amount.0.to_u64().ok_or_else(bad)?,
        limit: limit.0.to_u64().ok_or_else(bad)?,
        expected_input: 0,
        expected_output: 0,
    })
}
fn current(api: &Api, s: &Selection) -> Result<()> {
    api.check_view(&s.view)?;
    if now_ms() >= s.context.deadline_ms {
        return Err(err("QUOTE_EXPIRED"));
    }
    if api.replica.view(&s.context.chain_key)?.view_id != s.view.view_id {
        return Err(err("QUOTE_STATE_CHANGED"));
    }
    Ok(())
}
pub(super) async fn prepare(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<Request>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit_admin(&headers, crate::Bucket::Quote)?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    let cached = select(&api, &id).map_err(failure)?;
    check_ordered_quote(&api, &id, &cached).map_err(failure)?;
    let deadline = Instant::now()
        + Duration::from_millis(api.config.config.api.quote_timeout_ms.clamp(1000, 15000));
    if cached
        .view()
        .reference
        .block
        .chain_key
        .starts_with("solana:")
    {
        if let Some(route) = candidate_route(&cached).map_err(failure)? {
            if !request.supports_atomic_route_accounts() {
                return Err(failure(err("PREPARATION_OPTIONS_UNSUPPORTED")));
            }
            check_route_current(&api, &cached, deadline)
                .await
                .map_err(failure)?;
            let prepared = prepare_route(&api, &route, deadline)
                .await
                .map_err(failure)?;
            check_route_current(&api, &cached, deadline)
                .await
                .map_err(failure)?;
            let mut result = prepared.result;
            result["quoteId"] = id.into();
            result["quoteKind"] = if route.exact_out {
                "EXACT_OUT"
            } else {
                "EXACT_IN"
            }
            .into();
            result["minBuyAmount"] = if route.exact_out {
                route.quoted_output
            } else {
                route.limit
            }
            .to_string()
            .into();
            if let Some(policy) = cached.response().get("statePolicy") {
                result["statePolicy"] = policy.clone();
            }
            solana_simulation::bind_verified_preparation(&cached, &mut result).map_err(failure)?;
            super::solana_valuation::bind_preparation(&api.config, cached.response(), &mut result)
                .map_err(failure)?;
            solana_simulation::bind_account_capture(&mut result, prepared.accounts.as_ref())
                .map_err(failure)?;
            let pools = route
                .legs
                .into_iter()
                .map(|leg| leg.pool)
                .collect::<Vec<_>>();
            solana_simulation::store(
                &api,
                cached.view().clone(),
                route.context,
                pools[0].clone(),
                pools,
                &result,
                prepared.accounts,
            )
            .map_err(failure)?;
            return Ok(Json(result));
        }
    }
    let s = match &cached {
        local_simulation::Selection::ExactIn(c) => select_exact_in(c),
        local_simulation::Selection::ExactOut(c) => select_exact_out(c),
    }
    .map_err(failure)?;
    let quote = cached.response();
    current(&api, &s).map_err(failure)?;
    api.check_cached_state_policy(&s.view, quote, deadline)
        .await
        .map_err(failure)?;
    let result =
        tokio::time::timeout_at(deadline.into(), prepare_inner(&api, &s, request, deadline))
            .await
            .map_err(|_| failure(err("PREPARATION_RPC_TIMEOUT")))?
            .map_err(failure)?;
    api.check_cached_state_policy(&s.view, quote, deadline)
        .await
        .map_err(failure)?;
    current(&api, &s).map_err(failure)?;
    let captured = result.accounts;
    let mut result = result.result;
    result["quoteId"] = id.into();
    result["quoteKind"] = if s.exact { "EXACT_OUT" } else { "EXACT_IN" }.into();
    result["minBuyAmount"] = if s.exact { s.amount } else { s.limit }.to_string().into();
    if let Some(policy) = quote.get("statePolicy") {
        result["statePolicy"] = policy.clone();
    }
    solana_simulation::bind_verified_preparation(&cached, &mut result).map_err(failure)?;
    super::solana_valuation::bind_preparation(&api.config, quote, &mut result)
        .map_err(failure)?;
    solana_simulation::bind_account_capture(&mut result, captured.as_ref()).map_err(failure)?;
    solana_simulation::store(
        &api,
        s.view.clone(),
        s.context.clone(),
        s.pool.clone(),
        Vec::new(),
        &result,
        captured,
    )
    .map_err(failure)?;
    Ok(Json(result))
}

async fn check_route_current(
    api: &Api,
    cached: &local_simulation::Selection,
    deadline: Instant,
) -> Result<()> {
    api.check_cached_state_policy(cached.view(), cached.response(), deadline)
        .await?;
    api.check_view(cached.view())?;
    if cached.expires() <= now_ms() {
        return Err(err("QUOTE_EXPIRED"));
    }
    if api.replica.view(&cached.context().chain_key)?.view_id != cached.view().view_id {
        return Err(err("QUOTE_STATE_CHANGED"));
    }
    Ok(())
}

pub(super) async fn prepare_route(
    api: &Api,
    route: &xone_execution_preparation::SolanaRouteQuote,
    deadline: Instant,
) -> Result<xone_execution_preparation::SolanaPreparation> {
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == route.context.chain_key)
        .ok_or_else(bad)?;
    let prepared = xone_execution_preparation::prepare_solana_route_with_price(
        &chain.rpc_urls,
        &chain.genesis_hash,
        route,
        deadline.into(),
        api.config.config.routing.max_touched_ticks,
        api.config.config.simulation.solana_compute_unit_price_micro_lamports,
    )
    .await?;
    if prepared.result["ready"] == true {
        solana_simulation::verify_candidate_route(route, &prepared.result)?;
    }
    Ok(prepared)
}
async fn prepare_inner(
    api: &Api,
    s: &Selection,
    request: Request,
    deadline: Instant,
) -> Result<xone_execution_preparation::SolanaPreparation> {
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == s.context.chain_key)
        .ok_or_else(bad)?;
    let quote = SolanaQuote {
        context: s.context.clone(),
        pool: s.pool.clone(),
        plan_hash: s.plan_hash.clone(),
        quote_view_id: s.view.view_id.clone(),
        snapshot: s.view.reference.clone(),
        zero: s.zero,
        exact: s.exact,
        amount: s.amount,
        limit: s.limit,
        expected_input: s.expected_input,
        expected_output: s.expected_output,
    };
    xone_execution_preparation::prepare_solana_single_with_price(
        &chain.rpc_urls,
        &chain.genesis_hash,
        &quote,
        request,
        deadline.into(),
        api.config.config.routing.max_touched_ticks,
        api.config.config.simulation.solana_compute_unit_price_micro_lamports,
    )
    .await
}
