use super::*;
use crate::worker_op::{self, OP_SIGNED_SIMULATOR_VERSION};
use revm::primitives::Log;
use xone_domain::SnapshotRef;
use xone_execution_plan::{mixed_v2_v3, v3_swap};

pub const V3_SWAP_SIMULATOR_VERSION: &str = "provided-local-state/uniswap-v3-swap-router-v4";
pub const MIXED_V2_V3_SIMULATOR_VERSION: &str = "provided-local-state/mixed-v2-v3-swap-v4";

#[derive(Clone, Copy)]
pub(crate) enum ConcentratedSwap<'a> {
    V3(&'a v3_swap::BoundSwap),
    Mixed(&'a mixed_v2_v3::BoundSwap),
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn simulate_concentrated_swap(
    bound: ConcentratedSwap<'_>,
    context: &xone_execution_plan::Context,
    snapshot: &SnapshotRef,
    pools: &[Pool],
    fixture: &FixtureState,
    tx: &TransactionContext,
    budget: &SimulationBudget,
    control: core::ExecutionControl,
    op: Option<&OpTransactionContext>,
) -> Result<SimulationOutcome> {
    control_check(&control, "v3_swap")?;
    let env = &fixture.execution_environment;
    let local = env.restricted_v3_version();
    if local.is_some() || restricted_v3_version(&fixture.state_anchor.chain_key).is_some() {
        if !matches!(bound, ConcentratedSwap::V3(_)) || op.is_some() {
            return Err(failure(
                SimulationEnvironmentMismatch,
                "v3_swap",
                "restricted local estimation requires an unsigned V3 swap",
            ));
        }
        fixture.validate_restricted_v3()?;
        fixture.validate_snapshot_environment(snapshot, &env.fork)?;
    } else if let Some(op) = op {
        if fixture.validate_historical_op_environment(snapshot)? != op.fork {
            return Err(failure(
                SimulationEnvironmentMismatch,
                "op_environment",
                "signed OP fork mismatch",
            ));
        }
    } else {
        if env.chain_id == 42161
            || env.atomic_v2_simulator_version().is_none()
            || env.parent_beacon_block_root.is_none()
        {
            return Err(failure(
                SimulationEnvironmentMismatch,
                "v3_swap",
                "unsupported fixture fork",
            ));
        }
        fixture.validate_snapshot_environment(snapshot, &env.fork)?;
    }
    let max_fee = amount(&tx.gas_price)?;
    let priority = tx
        .max_priority_fee_per_gas
        .as_ref()
        .map(amount)
        .transpose()?;
    if tx.chain_id != env.chain_id
        || tx.gas_limit == 0
        || tx.gas_limit > env.gas_limit
        || max_fee < amount(&env.base_fee)?
        || priority.is_some_and(|tip| tip > max_fee)
    {
        return Err(failure(
            SimulationTransactionContext,
            "v3_swap",
            "invalid chain, gas limit, or fees",
        ));
    }
    let mut image = fixture.to_image(budget)?;
    if op.is_none() && local.is_none() {
        image = singleton::apply_beacon_root(fixture, image)?;
        image = apply_block_hash_history(fixture, image)?;
    }
    let pre = image;
    let (
        template,
        dependencies,
        max_input,
        min_output,
        exact_out,
        binding,
        version,
        allowance_phase,
    ) = match bound {
        ConcentratedSwap::V3(swap) => {
            let executor = &swap.executor;
            code_check(&pre, &executor.target, &executor.code_sha256)?;
            code_check(&pre, &executor.factory, &executor.factory_code_sha256)?;
            (
                &swap.transaction,
                &swap.code_dependencies,
                &swap.input_limit,
                &swap.min_output,
                swap.exact_out,
                &swap.binding_hash,
                local.unwrap_or(V3_SWAP_SIMULATOR_VERSION),
                "v3_caller_allowance_before",
            )
        }
        ConcentratedSwap::Mixed(swap) => (
            &swap.transaction,
            &swap.code_dependencies,
            &swap.max_input,
            &swap.min_output,
            swap.exact_out,
            &swap.binding_hash,
            MIXED_V2_V3_SIMULATOR_VERSION,
            "mixed_caller_allowance_before",
        ),
    };
    for (contract, digest) in dependencies {
        code_check(&pre, contract, digest)?;
    }
    let target = &template.to;
    let caller = address(&context.caller)?;
    let router = address(target)?;
    let data = hex::decode(&template.data[2..])
        .map_err(|error| failure(SimulationBindingMismatch, "transaction_input", error))?;
    let mut transaction = TxEnv {
        caller,
        transact_to: TxKind::Call(router),
        value: U256::ZERO,
        data: Bytes::from(data),
        nonce: Some(tx.nonce),
        chain_id: Some(tx.chain_id),
        gas_limit: tx.gas_limit,
        gas_price: max_fee,
        gas_priority_fee: priority,
        ..TxEnv::default()
    };
    let mut usage = BudgetUsage::default();
    if let Some(op) = op {
        let authenticated = op.transaction.environment();
        transaction.access_list = authenticated.access_list.clone();
        transaction.optimism = authenticated.optimism.clone();
        if &transaction != authenticated {
            return Err(failure(
                SimulationBindingMismatch,
                "op_signed_binding",
                "signed envelope differs from BOUND plan",
            ));
        }
        let wire = authenticated
            .optimism
            .enveloped_tx
            .as_ref()
            .ok_or_else(|| {
                failure(
                    SimulationBindingMismatch,
                    "op_signed_input",
                    "missing signed envelope",
                )
            })?;
        usage.input_bytes = wire
            .len()
            .checked_add(op.attributes_calldata.len())
            .and_then(|bytes| u64::try_from(bytes).ok())
            .filter(|bytes| {
                wire.len() <= budget.max_input_bytes
                    && *bytes <= budget.max_total_input_bytes
                    && op.attributes_calldata.len() <= 260
            })
            .ok_or_else(|| {
                failure(
                    SimulationBudgetExceeded,
                    "op_signed_input",
                    "signed wire and attributes budget",
                )
            })?;
    }
    let mut runner = Runner {
        caller_address: caller,
        budget,
        env,
        tx,
        control,
        usage,
        observations: Vec::new(),
        op,
        op_fees: None,
    };
    match bound {
        ConcentratedSwap::V3(swap) => {
            runner.expect_address(
                pre.clone(),
                target,
                "factory()",
                &[],
                &swap.executor.factory,
            )?;
        }
        ConcentratedSwap::Mixed(swap) => {
            runner.expect_address(
                pre.clone(),
                target,
                "v2Factory()",
                &[],
                &swap.executor.v2_factory.address,
            )?;
            runner.expect_address(
                pre.clone(),
                target,
                "v3Factory()",
                &[],
                &swap.executor.v3_factory.address,
            )?;
        }
    }
    let allowance = runner.probe(
        pre.clone(),
        &context.sell_token,
        calldata(
            "allowance(address,address)",
            &[address_word(&context.caller)?, address_word(target)?],
        ),
        allowance_phase,
        32,
    )?;
    let sell_before = runner.balance(
        pre.clone(),
        &context.sell_token,
        &context.caller,
        "caller_sell_before",
    )?;
    let buy_before = runner.balance(
        pre.clone(),
        &context.buy_token,
        &context.recipient,
        "recipient_buy_before",
    )?;
    let actual = runner
        .run(pre.clone(), transaction, "v3_swap", false)?
        .result_and_state;
    let post = Arc::new(
        pre.apply(&actual.state)
            .map_err(|error| runner.error(SimulationExecutionUnavailable, "post_state", error))?,
    );
    let sell_after = runner.balance(
        post.clone(),
        &context.sell_token,
        &context.caller,
        "caller_sell_after",
    )?;
    let buy_after = runner.balance(
        post.clone(),
        &context.buy_token,
        &context.recipient,
        "recipient_buy_after",
    )?;
    let direction = || {
        runner.error(
            SimulationBalanceDirection,
            "balances",
            "invalid swap balance delta",
        )
    };
    let spent = sell_before.checked_sub(sell_after).ok_or_else(direction)?;
    let bought = buy_after.checked_sub(buy_before).ok_or_else(direction)?;
    let unused = amount(max_input)?
        .checked_sub(spent)
        .ok_or_else(direction)?;
    let (status, gas_refunded, halt_reason) = match &actual.result {
        ExecutionResult::Success { gas_refunded, .. } => (EvmStatus::Success, *gas_refunded, None),
        ExecutionResult::Revert { .. } => (EvmStatus::Revert, 0, None),
        ExecutionResult::Halt { reason, .. } => (EvmStatus::Halt, 0, Some(format!("{reason:?}"))),
    };
    let returned = actual
        .result
        .output()
        .map_or(&[][..], |bytes| bytes.as_ref());
    let success = status == EvmStatus::Success;
    let invalid_settlement = || {
        runner.error(
            SimulationObservationMismatch,
            "v3_settlement",
            "return data, limits, or swap events disagree with wallet balances",
        )
    };
    let matches_legs = if success {
        if spent > U256::from_be_slice(&allowance)
            || bought < amount(min_output)?
            || (!exact_out && !unused.is_zero())
        {
            return Err(invalid_settlement());
        }
        let recipient = address(&context.recipient)?;
        let matches_amounts = match bound {
            ConcentratedSwap::V3(swap) => {
                check_settlement(swap, &actual.result, router, recipient, spent, bought)
            }
            ConcentratedSwap::Mixed(swap) => {
                check_mixed_settlement(swap, &actual.result, router, recipient, spent, bought)
            }
        }?
        .ok_or_else(invalid_settlement)?;
        if !matches_amounts {
            false
        } else if let Some(projected) = replay_pool_projections(
            pools,
            actual.result.logs(),
            exact_out,
            env.timestamp,
            &runner.control,
        )? {
            let mut matches_storage = true;
            for pool in pools {
                if let (Some(before), Some(after)) =
                    (pool.v3.as_ref(), projected.get(&pool.pool_id))
                {
                    if let Some(after_state) = &after.pool.v3 {
                        matches_storage &= v3_storage::verify(
                            &mut runner,
                            (&pre, &post),
                            &pool.pool_id,
                            (before, after_state),
                            &after.crossed_ticks,
                            (fixture.state_anchor.timestamp, env.timestamp),
                        )?;
                    }
                }
            }
            matches_storage
        } else {
            false
        }
    } else {
        if !spent.is_zero() || !bought.is_zero() {
            return Err(invalid_settlement());
        }
        false
    };
    let gas_used = actual.result.gas_used();
    let native_fees = op
        .is_none()
        .then(|| runner.native_fees(&pre, &post, gas_used))
        .transpose()?;
    let mut outcome = SimulationOutcome {
        signed_transaction_hash: None,
        approval: None,
        allowance_reset: None,
        wrap: None,
        verified: false,
        authority: DataAuthority::ProvidedLocalState,
        plan_validation: "BOUND_REVALIDATED".into(),
        execution: EvmReceipt {
            logs_hash: Some(execution_logs_hash(&actual.result)?),
            status,
            gas_used,
            gas_refunded,
            output: format!("0x{}", hex::encode(returned)),
            return_classification: if success {
                match bound {
                    ConcentratedSwap::V3(swap) if swap.legs.len() > 1 => "ABI_BYTES_ARRAY",
                    ConcentratedSwap::V3(_) => "ABI_UINT256",
                    ConcentratedSwap::Mixed(_) => "ABI_UINT256_PAIR",
                }
            } else if returned.is_empty() {
                "EMPTY"
            } else {
                "OPAQUE"
            }
            .into(),
            halt_reason,
            sender_nonce_before: tx.nonce,
            sender_nonce_after: runner.tx_caller(&post)?.1,
            post_state_digest: delta_hash(&actual.state)?,
        },
        matches_plan: matches_legs,
        balances: BalanceMeasurements {
            caller_sell_before: as_amount(sell_before)?,
            caller_sell_after: as_amount(sell_after)?,
            recipient_buy_before: as_amount(buy_before)?,
            recipient_buy_after: as_amount(buy_after)?,
        },
        actual_input_consumed: as_amount(spent)?,
        refund: Amount::zero(),
        unused_input_budget: exact_out.then(|| as_amount(unused)).transpose()?,
        actual_buy_amount: as_amount(bought)?,
        native_fees,
        op_fees: runner.op_fees.take(),
        observations: std::mem::take(&mut runner.observations),
        usage: runner.usage.clone(),
        source_fixture_hash: canonical_hash(fixture)?,
        simulator_version: if op.is_some() {
            OP_SIGNED_SIMULATOR_VERSION
        } else {
            version
        }
        .into(),
        receipt_hash: String::new(),
    };
    outcome.receipt_hash = if op.is_some() {
        let mut input = worker_op::receipt_input(
            worker_op::concentrated_bound(version, binding),
            &outcome.source_fixture_hash,
            tx,
            budget,
        );
        let mut value = serde_json::to_value(&outcome)
            .map_err(|error| failure(SimulationInvalidFixture, "hash", error))?;
        if let Some(fields) = value.as_object_mut() {
            fields.remove("receipt_hash");
        }
        input["outcome"] = value;
        canonical_hash(&input)?
    } else {
        canonical_hash(&(binding, tx, budget, &outcome))?
    };
    control_check(&runner.control, "receipt").map_err(|error| runner.observe_error(error))?;
    Ok(outcome)
}

struct ProjectedPool {
    pool: Pool,
    crossed_ticks: BTreeSet<i32>,
}

fn replay_pool_projections(
    pools: &[Pool],
    logs: &[Log],
    exact_out: bool,
    timestamp: u64,
    control: &core::ExecutionControl,
) -> Result<Option<BTreeMap<String, ProjectedPool>>> {
    let v3_swap_topic = keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)");
    let v2_swap_topic = v2_projection::swap_topic();
    let mut updated = BTreeMap::<String, ProjectedPool>::new();
    for (index, log) in logs.iter().enumerate() {
        let topic = log.data.topics().first();
        let v3 = topic == Some(&v3_swap_topic);
        if !v3 && topic != Some(&v2_swap_topic) {
            continue;
        }
        control_check(control, "post_swap_state")?;
        let pool_id = format!("{:#x}", log.address);
        let previous = updated.remove(&pool_id);
        let Some(pool) = previous
            .as_ref()
            .map(|state| &state.pool)
            .or_else(|| pools.iter().find(|pool| pool.pool_id == pool_id))
        else {
            return Ok(None);
        };
        if !v3 {
            let sync = index.checked_sub(1).and_then(|previous| logs.get(previous));
            let Some(next) = v2_projection::project(pool, log, sync, exact_out, timestamp)? else {
                return Ok(None);
            };
            updated.insert(
                pool_id,
                ProjectedPool {
                    pool: next,
                    crossed_ticks: BTreeSet::new(),
                },
            );
            continue;
        }
        let data = log.data.data.as_ref();
        if data.len() != 160 {
            return Ok(None);
        }
        // Settlement has already checked the signs, pool and recipient.
        let word = |offset| U256::from_be_slice(&data[offset..offset + 32]);
        let zero_for_one = data[0] & 0x80 == 0;
        let input_offset = if zero_for_one { 0 } else { 32 };
        let output_offset = 32 - input_offset;
        let paid = as_amount(word(input_offset))?;
        let received = as_amount(U256::ZERO.wrapping_sub(word(output_offset)))?;
        // Quote snapshots use H's fixed clock. REVM executes at H+1 and the
        // replay must use that declared clock for every leg in the transaction.
        let adjusted = pool
            .v3
            .as_ref()
            .and_then(|state| state.oracle.as_ref())
            .filter(|oracle| oracle.bank_unix_timestamp != timestamp)
            .map(|_| {
                let mut pool = pool.clone();
                if let Some(oracle) = pool.v3.as_mut().and_then(|state| state.oracle.as_mut()) {
                    oracle.bank_unix_timestamp = timestamp;
                }
                pool
            });
        let quote_pool = adjusted.as_ref().unwrap_or(pool);
        let track_storage = quote_pool
            .v3
            .as_ref()
            .is_some_and(|state| state.oracle.is_some() || state.swap_fees.is_some());
        let calculate = || match (exact_out, track_storage) {
            (true, true) => xone_protocol_math::v3::quote_exact_out_with_trace(
                quote_pool,
                &received,
                zero_for_one,
            ),
            (false, true) => {
                xone_protocol_math::v3::quote_exact_in_with_trace(quote_pool, &paid, zero_for_one)
            }
            (true, false) => {
                xone_protocol_math::v3::quote_exact_out(quote_pool, &received, zero_for_one)
                    .map(|swap| (swap, Vec::new()))
            }
            (false, false) => {
                xone_protocol_math::v3::quote_exact_in(quote_pool, &paid, zero_for_one)
                    .map(|swap| (swap, Vec::new()))
            }
        };
        let projection = if let Some(deadline) = control.deadline {
            xone_protocol_math::work_budget::with_traversal_deadline(deadline, calculate)
        } else {
            calculate()
        };
        control_check(control, "post_swap_state")?;
        let Ok((projection, trace)) = projection else {
            return Ok(None);
        };
        let Some(state) = projection.next_pool.v3.as_ref() else {
            return Ok(None);
        };
        let mut tick = [if state.tick < 0 { 0xff } else { 0 }; 32];
        tick[28..].copy_from_slice(&state.tick.to_be_bytes());
        if projection.consumed_in != paid
            || projection.amount_out != received
            || word(64) != amount(&state.sqrt_price_x96)?
            || word(96) != amount(&state.liquidity)?
            || data[128..] != tick
        {
            return Ok(None);
        }
        // Splits can touch a pool again in a later leg.
        let mut crossed_ticks = previous.map_or_else(BTreeSet::new, |before| before.crossed_ticks);
        crossed_ticks.extend(trace.into_iter().filter_map(|step| step.crossed_tick));
        updated.insert(
            pool_id,
            ProjectedPool {
                pool: projection.next_pool,
                crossed_ticks,
            },
        );
    }
    Ok(Some(updated))
}

#[cfg(test)]
fn check_pool_projections(
    pools: &[Pool],
    logs: &[Log],
    exact_out: bool,
    timestamp: u64,
    control: &core::ExecutionControl,
) -> Result<bool> {
    Ok(replay_pool_projections(pools, logs, exact_out, timestamp, control)?.is_some())
}

fn check_settlement(
    bound: &v3_swap::BoundSwap,
    result: &ExecutionResult,
    router: Address,
    recipient: Address,
    spent: U256,
    bought: U256,
) -> Result<Option<bool>> {
    let topic = keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)");
    let mut swaps = result
        .logs()
        .iter()
        .filter(|log| log.data.topics().first() == Some(&topic));
    // Exact output invokes upstream swaps from callbacks. Each pool emits
    // after its callback returns, so both order kinds emit in path order.
    let mut total_input = U256::ZERO;
    let mut total_output = U256::ZERO;
    let mut matches_legs = true;
    let mut returns = Vec::<[u8; 32]>::with_capacity(bound.legs.len());
    for leg in &bound.legs {
        let mut input = U256::ZERO;
        let mut output = U256::ZERO;
        for (index, hop) in leg.hops.iter().enumerate() {
            let Some(log) = swaps.next() else {
                return Ok(None);
            };
            let hop_recipient = match leg.hops.get(index + 1) {
                Some(next) if bound.exact_out => address(&next.pool_id)?,
                Some(_) => router,
                None => recipient,
            };
            let Some((paid, received)) = pool_transfer(
                log,
                address(&hop.pool_id)?,
                router,
                hop_recipient,
                true,
                hop.zero_for_one,
            ) else {
                return Ok(None);
            };
            if index == 0 {
                input = paid;
            } else if paid != output {
                return Ok(None);
            }
            output = received;
        }
        let input_limit = amount(&leg.input_limit)?;
        let min_output = amount(&leg.min_output)?;
        let (within_limits, result_word) = if bound.exact_out {
            (input <= input_limit && output == min_output, input)
        } else {
            (input == input_limit && output >= min_output, output)
        };
        if !within_limits {
            return Ok(None);
        }
        let Some(next_input) = total_input.checked_add(input) else {
            return Ok(None);
        };
        let Some(next_output) = total_output.checked_add(output) else {
            return Ok(None);
        };
        total_input = next_input;
        total_output = next_output;
        matches_legs &=
            input == amount(&leg.quoted_input)? && output == amount(&leg.quoted_output)?;
        returns.push(result_word.to_be_bytes());
    }
    let expected_return = if let [single] = returns.as_slice() {
        single.to_vec()
    } else {
        v3_swap::encode_bytes_array(&returns)
    };
    if total_input != spent
        || total_output != bought
        || swaps.next().is_some()
        || result
            .output()
            .is_none_or(|output| output.as_ref() != expected_return)
    {
        return Ok(None);
    }
    Ok(Some(matches_legs))
}

fn check_mixed_settlement(
    bound: &mixed_v2_v3::BoundSwap,
    result: &ExecutionResult,
    executor: Address,
    recipient: Address,
    spent: U256,
    bought: U256,
) -> Result<Option<bool>> {
    let v2_topic = keccak256("Swap(address,uint256,uint256,uint256,uint256,address)");
    let v3_topic = keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)");
    let mut events = result.logs().iter().filter(|log| {
        log.data
            .topics()
            .first()
            .is_some_and(|topic| *topic == v2_topic || *topic == v3_topic)
    });
    let mut paid_total = U256::ZERO;
    let mut received_total = U256::ZERO;
    let mut matches_legs = true;
    for leg in &bound.legs {
        let mut paid = U256::ZERO;
        let mut received = U256::ZERO;
        for (index, hop) in leg.hops.iter().enumerate() {
            let Some(event) = events.next() else {
                return Ok(None);
            };
            let expected_topic = if hop.v3 { v3_topic } else { v2_topic };
            let destination = match leg.hops.get(index + 1) {
                Some(next) if bound.exact_out => address(&next.pool)?,
                Some(_) => executor,
                None => recipient,
            };
            if event.data.topics().first() != Some(&expected_topic) {
                return Ok(None);
            }
            let Some((input, output)) = pool_transfer(
                event,
                address(&hop.pool)?,
                executor,
                destination,
                hop.v3,
                hop.token_in < hop.token_out,
            ) else {
                return Ok(None);
            };
            if index == 0 {
                paid = input;
            } else if received != input {
                return Ok(None);
            }
            received = output;
        }
        let quoted_input = amount(&leg.quoted_input)?;
        let quoted_output = amount(&leg.quoted_output)?;
        if (bound.exact_out && received != quoted_output)
            || (!bound.exact_out && paid != quoted_input)
        {
            return Ok(None);
        }
        matches_legs &= paid == quoted_input && received == quoted_output;
        let Some(next_paid) = paid_total.checked_add(paid) else {
            return Ok(None);
        };
        let Some(next_received) = received_total.checked_add(received) else {
            return Ok(None);
        };
        paid_total = next_paid;
        received_total = next_received;
    }
    let Some(output) = result.output().filter(|bytes| bytes.len() == 64) else {
        return Ok(None);
    };
    if paid_total != spent
        || received_total != bought
        || events.next().is_some()
        || U256::from_be_slice(&output[..32]) != spent
        || U256::from_be_slice(&output[32..]) != bought
    {
        return Ok(None);
    }
    Ok(Some(matches_legs))
}

fn pool_transfer(
    log: &Log,
    pool: Address,
    sender: Address,
    receiver: Address,
    v3: bool,
    zero_for_one: bool,
) -> Option<(U256, U256)> {
    let topics = log.data.topics();
    let data = log.data.data.as_ref();
    if log.address != pool
        || topics.len() != 3
        || topics[1][..12] != [0; 12]
        || topics[1][12..] != sender[..]
        || topics[2][..12] != [0; 12]
        || topics[2][12..] != receiver[..]
        || data.len() != if v3 { 160 } else { 128 }
    {
        return None;
    }
    let input_offset = if zero_for_one { 0 } else { 32 };
    let other_offset = 32 - input_offset;
    let word = |offset| U256::from_be_slice(&data[offset..offset + 32]);
    let input = word(input_offset);
    let output = if v3 {
        if data[input_offset] & 0x80 != 0 || data[other_offset] & 0x80 == 0 {
            return None;
        }
        U256::ZERO.wrapping_sub(word(other_offset))
    } else {
        if !word(other_offset).is_zero() || !word(64 + input_offset).is_zero() {
            return None;
        }
        word(64 + other_offset)
    };
    (!input.is_zero() && !output.is_zero()).then_some((input, output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use revm::primitives::{Log, Output, SuccessReason};
    use xone_execution_plan::v3_swap::{BoundSwap, Executor, Hop, Leg};

    #[test]
    fn verifies_v2_reserves_in_swap_order_against_original_execution() {
        let corpus: serde_json::Value =
            serde_json::from_str(include_str!("../../../../test/contracts/v2-complete.json")).unwrap();
        let cases = corpus["cases"].as_array().unwrap();
        let load_case = |name| cases.iter().find(|case| case["name"] == name).unwrap();
        let first = load_case("sync-0-to-1");
        let second = load_case("sync-1-to-0");
        let pool: Pool = serde_json::from_value(first["pool"].clone()).unwrap();
        let read_logs = |case: &serde_json::Value| {
            case["evidence"]["receipt"]["logs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    let topics = row["topics"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|topic| topic.as_str().unwrap().parse::<B256>().unwrap())
                        .collect();
                    let data = hex::decode(&row["data"].as_str().unwrap()[2..]).unwrap();
                    Log::new_unchecked(
                        address(row["address"].as_str().unwrap()).unwrap(),
                        topics,
                        data.into(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let mut logs = read_logs(first);
        let first_sync = logs[logs.len() - 2].clone();
        logs.extend(read_logs(second));
        let control = core::ExecutionControl::default();
        let timestamp = second["execution_timestamp"].as_u64().unwrap();
        let pools = std::slice::from_ref(&pool);
        assert!(check_pool_projections(pools, &logs, false, timestamp, &control).unwrap());
        let second_sync_index = logs.len() - 2;
        logs[second_sync_index] = first_sync;
        assert!(!check_pool_projections(pools, &logs, false, timestamp, &control).unwrap());
        logs.remove(second_sync_index);
        assert!(!check_pool_projections(pools, &logs, false, timestamp, &control).unwrap());

        let donated = load_case("donate-both-0-to-1");
        let start: Pool = serde_json::from_value(donated["pool"].clone()).unwrap();
        let expected: Pool =
            serde_json::from_value(donated["expected"]["pool_after"].clone()).unwrap();
        let replayed = v2_projection::replay(
            &[&start],
            &read_logs(donated),
            std::iter::once(&start.pool_id),
            false,
            donated["execution_timestamp"].as_u64().unwrap(),
            &control,
        )
        .unwrap()
        .unwrap();
        let post = &replayed[&start.pool_id];
        assert_eq!(post.reserve0, expected.reserve0);
        assert_eq!(post.reserve1, expected.reserve1);
        let projected = post.v2.as_ref().unwrap().swap.as_ref().unwrap();
        let observed = expected.v2.as_ref().unwrap().swap.as_ref().unwrap();
        assert_eq!(projected.block_timestamp_last, observed.block_timestamp_last);
        assert_eq!(projected.price0_cumulative_last, observed.price0_cumulative_last);
        assert_eq!(projected.price1_cumulative_last, observed.price1_cumulative_last);
    }

    #[test]
    fn verifies_v2_exact_out_reserves_and_rounded_input() {
        let corpus: serde_json::Value =
            serde_json::from_str(include_str!("../../../../test/contracts/v2-exact-out.json")).unwrap();
        let case = &corpus["cases"][3];
        let pools: Vec<Pool> = serde_json::from_value(case["pools"].clone()).unwrap();
        let after: Vec<Pool> = serde_json::from_value(case["expected_pools"].clone()).unwrap();
        let sell = case["path"][0].as_str().unwrap();
        let buy = case["path"][1].as_str().unwrap();
        let pool = pools
            .iter()
            .find(|p| (p.token0 == sell && p.token1 == buy) || (p.token1 == sell && p.token0 == buy))
            .unwrap();
        let post = after.iter().find(|p| p.pool_id == pool.pool_id).unwrap();
        let paid: Amount = case["expected"]["required_input"].as_str().unwrap().parse().unwrap();
        let received: Amount = case["amount_out"].as_str().unwrap().parse().unwrap();
        let encode = |words: &[&Amount]| {
            words
                .iter()
                .flat_map(|word| word.to_be_bytes().unwrap())
                .collect::<Vec<_>>()
        };
        let pair = address(&pool.pool_id).unwrap();
        let sync = Log::new_unchecked(
            pair,
            vec![keccak256("Sync(uint112,uint112)")],
            encode(&[&post.reserve0, &post.reserve1]).into(),
        );
        let zero = Amount::zero();
        let words = if pool.token0 == sell {
            [&paid, &zero, &zero, &received]
        } else {
            [&zero, &paid, &received, &zero]
        };
        let swap = Log::new_unchecked(
            pair,
            vec![keccak256("Swap(address,uint256,uint256,uint256,uint256,address)")],
            encode(&words).into(),
        );
        let control = core::ExecutionControl::default();
        let timestamp = post.v2.as_ref().unwrap().swap.as_ref().unwrap().bank_unix_timestamp;
        assert!(check_pool_projections(&pools, &[sync, swap], true, timestamp, &control).unwrap());
    }

    #[test]
    fn verifies_v3_state_after_each_swap_in_both_amount_directions() {
        let pool: Pool =
            serde_json::from_str(include_str!("../../../../test/contracts/v3-state.json")).unwrap();
        let topic = keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)");
        let make_step = |pool: &Pool, exact_out| {
            let specified = Amount(10_000u64.into());
            let quote = if exact_out {
                xone_protocol_math::v3::quote_exact_out(pool, &specified, true)
            } else {
                xone_protocol_math::v3::quote_exact_in(pool, &specified, true)
            }
            .unwrap();
            let state = quote.next_pool.v3.as_ref().unwrap();
            let mut data = Vec::new();
            for word in [
                amount(&quote.consumed_in).unwrap(),
                U256::ZERO.wrapping_sub(amount(&quote.amount_out).unwrap()),
                amount(&state.sqrt_price_x96).unwrap(),
                amount(&state.liquidity).unwrap(),
            ] {
                data.extend(word.to_be_bytes::<32>());
            }
            let mut tick = [if state.tick < 0 { 0xff } else { 0 }; 32];
            tick[28..].copy_from_slice(&state.tick.to_be_bytes());
            data.extend(tick);
            let log = Log::new_unchecked(address(&pool.pool_id).unwrap(), vec![topic], data.into());
            (log, quote.next_pool)
        };
        let control = core::ExecutionControl {
            cancellation: Arc::default(),
            deadline: None,
            progress: None,
        };
        for exact_out in [false, true] {
            let (first, after_first) = make_step(&pool, exact_out);
            let (second, _) = make_step(&after_first, exact_out);
            let pools = std::slice::from_ref(&pool);
            assert!(
                check_pool_projections(pools, &[first.clone(), second], exact_out, 0, &control)
                    .unwrap()
            );
            assert!(
                !check_pool_projections(pools, &[first.clone(), first], exact_out, 0, &control)
                    .unwrap()
            );
        }
    }

    #[test]
    fn repeated_pool_legs_reconcile_in_order_even_when_wallet_totals_agree() {
        let router = Address::repeat_byte(1);
        let recipient = Address::repeat_byte(2);
        let pool = Address::repeat_byte(3);
        let swap = |outputs: [u64; 2]| {
            let logs = [5, 7]
                .into_iter()
                .zip(outputs)
                .map(|(input, output)| {
                    let mut data = vec![0; 160];
                    data[..32].copy_from_slice(&U256::from(input).to_be_bytes::<32>());
                    data[32..64].copy_from_slice(
                        &U256::ZERO
                            .wrapping_sub(U256::from(output))
                            .to_be_bytes::<32>(),
                    );
                    let indexed_address = |address: Address| {
                        let mut word = [0; 32];
                        word[12..].copy_from_slice(address.as_slice());
                        B256::from(word)
                    };
                    Log::new_unchecked(
                        pool,
                        vec![
                            keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)"),
                            indexed_address(router),
                            indexed_address(recipient),
                        ],
                        Bytes::from(data),
                    )
                })
                .collect();
            // The offsets are relative to the start of the elements' head.
            let output = [32, 2, 64, 128, 32, outputs[0], 32, outputs[1]]
                .into_iter()
                .flat_map(|value| U256::from(value).to_be_bytes::<32>())
                .collect::<Vec<_>>();
            ExecutionResult::Success {
                reason: SuccessReason::Return,
                gas_used: 100_000,
                gas_refunded: 0,
                logs,
                output: Output::Call(output.into()),
            }
        };
        let amount = |n: u64| Amount(n.into());
        let leg = |input, output| Leg {
            hops: vec![Hop {
                pool_id: format!("{pool:#x}"),
                zero_for_one: true,
                state_hash: String::new(),
            }],
            input_limit: amount(input),
            min_output: amount(output - 1),
            quoted_input: amount(input),
            quoted_output: amount(output),
        };
        let bound = BoundSwap {
            transaction: xone_execution_plan::Transaction {
                chain_key: "evm:1".into(),
                from: String::new(),
                to: format!("{router:#x}"),
                data: String::new(),
                value: Amount::zero(),
            },
            executor: Executor {
                target: format!("{router:#x}"),
                code_sha256: String::new(),
                factory: String::new(),
                factory_code_sha256: String::new(),
                token_code_sha256: BTreeMap::new(),
            },
            legs: vec![leg(5, 11), leg(7, 17)],
            code_dependencies: BTreeMap::new(),
            input_limit: amount(12),
            min_output: amount(26),
            quoted_input: amount(12),
            quoted_output: amount(28),
            exact_out: false,
            binding_hash: String::new(),
        };
        let check = |outputs| {
            check_settlement(
                &bound,
                &swap(outputs),
                router,
                recipient,
                U256::from(12),
                U256::from(28),
            )
            .unwrap()
        };
        assert_eq!(check([11, 17]), Some(true));
        assert_eq!(check([10, 18]), Some(false));
        assert_eq!(check([9, 19]), None);
    }
}
