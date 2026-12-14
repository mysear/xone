//! Recheck preparation evidence before a signed simulation leaves the router.
use super::*;
use xone_execution_preparation::solana_rpc_fingerprint;

// Each node supplies at most 33 header-only blocks and one genesis hash.
const MAX_BYTES_PER_SOURCE: usize = 1 << 20;

async fn check_source(api: &Api, url: &str, genesis: &str, headers: &[&Value]) -> Result<()> {
    let mut budget = MAX_BYTES_PER_SOURCE;
    if rpc_at_with_budget(api, url, "getGenesisHash", json!([]), Some(&mut budget)).await?
        != genesis
    {
        return Err(err("PREPARATION_WRONG_CHAIN"));
    }
    for header in headers {
        let block = rpc_at_with_budget(
            api,
            url,
            "getBlock",
            json!([header["slot"], {
                "commitment":"finalized", "transactionDetails":"none", "rewards":false
            }]),
            Some(&mut budget),
        )
        .await?;
        if block.is_null() {
            return Err(err("PREPARATION_BLOCK_UNAVAILABLE"));
        }
        let timestamp = block["blockTime"]
            .as_u64()
            .and_then(|s| s.checked_mul(1000));
        if block["blockhash"] != header["blockhash"]
            || block["previousBlockhash"] != header["previousBlockhash"]
            || block["parentSlot"] != header["parentSlot"]
            || timestamp != header["timestampMs"].as_u64()
        {
            return Err(err("PREPARATION_BLOCK_CONFLICT"));
        }
    }
    Ok(())
}

pub(super) async fn verify(
    api: &Api,
    p: &solana_simulation::Prepared,
    genesis: &str,
) -> Result<Value> {
    let headers = execution_receipts::finalized_headers(&p.result)?;
    let chain = &p.context.chain_key;
    let primary = rpc_endpoint(api, chain, Some(&p.result))?;
    let witness = requires_pair(api, chain, &p.result)
        .then(|| witness_endpoint(api, chain, primary, None))
        .transpose()?;
    let remaining = p
        .context
        .deadline_ms
        .checked_sub(now_ms())
        .filter(|ms| *ms > 0)
        .ok_or_else(|| err("QUOTE_EXPIRED"))?;
    let limit = remaining.min(api.config.config.api.quote_timeout_ms.clamp(1000, 15000));
    tokio::time::timeout(Duration::from_millis(limit), async {
        let main = check_source(api, primary, genesis, &headers);
        if let Some(other) = witness {
            tokio::try_join!(main, check_source(api, other, genesis, &headers))?;
            Ok(())
        } else {
            main.await
        }
    })
    .await
    .map_err(|_| {
        if now_ms() >= p.context.deadline_ms {
            err("QUOTE_EXPIRED")
        } else {
            err("TRANSACTION_RPC_UNAVAILABLE")
        }
    })??;
    let accounts = &p.result["finalizedBlocks"]["accounts"];
    Ok(json!({
        "accountBlock":{"slot":accounts["slot"],"blockhash":accounts["blockhash"]},
        "primaryFingerprint":solana_rpc_fingerprint(primary),
        "witnessFingerprint":witness.map(solana_rpc_fingerprint),
        "blocksHash":hash(&p.result["finalizedBlocks"])?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recheck_uses_each_prepared_parent_even_across_skipped_slots() {
        let api =
            Api::new(xone_config::load("../../config/config-test.yaml", "dex-router").unwrap())
                .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let trace = calls.clone();
        let rpc = axum::Router::new().route("/", axum::routing::post(move |Json(req): Json<Value>| {
            let trace = trace.clone();
            async move {
                let result = match req["method"].as_str().unwrap() {
                    "getGenesisHash" => json!("genesis"),
                    "getBlock" => {
                        assert_eq!(req["params"][1],json!({"commitment":"finalized","transactionDetails":"none","rewards":false}));
                        let slot = req["params"][0].as_u64().unwrap();
                        trace.lock().unwrap().push(slot);
                        json!({"blockhash":slot.to_string(),"previousBlockhash":(slot-2).to_string(),
                            "parentSlot":slot-2,"blockTime":10})
                    }
                    _ => unreachable!(),
                };
                Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
            }
        }));
        let task = tokio::spawn(async move { axum::serve(listener, rpc).await.unwrap() });
        let mut headers = [4, 6, 8].map(|slot| {
            json!({"slot":slot,"blockhash":slot.to_string(),
            "previousBlockhash":(slot-2).to_string(),"parentSlot":slot-2,"timestampMs":10000})
        });
        check_source(&api, &url, "genesis", &headers.iter().collect::<Vec<_>>())
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), [4, 6, 8]);
        headers[1]["timestampMs"] = json!(11000);
        let failed = check_source(&api, &url, "genesis", &headers.iter().collect::<Vec<_>>())
            .await
            .unwrap_err();
        assert_eq!(failed.0, "PREPARATION_BLOCK_CONFLICT");
        assert_eq!(*calls.lock().unwrap(), [4, 6, 8, 4, 6]);
        task.abort();
    }
}
