//! Controlled BSC single-pool replay using the Shanghai instruction set.
//! The source anchor, execution block and supplied image do not prove BSC finality.
use super::*;
use v3_storage::{observation_word, pack, pack_amount, pack_cumulative};
use xone_execution_plan::pancake_v3::{self, BoundSwap};
use xone_execution_preparation::evm::FundingObservation;

pub const PANCAKE_V3_SIMULATOR_VERSION: &str = "provided-local-state/pancake-v3-shanghai-v1";
const LM_SLOT: u64 = 0x10008;

fn mismatch(phase: &str) -> SimulationError {
    failure(
        SimulationBindingMismatch,
        phase,
        "Pancake V3 state differs from bound swap",
    )
}

fn mapping(index: i32, slot: u8) -> U256 {
    let mut key = [0u8; 64];
    if index < 0 {
        key[..28].fill(0xff);
    }
    key[28..32].copy_from_slice(&index.to_be_bytes());
    key[63] = slot;
    U256::from_be_slice(keccak256(key).as_slice())
}

/// Static reads made by the simulator in addition to the transaction's own
/// access list. Never infer a token's balance/allowance layout here.
pub fn pancake_v3_layout(
    bound: &BoundSwap<'_>,
    mut add: impl FnMut(&str, [u8; 32]) -> bool,
) -> Result<()> {
    let pool = bound.pool();
    let state = pool.v3.as_ref().ok_or_else(|| mismatch("pool"))?;
    let oracle = state.oracle.as_ref().ok_or_else(|| mismatch("oracle"))?;
    let index = oracle.observation_index;
    let cardinality = oracle.observation_cardinality;
    if index >= cardinality
        || cardinality > oracle.observation_cardinality_next
        || oracle.observation_cardinality_next > u32::from(u16::MAX)
    {
        return Err(mismatch("oracle"));
    }
    let next = if index + 1 == cardinality && cardinality == oracle.observation_cardinality_next {
        0
    } else {
        index + 1
    };
    let mut read = |slot: U256| {
        add(&pool.pool_id, slot.to_be_bytes())
            .then_some(())
            .ok_or_else(|| mismatch("read_budget"))
    };
    for slot in (0..=5).chain([LM_SLOT, 9 + u64::from(index), 9 + u64::from(next)]) {
        read(U256::from(slot))?;
    }
    for word in &state.tick_words {
        read(mapping(word.word_pos, 7))?;
    }
    for tick in &state.ticks {
        let base = mapping(tick.tick, 6);
        for offset in 0..4u64 {
            read(base.wrapping_add(U256::from(offset)))?;
        }
    }
    if !add(pancake_v3::ROUTER, [0; 32]) {
        return Err(mismatch("read_budget"));
    }
    // Factory.getPool[tokenA][tokenB][fee] starts at storage slot 2.
    for (a, b) in [(&pool.token0, &pool.token1), (&pool.token1, &pool.token0)] {
        let mut slot = U256::from(2).to_be_bytes::<32>();
        for key in [
            address_word(a)?,
            address_word(b)?,
            U256::from(pool.fee_numerator).to_be_bytes(),
        ] {
            slot = keccak256([key, slot].concat()).into();
        }
        if !add(&bound.executor().factory, slot) {
            return Err(mismatch("read_budget"));
        }
    }
    Ok(())
}

// Unlike Uniswap V3, feeProtocol is uint32 and starts a second storage
// word. The fee counters, ticks, bitmap and observations are shifted by one.
fn check_pool(
    r: &mut Runner<'_>,
    pre: &Arc<core::StateImage>,
    bound: &BoundSwap<'_>,
    source_time: u64,
) -> Result<()> {
    let pool = bound.pool();
    let id = pool.pool_id.as_str();
    let state = pool.v3.as_ref().ok_or_else(|| mismatch("pool"))?;
    let oracle = state.oracle.as_ref().ok_or_else(|| mismatch("oracle"))?;
    let fees = state.swap_fees.as_ref().ok_or_else(|| mismatch("fees"))?;
    if oracle.bank_unix_timestamp != source_time
        || oracle.ticks.len() != state.ticks.len()
        || fees.ticks.len() != state.ticks.len()
    {
        return Err(mismatch("pool"));
    }
    let executor = bound.executor();
    code_check(pre, id, &state.code_sha256)?;
    code_check(pre, &executor.target, &executor.code_sha256)?;
    code_check(pre, &executor.factory, &executor.factory_code_sha256)?;
    for (token, digest) in bound.token_code_sha256() {
        code_check(pre, token, digest)?;
    }
    for (target, sig, expected) in [
        (pancake_v3::ROUTER, "factory()", executor.factory.as_str()),
        (pancake_v3::ROUTER, "deployer()", pancake_v3::DEPLOYER),
        (pancake_v3::ROUTER, "WETH9()", pancake_v3::WBNB),
        (id, "factory()", executor.factory.as_str()),
        (id, "token0()", pool.token0.as_str()),
        (id, "token1()", pool.token1.as_str()),
        (id, "lmPool()", xone_domain::singleton::ZERO_ADDRESS),
    ] {
        r.expect_address(pre.clone(), target, sig, &[], expected)?;
    }
    let fee = U256::from(pool.fee_numerator).to_be_bytes::<32>();
    for (a, b) in [(&pool.token0, &pool.token1), (&pool.token1, &pool.token0)] {
        r.expect_address(
            pre.clone(),
            &executor.factory,
            "getPool(address,address,uint24)",
            &[address_word(a)?, address_word(b)?, fee],
            id,
        )?;
    }
    if r.probe(pre.clone(), id, calldata("fee()", &[]), "pool_fee", 32)? != fee
        || r.probe(
            pre.clone(),
            id,
            calldata("tickSpacing()", &[]),
            "pool_spacing",
            32,
        )? != U256::from(state.tick_spacing.unsigned_abs()).to_be_bytes::<32>()
        || state.tick_spacing <= 0
    {
        return Err(mismatch("pool_immutables"));
    }
    let mut check = |slot, expected| {
        if r.storage_word(pre.clone(), id, slot, "pancake_pool_before")? != expected {
            return Err(mismatch("pancake_pool_before"));
        }
        Ok(())
    };
    let mut slot0 = [0u8; 32];
    pack_amount(&mut slot0, 0, 20, &state.sqrt_price_x96)?;
    pack(&mut slot0, 20, &state.tick.to_be_bytes()[1..]);
    for (offset, n) in [
        (23, oracle.observation_index),
        (25, oracle.observation_cardinality),
        (27, oracle.observation_cardinality_next),
    ] {
        pack(
            &mut slot0,
            offset,
            &u16::try_from(n)
                .map_err(|_| mismatch("oracle"))?
                .to_be_bytes(),
        );
    }
    check(U256::ZERO, U256::from_be_bytes(slot0))?;
    check(
        U256::from(1),
        U256::from((1u64 << 32) | u64::from(state.fee_protocol)),
    )?;
    check(U256::from(2), amount(&fees.fee_growth_global0_x128)?)?;
    check(U256::from(3), amount(&fees.fee_growth_global1_x128)?)?;
    let mut protocol = [0u8; 32];
    pack_amount(&mut protocol, 0, 16, &fees.protocol_fees0)?;
    pack_amount(&mut protocol, 16, 16, &fees.protocol_fees1)?;
    check(U256::from(4), U256::from_be_bytes(protocol))?;
    check(U256::from(5), amount(&state.liquidity)?)?;
    check(
        U256::from(9 + oracle.observation_index),
        observation_word(&oracle.latest_observation)?,
    )?;
    check(U256::from(LM_SLOT), U256::ZERO)?;
    for word in &state.tick_words {
        check(mapping(word.word_pos, 7), amount(&word.bitmap)?)?;
    }
    for ((tick, growth), time) in state.ticks.iter().zip(&fees.ticks).zip(&oracle.ticks) {
        if tick.tick != growth.tick || tick.tick != time.tick {
            return Err(mismatch("tick"));
        }
        let slot = mapping(tick.tick, 6);
        let mut row = [0u8; 32];
        pack_amount(&mut row, 0, 16, &tick.liquidity_gross)?;
        let net = tick
            .liquidity_net
            .parse::<i128>()
            .map_err(|_| mismatch("tick"))?;
        pack(&mut row, 16, &net.to_be_bytes());
        check(slot, U256::from_be_bytes(row))?;
        check(
            slot.wrapping_add(U256::from(1)),
            amount(&growth.fee_growth_outside0_x128)?,
        )?;
        check(
            slot.wrapping_add(U256::from(2)),
            amount(&growth.fee_growth_outside1_x128)?,
        )?;
        let mut row = [0u8; 32];
        pack_cumulative(&mut row, 0, &time.tick_cumulative_outside)?;
        pack_amount(&mut row, 7, 20, &time.seconds_per_liquidity_outside_x128)?;
        pack(&mut row, 27, &time.seconds_outside.to_be_bytes());
        pack(&mut row, 31, &[1]);
        check(slot.wrapping_add(U256::from(3)), U256::from_be_bytes(row))?;
    }
    Ok(())
}

struct Balances {
    sell: U256,
    buy: U256,
    pool_sell: U256,
    pool_buy: U256,
    router_sell: U256,
    router_buy: U256,
    allowance: U256,
}

fn balances(
    r: &mut Runner<'_>,
    image: &Arc<core::StateImage>,
    bound: &BoundSwap<'_>,
    phase: &str,
) -> Result<Balances> {
    let c = bound.context();
    let pool = &bound.pool().pool_id;
    let router = pancake_v3::ROUTER;
    if r.storage_word(image.clone(), router, U256::ZERO, phase)? != U256::MAX {
        return Err(mismatch("router_cache"));
    }
    let allowance = r.probe(
        image.clone(),
        &c.sell_token,
        calldata(
            "allowance(address,address)",
            &[address_word(&c.caller)?, address_word(router)?],
        ),
        if phase == "pancake_before" {
            "pancake_caller_allowance_before"
        } else {
            "pancake_caller_allowance_after"
        },
        32,
    )?;
    Ok(Balances {
        sell: r.balance(image.clone(), &c.sell_token, &c.caller, phase)?,
        buy: r.balance(image.clone(), &c.buy_token, &c.recipient, phase)?,
        pool_sell: r.balance(image.clone(), &c.sell_token, pool, phase)?,
        pool_buy: r.balance(image.clone(), &c.buy_token, pool, phase)?,
        router_sell: r.balance(image.clone(), &c.sell_token, router, phase)?,
        router_buy: r.balance(image.clone(), &c.buy_token, router, phase)?,
        allowance: U256::from_be_slice(&allowance),
    })
}

fn check_events(
    r: &mut Runner<'_>,
    post: &Arc<core::StateImage>,
    bound: &BoundSwap<'_>,
    result: &ExecutionResult,
    spent: U256,
    bought: U256,
) -> Result<()> {
    let c = bound.context();
    let pool = bound.pool();
    let id = &pool.pool_id;
    let [output, input, swap] = result.logs() else {
        return Err(mismatch("events"));
    };
    for (log, token, from, to, value) in [
        (output, &c.buy_token, id, &c.recipient, bought),
        (input, &c.sell_token, &c.caller, id, spent),
    ] {
        if log.address != address(token)?
            || log.data.topics()
                != [
                    keccak256(b"Transfer(address,address,uint256)"),
                    B256::from(address_word(from)?),
                    B256::from(address_word(to)?),
                ]
            || log.data.data.as_ref() != value.to_be_bytes::<32>()
        {
            return Err(mismatch("transfer"));
        }
    }
    let event =
        keccak256(b"Swap(address,address,int256,int256,uint160,uint128,int24,uint128,uint128)");
    if swap.address != address(id)?
        || swap.data.topics()
            != [
                event,
                B256::from(address_word(pancake_v3::ROUTER)?),
                B256::from(address_word(&c.recipient)?),
            ]
        || swap.data.data.len() != 7 * 32
    {
        return Err(mismatch("swap_log"));
    }
    let value = |i: usize| U256::from_be_slice(&swap.data.data[i * 32..(i + 1) * 32]);
    let out = U256::ZERO.wrapping_sub(bought);
    let forward = c.sell_token == pool.token0;
    let expected = if forward { (spent, out) } else { (out, spent) };
    let mut read =
        |slot: u64| r.storage_word(post.clone(), id, U256::from(slot), "pancake_pool_after");
    let slot0 = read(0)?.to_be_bytes::<32>();
    let mut tick = [if slot0[9] & 0x80 == 0 { 0 } else { 0xff }; 32];
    tick[29..].copy_from_slice(&slot0[9..12]);
    let fees = pool
        .v3
        .as_ref()
        .and_then(|v| v.swap_fees.as_ref())
        .ok_or_else(|| mismatch("fees"))?;
    let protocol = read(4)?.to_be_bytes::<32>();
    if (value(0), value(1)) != expected
        || value(2) != U256::from_be_slice(&slot0[12..])
        || value(3) != read(5)?
        || value(4) != U256::from_be_bytes(tick)
        || amount(&fees.protocol_fees0)?.checked_add(value(5))
            != Some(U256::from_be_slice(&protocol[16..]))
        || amount(&fees.protocol_fees1)?.checked_add(value(6))
            != Some(U256::from_be_slice(&protocol[..16]))
        || read(LM_SLOT)? != U256::ZERO
    {
        return Err(mismatch("swap_log_state"));
    }
    Ok(())
}

/// Run one EIP-1559 call from an already revalidated, single-pool binding.
/// Reject partial evidence and non-standard settlement. No signature is consumed.
pub fn simulate_pancake_v3(
    bound: &BoundSwap<'_>,
    fixture: &FixtureState,
    tx: &TransactionContext,
    budget: &SimulationBudget,
    control: core::ExecutionControl,
) -> Result<SimulationOutcome> {
    simulate_pancake_v3_with_funding(bound, fixture, tx, budget, control, None)
}

pub(crate) fn simulate_pancake_v3_with_funding(
    bound: &BoundSwap<'_>,
    fixture: &FixtureState,
    tx: &TransactionContext,
    budget: &SimulationBudget,
    control: core::ExecutionControl,
    funding: Option<&FundingObservation>,
) -> Result<SimulationOutcome> {
    control_check(&control, "pancake")?;
    fixture.validate_snapshot_environment(bound.snapshot(), "shanghai")?;
    let source = &fixture.state_anchor;
    let env = &fixture.execution_environment;
    let context = bound.context();
    if source.genesis_hash != pancake_v3::GENESIS
        || source.state_root.is_none()
        || source.base_fee_per_gas.is_none()
        || env.chain_id != 56
        || env.parent_beacon_block_root.is_some()
        || !fixture
            .block_hashes
            .iter()
            .any(|row| row.number == source.block_number && row.hash == source.block_hash)
    {
        return Err(mismatch("pancake_anchor"));
    }
    let caller = address(&context.caller)?;
    let router = address(pancake_v3::ROUTER)?;
    let max_fee = amount(&tx.gas_price)?;
    let tip = tx
        .max_priority_fee_per_gas
        .as_ref()
        .map(amount)
        .transpose()?
        .ok_or_else(|| mismatch("type_2_fees"))?;
    if tx.chain_id != env.chain_id
        || env.timestamp >= context.deadline_ms / 1000
        || tx.gas_limit == 0
        || tx.gas_limit > env.gas_limit
        || tip > max_fee
        || max_fee < amount(&env.base_fee)?
        || address(&env.coinbase)? == caller
    {
        return Err(failure(
            SimulationTransactionContext,
            "pancake",
            "invalid transaction context",
        ));
    }
    let call = TxEnv {
        caller,
        transact_to: TxKind::Call(router),
        data: Bytes::from(
            hex::decode(&bound.transaction().data[2..]).map_err(|_| mismatch("calldata"))?,
        ),
        nonce: Some(tx.nonce),
        chain_id: Some(tx.chain_id),
        gas_limit: tx.gas_limit,
        gas_price: max_fee,
        gas_priority_fee: Some(tip),
        ..TxEnv::default()
    };
    let pre = fixture.to_image(budget)?;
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
    replay(&mut runner, bound, fixture, pre, call, funding).map_err(|error| {
        // Runner errors already carry telemetry. Attach the same cumulative
        // cost to pure validation failures, including post-execution checks.
        if error.usage == BudgetUsage::default() {
            runner.observe_error(error)
        } else {
            error
        }
    })
}

fn replay(
    runner: &mut Runner<'_>,
    bound: &BoundSwap<'_>,
    fixture: &FixtureState,
    pre: Arc<core::StateImage>,
    call: TxEnv,
    funding: Option<&FundingObservation>,
) -> Result<SimulationOutcome> {
    let tx = runner.tx;
    let payer = pre
        .data()
        .accounts
        .get(&call.caller)
        .and_then(|a| a.as_ref())
        .ok_or_else(|| mismatch("caller"))?;
    if payer.nonce != tx.nonce
        || payer.code_hash != keccak256([])
        || call
            .gas_price
            .checked_mul(U256::from(tx.gas_limit))
            .is_none_or(|fee| fee > payer.balance)
        || (bound.context().sell_token == pancake_v3::WBNB
            && !runner
                .native_balance(&pre, address(pancake_v3::ROUTER)?, "router")?
                .is_zero())
    {
        return Err(mismatch("funding"));
    }
    check_pool(runner, &pre, bound, fixture.state_anchor.timestamp)?;
    let before = balances(runner, &pre, bound, "pancake_before")?;
    if let Some(observed) = funding {
        if amount(&observed.allowance)? != before.allowance
            || amount(&observed.token_balance)? != before.sell
            || amount(&observed.native_balance)? != payer.balance
            || observed.pending_nonce != payer.nonce
        {
            return Err(mismatch("prepared_funding"));
        }
    }
    let limit = amount(bound.required_input())?;
    if before.allowance < limit || before.sell < limit {
        return Err(mismatch("input_limit"));
    }
    // The sixth ABI argument is amountOut for exact output, amountIn otherwise.
    let fixed_amount = U256::from_be_slice(&call.data[4 + 5 * 32..4 + 6 * 32]);
    let actual = runner
        .run(pre.clone(), call, "pancake_swap", false)?
        .result_and_state;
    let ExecutionResult::Success { gas_refunded, .. } = &actual.result else {
        return Err(runner.error(
            SimulationObservationMismatch,
            "pancake_swap",
            "swap reverted or halted",
        ));
    };
    let post = Arc::new(
        pre.apply(&actual.state)
            .map_err(|e| runner.error(SimulationExecutionUnavailable, "post_state", e))?,
    );
    let after = balances(runner, &post, bound, "pancake_after")?;
    let spent = before
        .sell
        .checked_sub(after.sell)
        .ok_or_else(|| mismatch("spent"))?;
    let bought = after
        .buy
        .checked_sub(before.buy)
        .ok_or_else(|| mismatch("bought"))?;
    let unused = limit
        .checked_sub(spent)
        .ok_or_else(|| mismatch("unused_input"))?;
    let result = amount(bound.quoted_result())?;
    let expected = if bound.exact_out() {
        (result, fixed_amount)
    } else {
        (fixed_amount, result)
    };
    let returned = actual.result.output().ok_or_else(|| mismatch("return"))?;
    if returned.as_ref() != result.to_be_bytes::<32>()
        || (spent, bought) != expected
        || before.pool_sell.checked_add(spent) != Some(after.pool_sell)
        || before.pool_buy.checked_sub(bought) != Some(after.pool_buy)
        || before.router_sell != after.router_sell
        || before.router_buy != after.router_buy
        || (before.allowance.checked_sub(spent) != Some(after.allowance)
            && !(before.allowance == U256::MAX && after.allowance == U256::MAX))
    {
        return Err(mismatch("pancake_settlement"));
    }
    check_events(runner, &post, bound, &actual.result, spent, bought)?;
    let gas_used = actual.result.gas_used();
    let fees = runner.native_fees(&pre, &post, gas_used)?;
    let nonce = runner.tx_caller(&post)?.1;
    if tx.nonce.checked_add(1) != Some(nonce)
        || amount(&fees.caller_before)?.checked_sub(amount(&fees.execution_fee)?)
            != Some(amount(&fees.caller_after)?)
        || amount(&fees.coinbase_before)?.checked_add(amount(&fees.priority_fee_paid)?)
            != Some(amount(&fees.coinbase_after)?)
    {
        return Err(mismatch("pancake_native"));
    }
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
            status: EvmStatus::Success,
            gas_used,
            gas_refunded: *gas_refunded,
            output: format!("0x{}", hex::encode(returned)),
            return_classification: "ABI_UINT256".into(),
            halt_reason: None,
            sender_nonce_before: tx.nonce,
            sender_nonce_after: nonce,
            post_state_digest: delta_hash(&actual.state)?,
        },
        matches_plan: true,
        balances: BalanceMeasurements {
            caller_sell_before: as_amount(before.sell)?,
            caller_sell_after: as_amount(after.sell)?,
            recipient_buy_before: as_amount(before.buy)?,
            recipient_buy_after: as_amount(after.buy)?,
        },
        actual_input_consumed: as_amount(spent)?,
        refund: Amount::zero(),
        unused_input_budget: bound.exact_out().then(|| as_amount(unused)).transpose()?,
        actual_buy_amount: as_amount(bought)?,
        native_fees: Some(fees),
        op_fees: None,
        observations: std::mem::take(&mut runner.observations),
        usage: runner.usage.clone(),
        source_fixture_hash: canonical_hash(fixture)?,
        simulator_version: PANCAKE_V3_SIMULATOR_VERSION.into(),
        receipt_hash: String::new(),
    };
    outcome.receipt_hash = canonical_hash(&(bound.binding_hash(), tx, runner.budget, &outcome))?;
    control_check(&runner.control, "receipt")?;
    Ok(outcome)
}
