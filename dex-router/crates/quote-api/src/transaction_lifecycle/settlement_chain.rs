//! Link a paired finalized transaction to the exact account block reviewed
//! before sending it. Slot numbers alone do not establish ancestry.
use super::*;
use execution_receipts::MAX_SETTLEMENT_LINKS;

pub(super) async fn paired_block(
    api: &Api,
    primary: &str,
    witness: &str,
    slot: u64,
    record: &Receipt,
) -> Result<Value> {
    let membership = async {
        let (block, peer) = tokio::join!(
            finalized_block(api, primary, slot, record),
            finalized_block(api, witness, slot, record)
        );
        let block = block?;
        if block != peer? {
            return Err(err("RECEIPT_WITNESS_MISMATCH"));
        }
        Ok(block)
    };
    if record.schema_version < 4 {
        return membership.await;
    }
    let anchor = &record.preparation["finalizedBlocks"]["accounts"];
    if anchor["slot"].as_u64().is_none_or(|n| n >= slot) {
        return Err(err("RECEIPT_WITNESS_MISMATCH"));
    }
    let limit = Duration::from_millis(api.config.config.api.quote_timeout_ms.clamp(1000, 15000));
    tokio::time::timeout(limit, async {
        let mut block = membership.await?;
        let (path, peer) = tokio::try_join!(
            ancestors(api, primary, anchor, &block),
            ancestors(api, witness, anchor, &block)
        )?;
        if path != peer {
            return Err(err("RECEIPT_WITNESS_MISMATCH"));
        }
        block["ancestry"] = Value::Array(path);
        Ok(block)
    })
    .await
    .map_err(|_| err("RECEIPT_WITNESS_UNAVAILABLE"))?
}

fn header(slot: u64, block: &Value) -> Value {
    json!({"slot":slot, "blockhash":block["blockhash"],
        "parentSlot":block["parentSlot"], "previousBlockhash":block["previousBlockhash"]})
}

async fn ancestors(api: &Api, url: &str, anchor: &Value, inclusion: &Value) -> Result<Vec<Value>> {
    let mismatch = || err("RECEIPT_WITNESS_MISMATCH");
    let unavailable = || err("RECEIPT_WITNESS_UNAVAILABLE");
    let anchor_slot = anchor["slot"].as_u64().ok_or_else(mismatch)?;
    let mut slot = inclusion["parentSlot"].as_u64().ok_or_else(mismatch)?;
    let mut expected = inclusion["previousBlockhash"]
        .as_str()
        .ok_or_else(mismatch)?
        .to_owned();
    let mut seen = std::collections::HashSet::from([
        anchor["previousBlockhash"]
            .as_str()
            .ok_or_else(mismatch)?
            .to_owned(),
        anchor["blockhash"]
            .as_str()
            .ok_or_else(mismatch)?
            .to_owned(),
    ]);
    if !seen.insert(
        inclusion["blockhash"]
            .as_str()
            .ok_or_else(mismatch)?
            .to_owned(),
    ) {
        return Err(mismatch());
    }
    let mut path = Vec::new();
    // Reuse the connection while following a node's parents. The signature
    // list has its own 8 MiB limit. All additional envelopes share 1 MiB.
    let client = rpc_client(api).map_err(|_| unavailable())?;
    let mut remaining = 1 << 20;
    while slot > anchor_slot {
        if path.len() >= MAX_SETTLEMENT_LINKS - 1 {
            return Err(unavailable());
        }
        if !seen.insert(expected.clone()) {
            return Err(mismatch());
        }
        let parent = read_rpc(
            &client,
            url,
            "getBlock",
            json!([slot, {"commitment":"finalized","transactionDetails":"none","rewards":false}]),
            Some(&mut remaining),
        )
        .await
        .map_err(|e| match e.0.as_str() {
            "TRANSACTION_RPC_UNAVAILABLE"
            | "TRANSACTION_RPC_LIMIT"
            | "PREPARATION_BLOCK_UNAVAILABLE" => unavailable(),
            _ => mismatch(),
        })?;
        if parent.is_null() {
            return Err(unavailable());
        }
        if parent["blockhash"] != expected {
            return Err(mismatch());
        }
        path.push(header(slot, &parent));
        slot = parent["parentSlot"]
            .as_u64()
            .filter(|s| *s < slot)
            .ok_or_else(mismatch)?;
        expected = parent["previousBlockhash"]
            .as_str()
            .filter(|hash| execution_receipts::valid_blockhash(hash))
            .ok_or_else(mismatch)?
            .to_owned();
    }
    if slot != anchor_slot || anchor["blockhash"] != expected {
        return Err(mismatch());
    }
    path.push(header(anchor_slot, anchor));
    path.reverse();
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(slot: u64) -> Value {
        let key = |n: u64| {
            let mut bytes = [1; 32];
            bytes[..8].copy_from_slice(&n.to_le_bytes());
            bs58::encode(bytes).into_string()
        };
        json!({"slot":slot, "parentSlot":slot-2,
            "blockhash":key(slot), "previousBlockhash":key(slot-2)})
    }

    #[tokio::test]
    async fn skipped_slots_do_not_consume_the_link_budget() {
        let api =
            Api::new(xone_config::load("../../config/config-test.yaml", "dex-router").unwrap())
                .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let rpc = axum::Router::new().route(
            "/",
            axum::routing::post(|Json(req): Json<Value>| async move {
                let slot = req["params"][0].as_u64().unwrap();
                assert_eq!(
                    req["params"][1],
                    json!({"commitment":"finalized","transactionDetails":"none","rewards":false})
                );
                let mut parent = block(slot);
                parent.as_object_mut().unwrap().remove("slot");
                Json(json!({"jsonrpc":"2.0","id":req["id"],"result":parent}))
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, rpc).await.unwrap() });
        let anchor = block(4);
        let tip = 4 + 2 * MAX_SETTLEMENT_LINKS as u64;
        let path = ancestors(&api, &url, &anchor, &block(tip)).await.unwrap();
        assert_eq!(path.len(), MAX_SETTLEMENT_LINKS);
        assert_eq!(path.first(), Some(&anchor));
        assert_eq!(path.last(), Some(&block(tip - 2)));
        let over = ancestors(&api, &url, &anchor, &block(tip + 2))
            .await
            .unwrap_err();
        assert_eq!(over.0, "RECEIPT_WITNESS_UNAVAILABLE");
        let mut fork = block(8);
        fork["previousBlockhash"] = block(12)["blockhash"].clone();
        let failed = ancestors(&api, &url, &anchor, &fork).await.unwrap_err();
        assert_eq!(failed.0, "RECEIPT_WITNESS_MISMATCH");
        task.abort();
    }
}
