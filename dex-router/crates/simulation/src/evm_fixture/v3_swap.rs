use super::*;
use xone_domain::SnapshotRef;
use xone_execution_plan::v3_swap::{encode_bytes_array, BoundSwap};

pub const V3_SWAP_SIMULATOR_VERSION: &str = "provided-local-state/uniswap-v3-swap-router-v2";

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
    let invalid_settlement = || {
        runner.error(
            SimulationObservationMismatch,
            "v3_settlement",
            "return data, limits, or swap events disagree with wallet balances",
        )
    };
    let matches_legs = if success {
        if spent > U256::from_be_slice(&allowance)
            || bought < amount(&bound.min_output)?
            || (!bound.exact_out && !unused.is_zero())
        {
            return Err(invalid_settlement());
        }
        check_settlement(
            bound,
            &actual.result,
            router,
            address(&context.recipient)?,
            spent,
            bought,
        )?
        .ok_or_else(invalid_settlement)?
    } else {
        if !spent.is_zero() || !bought.is_zero() {
            return Err(invalid_settlement());
        }
        false
    };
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
            return_classification: if success && bound.legs.len() > 1 {
                "ABI_BYTES_ARRAY"
            } else if success {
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
        matches_plan: matches_legs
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

fn check_settlement(
    bound: &BoundSwap,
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
            let topics = log.data.topics();
            let data = log.data.data.as_ref();
            let hop_recipient = match leg.hops.get(index + 1) {
                Some(next) if bound.exact_out => address(&next.pool_id)?,
                Some(_) => router,
                None => recipient,
            };
            if log.address != address(&hop.pool_id)?
                || topics.len() != 3
                || topics[1][..12] != [0; 12]
                || topics[1][12..] != router[..]
                || topics[2][..12] != [0; 12]
                || topics[2][12..] != hop_recipient[..]
                || data.len() != 160
            {
                return Ok(None);
            }
            let (positive, negative) = if hop.zero_for_one {
                (&data[..32], &data[32..64])
            } else {
                (&data[32..64], &data[..32])
            };
            let paid = U256::from_be_slice(positive);
            if paid.is_zero() || positive[0] & 0x80 != 0 || negative[0] & 0x80 == 0 {
                return Ok(None);
            }
            if index == 0 {
                input = paid;
            } else if paid != output {
                return Ok(None);
            }
            output = U256::ZERO.wrapping_sub(U256::from_be_slice(negative));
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
        encode_bytes_array(&returns)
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

#[cfg(test)]
mod tests {
    use super::*;
    use revm::primitives::{Log, Output, SuccessReason};
    use xone_execution_plan::v3_swap::{Executor, Hop, Leg};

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
