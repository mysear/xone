use super::{
    balance, balance_call, check_execution_context, err, hash, json, quantity, quantity_u64, rpc,
    source_state, token_balance, verify_bor_header, verify_execution_header, Api, BalancePoint,
    Instant, Result, Value,
};
use crate::local_simulation::Failure;
use xone_domain::singleton::ZERO_ADDRESS;
use xone_domain::BlockRef;
use xone_execution_plan::{Context, Transaction};
use xone_execution_preparation::evm_native_cost::measured_native_cost;
use xone_simulation::evm_fixture::{
    EvmStatus, FixtureState, SimulationOutcome, TransactionContext,
    MIXED_V2_V3_SIMULATOR_VERSION, TRIDENT_SIMULATOR_VERSION, V3_SWAP_SIMULATOR_VERSION,
};

pub(crate) async fn compare(
    api: &Api,
    fixture: &FixtureState,
    context: &Context,
    replay: &Value,
    trident_source: Option<&Value>,
    deadline: Instant,
) -> std::result::Result<Value, Failure> {
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| Failure::new("SIMULATION_BUSY", "node_simulation"))?;
    tokio::time::timeout_at(deadline.into(), observe(api, fixture, context, replay, trident_source))
        .await
        .map_err(|_| Failure::new("SIMULATION_TIMEOUT", "node_simulation"))?
        .map_err(|error| Failure::new(&error.0, "node_simulation"))
}

pub(crate) async fn recheck(
    api: &Api,
    source: &BlockRef,
    execution_hash: &str,
    execution_fork: &str,
    deadline: Instant,
) -> std::result::Result<(), Failure> {
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| Failure::new("SIMULATION_BUSY", "node_simulation"))?;
    let canonical = async {
        let (source_header, ()) = tokio::try_join!(
            rpc(
                api,
                &source.chain_key,
                "eth_getBlockByNumber",
                json!([format!("0x{:x}", source.number_or_slot), false]),
            ),
            check_canonical(
                api,
                &source.chain_key,
                source.number_or_slot,
                &source.hash,
                execution_hash,
                execution_fork,
            ),
        )?;
        if source_header["hash"] != source.hash {
            return Err(err("EVM_NODE_SIMULATION_REORGED"));
        }
        verify_execution_header(&source_header, super::header_fork(&source_header))
    };
    tokio::time::timeout_at(deadline.into(), canonical)
        .await
        .map_err(|_| Failure::new("SIMULATION_TIMEOUT", "node_simulation"))?
        .map_err(|error| Failure::new(&error.0, "node_simulation"))
}

async fn check_canonical(
    api: &Api,
    chain: &str,
    source_height: u64,
    source_hash: &str,
    execution_hash: &str,
    fork: &str,
) -> Result<()> {
    let height = source_height
        .checked_add(1)
        .ok_or_else(|| err("EVM_NODE_SIMULATION_UNSUPPORTED"))?;
    let current = rpc(
        api,
        chain,
        "eth_getBlockByNumber",
        json!([format!("0x{height:x}"), false]),
    )
    .await?;
    if current["hash"] != execution_hash || current["parentHash"] != source_hash {
        return Err(err("EVM_NODE_SIMULATION_REORGED"));
    }
    if chain == "evm:137" {
        verify_bor_header(&current)
    } else {
        verify_execution_header(&current, fork)
    }
}

async fn observe(
    api: &Api,
    fixture: &FixtureState,
    context: &Context,
    replay: &Value,
    trident_source: Option<&Value>,
) -> Result<Value> {
    let bad = || err("EVM_NODE_SIMULATION_MISMATCH");
    let unsupported = || err("EVM_NODE_SIMULATION_UNSUPPORTED");
    let env = &fixture.execution_environment;
    let source = &fixture.state_anchor;
    let chain = &context.chain_key;
    let transaction: Transaction =
        serde_json::from_value(replay["transaction"].clone()).map_err(|_| unsupported())?;
    let tx: TransactionContext =
        serde_json::from_value(replay["transactionContext"].clone()).map_err(|_| unsupported())?;
    let local: SimulationOutcome =
        serde_json::from_value(replay["outcome"].clone()).map_err(|_| unsupported())?;
    let trident = local.simulator_version == TRIDENT_SIMULATOR_VERSION;
    if trident != trident_source.is_some()
        || (trident
            && (chain != "evm:137" || context.sell_token == ZERO_ADDRESS || context.buy_token == ZERO_ADDRESS))
        || (!trident && !matches!(
            (env.fork.as_str(), env.parent_beacon_block_root.as_ref()),
            ("shanghai", None) | ("cancun" | "prague" | "osaka", Some(_))
        ))
        || source.chain_key != *chain
        || transaction.chain_key != *chain
        || transaction.from != context.caller
        || tx.chain_id != env.chain_id
        || local.execution.logs_hash.is_none()
        || local.approval.is_some()
        || local.allowance_reset.is_some()
        || local.wrap.is_some()
        || local.op_fees.is_some()
    {
        return Err(unsupported());
    }
    let chain_id = format!("0x{:x}", env.chain_id);
    let height = format!("0x{:x}", env.block_number);
    let request = |method, params| rpc(api, chain, method, params);
    let (observed_chain, genesis, execution) = tokio::try_join!(
        request("eth_chainId", json!([])),
        request("eth_getBlockByNumber", json!(["0x0", false])),
        request("eth_getBlockByNumber", json!([height, false])),
    )?;
    if observed_chain != chain_id || genesis["hash"] != source.genesis_hash {
        return Err(bad());
    }
    if execution["hash"] != env.block_hash {
        return Err(err("EVM_NODE_SIMULATION_REORGED"));
    }
    if execution["parentBeaconBlockRoot"] != json!(env.parent_beacon_block_root) {
        return Err(bad());
    }
    let state_root = if let Some(proof) = trident_source {
        if proof["blockHash"] != source.block_hash || proof["headerHashVerified"] != true {
            return Err(bad());
        }
        source_state::check_trident_environment(&execution, fixture)?;
        verify_bor_header(&execution)?;
        proof["stateRoot"].clone()
    } else {
        check_execution_context(&execution, fixture).map_err(|_| bad())?;
        verify_execution_header(&execution, &env.fork).map_err(|_| bad())?;
        source_state::verify(api, chain, fixture, &execution).await?
    };

    let mut call = json!({
        "chainId":chain_id,"from":transaction.from,"to":transaction.to,
        "input":transaction.data,"value":format!("0x{:x}",transaction.value.0),
        "gas":format!("0x{:x}",tx.gas_limit),"nonce":format!("0x{:x}",tx.nonce),
    });
    if let Some(priority) = &tx.max_priority_fee_per_gas {
        call["maxFeePerGas"] = format!("0x{:x}", tx.gas_price.0).into();
        call["maxPriorityFeePerGas"] = format!("0x{:x}", priority.0).into();
    } else {
        call["gasPrice"] = format!("0x{:x}", tx.gas_price.0).into();
    }
    let mut block_overrides = json!({
        "number":height,"time":execution["timestamp"],"gasLimit":execution["gasLimit"],
        "feeRecipient":env.coinbase,"prevRandao":env.prevrandao,
        "baseFeePerGas":execution["baseFeePerGas"],
    });
    if let Some(root) = &env.parent_beacon_block_root {
        block_overrides["beaconRoot"] = root.clone().into();
    }
    let options = json!({
        "validation":true,"returnFullTransactions":true,"blockStateCalls":[{
            "blockOverrides":block_overrides,
            "calls":[call]
        }]
    });
    let anchor = json!({"blockHash":source.block_hash,"requireCanonical":true});
    let mut requests = vec![json!([options, anchor])];
    if context.sell_token != ZERO_ADDRESS && context.buy_token != ZERO_ADDRESS {
        for (token, owner) in [
            (&context.sell_token, &context.caller),
            (&context.buy_token, &context.recipient),
        ] {
            let mut params = requests[0].clone();
            let mut probe = balance_call(context, token, owner);
            probe["gasPrice"] = execution["baseFeePerGas"].clone();
            params[0]["blockStateCalls"][0]["calls"]
                .as_array_mut()
                .ok_or_else(bad)?
                .push(probe);
            requests.push(params);
        }
    }
    let simulated = request("eth_simulateV1", requests[0].clone()).await?;
    let outcome = check_swap(&simulated, fixture, &call, &local, 1, trident)?;
    let mut settlement = Value::Null;
    if let [_, sell_request, buy_request] = requests.as_slice() {
        let point = if trident {
            BalancePoint::Block(&source.block_hash, None)
        } else {
            BalancePoint::Transaction(&env.block_hash, 0)
        };
        let (sell_before, buy_before, sell, buy) = tokio::try_join!(
            balance(api, context, &context.sell_token, &context.caller, point),
            balance(api, context, &context.buy_token, &context.recipient, point),
            request("eth_simulateV1", sell_request.clone()),
            request("eth_simulateV1", buy_request.clone()),
        )?;
        check_swap(&sell, fixture, &call, &local, 2, trident)?;
        check_swap(&buy, fixture, &call, &local, 2, trident)?;
        let sell_after = post_balance(&sell, sell_request)?;
        let buy_after = post_balance(&buy, buy_request)?;
        if sell_before != local.balances.caller_sell_before
            || sell_after != local.balances.caller_sell_after
            || buy_before != local.balances.recipient_buy_before
            || buy_after != local.balances.recipient_buy_after
        {
            return Err(bad());
        }
        settlement = json!({"callerSellBefore":sell_before,"callerSellAfter":sell_after,
            "recipientBuyBefore":buy_before,"recipientBuyAfter":buy_after,
            "actualInputConsumed":local.actual_input_consumed,"actualBuyAmount":local.actual_buy_amount});
    }
    check_canonical(
        api,
        chain,
        source.block_number,
        &source.block_hash,
        &env.block_hash,
        &env.fork,
    )
    .await?;
    let mut evidence = json!({
        "authority":if trident { "HASH_PINNED_BOR_RPC_SIMULATION" } else { "CANONICAL_RPC_SIMULATED" },
        "sourceBlockHash":source.block_hash,
        "sourceStateRoot":state_root,"executionContextBlockHash":env.block_hash,"executionFork":env.fork,
        "bindingHash":replay["bindingHash"],"requestHash":hash(&requests)?,
        "gasUsed":local.execution.gas_used,"logsHash":local.execution.logs_hash,
        "returnData":outcome["returnData"],"localReceiptHash":local.receipt_hash,"settlement":settlement,
    });
    if !trident && (env.fork == "shanghai"
        || matches!(local.simulator_version.as_str(), V3_SWAP_SIMULATOR_VERSION | MIXED_V2_V3_SIMULATOR_VERSION)
        || env.atomic_v2_simulator_version() == Some(local.simulator_version.as_str()))
    {
        let native = local.native_fees.as_ref().ok_or_else(unsupported)?;
        let gas_price = quantity(&simulated[0]["transactions"][0]["gasPrice"])?;
        let model = measured_native_cost(
            quantity_u64(&outcome["gasUsed"])?,
            tx.gas_limit,
            &env.base_fee,
            &tx.gas_price,
            tx.max_priority_fee_per_gas.as_ref(),
        )
        .map_err(|_| bad())?;
        if gas_price != model.effective_gas_price
            || gas_price != native.effective_gas_price
            || model.execution_fee != native.execution_fee
            || model.base_fee_burned != native.base_fee_burned
            || model.priority_fee_paid != native.priority_fee_paid
        {
            return Err(bad());
        }
        evidence["executionFee"] = json!({
            "gasPriceWei":gas_price,"amountWei":model.execution_fee,
            "baseFeeBurnedWei":model.base_fee_burned,"priorityFeeWei":model.priority_fee_paid,
        });
    }
    evidence["evidenceHash"] = hash(&evidence)?.into();
    Ok(evidence)
}

fn check_swap<'a>(
    simulated: &'a Value,
    fixture: &FixtureState,
    call: &Value,
    local: &SimulationOutcome,
    count: usize,
    trident: bool,
) -> Result<&'a Value> {
    let bad = || err("EVM_NODE_SIMULATION_MISMATCH");
    let block = only(simulated).ok_or_else(bad)?;
    if trident {
        source_state::check_trident_environment(block, fixture).map_err(|_| bad())?;
    } else {
        check_execution_context(block, fixture).map_err(|_| bad())?;
    }
    if block["parentBeaconBlockRoot"] != json!(fixture.execution_environment.parent_beacon_block_root) {
        return Err(bad());
    }
    if matches!(fixture.execution_environment.fork.as_str(), "prague" | "osaka") {
        super::receipt_bytes::<32>(&block["requestsHash"]).map_err(|_| bad())?;
    } else if (trident && !block["requestsHash"].is_null())
        || (!trident && block.get("requestsHash").is_some())
    {
        return Err(bad());
    }
    let transactions = block["transactions"]
        .as_array()
        .filter(|items| items.len() == count)
        .ok_or_else(bad)?;
    for (key, expected) in call.as_object().ok_or_else(bad)? {
        if key == "chainId" && call.get("gasPrice").is_some() {
            continue;
        }
        if &transactions[0][key] != expected {
            return Err(bad());
        }
    }
    let calls = block["calls"]
        .as_array()
        .filter(|items| items.len() == count)
        .ok_or_else(bad)?;
    let gas = calls.iter().try_fold(0_u64, |total, outcome| {
        total
            .checked_add(quantity_u64(&outcome["gasUsed"])?)
            .ok_or_else(bad)
    })?;
    let outcome = &calls[0];
    let logs = outcome["logs"]
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|log| json!({"address":log["address"],"topics":log["topics"],"data":log["data"]}))
        .collect::<Vec<_>>();
    let logs_hash = hash(&logs)?;
    if outcome["status"] != "0x1"
        || local.execution.status != EvmStatus::Success
        || !local.matches_plan
        || quantity_u64(&outcome["gasUsed"])? != local.execution.gas_used
        || quantity_u64(&block["gasUsed"])? != gas
        || outcome["returnData"] != local.execution.output
        || local.execution.logs_hash.as_deref() != Some(&logs_hash)
    {
        return Err(bad());
    }
    Ok(outcome)
}

fn post_balance(result: &Value, params: &Value) -> Result<xone_domain::Amount> {
    let probe = &params[0]["blockStateCalls"][0]["calls"][1];
    let executed = &result[0]["transactions"][1];
    let outcome = &result[0]["calls"][1];
    if executed["input"] != probe["data"]
        || executed["from"] != probe["from"]
        || executed["to"] != probe["to"]
        || executed["gas"] != probe["gas"]
        || executed["gasPrice"] != probe["gasPrice"]
        || executed["value"] != "0x0"
        || outcome["status"] != "0x1"
        || outcome["logs"] != json!([])
    {
        return Err(err("EVM_NODE_SIMULATION_MISMATCH"));
    }
    token_balance(&outcome["returnData"])
}

fn only(value: &Value) -> Option<&Value> {
    value.as_array().filter(|values| values.len() == 1)?.first()
}
