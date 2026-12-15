use super::{err, json, keccak256, quantity, receipt_bytes, receipt_hex, rpc, Api, Result, Value};
use alloy_trie::root::ordered_trie_root_with_encoder;
use tokio::task::JoinSet;

pub(super) const MAX_TRANSACTIONS: usize = 4096;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const READ_CONCURRENCY: usize = 4;

pub(super) async fn pending(api: &Api, chain: &str, hash: &str, binding: &Value) -> Result<Value> {
    pending_call(
        api,
        chain,
        hash,
        &binding["transaction"],
        |wire| match chain {
            "evm:43114" => xone_simulation::lfj_settlement::reconcile_pending(hash, wire, binding),
            "evm:8453" => super::base_settlement::reconcile_pending(hash, wire, binding),
            _ => Err(err("EVM_NODE_RECEIPT_MISMATCH")),
        },
    )
    .await
}

// A node can lose the transaction or mine it between reads. Authenticate the
// envelope independently, then reject a receipt that appeared during lookup.
pub(super) async fn pending_call(
    api: &Api,
    chain: &str,
    hash: &str,
    call: &Value,
    reconcile: impl FnOnce(&str) -> Result<Value>,
) -> Result<Value> {
    const MISMATCH: &str = "EVM_NODE_RECEIPT_MISMATCH";
    let chain_id = match chain {
        "evm:43114" => "0xa86a",
        "evm:8453" => "0x2105",
        _ => return Err(err(MISMATCH)),
    };
    let tx = rpc(api, chain, "eth_getTransactionByHash", json!([hash])).await?;
    let mut summary = Value::Null;
    if !tx.is_null() {
        if tx["hash"] != hash
            || tx["type"] != "0x2"
            || tx["chainId"] != chain_id
            || tx["from"] != call["from"]
            || tx["to"] != call["to"]
            || tx["input"] != call["data"]
            || tx["value"] != "0x0"
            || tx.get("accessList").is_some_and(|v| v != &json!([]))
            || ["blockHash", "blockNumber", "transactionIndex"]
                .iter()
                .any(|key| tx.get(*key) != Some(&Value::Null))
        {
            return Err(err(MISMATCH));
        }
        let raw = rpc(api, chain, "eth_getRawTransactionByHash", json!([hash])).await?;
        let wire = raw.as_str().ok_or_else(|| err(MISMATCH))?;
        summary = reconcile(wire).map_err(|_| err(MISMATCH))?;
        for (field, signed) in [
            ("nonce", "nonce"),
            ("gas", "gasLimit"),
            ("maxFeePerGas", "maxFeePerGas"),
            ("maxPriorityFeePerGas", "maxPriorityFeePerGas"),
        ] {
            if summary[signed] != quantity(&tx[field]).map_err(|_| err(MISMATCH))?.to_string() {
                return Err(err(MISMATCH));
            }
        }
    }
    if !rpc(api, chain, "eth_getTransactionReceipt", json!([hash]))
        .await?
        .is_null()
    {
        return Err(err(MISMATCH));
    }
    Ok(summary)
}

pub(super) async fn verify(api: &Api, chain: &str, block: &Value, hashes: &[Value]) -> Result<()> {
    verified_wires(api, chain, block, hashes).await.map(drop)
}

pub(super) async fn verified_wires(
    api: &Api,
    chain: &str,
    block: &Value,
    hashes: &[Value],
) -> Result<Vec<Vec<u8>>> {
    let mismatch = || err("EVM_NODE_RECEIPT_MISMATCH");
    let over_budget = || err("EVM_NODE_RECEIPT_BODY_LIMIT");
    if hashes.len() > MAX_TRANSACTIONS {
        return Err(over_budget());
    }
    let mut remaining = hashes.iter().enumerate();
    let mut wires = vec![Vec::new(); hashes.len()];
    let mut running = JoinSet::new();
    let mut bytes_left = MAX_BODY_BYTES;
    loop {
        while running.len() < READ_CONCURRENCY {
            let Some((index, hash)) = remaining.next() else {
                break;
            };
            let expected = receipt_bytes::<32>(hash)?;
            let params = json!([hash]);
            let chain = chain.to_owned();
            let api = api.clone();
            running.spawn(crate::quote_metrics::inherit(async move {
                let raw = rpc(&api, &chain, "eth_getRawTransactionByHash", params).await?;
                let wire = hex::decode(receipt_hex(&raw)?).map_err(|_| mismatch())?;
                if wire.is_empty() || keccak256(&wire) != expected {
                    return Err(mismatch());
                }
                Ok((index, wire))
            }));
        }
        let Some(result) = running.join_next().await else {
            break;
        };
        let (index, wire) = result.map_err(|_| mismatch())??;
        bytes_left = bytes_left.checked_sub(wire.len()).ok_or_else(over_budget)?;
        wires[index] = wire;
    }
    let root = ordered_trie_root_with_encoder(&wires, |wire, output| output.extend(wire));
    if block["transactionsRoot"] != format!("{root:#x}") {
        return Err(mismatch());
    }
    Ok(wires)
}
