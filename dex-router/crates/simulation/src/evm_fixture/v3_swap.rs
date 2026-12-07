use super::*;
use xone_domain::SnapshotRef;
use xone_execution_plan::v3_swap::BoundSwap;

pub const V3_SWAP_SIMULATOR_VERSION: &str = "provided-local-state/uniswap-v3-swap-router-v1";

pub(crate) fn simulate_v3_swap(
    bound: &BoundSwap,
    context: &xone_execution_plan::Context,
    snapshot: &SnapshotRef,
    fixture: &FixtureState,
    tx: &TransactionContext,
    budget: &SimulationBudget,
    control: core::ExecutionControl,
) -> Result<SimulationOutcome> {
    control_check(&control, "v3_swap")?;
    let env = &fixture.execution_environment;
    if env.atomic_v2_simulator_version().is_none() || env.parent_beacon_block_root.is_none() {
        return Err(failure(
            SimulationEnvironmentMismatch,
            "v3_swap",
            "unsupported fixture fork",
        ));
    }
    fixture.validate_snapshot_environment(snapshot, &env.fork)?;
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
    let pre = singleton::apply_beacon_root(fixture, fixture.to_image(budget)?)?;
    let pre = apply_block_hash_history(fixture, pre)?;
    let target = &bound.transaction.to;
    let executor = &bound.executor;
    code_check(&pre, target, &executor.code_sha256)?;
    code_check(&pre, &executor.factory, &executor.factory_code_sha256)?;
    for (contract, digest) in &bound.code_dependencies {
        code_check(&pre, contract, digest)?;
    }
    let caller = address(&context.caller)?;
    let router = address(target)?;
    let data = hex::decode(&bound.transaction.data[2..])
        .map_err(|error| failure(SimulationBindingMismatch, "transaction_input", error))?;
    let transaction = TxEnv {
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
    let mut runner = Runner {
        caller_address: caller,
        budget,
        env,
        tx,
        control,
        usage: BudgetUsage::default(),
        observations: Vec::new(),
        op: None,
        op_fees: None,
    };
    runner.expect_address(pre.clone(), target, "factory()", &[], &executor.factory)?;
    let allowance = runner.probe(
        pre.clone(),
        &context.sell_token,
        calldata(
            "allowance(address,address)",
            &[address_word(&context.caller)?, address_word(target)?],
        ),
        "v3_caller_allowance_before",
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
    let unused = amount(&bound.input_limit)?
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
    let settled = if bound.exact_out { spent } else { bought };
    if success
        && (returned.len() != 32
            || U256::from_be_slice(returned) != settled
            || spent > U256::from_be_slice(&allowance)
            || bought < amount(&bound.min_output)?
            || (!bound.exact_out && !unused.is_zero())
            || !swaps_match(bound, &actual.result, router, spent, bought)?)
        || !success && (!spent.is_zero() || !bought.is_zero())
    {
        return Err(runner.error(
            SimulationObservationMismatch,
            "v3_settlement",
            "return data, limits, or swap events disagree with wallet balances",
        ));
    }
    let gas_used = actual.result.gas_used();
    let native_fees = runner.native_fees(&pre, &post, gas_used)?;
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
                "ABI_UINT256"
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
        matches_plan: success
            && spent == amount(&bound.quoted_input)?
            && bought == amount(&bound.quoted_output)?,
        balances: BalanceMeasurements {
            caller_sell_before: as_amount(sell_before)?,
            caller_sell_after: as_amount(sell_after)?,
            recipient_buy_before: as_amount(buy_before)?,
            recipient_buy_after: as_amount(buy_after)?,
        },
        actual_input_consumed: as_amount(spent)?,
        refund: Amount::zero(),
        unused_input_budget: bound.exact_out.then(|| as_amount(unused)).transpose()?,
        actual_buy_amount: as_amount(bought)?,
        native_fees: Some(native_fees),
        op_fees: None,
        observations: std::mem::take(&mut runner.observations),
        usage: runner.usage.clone(),
        source_fixture_hash: canonical_hash(fixture)?,
        simulator_version: V3_SWAP_SIMULATOR_VERSION.into(),
        receipt_hash: String::new(),
    };
    outcome.receipt_hash = canonical_hash(&(&bound.binding_hash, tx, budget, &outcome))?;
    control_check(&runner.control, "receipt").map_err(|error| runner.observe_error(error))?;
    Ok(outcome)
}

fn swaps_match(
    bound: &BoundSwap,
    result: &ExecutionResult,
    router: Address,
    spent: U256,
    bought: U256,
) -> Result<bool> {
    let topic = keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)");
    let mut swaps = result
        .logs()
        .iter()
        .filter(|log| log.data.topics().first() == Some(&topic));
    // Exact output invokes upstream swaps from callbacks. Each pool emits
    // after its callback returns, so both order kinds emit in path order.
    let mut input = spent;
    for hop in &bound.hops {
        let Some(log) = swaps.next() else {
            return Ok(false);
        };
        let topics = log.data.topics();
        let data = log.data.data.as_ref();
        if log.address != address(&hop.pool_id)?
            || topics.len() != 3
            || topics[1][..12] != [0; 12]
            || topics[1][12..] != router[..]
            || data.len() != 160
        {
            return Ok(false);
        }
        let (positive, negative) = if hop.zero_for_one {
            (&data[..32], &data[32..64])
        } else {
            (&data[32..64], &data[..32])
        };
        if input.is_zero()
            || positive[0] & 0x80 != 0
            || negative[0] & 0x80 == 0
            || U256::from_be_slice(positive) != input
        {
            return Ok(false);
        }
        input = U256::ZERO.wrapping_sub(U256::from_be_slice(negative));
    }
    Ok(input == bought && swaps.next().is_none())
}
