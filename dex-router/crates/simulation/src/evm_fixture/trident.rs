use super::*;
use xone_execution_plan::{exact_out::ExactOutPlan, trident, Plan};

pub const TRIDENT_SIMULATOR_VERSION: &str = "provided-local-state/trident-wallet-v1";

#[derive(Clone, Copy)]
pub enum TridentPlan<'a> {
    ExactIn(&'a Plan),
    ExactOut(&'a ExactOutPlan),
}

/// Replays the bound swap in the supplied H+1 EVM environment and measures
/// wallet settlement through independent pre- and post-state balance calls.
pub fn simulate_trident(
    plan: TridentPlan<'_>,
    pools: &[Pool],
    executor: &trident::Executor,
    fixture: &FixtureState,
    tx: &TransactionContext,
    budget: &SimulationBudget,
    control: core::ExecutionControl,
) -> Result<SimulationOutcome> {
    control_check(&control, "trident")?;
    let (context, snapshot, bound) = match plan {
        TridentPlan::ExactIn(plan) => (
            &plan.context,
            &plan.snapshot,
            trident::bind_exact_in(plan, pools, executor),
        ),
        TridentPlan::ExactOut(plan) => (
            &plan.context,
            &plan.snapshot,
            trident::bind_exact_out(plan, pools, executor),
        ),
    };
    let bound = bound.map_err(|error| failure(SimulationBindingMismatch, "trident", error))?;
    let env = &fixture.execution_environment;
    if !matches!(env.fork.as_str(), "shanghai" | "cancun") {
        return Err(failure(
            SimulationEnvironmentMismatch,
            "trident",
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
            "trident",
            "invalid chain, gas limit, or fees",
        ));
    }
    let mut pre = fixture.to_image(budget)?;
    if env.fork == "cancun" {
        pre = singleton::apply_beacon_root(fixture, pre)?;
    }
    let target = &bound.transaction.to;
    let local_executor = fixture
        .accounts
        .iter()
        .find(|account| account.address == *target && account.exists)
        .ok_or_else(|| failure(SimulationCodeMismatch, "trident_executor", target))?;
    let runtime = hex::decode(&local_executor.code[2..])
        .map_err(|error| failure(SimulationCodeMismatch, "trident_executor", error))?;
    trident::verify_executor_runtime(&bound, &runtime)
        .map_err(|error| failure(SimulationCodeMismatch, "trident_executor", error))?;
    for contract in [
        &executor.factory,
        &executor.master_deployer,
        &executor.bento_box,
    ] {
        code_check(&pre, &contract.address, &contract.code_sha256)?;
    }
    for (address, digest) in &bound.code_dependencies {
        code_check(&pre, address, digest)?;
    }
    for (token, implementation) in &bound.token_implementations {
        let slot = word(xone_domain::trident::POLYGON_USDC_E_IMPLEMENTATION_SLOT)?;
        let expected = U256::from_be_bytes(address_word(&implementation.address)?);
        if pre.data().storage.get(&(address(token)?, slot)) != Some(&expected) {
            return Err(failure(
                SimulationCodeMismatch,
                "trident_proxy_implementation",
                token,
            ));
        }
        code_check(&pre, &implementation.address, &implementation.code_sha256)?;
    }
    let caller = address(&context.caller)?;
    let transaction = TxEnv {
        caller,
        transact_to: TxKind::Call(address(target)?),
        value: U256::ZERO,
        data: Bytes::from(
            hex::decode(&bound.transaction.data[2..])
                .map_err(|error| failure(SimulationBindingMismatch, "transaction_input", error))?,
        ),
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
        .run(pre.clone(), transaction, "trident_swap", false)?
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
    let unused = amount(&bound.input)?
        .checked_sub(spent)
        .ok_or_else(direction)?;
    let return_matches = if bound.exact_out {
        returned.len() == 64
            && U256::from_be_slice(&returned[..32]) == spent
            && U256::from_be_slice(&returned[32..]) == bought
    } else {
        returned.len() == 32 && U256::from_be_slice(returned) == bought && unused.is_zero()
    };
    if (success && (!return_matches || spent.is_zero() || bought < amount(&bound.min_output)?))
        || (!success && (!spent.is_zero() || !bought.is_zero()))
    {
        return Err(runner.error(
            SimulationObservationMismatch,
            "trident_settlement",
            "return data or limits disagree with wallet balances",
        ));
    }
    let gas_used = actual.result.gas_used();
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
            return_classification: match (success, bound.exact_out, returned.is_empty()) {
                (true, true, _) => "ABI_UINT256_PAIR",
                (true, false, _) => "ABI_UINT256",
                (false, _, true) => "EMPTY",
                (false, _, false) => "OPAQUE",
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
        native_fees: None,
        op_fees: None,
        observations: std::mem::take(&mut runner.observations),
        usage: runner.usage.clone(),
        source_fixture_hash: canonical_hash(fixture)?,
        simulator_version: TRIDENT_SIMULATOR_VERSION.into(),
        receipt_hash: String::new(),
    };
    outcome.receipt_hash = canonical_hash(&(&bound.binding_hash, tx, budget, &outcome))?;
    control_check(&runner.control, "receipt").map_err(|error| runner.observe_error(error))?;
    Ok(outcome)
}
