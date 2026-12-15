//! Bounded, block-hash pinned RPC observations for declared EVM executors.
//! RPC agreement is provenance, not consensus or independent execution proof.
use crate::evm::{self, FeeContext, FundingObservation};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_keccak::{Hasher, Keccak};
use xone_domain::{err, hash, v2_swap, Amount, Pool, Result, SnapshotRef};
use xone_execution_plan::{
    curve_ng::BoundSwap, pancake_v3, v4_single::BoundV4Swap, BoundEvmExactOutExecution, BoundEvmExecution,
    Context, ExecutorIdentity, Transaction,
};

mod base_split_fees;
mod base_split_signed;
pub mod direct_v2;
mod lfj_single;
pub use lfj_single::{
    observe_lfj_single, observe_lfj_v3, validate_lfj_v3_binding, LfjFees, LfjObservation,
    LfjPreflight, Mode as LfjMode,
};
pub use base_split_fees::{estimate_base_v3_split, BaseSplitFeeEstimate, BaseSplitFees};
pub use base_split_signed::{
    base_split_deposit_parameters, estimate_signed_base_v3_split, BaseSplitSignedFees,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseSplitObservation {
    pub allowance: Amount,
    pub balance: Amount,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulation: Option<SwapSimulation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas_estimate: Option<SwapGasEstimate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<BaseSplitHead>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fees: Option<BaseSplitFeeEstimate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_fees: Option<BaseSplitSignedFees>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseSplitHead {
    pub number: u64,
    pub hash: String,
    pub is_snapshot: bool,
}

const BASE_SPLIT_GAS_LIMIT: u64 = 5_000_000;

/// Observe funding at the bound Base block. This does not simulate the swap
/// or authorize signing, and it never sends the prepared transaction.
pub async fn observe_base_v3_split(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    bound: &xone_execution_plan::base_v3_split::BoundSwap,
    deadline: Instant,
) -> Result<BaseSplitObservation> {
    base_split_rpc(url, genesis_hash, snapshot, bound, None, None, deadline).await
}

/// Compare the executor's fixed-block return values against the quoted
/// settlement. A later head does not change the block used for the call.
pub async fn simulate_base_v3_split(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    bound: &xone_execution_plan::base_v3_split::BoundSwap,
    quoted_input: &Amount,
    quoted_output: &Amount,
    deadline: Instant,
) -> Result<BaseSplitObservation> {
    base_split_rpc(
        url,
        genesis_hash,
        snapshot,
        bound,
        Some((quoted_input, quoted_output)),
        None,
        deadline,
    )
    .await
}

async fn base_split_rpc(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    bound: &xone_execution_plan::base_v3_split::BoundSwap,
    quote: Option<(&Amount, &Amount)>,
    fee_request: Option<(&BaseSplitFees, Option<&[u8]>)>,
    deadline: Instant,
) -> Result<BaseSplitObservation> {
    let fees = fee_request.map(|(fees, _)| fees);
    let signed_wire = fee_request.and_then(|(_, wire)| wire);
    if let Some((quoted_input, quoted_output)) = quote {
        if *quoted_input == Amount::zero()
            || *quoted_output == Amount::zero()
            || *quoted_input > bound.max_input
            || *quoted_output < bound.min_output
            || (!bound.exact_out && *quoted_input != bound.max_input)
            || (bound.exact_out && *quoted_output != bound.min_output)
        {
            return Err(err("BASE_V3_SPLIT_SIMULATION_AMOUNT_MISMATCH"));
        }
    }
    let tx = &bound.transaction;
    let auth = &bound.allowance;
    bound.verify_binding()?;
    if snapshot.block.chain_key != "evm:8453"
        || tx.chain_key != snapshot.block.chain_key
        || !genesis_hash.strip_prefix("0x").is_some_and(digest)
        || !snapshot.block.hash.strip_prefix("0x").is_some_and(digest)
        || tx.to != bound.executor.target
        || tx.from == xone_domain::singleton::ZERO_ADDRESS
        || tx.to == xone_domain::singleton::ZERO_ADDRESS
        || tx.to == tx.from
        || !digest(&bound.executor.code_sha256)
        || tx.value != Amount::zero()
        || auth.owner != tx.from
        || auth.spender != tx.to
        || auth.amount != bound.max_input
        || auth.amount == Amount::zero()
        || !matches!(
            auth.token.as_str(),
            "0x4200000000000000000000000000000000000006"
                | "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913"
        )
    {
        return Err(err("BASE_V3_SPLIT_BINDING_MISMATCH"));
    }
    let caller = word_address(&tx.from)?;
    let spender = word_address(&tx.to)?;
    let allowance_data = format!("0xdd62ed3e{caller}{spender}");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| err("EVM_RPC_CONFIG"))?;
    let mut rpc = Rpc {
        client,
        url: url.into(),
        max_calls: match (fees, quote) {
            (Some(_), _) if signed_wire.is_some() => 24,
            (Some(_), _) => 23,
            (_, Some(_)) => 15,
            _ => 10,
        },
        bytes_left: 1024 * 1024,
        anchor: json!({"blockHash": snapshot.block.hash, "requireCanonical": true}),
        caller: tx.from.clone(),
        observations: Vec::new(),
    };
    let now = Instant::now();
    if deadline <= now {
        return Err(err("EVM_RPC_TIMEOUT"));
    }
    let rpc_deadline = deadline.min(now + Duration::from_secs(5));
    tokio::time::timeout_at(rpc_deadline.into(), async {
        if uint64(&rpc.call("eth_chainId", json!([])).await?)? != 8453 {
            return Err(err("EVM_RPC_WRONG_CHAIN"));
        }
        let genesis = rpc.call("eth_getBlockByNumber", json!(["0x0", false])).await?;
        if genesis["hash"] != genesis_hash || uint64(&genesis["number"])? != 0 {
            return Err(err("EVM_RPC_WRONG_GENESIS"));
        }
        let header = rpc.header(snapshot).await?;
        let mut random = [0; 32];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| err("EVM_RPC_CONTROL_ENTROPY"))?;
        let control = json!({"blockHash": format!("0x{}", hex::encode(random)), "requireCanonical": true});
        for (method, params) in [
            ("eth_getCode", json!([tx.to, control])),
            (
                "eth_call",
                json!([{"from":tx.from,"to":auth.token,"data":allowance_data}, control]),
            ),
        ] {
            rpc.require_unknown_block(method, params).await?;
        }
        rpc.code(&tx.to, &bound.executor.code_sha256, false).await?;
        rpc.code(&tx.from, "", true).await?;
        let allowance = Amount::from_be_bytes(&data(
            &rpc.contract(&auth.token, &allowance_data).await?,
            Some(32),
        )?)?;
        let balance = Amount::from_be_bytes(&data(
            &rpc.contract(&auth.token, &format!("0x70a08231{caller}")).await?,
            Some(32),
        )?)?;
        let mut observation = BaseSplitObservation {
            allowance,
            balance,
            simulation: None,
            gas_estimate: None,
            latest: None,
            fees: None,
            signed_fees: None,
        };
        if let Some((quoted_input, quoted_output)) = quote {
            if observation.allowance >= bound.max_input && observation.balance >= bound.max_input {
                let envelope = match fees {
                    Some(fees) => Some(fees.prepare(&mut rpc, tx, &header, &control).await?),
                    None => None,
                };
                let call = match &envelope {
                    Some(tx) => tx.rpc_parameters(),
                    None => json!({
                        "from": tx.from, "to": tx.to, "data": tx.data, "value": "0x0",
                        "gas": format!("0x{BASE_SPLIT_GAS_LIMIT:x}"),
                    }),
                };
                rpc.require_unknown_block("eth_call", json!([call, control])).await?;
                let result = rpc.call("eth_call", json!([call, rpc.anchor])).await?;
                let output = data(&result, Some(64))?;
                let spent = Amount::from_be_bytes(&output[..32])?;
                let received = Amount::from_be_bytes(&output[32..])?;
                if &spent != quoted_input || &received != quoted_output {
                    return Err(err("BASE_V3_SPLIT_SIMULATION_AMOUNT_MISMATCH"));
                }
                observation.simulation = Some(SwapSimulation { spent, received });
                let remaining = rpc_deadline.saturating_duration_since(Instant::now());
                observation.gas_estimate = tokio::time::timeout(
                    (remaining / 2).min(Duration::from_secs(1)),
                    pinned_swap_gas_estimate(&mut rpc, &call, &header, &control),
                )
                .await
                .ok()
                .flatten();
                if let Some(tx) = envelope {
                    let gas = observation.gas_estimate.as_ref()
                        .ok_or_else(|| err("BASE_V3_SPLIT_GAS_UNAVAILABLE"))?;
                    let estimate = base_split_fees::estimate(&mut rpc, tx, gas, &control).await?;
                    if let Some(wire) = signed_wire {
                        observation.signed_fees = Some(base_split_signed::reconcile(
                            &mut rpc, snapshot, &header, &estimate, wire,
                        ).await?);
                    }
                    observation.fees = Some(estimate);
                }
            } else if fees.is_some() {
                return Err(err("BASE_V3_SPLIT_FUNDING_REQUIRED"));
            }
            observation.latest = Some(pinned_swap_head(&mut rpc, &header, snapshot).await?);
        }
        let after = rpc.header(snapshot).await?;
        if after["stateRoot"] != header["stateRoot"]
            || after["baseFeePerGas"] != header["baseFeePerGas"]
            || (quote.is_some() && after["gasLimit"] != header["gasLimit"])
            || (signed_wire.is_some() && after["transactions"][0] != header["transactions"][0])
        {
            return Err(err("EVM_RPC_BLOCK_CHANGED"));
        }
        Ok(observation)
    })
    .await
    .map_err(|_| err("EVM_RPC_TIMEOUT"))?
}

async fn pinned_swap_head(
    rpc: &mut Rpc,
    header: &Value,
    snapshot: &SnapshotRef,
) -> Result<BaseSplitHead> {
    Ok(pinned_swap_header(rpc, header, snapshot).await?.0)
}

async fn pinned_swap_header(
    rpc: &mut Rpc,
    header: &Value,
    snapshot: &SnapshotRef,
) -> Result<(BaseSplitHead, Value)> {
    let latest = rpc.call("eth_getBlockByNumber", json!(["latest", false])).await?;
    let number = uint64(&latest["number"])?;
    let hash = latest["hash"]
        .as_str()
        .filter(|h| h.strip_prefix("0x").is_some_and(digest))
        .ok_or_else(|| err("EVM_RPC_BLOCK_CHANGED"))?;
    let is_snapshot = number == snapshot.block.number_or_slot;
    if number < snapshot.block.number_or_slot
        || is_snapshot != (hash == snapshot.block.hash)
        || (is_snapshot && ["stateRoot", "parentHash", "timestamp", "timestampMilliseconds", "baseFeePerGas", "gasLimit"]
            .iter()
            .any(|key| latest[*key] != header[*key]))
        || (number.checked_sub(1) == Some(snapshot.block.number_or_slot)
            && latest["parentHash"] != snapshot.block.hash)
    {
        return Err(err("EVM_RPC_BLOCK_CHANGED"));
    }
    Ok((BaseSplitHead { number, hash: hash.to_owned(), is_snapshot }, latest))
}

// Only the execution base-fee component. No priority fee or rollup fees.
async fn pinned_swap_gas_estimate(
    rpc: &mut Rpc,
    call: &Value,
    header: &Value,
    control: &Value,
) -> Option<SwapGasEstimate> {
    let limit = uint64(&header["gasLimit"]).ok()?.min(uint64(&call["gas"]).ok()?);
    let minimum = evm::intrinsic_gas_lower_bound(call["data"].as_str()?).ok()?;
    let base_fee_per_gas = quantity(&header["baseFeePerGas"]).ok()?;
    let estimate = rpc.call("eth_estimateGas", json!([call, rpc.anchor])).await.ok()?;
    let gas_units = uint64(&estimate).ok()?;
    if !(minimum..=limit).contains(&gas_units) {
        return None;
    }
    rpc.require_unknown_block("eth_estimateGas", json!([call, control])).await.ok()?;
    let estimated_base_fee = Amount::checked(&base_fee_per_gas.0 * gas_units).ok()?;
    Some(SwapGasEstimate {
        block_hash: rpc.anchor["blockHash"].as_str()?.to_owned(),
        gas_units,
        base_fee_per_gas,
        estimated_base_fee,
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TridentObservation {
    pub allowance: Amount,
    pub balance: Amount,
    pub simulation: Option<TridentSimulation>,
    pub gas_estimate: Option<TridentGasEstimate>,
}

#[derive(Debug, Serialize)]
pub struct SwapSimulation {
    pub spent: Amount,
    pub received: Amount,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapGasEstimate {
    pub block_hash: String,
    pub gas_units: u64,
    pub base_fee_per_gas: Amount,
    pub estimated_base_fee: Amount,
}

pub use SwapGasEstimate as TridentGasEstimate;
pub use SwapSimulation as TridentSimulation;

pub async fn verify_trident_executor(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    bound: &xone_execution_plan::trident::BoundTridentSwap,
    deadline: Instant,
) -> Result<TridentObservation> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| err("EVM_RPC_CONFIG"))?;
    let mut rpc = Rpc {
        client,
        url: url.into(),
        max_calls: 15 + bound.code_dependencies.len() + 4 * bound.token_implementations.len(),
        bytes_left: 1024 * 1024,
        anchor: json!({"blockHash":snapshot.block.hash,"requireCanonical":true}),
        caller: bound.transaction.from.clone(),
        observations: Vec::new(),
    };
    let rpc_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
    tokio::time::timeout_at(
        rpc_deadline.into(),
        async {
            let chain = uint64(&rpc.call("eth_chainId", json!([])).await?)?;
            let genesis = rpc
                .call("eth_getBlockByNumber", json!(["0x0", false]))
                .await?;
            if format!("evm:{chain}") != bound.transaction.chain_key
                || genesis["hash"] != genesis_hash
            {
                return Err(err("EVM_RPC_WRONG_CHAIN"));
            }
            let header = rpc.header(snapshot).await?;
            let executor = &bound.executor;
            let caller = word_address(&bound.transaction.from)?;
            let spender = word_address(&executor.contract.address)?;
            let allowance_data = format!("0xdd62ed3e{caller}{spender}");
            let mut random = [0; 32];
            SystemRandom::new()
                .fill(&mut random)
                .map_err(|_| err("EVM_RPC_CONTROL_ENTROPY"))?;
            let control = json!({"blockHash":format!("0x{}",hex::encode(random)),"requireCanonical":true});
            for (method, params) in [
                ("eth_getCode", json!([executor.contract.address, control])),
                (
                    "eth_call",
                    json!([{"from":bound.transaction.from,"to":bound.sell_token,"data":allowance_data}, control]),
                ),
            ] {
                if rpc.exchange(method, params).await?.is_ok() {
                    return Err(err("EVM_RPC_HASH_SELECTOR_IGNORED"));
                }
            }
            let raw = rpc
                .call(
                    "eth_getCode",
                    json!([executor.contract.address, rpc.anchor]),
                )
                .await?;
            let runtime = data(&raw, None)?;
            xone_execution_plan::trident::verify_executor_runtime(bound, &runtime)?;
            for dependency in [&executor.master_deployer, &executor.bento_box, &executor.factory] {
                rpc.code(&dependency.address, &dependency.code_sha256, false).await?;
            }
            for (address, digest) in &bound.code_dependencies {
                rpc.code(address, digest, false).await?;
            }
            for (token, implementation) in &bound.token_implementations {
                use xone_domain::trident::{POLYGON_USDC_E, POLYGON_USDC_E_IMPLEMENTATION_SLOT};
                if bound.transaction.chain_key != "evm:137" || token != POLYGON_USDC_E {
                    return Err(err("TRIDENT_TOKEN_PROXY_UNSUPPORTED"));
                }
                if rpc.exchange(
                    "eth_getStorageAt",
                    json!([token, POLYGON_USDC_E_IMPLEMENTATION_SLOT, control]),
                ).await?.is_ok() {
                    return Err(err("EVM_RPC_HASH_SELECTOR_IGNORED"));
                }
                let storage = rpc.call(
                    "eth_getStorageAt",
                    json!([token, POLYGON_USDC_E_IMPLEMENTATION_SLOT, rpc.anchor]),
                ).await?;
                address_result(&storage, &implementation.address)?;
                let getter = rpc.contract(token, "0x5c60da1b").await?;
                address_result(&getter, &implementation.address)?;
                rpc.code(&implementation.address, &implementation.code_sha256, false).await?;
            }
            let allowance = Amount::from_be_bytes(&data(
                &rpc.contract(&bound.sell_token, &allowance_data).await?,
                Some(32),
            )?)?;
            let balance = Amount::from_be_bytes(&data(
                &rpc.contract(&bound.sell_token, &format!("0x70a08231{caller}")).await?,
                Some(32),
            )?)?;
            let simulation = if allowance >= bound.quoted_input && balance >= bound.quoted_input {
                let output = rpc
                    .contract(&bound.transaction.to, &bound.transaction.data)
                    .await?;
                let output = data(&output, Some(if bound.exact_out { 64 } else { 32 }))?;
                let (spent, received) = if bound.exact_out {
                    (Amount::from_be_bytes(&output[..32])?, Amount::from_be_bytes(&output[32..])?)
                } else {
                    (bound.input.clone(), Amount::from_be_bytes(&output)?)
                };
                if spent != bound.quoted_input || received != bound.quoted_output {
                    return Err(err("TRIDENT_SIMULATION_AMOUNT_MISMATCH"));
                }
                Some(TridentSimulation { spent, received })
            } else {
                None
            };
            let gas_estimate = if simulation.is_some() {
                let remaining = rpc_deadline.saturating_duration_since(Instant::now());
                let budget = (remaining / 2).min(Duration::from_secs(1));
                tokio::time::timeout(
                    budget,
                    trident_gas_estimate(&mut rpc, &bound.transaction, &header, snapshot, &control),
                )
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            rpc.header(snapshot).await?;
            Ok(TridentObservation { allowance, balance, simulation, gas_estimate })
        },
    )
    .await
    .map_err(|_| err("EVM_RPC_TIMEOUT"))?
}

async fn trident_gas_estimate(
    rpc: &mut Rpc,
    transaction: &Transaction,
    header: &Value,
    snapshot: &SnapshotRef,
    control: &Value,
) -> Option<TridentGasEstimate> {
    let block_gas_limit = uint64(&header["gasLimit"]).ok()?;
    let base_fee_per_gas = quantity(&header["baseFeePerGas"]).ok()?;
    let tx = json!({
        "from": transaction.from,
        "to": transaction.to,
        "data": transaction.data,
        "value": "0x0",
    });
    // Only use nodes that reject the same estimate for a nonexistent block.
    let estimate = rpc
        .call("eth_estimateGas", json!([tx, rpc.anchor]))
        .await
        .ok()?;
    let gas_units = uint64(&estimate).ok()?;
    if !(21_000..=block_gas_limit).contains(&gas_units)
        || rpc
            .exchange("eth_estimateGas", json!([tx, control]))
            .await
            .ok()?
            .is_ok()
    {
        return None;
    }
    let estimated_base_fee = Amount::checked(&base_fee_per_gas.0 * gas_units).ok()?;
    Some(TridentGasEstimate {
        block_hash: snapshot.block.hash.clone(),
        gas_units,
        base_fee_per_gas,
        estimated_base_fee,
    })
}

pub async fn verify_curve_ng_executor(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    context: &Context,
    bound: &BoundSwap,
    pool: &Pool,
    deadline: Instant,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| err("EVM_RPC_CONFIG"))?;
    let mut rpc = Rpc {
        client,
        url: url.into(),
        max_calls: 11,
        bytes_left: 512 * 1024,
        anchor: json!({"blockHash":snapshot.block.hash,"requireCanonical":true}),
        caller: context.caller.clone(),
        observations: Vec::new(),
    };
    let assets = &pool
        .multi_asset
        .as_ref()
        .ok_or_else(|| err("CURVE_NG_EXECUTION_POOL"))?
        .assets;
    tokio::time::timeout_at(
        deadline.min(Instant::now() + Duration::from_secs(5)).into(),
        async {
            let chain = uint64(&rpc.call("eth_chainId", json!([])).await?)?;
            let genesis = rpc
                .call("eth_getBlockByNumber", json!(["0x0", false]))
                .await?;
            if format!("evm:{chain}") != context.chain_key || genesis["hash"] != genesis_hash {
                return Err(err("EVM_RPC_WRONG_CHAIN"));
            }
            rpc.header(snapshot).await?;
            rpc.code(&bound.pool, &bound.pool_code_sha256, false)
                .await?;
            let raw = rpc
                .call("eth_getCode", json!([bound.transaction.to, rpc.anchor]))
                .await?;
            // solc 0.8.19, default settings, source unit CurveNGSingleSwap.sol.
            let mut runtime = data(&raw, Some(4079))?;
            let immutable =
                hex::decode(word_address(&bound.pool)?).map_err(|_| err("EVM_RPC_DATA"))?;
            normalize_executor(
                &mut runtime,
                &immutable,
                &[375, 548, 706, 1441, 1883, 2070, 2675, 2911],
            )?;
            if format!("{:x}", Sha256::digest(&runtime))
                != "4962f06bad7d9a2000bf6c04de37c958448a1e04079adfb72b64751aa6b89567"
            {
                return Err(err("CURVE_NG_EXECUTOR_RUNTIME"));
            }
            address_result(
                &rpc.contract(&bound.transaction.to, "0x16f0115b").await?,
                &bound.pool,
            )?;
            for (index, token) in [
                (bound.sell_index, &context.sell_token),
                (bound.buy_index, &context.buy_token),
            ] {
                let asset = assets
                    .get(index)
                    .filter(|a| &a.token == token)
                    .ok_or_else(|| err("CURVE_NG_EXECUTION_BINDING"))?;
                address_result(
                    &rpc.contract(&bound.pool, &format!("0xc6610657{index:064x}"))
                        .await?,
                    token,
                )?;
                rpc.code(token, &asset.code_sha256, false).await?;
            }
            rpc.header(snapshot).await?;
            Ok(())
        },
    )
    .await
    .map_err(|_| err("EVM_RPC_TIMEOUT"))?
}

pub async fn verify_singleton_executor(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    context: &Context,
    bound: &BoundV4Swap,
    token_digests: &BTreeMap<String, String>,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| err("EVM_RPC_CONFIG"))?;
    let mut rpc = Rpc {
        client,
        url: url.into(),
        max_calls: 12,
        bytes_left: 512 * 1024,
        anchor: json!({"blockHash":snapshot.block.hash,"requireCanonical":true}),
        caller: context.caller.clone(),
        observations: Vec::new(),
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let chain = uint64(&rpc.call("eth_chainId", json!([])).await?)?;
        let genesis = rpc
            .call("eth_getBlockByNumber", json!(["0x0", false]))
            .await?;
        if format!("evm:{chain}") != context.chain_key || genesis["hash"] != genesis_hash {
            return Err(err("EVM_RPC_WRONG_CHAIN"));
        }
        rpc.header(snapshot).await?;
        rpc.code(&bound.manager, &bound.manager_code_sha256, false)
            .await?;
        let raw = rpc
            .call("eth_getCode", json!([bound.transaction.to, rpc.anchor]))
            .await?;
        let mut runtime = data(
            &raw,
            Some(if bound.infinity.is_some() { 4306 } else { 4068 }),
        )?;
        if format!("{:x}", Sha256::digest(&runtime)) != bound.executor_code_sha256 {
            return Err(err("EVM_RPC_CODE_CHANGED"));
        }
        let manager =
            hex::decode(word_address(&bound.manager)?).map_err(|_| err("EVM_RPC_DATA"))?;
        if let Some(binding) = &bound.infinity {
            if !matches!(
                binding.vault_code_sha256.as_str(),
                "41e153c88b63adef8484268a24d4d5b1ed96587fc5d380022ec5feee842d088e"
                    | "3accc3af412dcad7df29e86a12bb9e0426356695f5eddb189c0c55b272abb6a0"
            ) {
                return Err(err("INFINITY_VAULT_RUNTIME"));
            }
            let vault =
                hex::decode(word_address(&binding.vault)?).map_err(|_| err("EVM_RPC_DATA"))?;
            let mut is_bin = [0; 32];
            is_bin[31] = u8::from(binding.is_bin);
            normalize_executor(&mut runtime, &manager, &[839, 2197, 2507, 3774])?;
            normalize_executor(&mut runtime, &vault, &[106, 239, 3010, 3634])?;
            normalize_executor(&mut runtime, &is_bin, &[719, 3842])?;
            if format!("{:x}", Sha256::digest(&runtime))
                != "ebdd8ec95279f9439b2d06936b6fd3a0395b51fb1d44711eafe0271c331616c3"
            {
                return Err(err("INFINITY_EXECUTOR_RUNTIME"));
            }
            rpc.code(&binding.vault, &binding.vault_code_sha256, false)
                .await?;
            address_result(
                &rpc.contract(&bound.manager, "0xfbfa77cf").await?,
                &binding.vault,
            )?;
            let registered = rpc
                .contract(
                    &binding.vault,
                    &format!("0x8403be91{}", hex::encode(&manager)),
                )
                .await?;
            let mut yes = [0; 32];
            yes[31] = 1;
            if data(&registered, Some(32))? != yes {
                return Err(err("INFINITY_VAULT_UNREGISTERED"));
            }
        } else {
            normalize_executor(
                &mut runtime,
                &manager,
                &[
                    144, 813, 978, 1071, 1148, 1261, 1367, 1712, 1852, 2468, 2997, 3594,
                ],
            )?;
            if format!("{:x}", Sha256::digest(&runtime))
                != "c30d9d986bef0e4203793330c48d953755650e9dd606e5101db9cd945b29f3e4"
            {
                return Err(err("V4_EXECUTOR_RUNTIME"));
            }
        }
        for token in [&context.sell_token, &context.buy_token] {
            if token != xone_domain::singleton::ZERO_ADDRESS {
                let digest = token_digests
                    .get(token)
                    .ok_or_else(|| err("EVM_RPC_TOKEN_CODE_REQUIRED"))?;
                rpc.code(token, digest, false).await?;
            }
        }
        rpc.header(snapshot).await?;
        Ok(())
    })
    .await
    .map_err(|_| err("EVM_RPC_TIMEOUT"))?
}

// The pinned Cancun build records the byte offsets of each immutable word.
fn normalize_executor(runtime: &mut [u8], word: &[u8], offsets: &[usize]) -> Result<()> {
    for offset in offsets {
        let range = &mut runtime[*offset..*offset + 32];
        if range != word {
            return Err(err("EVM_RPC_CONTRACT_IDENTITY"));
        }
        range.fill(0);
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct RpcConfig {
    pub url: String,
    pub chain_key: String,
    pub genesis_hash: String,
    pub executor: ExecutorIdentity,
    pub token_code_sha256: BTreeMap<String, String>,
    pub timeout_ms: u64,
    pub max_calls: usize,
    pub max_response_bytes: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(with = "evm::decimal_u64")]
    pub gas_limit: u64,
    pub max_fee_per_gas: Amount,
    pub max_priority_fee_per_gas: Amount,
    pub max_network_fee: Amount,
}
#[derive(Clone, Debug, Serialize)]
pub struct RpcObservation {
    pub method: String,
    pub params: Value,
    pub result: Value,
}
#[derive(Clone, Debug, Serialize)]
pub struct CapturedPreparation {
    pub result: Value,
    pub observations: Vec<RpcObservation>,
    pub funding: FundingObservation,
    pub fees: FeeContext,
}
pub enum Bound<'a> {
    ExactIn(&'a BoundEvmExecution),
    ExactOut(&'a BoundEvmExactOutExecution),
    PancakeV3(&'a pancake_v3::BoundSwap<'a>),
}
impl Bound<'_> {
    fn parts(
        &self,
    ) -> (
        &Context,
        &SnapshotRef,
        &ExecutorIdentity,
        &Transaction,
        &[String],
    ) {
        match self {
            Self::ExactIn(b) => (
                &b.plan.context,
                &b.plan.snapshot,
                &b.executor,
                &b.transaction,
                &b.touched_pool_ids,
            ),
            Self::ExactOut(b) => (
                &b.plan.context,
                &b.plan.snapshot,
                &b.executor,
                &b.transaction,
                &b.touched_pool_ids,
            ),
            Self::PancakeV3(b) => (
                b.context(),
                b.snapshot(),
                b.executor(),
                b.transaction(),
                std::slice::from_ref(&b.pool().pool_id),
            ),
        }
    }
}
fn clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}
fn data(value: &Value, expected: Option<usize>) -> Result<Vec<u8>> {
    let text = value.as_str().ok_or_else(|| err("EVM_RPC_DATA"))?;
    if !text.starts_with("0x")
        || text.len() % 2 != 0
        || expected.is_some_and(|n| text.len() != 2 + 2 * n)
    {
        return Err(err("EVM_RPC_DATA"));
    }
    hex::decode(&text[2..]).map_err(|_| err("EVM_RPC_DATA"))
}
fn quantity(value: &Value) -> Result<Amount> {
    let text = value.as_str().ok_or_else(|| err("EVM_RPC_QUANTITY"))?;
    let digits = text
        .strip_prefix("0x")
        .ok_or_else(|| err("EVM_RPC_QUANTITY"))?;
    if digits.is_empty()
        || digits.len() > 64
        || (digits.len() > 1 && digits.starts_with('0'))
        || !digits
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(err("EVM_RPC_QUANTITY"));
    }
    let padded = format!("{:0>64}", digits);
    Amount::from_be_bytes(&hex::decode(padded).map_err(|_| err("EVM_RPC_QUANTITY"))?)
}
fn uint64(value: &Value) -> Result<u64> {
    let amount = quantity(value)?;
    let bytes = amount.to_be_bytes()?;
    if bytes[..24] != [0; 24] {
        return Err(err("EVM_RPC_QUANTITY_WIDTH"));
    }
    Ok(u64::from_be_bytes(
        bytes[24..]
            .try_into()
            .map_err(|_| err("EVM_RPC_QUANTITY_WIDTH"))?,
    ))
}
fn word_address(address: &str) -> Result<String> {
    xone_domain::protocols::validate_address(address)?;
    Ok(format!("{}{}", "0".repeat(24), &address[2..]))
}
fn address_result(value: &Value, expected: &str) -> Result<()> {
    let bytes = data(value, Some(32))?;
    if bytes[..12] != [0; 12] || format!("0x{}", hex::encode(&bytes[12..])) != expected {
        return Err(err("EVM_RPC_CONTRACT_IDENTITY"));
    }
    Ok(())
}

fn selector(signature: &str) -> String {
    let mut hasher = Keccak::v256();
    hasher.update(signature.as_bytes());
    let mut output = [0u8; 32];
    hasher.finalize(&mut output);
    format!("0x{}", hex::encode(&output[..4]))
}

fn signed_word(value: i64) -> [u8; 32] {
    let mut word = [if value < 0 { 255 } else { 0 }; 32];
    word[24..].copy_from_slice(&value.to_be_bytes());
    word
}

fn uint_word(value: u64) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[24..].copy_from_slice(&value.to_be_bytes());
    word
}
fn digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && text.bytes().any(|b| b != b'0')
}
enum RpcFailure {
    UnknownBlock,
    Other,
}

struct Rpc {
    client: reqwest::Client,
    url: String,
    max_calls: usize,
    bytes_left: usize,
    anchor: Value,
    caller: String,
    observations: Vec<RpcObservation>,
}
impl Rpc {
    async fn require_unknown_block(&mut self, method: &str, params: Value) -> Result<()> {
        match self.exchange(method, params).await? {
            Err(RpcFailure::UnknownBlock) => Ok(()),
            Err(RpcFailure::Other) => Err(err("EVM_RPC_METHOD_FAILED")),
            Ok(_) => Err(err("EVM_RPC_HASH_SELECTOR_IGNORED")),
        }
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<std::result::Result<Value, RpcFailure>> {
        if self.observations.len() >= self.max_calls {
            return Err(err("EVM_RPC_CALL_BUDGET"));
        }
        let attempt = crate::rpc_meter::start(method, &params);
        let result = self.send_rpc(method, params).await;
        if let Some(attempt) = attempt {
            attempt.finish(result.as_ref().ok().and_then(|reply| reply.as_ref().ok()));
        }
        result
    }

    async fn send_rpc(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<std::result::Result<Value, RpcFailure>> {
        let id = self.observations.len() + 1;
        let mut response = self
            .client
            .post(&self.url)
            .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .send()
            .await
            .map_err(|_| err("EVM_RPC_UNAVAILABLE"))?;
        if !response.status().is_success() {
            return Err(err("EVM_RPC_HTTP"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| err("EVM_RPC_UNAVAILABLE"))?
        {
            if chunk.len() > self.bytes_left {
                return Err(err("EVM_RPC_RESPONSE_BUDGET"));
            }
            self.bytes_left -= chunk.len();
            bytes.extend_from_slice(&chunk);
        }
        let body = crate::evm_rpc_json::parse(&bytes)?;
        if body["jsonrpc"] != "2.0"
            || body["id"] != id
            || (body.get("result").is_some() == body.get("error").is_some())
        {
            return Err(err("EVM_RPC_ENVELOPE"));
        }
        if let Some(error) = body.get("error") {
            let code = error["code"].as_i64().ok_or_else(|| err("EVM_RPC_ENVELOPE"))?;
            let message = error["message"].as_str().ok_or_else(|| err("EVM_RPC_ENVELOPE"))?;
            let failure = if matches!(code, -32000 | -32001)
                && ["unknown block", "header not found", "block not found"]
                    .iter()
                    .any(|expected| message.trim().eq_ignore_ascii_case(expected))
            {
                RpcFailure::UnknownBlock
            } else {
                RpcFailure::Other
            };
            // Retain a value-free error marker; provider messages can contain credentials.
            self.observations.push(RpcObservation {
                method: method.into(),
                params,
                result: json!({"rpcError":true}),
            });
            return Ok(Err(failure));
        }
        let result = body["result"].clone();
        self.observations.push(RpcObservation {
            method: method.into(),
            params,
            result: result.clone(),
        });
        Ok(Ok(result))
    }
    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.exchange(method, params)
            .await?
            .map_err(|_| err("EVM_RPC_METHOD_FAILED"))
    }
    async fn contract(&mut self, target: &str, calldata: &str) -> Result<Value> {
        self.call(
            "eth_call",
            json!([{"from":self.caller,"to":target,"data":calldata},self.anchor]),
        )
        .await
    }
    async fn code(&mut self, target: &str, expected: &str, empty: bool) -> Result<()> {
        let value = self
            .call("eth_getCode", json!([target, self.anchor]))
            .await?;
        let raw = data(&value, None)?;
        if empty {
            if !raw.is_empty() {
                return Err(err("EVM_RPC_CONTRACT_CALLER_UNSUPPORTED"));
            }
        } else if raw.is_empty()
            || raw.len() > 24576
            || format!("{:x}", Sha256::digest(raw)) != expected
        {
            return Err(err("EVM_RPC_CODE_CHANGED"));
        }
        Ok(())
    }
    async fn header(&mut self, snapshot: &SnapshotRef) -> Result<Value> {
        let header = self
            .call(
                "eth_getBlockByNumber",
                json!([format!("0x{:x}", snapshot.block.number_or_slot), false]),
            )
            .await?;
        if uint64(&header["number"])? != snapshot.block.number_or_slot
            || header["hash"] != snapshot.block.hash
            || header["parentHash"] != snapshot.block.parent_hash
            || uint64(&header["timestamp"])?.checked_mul(1000) != Some(snapshot.block.timestamp_ms)
            || data(&header["stateRoot"], Some(32))?
                .iter()
                .all(|b| *b == 0)
        {
            return Err(err("EVM_RPC_BLOCK_CHANGED"));
        }
        quantity(&header["baseFeePerGas"])?;
        Ok(header)
    }
    async fn pool(&mut self, pool: &Pool) -> Result<()> {
        if pool.protocol != v2_swap::PROFILE {
            return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
        }
        let identity = pool
            .v2
            .as_ref()
            .ok_or_else(|| err("V2_IDENTITY_REQUIRED"))?;
        let state = identity
            .swap
            .as_ref()
            .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
        self.code(&pool.pool_id, &identity.code_sha256, false)
            .await?;
        for (selector, expected) in [
            ("0xc45a0155", &identity.factory),
            ("0x0dfe1681", &pool.token0),
            ("0xd21220a7", &pool.token1),
        ] {
            address_result(&self.contract(&pool.pool_id, selector).await?, expected)?;
        }
        for (from, to) in [(&pool.token0, &pool.token1), (&pool.token1, &pool.token0)] {
            let calldata = format!("0xe6a43905{}{}", word_address(from)?, word_address(to)?);
            address_result(
                &self.contract(&identity.factory, &calldata).await?,
                &pool.pool_id,
            )?;
        }
        self.verify_pair_balances(pool, state).await
    }

    async fn verify_pair_balances(&mut self, pool: &Pool, state: &v2_swap::V2SwapState) -> Result<()> {
        let reserves = data(&self.contract(&pool.pool_id, "0x0902f1ac").await?, Some(96))?;
        for (index, expected) in [
            (0, pool.reserve0.clone()),
            (1, pool.reserve1.clone()),
            (2, Amount::checked(state.block_timestamp_last.into())?),
        ] {
            if Amount::from_be_bytes(&reserves[index * 32..(index + 1) * 32])? != expected {
                return Err(err("QUOTE_STATE_CHANGED"));
            }
        }
        for (target, calldata, expected) in [
            (
                &pool.token0,
                format!("0x70a08231{}", word_address(&pool.pool_id)?),
                state.raw_balance0.clone(),
            ),
            (
                &pool.token1,
                format!("0x70a08231{}", word_address(&pool.pool_id)?),
                state.raw_balance1.clone(),
            ),
            (
                &pool.pool_id,
                "0x5909c0d5".into(),
                state.price0_cumulative_last.clone(),
            ),
            (
                &pool.pool_id,
                "0x5a3d5493".into(),
                state.price1_cumulative_last.clone(),
            ),
        ] {
            if Amount::from_be_bytes(&data(&self.contract(target, &calldata).await?, Some(32))?)?
                != expected
            {
                return Err(err("QUOTE_STATE_CHANGED"));
            }
        }
        let unlocked = self
            .call(
                "eth_getStorageAt",
                json!([pool.pool_id, "0xc", self.anchor]),
            )
            .await?;
        if Amount::from_be_bytes(&data(&unlocked, Some(32))?)? != Amount::checked(1u8.into())? {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    }

    async fn pancake_v3_pool(&mut self, pool: &Pool) -> Result<()> {
        let state = pool.v3.as_ref().ok_or_else(|| err("V3_STATE_REQUIRED"))?;
        let oracle = state.oracle.as_ref().ok_or_else(|| err("V3_ORACLE_LATEST_REQUIRED"))?;
        let fees = state.swap_fees.as_ref().ok_or_else(|| err("V3_SWAP_FEE_STATE"))?;
        self.code(&pool.pool_id, &state.code_sha256, false).await?;
        for (signature, expected) in [
            ("factory()", state.factory.as_str()),
            ("token0()", pool.token0.as_str()),
            ("token1()", pool.token1.as_str()),
            ("lmPool()", xone_domain::singleton::ZERO_ADDRESS),
        ] {
            address_result(&self.contract(&pool.pool_id, &selector(signature)).await?, expected)?;
        }
        let slot = self.call("eth_getStorageAt", json!([pool.pool_id, "0x10008", self.anchor])).await?;
        if data(&slot, Some(32))? != [0u8; 32] {
            return Err(err("PANCAKE_LM_POOL_UNSUPPORTED"));
        }
        for (from, to) in [(&pool.token0, &pool.token1), (&pool.token1, &pool.token0)] {
            let calldata = format!(
                "{}{}{}{}", selector("getPool(address,address,uint24)"),
                word_address(from)?, word_address(to)?, hex::encode(uint_word(pool.fee_numerator))
            );
            address_result(&self.contract(&state.factory, &calldata).await?, &pool.pool_id)?;
        }
        let slot0 = [
            state.sqrt_price_x96.to_be_bytes()?, signed_word(i64::from(state.tick)),
            uint_word(u64::from(oracle.observation_index)),
            uint_word(u64::from(oracle.observation_cardinality)),
            uint_word(u64::from(oracle.observation_cardinality_next)),
            uint_word(u64::from(state.fee_protocol)), uint_word(1),
        ].concat();
        let protocol_fees = [fees.protocol_fees0.to_be_bytes()?, fees.protocol_fees1.to_be_bytes()?].concat();
        let latest = &oracle.latest_observation;
        let observation = [
            uint_word(u64::from(latest.block_timestamp)),
            signed_word(xone_domain::v3_oracle::tick_cumulative(&latest.tick_cumulative)?),
            latest.seconds_per_liquidity_cumulative_x128.to_be_bytes()?, uint_word(1),
        ].concat();
        for (calldata, expected) in [
            (selector("slot0()"), slot0),
            (selector("liquidity()"), state.liquidity.to_be_bytes()?.to_vec()),
            (selector("fee()"), uint_word(pool.fee_numerator).to_vec()),
            (selector("protocolFees()"), protocol_fees),
            (selector("feeGrowthGlobal0X128()"), fees.fee_growth_global0_x128.to_be_bytes()?.to_vec()),
            (selector("feeGrowthGlobal1X128()"), fees.fee_growth_global1_x128.to_be_bytes()?.to_vec()),
            (
                format!("{}{}", selector("observations(uint256)"), hex::encode(uint_word(u64::from(oracle.observation_index)))),
                observation,
            ),
        ] {
            if data(&self.contract(&pool.pool_id, &calldata).await?, Some(expected.len()))? != expected {
                return Err(err("QUOTE_STATE_CHANGED"));
            }
        }
        Ok(())
    }
}

pub async fn prepare(
    config: &RpcConfig,
    bound: Bound<'_>,
    pools: &[Pool],
    request: Request,
) -> Result<CapturedPreparation> {
    let (context, snapshot, executor, _, _) = bound.parts();
    if context.chain_key != config.chain_key
        || serde_json::to_value(executor).map_err(|_| err("HASH_ENCODING"))?
            != serde_json::to_value(&config.executor).map_err(|_| err("HASH_ENCODING"))?
        || !(100..=15000).contains(&config.timeout_ms)
        || !(32..=256).contains(&config.max_calls)
        || !(65536..=16777216).contains(&config.max_response_bytes)
        || !config.genesis_hash.starts_with("0x")
        || !digest(&config.genesis_hash[2..])
    {
        return Err(err("EVM_RPC_CONFIG"));
    }
    let parsed = reqwest::Url::parse(&config.url).map_err(|_| err("EVM_RPC_CONFIG"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.fragment().is_some()
        || !digest(&executor.code_sha256)
        || !digest(&executor.factory_code_sha256)
        || request.gas_limit > 15_000_000
        || request.gas_limit < 21000
        || request.max_priority_fee_per_gas > request.max_fee_per_gas
    {
        return Err(err("EVM_RPC_CONFIG"));
    }
    for value in [
        &request.max_fee_per_gas,
        &request.max_priority_fee_per_gas,
        &request.max_network_fee,
    ] {
        Amount::checked(value.0.clone())?;
    }
    for pool in pools
        .iter()
        .filter(|p| bound.parts().4.contains(&p.pool_id))
    {
        if [
            &pool.pool_id,
            &pool.token0,
            &pool.token1,
            &executor.factory,
            &executor.target,
        ]
        .iter()
        .any(|address| **address == context.caller || **address == context.recipient)
        {
            return Err(err("EXECUTION_FUNDS_CONTEXT"));
        }
    }
    let allowed = vec![config.executor.target.clone()];
    match &bound {
        Bound::ExactIn(b) => xone_execution_plan::validate_bound_execution(b, pools, &allowed)?,
        Bound::ExactOut(b) => {
            xone_execution_plan::validate_bound_exact_out_execution(b, pools, &allowed)?
        }
        Bound::PancakeV3(b) => {
            if config.genesis_hash != pancake_v3::GENESIS
                || !pools.iter().any(|pool| pool == b.pool())
                || b.token_code_sha256().iter().any(|(token, code)| {
                    config.token_code_sha256.get(token) != Some(code)
                })
            {
                return Err(err("EVM_RPC_CONFIG"));
            }
        }
    }
    let remaining = context
        .deadline_ms
        .checked_sub(clock_ms())
        .filter(|ms| *ms > 0)
        .ok_or_else(|| err("QUOTE_EXPIRED"))?;
    let limit = Duration::from_millis(config.timeout_ms.min(remaining));
    let started = Instant::now();
    let result = tokio::time::timeout(limit, resolve(config, &bound, pools, &request, snapshot))
        .await
        .map_err(|_| err("EVM_RPC_TIMEOUT"))??;
    // A ready future may finish synchronous JSON/hash work before Tokio polls
    // its timer again. Do not publish a result past the aggregate wall budget.
    if started.elapsed() >= limit {
        return Err(err("EVM_RPC_TIMEOUT"));
    }
    Ok(result)
}
async fn capture_funding(
    rpc: &mut Rpc,
    context: &Context,
    snapshot: &SnapshotRef,
    spender: &str,
    chain: u64,
    base_fee: Amount,
    request: &Request,
) -> Result<(FundingObservation, FeeContext)> {
    let fixed_nonce = uint64(
        &rpc.call(
            "eth_getTransactionCount",
            json!([context.caller, rpc.anchor]),
        )
        .await?,
    )?;
    let pending = uint64(
        &rpc.call(
            "eth_getTransactionCount",
            json!([context.caller, "pending"]),
        )
        .await?,
    )?;
    if pending != fixed_nonce {
        return Err(err("EVM_RPC_PENDING_TRANSACTIONS"));
    }
    let native = quantity(
        &rpc.call("eth_getBalance", json!([context.caller, rpc.anchor]))
            .await?,
    )?;
    let balance_call = format!("0x70a08231{}", word_address(&context.caller)?);
    let allowance_call = format!(
        "0xdd62ed3e{}{}",
        word_address(&context.caller)?,
        word_address(spender)?
    );
    let token_balance = Amount::from_be_bytes(&data(
        &rpc.contract(&context.sell_token, &balance_call).await?,
        Some(32),
    )?)?;
    let allowance = Amount::from_be_bytes(&data(
        &rpc.contract(&context.sell_token, &allowance_call).await?,
        Some(32),
    )?)?;
    let observed = FundingObservation {
        snapshot_hash: hash(snapshot)?,
        caller: context.caller.clone(),
        sell_token: context.sell_token.clone(),
        spender: spender.to_owned(),
        pending_nonce: pending,
        native_balance: native,
        token_balance,
        allowance,
        base_fee_per_gas: base_fee,
    };
    let fees = FeeContext {
        chain_id: chain,
        nonce: pending,
        gas_limit: request.gas_limit,
        max_fee_per_gas: request.max_fee_per_gas.clone(),
        max_priority_fee_per_gas: request.max_priority_fee_per_gas.clone(),
        max_network_fee: request.max_network_fee.clone(),
    };
    Ok((observed, fees))
}

async fn resolve(
    config: &RpcConfig,
    bound: &Bound<'_>,
    pools: &[Pool],
    request: &Request,
    snapshot: &SnapshotRef,
) -> Result<CapturedPreparation> {
    let (context, _, executor, _, touched) = bound.parts();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(config.timeout_ms))
        .build()
        .map_err(|_| err("EVM_RPC_CONFIG"))?;
    let mut rpc = Rpc {
        client,
        url: config.url.clone(),
        max_calls: config.max_calls,
        bytes_left: config.max_response_bytes,
        anchor: json!({"blockHash":snapshot.block.hash,"requireCanonical":true}),
        caller: context.caller.clone(),
        observations: Vec::new(),
    };
    let chain = uint64(&rpc.call("eth_chainId", json!([])).await?)?;
    if format!("evm:{chain}") != config.chain_key {
        return Err(err("EVM_RPC_WRONG_CHAIN"));
    }
    let genesis = rpc
        .call("eth_getBlockByNumber", json!(["0x0", false]))
        .await?;
    if genesis["hash"] != config.genesis_hash || uint64(&genesis["number"])? != 0 {
        return Err(err("EVM_RPC_WRONG_GENESIS"));
    }
    let header = rpc.header(snapshot).await?;
    let base_fee = quantity(&header["baseFeePerGas"])?;
    // A fresh impossible selector detects providers ignoring EIP-1898. It does
    // not prove provider honesty, consensus or independent failure domains.
    let mut random = [0u8; 32];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| err("EVM_RPC_CONTROL_ENTROPY"))?;
    let control = json!({"blockHash":format!("0x{}",hex::encode(random)),"requireCanonical":true});
    for (method, params) in [
        ("eth_getBalance", json!([context.caller, control])),
        ("eth_getTransactionCount", json!([context.caller, control])),
        ("eth_getCode", json!([executor.target, control])),
        (
            "eth_getStorageAt",
            json!([executor.factory, "0x0", control]),
        ),
        (
            "eth_call",
            json!([{"from":context.caller,"to":executor.target,"data":"0xc45a0155"},control]),
        ),
    ] {
        rpc.require_unknown_block(method, params).await?;
    }
    rpc.code(&context.caller, "", true).await?;
    rpc.code(&executor.target, &executor.code_sha256, false)
        .await?;
    rpc.code(&executor.factory, &executor.factory_code_sha256, false)
        .await?;
    address_result(
        &rpc.contract(&executor.target, "0xc45a0155").await?,
        &executor.factory,
    )?;
    if matches!(bound, Bound::PancakeV3(_)) {
        for (signature, expected) in [("deployer()", pancake_v3::DEPLOYER), ("WETH9()", pancake_v3::WBNB)] {
            address_result(&rpc.contract(&executor.target, &selector(signature)).await?, expected)?;
        }
        if context.sell_token == pancake_v3::WBNB
            && quantity(&rpc.call("eth_getBalance", json!([executor.target, rpc.anchor])).await?)?
                != Amount::zero()
        {
            return Err(err("EVM_PANCAKE_V3_ROUTER_NATIVE_BALANCE"));
        }
    }
    let mut tokens = BTreeSet::new();
    for id in touched {
        let pool = pools
            .iter()
            .find(|pool| &pool.pool_id == id)
            .ok_or_else(|| err("MISSING_POOL"))?;
        if matches!(bound, Bound::PancakeV3(_)) {
            rpc.pancake_v3_pool(pool).await?;
        } else {
            rpc.pool(pool).await?;
        }
        tokens.insert(pool.token0.clone());
        tokens.insert(pool.token1.clone());
    }
    for token in tokens {
        let pin = config
            .token_code_sha256
            .get(&token)
            .filter(|p| digest(p))
            .ok_or_else(|| err("EVM_RPC_TOKEN_NOT_ADMITTED"))?;
        rpc.code(&token, pin, false).await?;
    }
    let (observed, fees) = capture_funding(
        &mut rpc, context, snapshot, &executor.target, chain, base_fee, request,
    ).await?;
    let pending = observed.pending_nonce;
    let component = match bound {
        Bound::ExactIn(b) => serde_json::to_value(evm::prepare(
            b,
            pools,
            std::slice::from_ref(&executor.target),
            &observed,
            &fees,
            clock_ms(),
        )?),
        Bound::ExactOut(b) => serde_json::to_value(evm::prepare_exact_out(
            b,
            pools,
            std::slice::from_ref(&executor.target),
            &observed,
            &fees,
            clock_ms(),
        )?),
        Bound::PancakeV3(b) => {
            let prepared = evm::prepare_pancake_v3(b, &observed, &fees, clock_ms())?;
            if prepared.ready {
                let tx = b.transaction();
                let result = rpc.call("eth_call", json!([{
                    "from": tx.from, "to": tx.to, "data": tx.data,
                    "value": "0x0", "gas": format!("0x{:x}", request.gas_limit),
                }, rpc.anchor])).await?;
                if Amount::from_be_bytes(&data(&result, Some(32))?)? != *b.quoted_result() {
                    return Err(err("EVM_PANCAKE_V3_SETTLEMENT_MISMATCH"));
                }
            }
            serde_json::to_value(prepared)
        }
    }
    .map_err(|_| err("HASH_ENCODING"))?;
    // Recheck canonical bank and live nonce after all reads, even for blocked funding.
    if rpc.header(snapshot).await? != header {
        return Err(err("EVM_RPC_BLOCK_CHANGED"));
    }
    if uint64(
        &rpc.call(
            "eth_getTransactionCount",
            json!([context.caller, "pending"]),
        )
        .await?,
    )? != pending
    {
        return Err(err("PREPARATION_EVM_NONCE_CHANGED"));
    }
    if uint64(&rpc.call("eth_chainId", json!([])).await?)? != chain {
        return Err(err("EVM_RPC_WRONG_CHAIN"));
    }
    if clock_ms() >= context.deadline_ms {
        return Err(err("QUOTE_EXPIRED"));
    }
    let capture_hash = hash(&rpc.observations)?;
    let mut result = json!({"schema_version":1,"component":component,
        "rpc_observation":{"schemaVersion":1,"authority":"HASH_PINNED_RPC_OBSERVATION","snapshotHash":hash(snapshot)?,
        "captureHash":capture_hash,"observedAtMs":clock_ms().to_string(),"calls":rpc.observations.len(),"consensusVerified":false,
        "independentExecutionVerified":false,"currentNonceRechecked":true,"chainFeesComplete":false}});
    if matches!(bound, Bound::PancakeV3(_)) {
        result["rpc_observation"]["sameCalldataReturnChecked"] = result["component"]["ready"].clone();
    }
    // Preserve the component hash as a nested commitment; this outer hash binds
    // the RPC evidence as well. No URL, credentials or provider error text is exposed.
    result["rpc_preparation_hash"] = hash(&result)?.into();
    Ok(CapturedPreparation {
        result,
        observations: rpc.observations,
        funding: observed,
        fees,
    })
}
