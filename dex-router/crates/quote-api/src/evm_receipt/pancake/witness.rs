//! Compare independent endpoint observations. Finalized is a node label;
//! these checks do not establish consensus or execution proofs.
use super::{
    digest, err, json, observe, quantity_u64, rpc, Api, Observation, Query, Result, Value, CHAIN,
    GENESIS,
};
use std::sync::Arc;

const MAX_SPAN: u64 = 32;

fn mismatch() -> xone_domain::Error {
    err("EVM_NODE_RECEIPT_WITNESS_MISMATCH")
}

pub(super) fn evidence(block: &Value, receipt: &Value) -> Value {
    // Omit provider extensions (e.g. log timestamps). Each observation has
    // already checked log ordering, emitter, and transaction references.
    let logs: Vec<_> = receipt["logs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|log| json!([log["logIndex"], log["address"], log["topics"], log["data"]]))
        .collect();
    json!({
        "parentHash":block["parentHash"], "transactions":block["transactions"],
        "gasLimit":block["gasLimit"], "gasUsed":block["gasUsed"],
        "timestamp":block["timestamp"], "baseFeePerGas":block["baseFeePerGas"],
        "transactionIndex":receipt["transactionIndex"], "cumulativeGasUsed":receipt["cumulativeGasUsed"],
        "logs":logs
    })
}

pub(super) async fn query(api: &Api, request: &Query) -> Result<Value> {
    if !request.check_witness {
        return Ok(observe(api, request).await?.public);
    }
    let mut witness = api.clone();
    let config = &mut Arc::make_mut(&mut witness.config).config;
    let chain = config
        .chains
        .iter_mut()
        .find(|chain| chain.key == CHAIN && chain.rpc_urls.len() == 1)
        .ok_or_else(|| err("PANCAKE_RECEIPT_WITNESS_CONFIG"))?;
    let url = &config.api.pancake_receipt_witness_rpc;
    xone_config::validate_pancake_receipt_witness(&chain.rpc_urls[0], url)?;
    chain.rpc_urls[0].clone_from(url);
    let (mut primary, secondary) =
        tokio::try_join!(observe(api, request), observe(&witness, request),)?;
    if primary != secondary {
        return Err(mismatch());
    }
    primary.public["witness"] = json!({"sources":2, "matched":true});
    if request.check_finality && !primary.public["receipt"].is_null() {
        let coverage = finality(api, &witness, &primary).await?;
        primary.public["finality"] = coverage;
    }
    Ok(primary.public)
}

#[derive(PartialEq)]
struct Header {
    number: u64,
    hash: String,
    parent: String,
}

async fn header(api: &Api, tag: &str) -> Result<Header> {
    let block = rpc(api, CHAIN, "eth_getBlockByNumber", json!([tag, false])).await?;
    let number = quantity_u64(&block["number"]).map_err(|_| mismatch())?;
    let parse = |key: &str| {
        block[key]
            .as_str()
            .filter(|s| s.strip_prefix("0x").is_some_and(digest))
            .map(str::to_owned)
            .ok_or_else(mismatch)
    };
    let hash = parse("hash")?;
    let parent = parse("parentHash")?;
    let zero = format!("0x{:064x}", 0);
    if hash == zero
        || hash == parent
        || (number == 0) != (hash == GENESIS)
        || (number == 0) != (parent == zero)
        || (number == 1) != (parent == GENESIS)
    {
        return Err(mismatch());
    }
    Ok(Header {
        number,
        hash,
        parent,
    })
}

// Track each source through its own tip. The faster node must connect its
// tag to the common checkpoint even when the other node lacks those blocks.
async fn lineage(api: &Api, low: u64, tx: &Header, first: &Header) -> Result<Vec<Header>> {
    let mut path: Vec<Header> = Vec::new();
    let mut high = tx.number.max(first.number);
    let mut last = None;
    loop {
        if high - low > MAX_SPAN {
            return Err(mismatch());
        }
        while path.len() as u64 <= high - low {
            let number = low + path.len() as u64;
            let row = header(api, &format!("0x{number:x}")).await?;
            if row.number != number
                || path.last().is_some_and(|prev| prev.hash != row.parent)
                || path.first().is_some_and(|start| start.parent == row.hash)
                || path.iter().any(|prev| prev.hash == row.hash)
                || (number == tx.number && &row != tx)
                || (number == first.number && &row != first)
            {
                return Err(mismatch());
            }
            path.push(row);
        }
        if let Some(tip) = last {
            if !path.contains(&tip) {
                return Err(mismatch());
            }
            return Ok(path);
        }
        // A tag can advance while we read the window. Validate its extension
        // once, without indefinitely chasing new blocks.
        let tip = header(api, "finalized").await?;
        if tip.number < first.number {
            return Err(mismatch());
        }
        high = high.max(tip.number);
        last = Some(tip);
    }
}

async fn finality(api: &Api, witness: &Api, observation: &Observation) -> Result<Value> {
    let receipt = &observation.public["receipt"];
    let tx = Header {
        number: receipt["blockNumber"]
            .as_str()
            .ok_or_else(mismatch)?
            .parse()
            .map_err(|_| mismatch())?,
        hash: receipt["blockHash"]
            .as_str()
            .ok_or_else(mismatch)?
            .to_owned(),
        parent: observation.evidence["parentHash"]
            .as_str()
            .ok_or_else(mismatch)?
            .to_owned(),
    };
    let (left, right) = tokio::try_join!(header(api, "finalized"), header(witness, "finalized"))?;
    let common = if left.number <= right.number {
        &left
    } else {
        &right
    };
    let low = common.number.min(tx.number);
    if tx.number.max(left.number).max(right.number) - low > MAX_SPAN {
        return Err(mismatch());
    }
    let (a, b) = tokio::try_join!(
        lineage(api, low, &tx, &left),
        lineage(witness, low, &tx, &right)
    )?;
    if a.iter().zip(&b).any(|(x, y)| x != y) {
        return Err(mismatch());
    }
    Ok(json!({
        "status":if common.number >= tx.number {"COVERED"} else {"NOT_COVERED"},
        "blockNumber":common.number.to_string(), "blockHash":common.hash,
    }))
}
