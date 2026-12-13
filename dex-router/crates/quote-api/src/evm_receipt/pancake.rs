//! Hash-only observations of external Pancake V3 transactions. The signed
//! envelope supplies the terms; no cached quote or local submission is implied.
use super::{
    base_split::digest, err, json, keccak256, quantity, quantity_u64, receipt_bytes, receipt_hex,
    rpc, Amount, Api, Result, Value, ZERO_ADDRESS,
};
use crate::{
    execution_receipts::{pancake::Checks, Journal},
    failure,
    local_simulation::Failure,
    read_execution_request, simulation_failure, Bucket, HttpError,
};
use axum::{
    extract::{Request, State},
    http::HeaderMap,
    Json,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use xone_domain::v3::PANCAKE_V3_BSC_FACTORY as FACTORY;
use xone_execution_plan::pancake_v3::{self, CHAIN, GENESIS, ROUTER};
use xone_execution_preparation::evm_native_cost;

mod balances;
mod swap;
pub(crate) use swap::{registration_swap, validate_registration_swap};
mod witness;
use swap::Swap;

const INVALID: &str = "INVALID_RECEIPT_REQUEST";
fn bad() -> xone_domain::Error {
    err("EVM_NODE_RECEIPT_MISMATCH")
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Query {
    transaction_hash: String,
    #[serde(default)]
    check_balances: bool,
    #[serde(default)]
    check_witness: bool,
    #[serde(default)]
    check_finality: bool,
    #[serde(default)]
    persist: bool,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    #[serde(default, deserialize_with = "super::base_split::binding_digest")]
    after: Option<String>,
    #[serde(default, deserialize_with = "page_limit")]
    limit: Option<usize>,
}

fn page_limit<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<usize>, D::Error> {
    usize::deserialize(d).map(Some)
}

pub(crate) fn journal(api: &Api) -> Result<std::sync::MutexGuard<'_, Journal>> {
    api.receipts
        .as_ref()
        .ok_or_else(|| err("RECEIPT_JOURNAL_UNAVAILABLE"))?
        .lock()
        .map_err(|_| err("RECEIPT_LOCK"))
}

pub(crate) async fn tracked(
    State(api): State<Api>,
    headers: HeaderMap,
    request: Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60000));
    api.admit_admin(&headers, Bucket::Simulation)?;
    let page: Page = read_execution_request(&api, request, deadline, INVALID).await?;
    journal(&api)
        .and_then(|j| j.pancake_page(page.after, page.limit.unwrap_or(4)))
        .map(Json)
        .map_err(failure)
}

pub(crate) async fn receipt(
    State(api): State<Api>,
    headers: HeaderMap,
    request: Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60000));
    api.admit_admin(&headers, Bucket::Simulation)?;
    let query: Query = read_execution_request(&api, request, deadline, INVALID).await?;
    if !query
        .transaction_hash
        .strip_prefix("0x")
        .is_some_and(digest)
        || query.transaction_hash == format!("0x{:064x}", 0)
        || (query.check_finality && !query.check_witness)
    {
        return Err(failure(err(INVALID)));
    }
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    let checks = Checks {
        balances: query.check_balances,
        witness: query.check_witness,
        finality: query.check_finality,
    };
    // Never hold the journal lock over a network call.
    let revision = if query.persist {
        Some(
            journal(&api)
                .and_then(|j| j.pancake_revision(&query.transaction_hash, checks))
                .map_err(failure)?,
        )
    } else {
        None
    };
    let mut observed = tokio::time::timeout_at(deadline.into(), witness::query(&api, &query))
        .await
        .map_err(|_| simulation_failure(Failure::new("SIMULATION_TIMEOUT", "pancake_receipt")))?
        .map_err(failure)?;
    if let Some(revision) = revision {
        let record = crate::execution_receipts::pancake::Record::new(
            &observed.public,
            &observed.evidence,
            checks,
        )
        .map_err(failure)?;
        observed.public["tracking"] = journal(&api)
            .and_then(|mut j| j.observe_pancake(record, revision, &observed.public["swap"]))
            .map_err(failure)?;
    }
    Ok(Json(observed.public))
}

async fn identity(api: &Api) -> Result<()> {
    if rpc(api, CHAIN, "eth_chainId", json!([])).await? != "0x38" {
        return Err(err("EVM_RPC_WRONG_CHAIN"));
    }
    let genesis = rpc(api, CHAIN, "eth_getBlockByNumber", json!(["0x0", false])).await?;
    if genesis["hash"] != GENESIS || genesis["number"] != "0x0" {
        return Err(err("EVM_RPC_WRONG_GENESIS"));
    }
    Ok(())
}

// Only use the current catalog for admission and code pins. No balances,
// liquidity or prices are inferred from the current state.
fn pins(api: &Api, swap: &Swap) -> Result<Vec<(String, String)>> {
    let cfg = api
        .config
        .config
        .api
        .pancake_v3_preparation
        .as_ref()
        .ok_or_else(|| err("EVM_PREPARATION_NOT_CONFIGURED"))?;
    let view = api.replica.view(CHAIN)?;
    let pool = view
        .pools
        .iter()
        .find(|p| p.pool_id == swap.pool)
        .ok_or_else(bad)?;
    let tokens = &cfg.token_code_sha256;
    if !pancake_v3::supports_pool(pool, tokens)
        || pool.fee_numerator != swap.fee_tier
        || pool.token0 != *std::cmp::min(&swap.sell_token, &swap.buy_token)
        || pool.token1 != *std::cmp::max(&swap.sell_token, &swap.buy_token)
    {
        return Err(bad());
    }
    let executor = pancake_v3::executor();
    Ok(vec![
        (ROUTER.into(), executor.code_sha256),
        (FACTORY.into(), executor.factory_code_sha256),
        (
            swap.pool.clone(),
            pool.v3.as_ref().ok_or_else(bad)?.code_sha256.clone(),
        ),
        (
            pool.token0.clone(),
            tokens.get(&pool.token0).ok_or_else(bad)?.clone(),
        ),
        (
            pool.token1.clone(),
            tokens.get(&pool.token1).ok_or_else(bad)?.clone(),
        ),
    ])
}

#[derive(PartialEq)]
struct Observation {
    public: Value,
    // Keep block and log evidence private. Public amounts alone don't bind
    // the transaction position, allowance event, or pool state in Swap.
    evidence: Value,
}

async fn observe(api: &Api, query: &Query) -> Result<Observation> {
    let hash = query.transaction_hash.as_str();
    let config = &api.config.config;
    if config.api.pancake_v3_preparation.is_none() {
        return Err(err("EVM_PREPARATION_NOT_CONFIGURED"));
    }
    if !config
        .chains
        .iter()
        .any(|c| c.key == CHAIN && c.genesis_hash == GENESIS)
    {
        return Err(err("EVM_RPC_WRONG_GENESIS"));
    }
    identity(api).await?;
    let read_receipt = || rpc(api, CHAIN, "eth_getTransactionReceipt", json!([hash]));
    let read_tx = || rpc(api, CHAIN, "eth_getTransactionByHash", json!([hash]));
    let receipt = read_receipt().await?;
    let tx = read_tx().await?;
    let mut evidence = Value::Null;
    let mut result = json!({"chainKey":CHAIN,"transactionHash":hash,"authority":"NODE_OBSERVATION","status":"NOT_OBSERVED",
 "independentExecutionVerified":false,"productionReady":false,"swap":null,"receipt":null});
    if !tx.is_null() {
        let wire = rpc(api, CHAIN, "eth_getRawTransactionByHash", json!([hash])).await?;
        let swap = swap::authenticate(hash, &wire, &tx).map_err(|_| bad())?;
        let pins = pins(api, &swap)?;
        result["swap"] = swap.summary();
        if receipt.is_null() {
            if ["blockHash", "transactionIndex", "blockNumber"]
                .iter()
                .any(|key| tx.get(*key) != Some(&Value::Null))
            {
                return Err(bad());
            }
            result["status"] = "PENDING".into();
        } else {
            let number = &receipt["blockNumber"];
            if quantity_u64(number).map_err(|_| bad())? == 0 {
                return Err(bad());
            }
            let block = || rpc(api, CHAIN, "eth_getBlockByNumber", json!([number, false]));
            let observed = block().await?;
            let (summary, settlement) = reconcile(api, &tx, &receipt, &observed, &swap)
                .await
                .map_err(|_| bad())?;
            result["receipt"] = summary;
            result["status"] = if receipt["status"] == "0x1" {
                "SUCCESS"
            } else {
                "REVERTED"
            }
            .into();
            for (addr, pin) in pins {
                let code = rpc(
                    api,
                    CHAIN,
                    "eth_getCode",
                    json!([addr,{"blockHash":receipt["blockHash"],"requireCanonical":true}]),
                )
                .await?;
                let raw = receipt_hex(&code)?;
                if raw.is_empty()
                    || raw.len() > 49152
                    || hex::encode(Sha256::digest(hex::decode(raw).map_err(|_| bad())?)) != pin
                {
                    return Err(bad());
                }
            }
            if query.check_balances {
                let block_hash = observed["hash"].as_str().ok_or_else(bad)?;
                result["balances"] = balances::check(api, &swap, block_hash, settlement)
                    .await
                    .map_err(|_| bad())?;
            }
            if observed != block().await? {
                return Err(bad());
            }
            if query.check_witness || query.persist {
                evidence = witness::evidence(&observed, &receipt);
            }
        }
    } else if !receipt.is_null() {
        return Err(bad());
    }
    if receipt.is_null() && read_tx().await? != tx {
        return Err(bad());
    }
    if read_receipt().await? != receipt {
        return Err(bad());
    }
    Ok(Observation {
        public: result,
        evidence,
    })
}

async fn reconcile(
    api: &Api,
    tx: &Value,
    r: &Value,
    block: &Value,
    swap: &Swap,
) -> Result<(Value, balances::Settlement)> {
    let index = usize::try_from(quantity_u64(&r["transactionIndex"])?).map_err(|_| bad())?;
    let hashes = block["transactions"].as_array().ok_or_else(bad)?;
    if !receipt_hex(&r["blockHash"]).is_ok_and(digest)
        || receipt_bytes::<32>(&r["blockHash"])? == [0; 32]
        || r["blockHash"] == GENESIS
        || block["hash"] != r["blockHash"]
        || block["number"] != r["blockNumber"]
        || hashes.get(index) != Some(&tx["hash"])
        || hashes.iter().filter(|h| **h == tx["hash"]).count() != 1
        || tx["hash"] != r["transactionHash"]
        || r["type"] != "0x2"
        || r.get("contractAddress") != Some(&Value::Null)
        || ["blockHash", "blockNumber", "transactionIndex", "from", "to"]
            .iter()
            .any(|k| r[*k] != tx[*k])
    {
        return Err(bad());
    }
    let gas = quantity_u64(&r["gasUsed"])?;
    let cumulative = quantity_u64(&r["cumulativeGasUsed"])?;
    let total = quantity_u64(&block["gasUsed"])?;
    let limit = quantity_u64(&block["gasLimit"])?;
    if gas < swap.intrinsic
        || total > limit
        || swap.gas_limit > limit
        || cumulative > total
        || (index + 1 == hashes.len()) != (cumulative == total)
    {
        return Err(bad());
    }
    // A receipt's gasUsed is a derived RPC field. Recompute it from the
    // cumulative counters at the two boundaries of this transaction.
    let previous = if index == 0 {
        0
    } else {
        let id = &hashes[index - 1];
        if !digest(receipt_hex(id)?)
            || receipt_bytes::<32>(id)? == [0; 32]
            || hashes.iter().filter(|h| *h == id).count() != 1
        {
            return Err(bad());
        }
        let prior = rpc(api, CHAIN, "eth_getTransactionReceipt", json!([id])).await?;
        let used = quantity_u64(&prior["cumulativeGasUsed"])?;
        if used == 0
            || prior["transactionHash"] != *id
            || prior["blockHash"] != r["blockHash"]
            || prior["blockNumber"] != r["blockNumber"]
            || quantity_u64(&prior["transactionIndex"])? != (index - 1) as u64
        {
            return Err(bad());
        }
        used
    };
    if cumulative.checked_sub(previous) != Some(gas) {
        return Err(bad());
    }
    let cost = evm_native_cost::measured_native_cost(
        gas,
        swap.gas_limit,
        &quantity(&block["baseFeePerGas"])?,
        &swap.max_fee_per_gas,
        Some(&swap.max_priority_fee_per_gas),
    )?;
    if quantity(&r["effectiveGasPrice"])? != cost.effective_gas_price
        || tx
            .get("gasPrice")
            .is_some_and(|price| price != &r["effectiveGasPrice"])
    {
        return Err(bad());
    }
    let logs = r["logs"].as_array().ok_or_else(bad)?;
    let (spent, received, approval) = match r["status"].as_str() {
        Some("0x0") if logs.is_empty() => (Amount::zero(), Amount::zero(), None),
        Some("0x1") if quantity_u64(&block["timestamp"])? <= swap.deadline => {
            swap.events(r, logs)?
        }
        _ => return Err(bad()),
    };
    Ok((
        json!({"blockHash":block["hash"],"blockNumber":quantity_u64(&block["number"])?.to_string(),
 "gasUsed":gas.to_string(),"effectiveGasPrice":cost.effective_gas_price,"networkFee":cost.execution_fee,"spent":spent,"received":received}),
        balances::Settlement {
            index,
            last: index + 1 == hashes.len(),
            reverted: r["status"] == "0x0",
            spent,
            received,
            approval,
            fee: cost.execution_fee,
        },
    ))
}
