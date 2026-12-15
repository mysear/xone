//! Native localnet scope change with a single continuously running Router.
//! The validator's own finalized RPC is a consistency check, not an
//! independent mainnet witness.
use super::{snapshot_proof, write_json, Parser, Router, Rpc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, time::Duration};
use xone_config::Chain;

pub(super) fn check_advance(previous: &Value, next: &Value) {
    for key in [
        "scope_hash",
        "canonical_epoch",
        "writer_epoch",
        "owner_assignment_version",
    ] {
        assert_eq!(previous[key], next[key], "{key}");
    }
    assert_eq!(previous["block"]["chain_key"], next["block"]["chain_key"]);
    if previous["journal_seq"] == next["journal_seq"] {
        assert_eq!(previous, next);
    } else {
        assert!(previous["journal_seq"].as_u64().unwrap() < next["journal_seq"].as_u64().unwrap());
        assert!(
            previous["online_generation"].as_u64().unwrap()
                < next["online_generation"].as_u64().unwrap()
        );
    }
}

async fn demand(
    parser: &Parser,
    rpc: &Rpc,
    base: &str,
    id: &str,
    reference: &Value,
    expected: u16,
) -> Value {
    let chain = reference["block"]["chain_key"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut current = reference.clone();
        loop {
            if expected != 409 {
                let phase = parser.stream_status(chain).unwrap();
                if phase.phase != "LIVE" || !phase.session_committed {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                let response = rpc
                    .http
                    .get(format!("{base}/baseline"))
                    .send()
                    .await
                    .unwrap();
                if response.status() == 503 {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                let snapshot: Value = response.error_for_status().unwrap().json().await.unwrap();
                check_advance(&current, &snapshot["reference"]);
                current = snapshot["reference"].clone();
            }
            let generation = &current["online_generation"];
            let response = rpc
                .http
                .post(format!("{base}/ensure-pool-scope"))
                .json(&json!({"pool_ids":[id], "expected_online_generation":generation}))
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            let body: Value = response.json().await.unwrap();
            if status == 429 && body["error"] == "CHAIN_ACTOR_BUSY" {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            if (expected != 409
                && status == 409
                && body["error"] == "POOL_SCOPE_GENERATION_CHANGED")
                || (expected == 200 && status == 503 && body["error"] == "POOL_SCOPE_NOT_READY")
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            assert_eq!(status, expected, "scope request: {body}");
            if expected == 200 {
                assert_eq!(body["snapshot_ref"], current);
            }
            return body;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("scope request timed out: {:?}", parser.stream_status(chain)))
}

async fn quotes(router: &mut Router, url: &str, chain: &Chain, snapshot: &Value) -> Vec<Value> {
    let reference = &snapshot["reference"];
    // Wait for the new scope once, then reject every regressing 200 response,
    // even if the normal retry loop would have skipped that quotation.
    router.scope_floor = Some(
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(response) = router
                    .client
                    .get(format!("{}/v1/quote-options", router.url))
                    .send()
                    .await
                {
                    let options: Value = response.error_for_status().unwrap().json().await.unwrap();
                    let state = &options["chains"][0];
                    let view = &state["snapshotRef"];
                    if state["ready"] == true
                        && view["journal_seq"]
                            .as_u64()
                            .is_some_and(|n| n >= reference["journal_seq"].as_u64().unwrap())
                    {
                        check_advance(reference, view);
                        break view.clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("Router did not observe requested scope"),
    );
    let rows = router
        .check_quotes(url, chain, Some(reference["journal_seq"].as_u64().unwrap()))
        .await;
    // Both directions and both amount modes for each pool and the CPMM/Orca route.
    assert_eq!(rows.len(), 4 * (chain.pools.len() + 1));
    for row in &rows {
        let quoted = &row["response"]["snapshotRef"];
        check_advance(reference, quoted);
        assert_eq!(
            row["owner_snapshot"]["pools"].as_array().unwrap().len(),
            chain.pools.len()
        );
    }
    rows
}

pub(super) async fn check(
    output: &Path,
    chain: &Chain,
    parser: &Parser,
    url: &str,
    rpc: &Rpc,
    router: &mut Router,
    before: &Value,
) {
    let base = format!("{url}/internal/chains/{}", chain.key);
    let mut initial = chain.clone();
    let extra = initial.pools.pop().unwrap();
    let old = &before["reference"];
    assert_eq!(before["pools"].as_array().unwrap().len(), 2);
    assert!(before["pools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["pool_id"] != extra.id));
    write_json(&output.join("before.json"), before);
    write_json(
        &output.join("before-quotes.json"),
        &quotes(router, url, &initial, before).await,
    );

    // The initial Bank cannot attest the CLMM accounts. Requesting them must
    // register demand but may not return a proof from that smaller snapshot.
    let pending = demand(parser, rpc, &base, &extra.id, old, 503).await;
    assert_eq!(pending["error"], "POOL_SCOPE_STREAM_RECOVERY_PENDING");
    write_json(&output.join("pending.json"), &pending);
    let cursor = old["journal_seq"].as_u64().unwrap();
    let after = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let response = rpc
                .http
                .get(format!("{base}/baseline"))
                .send()
                .await
                .unwrap();
            if response.status().is_success() {
                let snapshot: Value = response.json().await.unwrap();
                if snapshot["reference"]["scope_hash"] != old["scope_hash"] {
                    return snapshot;
                }
                assert_eq!(snapshot["pools"].as_array().unwrap().len(), 2);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "scope expansion timed out: {:?}",
            parser.stream_status(&chain.key)
        )
    });
    write_json(&output.join("after.json"), &after);
    assert_eq!(after["pools"].as_array().unwrap().len(), 3);
    let current = &after["reference"];
    let stale = demand(parser, rpc, &base, &extra.id, old, 409).await;
    assert_eq!(stale["error"], "POOL_SCOPE_GENERATION_CHANGED");
    write_json(&output.join("stale.json"), &stale);
    let ready = demand(parser, rpc, &base, &extra.id, current, 200).await;
    assert_eq!(ready["strict_historical_bank_proof"], true);
    check_advance(current, &ready["snapshot_ref"]);
    write_json(&output.join("ready.json"), &ready);
    // More ordinary Banks may have been published between the initial
    // quotes and the transition. Verify the exact committed pair.
    let body = rpc
        .http
        .get(format!("{base}/scope-handoff?after={cursor}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    fs::write(output.join("handoff.json"), &body).unwrap();
    let pair: Value = serde_json::from_slice(&body).unwrap();
    let observations = pair["observations"]
        .as_array()
        .expect("no witnessed handoff");
    let records = pair["journal"].as_array().unwrap();
    assert_eq!((observations.len(), records.len()), (2, 2));
    let previous = &observations[0]["snapshot_ref"];
    let promoted = &observations[1]["snapshot_ref"];
    check_advance(old, previous);
    check_advance(promoted, current);
    assert!(
        promoted["online_generation"].as_u64().unwrap()
            > previous["online_generation"].as_u64().unwrap()
    );
    assert_eq!(
        previous["journal_seq"].as_u64().unwrap() + 1,
        promoted["journal_seq"].as_u64().unwrap()
    );
    assert_eq!(previous["canonical_epoch"], promoted["canonical_epoch"]);
    assert_eq!(previous["block"]["hash"], promoted["block"]["parent_hash"]);
    assert_eq!(before["history_gaps"], after["history_gaps"]);
    let origin = &observations[0]["owner_source"];
    let next = &observations[1]["owner_source"];
    assert_ne!(origin["session_id"], next["session_id"]);
    assert_eq!(&next["scope_transition"]["previous"], previous);
    assert_eq!(
        next["scope_transition"]["previous_manifest_sha256"],
        origin["manifest_sha256"]
    );
    let mut blocks = Vec::new();
    for (index, (reference, expected)) in
        [(old, &initial), (current, chain)].into_iter().enumerate()
    {
        let row = &records[index];
        let r = &row["reference"];
        let source = &observations[index]["owner_source"];
        assert_eq!(r, &observations[index]["snapshot_ref"]);
        assert_eq!(r["scope_hash"], reference["scope_hash"]);
        assert_eq!(row["kind"], "ONLINE_BASELINE_COMMIT");
        assert_eq!(
            row["payload_hash"],
            xone_domain::hash(&row["pools"]).unwrap()
        );
        let pools = row["pools"].as_array().unwrap();
        assert_eq!(pools.len(), expected.pools.len());
        for pool in &expected.pools {
            assert!(pools
                .iter()
                .any(|p| p["pool_id"] == pool.id && p["protocol"] == pool.protocol));
        }
        let slot = r["block"]["number_or_slot"].as_u64().unwrap();
        let filename = format!(
            "{}-{slot}-{}.json",
            source["session_id"].as_str().unwrap(),
            source["bank_id"].as_u64().unwrap()
        );
        let bytes = fs::read(output.join("manifests").join(filename)).unwrap();
        let bank: super::BankManifest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(xone_domain::hash(&bank).unwrap(), source["manifest_sha256"]);
        assert_eq!(bank.bank.slot, slot);
        assert_eq!(bank.bank.blockhash, r["block"]["hash"]);
        assert_eq!(bank.genesis_hash, chain.genesis_hash);
        assert_eq!(source["finalized_witness"]["slot"], slot);
        let block = rpc
            .call(
                &chain.rpc_urls[0],
                "getBlock",
                json!([slot, {
                    "commitment":"finalized", "transactionDetails":"none", "rewards":false,
                }]),
            )
            .await
            .unwrap();
        assert_eq!(block["blockhash"], bank.bank.blockhash);
        assert_eq!(block["previousBlockhash"], bank.parent.blockhash);
        assert_eq!(block["parentSlot"], bank.parent.slot);
        let witness = &source["finalized_witness"];
        assert_eq!(witness["parent_slot"], block["parentSlot"]);
        assert_eq!(witness["blockhash"], block["blockhash"]);
        assert_eq!(witness["previous_blockhash"], block["previousBlockhash"]);
        assert_eq!(
            witness["source_sha256"],
            hex::encode(Sha256::digest(chain.rpc_urls[0].as_bytes()))
        );
        blocks.push(block);
    }
    write_json(&output.join("handoff-rpc.json"), &blocks);
    snapshot_proof(&after, &output.join("manifests"));
    write_json(
        &output.join("after-quotes.json"),
        &quotes(router, url, chain, &after).await,
    );
}
