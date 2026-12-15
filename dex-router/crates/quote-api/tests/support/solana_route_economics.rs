//! Controlled two-pool bank. The second pool and its accounts are synthetic;
//! both swaps execute the original CPMM and SPL Token programs.
use super::{call, number, same_bank, wallet_worker, Bank};
#[path = "solana_busy.rs"]
pub(crate) mod busy;
#[path = "solana_single_comparison.rs"]
mod single_comparison;
#[path = "solana_route_submission.rs"]
mod submission;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use xone_domain::{
    meteora::{pda, pubkey},
    pump_amm::{ata, WSOL},
    raydium::{observation_address, PROGRAM_ID},
    Pool,
};

fn edit(account: &mut Value, change: impl FnOnce(&mut [u8])) {
    let mut bytes = STANDARD
        .decode(account["data"][0].as_str().unwrap())
        .unwrap();
    change(&mut bytes);
    account["data"][0] = STANDARD.encode(bytes).into();
}

fn put_key(bytes: &mut [u8], start: usize, address: &str) {
    bytes[start..start + 32].copy_from_slice(&pubkey(address).unwrap());
}

fn make_pair(split: bool, exact_out: bool) -> (Bank, Pool, Value) {
    // Keep the fee objective in WSOL atoms in either mode.
    let mut bank = Bank::raydium(usize::from(!exact_out));
    let mut req = bank.request();
    let data = Arc::make_mut(&mut bank.data);
    let first: Pool = serde_json::from_value(data["pool"].clone()).unwrap();
    let state = first.raydium_cpmm.as_ref().unwrap();
    let mut second = first.clone();
    second.pool_id = pda(&[b"second-economics-pool"], PROGRAM_ID).unwrap();
    let pool_key = pubkey(&second.pool_id).unwrap();
    let observation = observation_address(&second.pool_id).unwrap();
    let lp = pda(&[b"pool_lp_mint", &pool_key], PROGRAM_ID).unwrap();
    let caller = req["caller"].as_str().unwrap();
    let recipient = req["recipient"].as_str().unwrap();
    let mut source = data["accounts"][data["sourceTokenAccount"].as_str().unwrap()].clone();
    let mut destination =
        data["accounts"][data["destinationTokenAccount"].as_str().unwrap()].clone();
    let accounts = &mut data["accounts"];
    let mut vault0 = accounts[&state.vault0].clone();
    if !split {
        // Create a nine-decimal SPL endpoint and a pre-existing caller ATA
        // for the intermediate mint. Its opening balance must be preserved.
        second.token0 = bs58::encode([1; 32]).into_string();
        let mut mint = accounts[WSOL].clone();
        edit(&mut mint, |raw| {
            raw[36..44].copy_from_slice(&2_000_000_000_000u64.to_le_bytes());
        });
        accounts[&second.token0] = mint;
        vault0["lamports"] = json!(2_039_280);
        edit(&mut vault0, |raw| {
            put_key(raw, 0, &second.token0);
            raw[109..121].fill(0); // ordinary SPL account, no native reserve
        });
        let endpoint = if exact_out {
            &mut destination
        } else {
            &mut source
        };
        let mut transit = endpoint.clone();
        edit(&mut transit, |raw| {
            put_key(raw, 32, caller);
            raw[64..72].copy_from_slice(&7u64.to_le_bytes());
        });
        accounts[ata(&first.token1, caller).unwrap()] = transit;
        edit(endpoint, |raw| put_key(raw, 0, &second.token0));
    }
    let vault = |mint: &str| {
        pda(
            &[b"pool_vault", &pool_key, &pubkey(mint).unwrap()],
            PROGRAM_ID,
        )
        .unwrap()
    };
    let v0 = vault(&second.token0);
    let v1 = vault(&second.token1);
    let next = second.raydium_cpmm.as_mut().unwrap();
    next.vault0.clone_from(&v0);
    next.vault1.clone_from(&v1);
    accounts[&v0] = vault0;
    accounts[&v1] = accounts[&state.vault1].clone();
    let mut raw_pool = accounts[&first.pool_id].clone();
    edit(&mut raw_pool, |raw| {
        put_key(raw, 72, &v0);
        put_key(raw, 104, &v1);
        put_key(raw, 136, &lp);
        put_key(raw, 168, &second.token0);
        put_key(raw, 296, &observation);
    });
    accounts[&second.pool_id] = raw_pool;
    let mut obs = accounts[observation_address(&first.pool_id).unwrap()].clone();
    edit(&mut obs, |raw| put_key(raw, 11, &second.pool_id));
    accounts[&observation] = obs;
    let other = if split { &first.token1 } else { &second.token0 };
    let (sell, buy) = if exact_out {
        (WSOL, other.as_str())
    } else {
        (other.as_str(), WSOL)
    };
    accounts[ata(sell, caller).unwrap()] = source;
    accounts[ata(buy, recipient).unwrap()] = destination;
    req["sellToken"] = sell.into();
    req["buyToken"] = buy.into();
    if exact_out {
        req["buyAmount"] = "5000000".into();
        req["maxSellAmount"] = "100000000".into();
    } else {
        req["kind"] = "EXACT_IN".into();
        req["sellAmount"] = "5000000".into();
        req.as_object_mut().unwrap().remove("maxSellAmount");
        req.as_object_mut().unwrap().remove("buyAmount");
    }
    (bank, second, req)
}

// The joint driver runs the actual quote handlers in a separate, dual-chain
// process. This process owns only the controlled Bank and its account witness.
#[tokio::test]
#[ignore = "requires the joint EVM/Solana quote driver and its release signal"]
async fn joint_verified_bank_provider() {
    use std::{env, fs, path::PathBuf, time::Duration};

    assert!(env::var_os("XONE_TEST_SUBMISSION_DIR").is_none());
    let dir = PathBuf::from(env::var_os("XONE_JOINT_SOLANA_DIR").unwrap());
    let exact_out = match env::var("XONE_JOINT_KIND").unwrap().as_str() {
        "EXACT_IN" => false,
        "EXACT_OUT" => true,
        _ => panic!("unexpected joint quote kind"),
    };
    let release = dir.join("release");
    let response = dir.join("quote.json");
    assert!(!release.exists() && !response.exists());
    let (mut bank, second, mut request) = make_pair(false, exact_out);
    request["verification"] = "VERIFIED".into();
    let (api, snapshot, rpc, owner) = same_bank(&mut bank, Some(second), 1).await;
    let config = &api.config.config;
    assert!(!config.api.transaction_submission_enabled);
    let chain = config
        .chains
        .iter()
        .find(|chain| chain.key == snapshot.reference.block.chain_key)
        .unwrap();
    let mut ready = tempfile::NamedTempFile::new_in(&dir).unwrap();
    serde_json::to_writer(
        &mut ready,
        &json!({
            "snapshot":snapshot, "request":request, "rpc_url":chain.rpc_urls[0],
            "owner_url":config.journal.source_urls[0], "genesis_hash":chain.genesis_hash,
        }),
    )
    .unwrap();
    ready.persist_noclobber(dir.join("ready.json")).unwrap();
    let released = tokio::time::timeout(Duration::from_secs(180), async {
        while !release.is_file() {
            assert!(!rpc.is_finished() && !owner.is_finished());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    for task in [rpc, owner] {
        task.abort();
        let _ = task.await;
    }
    released.expect("joint quote driver did not release the Bank");
    let quote: Value = serde_json::from_slice(&fs::read(response).unwrap()).unwrap();
    check_joint_quote(&quote, &request, &snapshot);
}

fn check_joint_quote(quote: &Value, request: &Value, snapshot: &xone_domain::Snapshot) {
    let verification = &quote["verification"];
    assert_eq!(verification["level"], "VERIFIED");
    assert_eq!(verification["success"], true);
    assert_eq!(
        verification["simulatorVersion"],
        "xone-solana-sbf-versioned-bank/1"
    );
    assert_eq!(
        verification["executionContextBlockHash"],
        snapshot.reference.block.hash
    );
    assert_eq!(quote["snapshotRef"], json!(snapshot.reference));
    assert_eq!(quote["kind"], request["kind"]);
    let ranking = &quote["quality"]["costRanking"];
    assert_eq!(ranking["costAdjustmentApplied"], true);
    let selected = &ranking["selectedExecution"];
    assert_eq!(
        verification["evidenceId"],
        xone_domain::hash(selected).unwrap()
    );
    assert_eq!(selected["snapshotRef"], quote["snapshotRef"]);
    assert_eq!(selected["planHash"], quote["planHash"]);
    assert_eq!(selected["quoteViewId"], quote["quoteViewId"]);
    for field in ["caller", "recipient", "sellToken", "buyToken"] {
        assert_eq!(selected[field], request[field]);
    }
    assert_eq!(selected["routePathEnds"], json!([2]));
    assert_eq!(selected["routeIntermediateBalancesReconciled"], true);
    let legs = selected["routeLegs"].as_array().unwrap();
    assert_eq!(legs.len(), 2);
    assert_ne!(legs[0]["poolId"], legs[1]["poolId"]);
    assert_eq!(legs[0]["input"], quote["consumedIn"]);
    assert_eq!(legs[0]["output"], legs[1]["input"]);
    assert_eq!(legs[1]["output"], quote["grossBuyAmount"]);
    assert_eq!(selected["feeBank"]["priorityFeeLamports"], "1");
    assert_eq!(selected["feeAtoms"], "5001");
    assert_eq!(quote["costs"]["networkFeeNative"], "5001");
    let objective = if request["kind"] == "EXACT_OUT" {
        assert_eq!(quote["grossBuyAmount"], request["buyAmount"]);
        assert!(number(quote, "consumedIn") <= number(request, "maxSellAmount"));
        number(quote, "consumedIn") + 5001
    } else {
        assert_eq!(quote["consumedIn"], request["sellAmount"]);
        number(quote, "grossBuyAmount") - 5001
    };
    assert_eq!(
        quote["feeAdjustedAmount"]["signedAmountAtoms"],
        objective.to_string()
    );
    single_comparison::verify(quote, request, false, 1);
}

#[tokio::test]
async fn verified_quote_chain_metrics_follow_original_program_checks() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    // Quote only. Each direction uses its own Bank and original CPMM programs.
    for (exact_out, path) in [(false, "/v1/quote"), (true, "/v1/quote-exact-out")] {
        let (mut bank, second, mut req) = make_pair(false, exact_out);
        req["verification"] = "VERIFIED".into();
        let (api, snapshot, rpc, owner) = same_bank(&mut bank, Some(second), 1).await;
        let quote = call(&api, path, req.clone()).await;
        assert_eq!(quote["verification"]["level"], "VERIFIED");
        assert_eq!(quote["verification"]["success"], true);
        single_comparison::verify(&quote, &req, false, 1);
        let response = api
            .handler()
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(response.status().is_success());
        let text = String::from_utf8(
            to_bytes(response.into_body(), 2 << 20)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let chain = snapshot.reference.block.chain_key;
        let key = format!("chain={chain:?},verification=\"VERIFIED\"");
        let kind = if exact_out { "EXACT_OUT" } else { "EXACT_IN" };
        for sample in [
            format!("xone_quote_chain_mode_results_total{{{key},result=\"success\"}} 1"),
            format!("xone_quote_chain_quality_responses_total{{{key},kind={kind:?}}} 1"),
            format!("xone_quote_chain_final_verifications_total{{{key},engine=\"solana\",result=\"success\"}} 1"),
            format!("xone_quote_chain_stage_duration_seconds_count{{{key},stage=\"simulation\"}} 1"),
        ] {
            assert!(text.lines().any(|line| line == sample), "{sample}");
        }
        for task in [rpc, owner] {
            task.abort();
            let _ = task.await;
        }
    }
}

async fn quote_pair(split: bool, exact_out: bool, price: u64) -> Value {
    let (mut bank, second, mut req) = make_pair(split, exact_out);
    if !split || price > 0 {
        req["verification"] = "VERIFIED".into();
    }
    let (api, snapshot, rpc, owner) = same_bank(&mut bank, Some(second), price).await;
    let path = if exact_out {
        "/v1/quote-exact-out"
    } else {
        "/v1/quote"
    };
    let quote = call(&api, path, req.clone()).await;
    let ranking = &quote["quality"]["costRanking"];
    let selected = &ranking["selectedExecution"];
    assert_eq!(ranking["costAdjustmentApplied"], true, "{ranking}");
    assert_eq!(selected["planHash"], quote["planHash"]);
    assert_eq!(selected["snapshotRef"], json!(snapshot.reference));
    assert_eq!(selected["actualInput"], quote["consumedIn"]);
    assert_eq!(selected["actualOutput"], quote["grossBuyAmount"]);
    assert_eq!(selected["retainedRentNative"], "0");
    single_comparison::verify(&quote, &req, split, price);
    if !split || price > 0 {
        assert_eq!(quote["verification"]["level"], "VERIFIED");
        assert_eq!(quote["verification"]["success"], true);
        let id = quote["quoteId"].as_str().unwrap();
        let prepared = call(&api, &format!("/v1/quotes/{id}/prepare"), json!({})).await;
        assert_eq!(prepared["ready"], true);
        assert_eq!(
            prepared["quoteVerificationEvidenceId"],
            xone_domain::hash(selected).unwrap()
        );
        for field in [
            "planHash",
            "quoteViewId",
            "snapshotRef",
            "routeLegs",
            "routePathEnds",
            "routeAtaCreations",
        ] {
            assert_eq!(prepared[field], selected[field], "{field}");
        }
        if selected.get("routeLegs").is_some() {
            assert_eq!(prepared["routeAtaCreations"], json!([]));
        }
        if price > 0 {
            let limit = if selected.get("routeLegs").is_some() {
                400_000
            } else {
                200_000
            };
            let priority = (limit * price).div_ceil(1_000_000);
            assert_eq!(prepared["computeUnitLimit"], limit);
            assert_eq!(number(&prepared, "computeUnitPriceMicroLamports"), price);
            assert_eq!(number(&prepared, "priorityFeeLamports"), priority);
            assert_eq!(number(&prepared, "feeLamports"), 5_000 + priority);
            for field in [
                "computeUnitLimit",
                "computeUnitPriceMicroLamports",
                "priorityFeeLamports",
            ] {
                assert_eq!(prepared["costs"][field], prepared[field]);
                assert_eq!(selected["feeBank"][field], prepared[field]);
            }
            // Execute the signed message only in the isolated wallet VM. The
            // receipt charge must be identical to the fee used when ranking.
            let signed = wallet_worker(
                &bank,
                "sign",
                prepared["unsignedTransaction"].as_str().unwrap(),
                "ready",
            )
            .await;
            let tx = wallet_worker(
                &bank,
                "execute",
                signed["signedTransaction"].as_str().unwrap(),
                "ready",
            )
            .await;
            assert!(tx["meta"]["err"].is_null(), "{tx}");
            assert_eq!(tx["meta"]["fee"], 5_000 + priority);
        } else {
            assert!(prepared.get("computeUnitPriceMicroLamports").is_none());
            assert!(prepared.get("priorityFeeLamports").is_none());
        }
        assert_eq!(prepared["feeLamports"], selected["feeAtoms"]);
        assert_eq!(
            prepared["costs"]["feeObservedSlot"],
            selected["feeBank"]["slot"]
        );
        let wire = STANDARD
            .decode(prepared["unsignedTransaction"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(wire)),
            selected["unsignedTransactionSha256"]
        );
        if price > 0 {
            if let Some(folder) = std::env::var_os("XONE_PRIORITY_GRID_DIR") {
                let shape = if !split {
                    "two-hop"
                } else if selected.get("routeLegs").is_some() {
                    "split"
                } else {
                    "single"
                };
                let mode = if exact_out { "exact-out" } else { "exact-in" };
                let path = std::path::PathBuf::from(folder);
                std::fs::create_dir_all(&path).unwrap();
                assert_eq!(prepared["signed"], false);
                let sample = json!({"quote":quote,"prepared":prepared,"caller":req["caller"]});
                std::fs::write(
                    path.join(format!("{shape}-{mode}.json")),
                    serde_json::to_vec(&sample).unwrap(),
                )
                .unwrap();
            }
        }
    }
    if split && price > 0 && selected.get("routeLegs").is_none() {
        // The premium made a single pool win. Advance just the single-pool
        // fee context. FAST must abandon net ranking for the entire request.
        *bank.mode.lock().unwrap() = "candidate_single_fee_ahead".into();
        req["verification"] = "FAST".into();
        let fallback = call(&api, path, req.clone()).await;
        let fallback_rank = &fallback["quality"]["costRanking"];
        assert_eq!(fallback["routes"].as_array().unwrap().len(), 2);
        assert_eq!(fallback_rank["costAdjustmentApplied"], false);
        assert_ne!(fallback["feeAdjustedAmount"]["rankingApplied"], true);
        assert!(
            fallback_rank["unavailableReasons"]["SOLANA_CANDIDATE_FEE_BANK_MOVED"]
                .as_u64()
                .is_some_and(|count| count > 0)
        );
        let same_slot = &fallback_rank["selectedExecution"];
        assert_eq!(same_slot["routePathEnds"], json!([1, 2]));
        assert_eq!(same_slot["snapshotRef"], selected["snapshotRef"]);
        single_comparison::verify(&fallback, &req, split, price);
    }
    for task in [rpc, owner] {
        task.abort();
        let _ = task.await;
    }
    quote
}

async fn check(split: bool, exact_out: bool) {
    let quote = quote_pair(split, exact_out, 0).await;
    let ranking = &quote["quality"]["costRanking"];
    let selected = &ranking["selectedExecution"];
    assert_eq!(
        selected["routeIntermediateBalancesReconciled"], true,
        "{ranking}"
    );
    assert_eq!(selected["feeAtoms"], "5000");
    assert_eq!(
        selected["routePathEnds"],
        if split { json!([1, 2]) } else { json!([2]) }
    );
    let legs = selected["routeLegs"].as_array().unwrap();
    assert_eq!(legs.len(), 2);
    assert_ne!(legs[0]["poolId"], legs[1]["poolId"]);
    if split {
        for (field, total) in [("input", "actualInput"), ("output", "actualOutput")] {
            let sum: u64 = legs.iter().map(|leg| number(leg, field)).sum();
            assert_eq!(sum, number(selected, total));
        }
    } else {
        assert_eq!(legs[0]["input"], selected["actualInput"]);
        assert_eq!(legs[0]["output"], legs[1]["input"]);
        assert_eq!(legs[1]["output"], selected["actualOutput"]);
        assert_eq!(
            legs[0]["destinationTokenAccount"],
            legs[1]["sourceTokenAccount"]
        );
        assert_eq!(legs[1]["sourceInitialTokenBalance"], "7");
    }
    let net = |e: &Value| {
        if exact_out {
            number(e, "actualInput") + number(e, "feeAtoms")
        } else {
            number(e, "actualOutput") - number(e, "feeAtoms")
        }
    };
    let best = net(selected);
    assert_eq!(
        quote["feeAdjustedAmount"]["signedAmountAtoms"],
        best.to_string()
    );
    assert_eq!(quote["feeAdjustedAmount"]["feeAtoms"], "5000");
    let candidates = ranking["candidateExecutions"].as_object().unwrap();
    let mut singles = 0;
    for candidate in candidates.values() {
        assert_eq!(candidate["snapshotRef"], selected["snapshotRef"]);
        assert_eq!(candidate["feeAtoms"], "5000");
        let other = net(candidate);
        assert!(if exact_out {
            best <= other
        } else {
            best >= other
        });
        if candidate.get("routeLegs").is_none() {
            singles += 1;
            assert_ne!(best, other);
        }
    }
    if split {
        assert_eq!(singles, 2, "{ranking}");
    }
}

#[tokio::test]
async fn two_hop_preserves_transit_balance_and_charges_one_message_fee() {
    check(false, false).await;
    check(false, true).await;
}

#[tokio::test]
async fn split_beats_both_individually_executed_pools_after_the_message_fee() {
    check(true, false).await;
    check(true, true).await;
}

#[tokio::test]
async fn two_hop_priority_fee_rounds_up_once_for_the_whole_message() {
    for exact_out in [false, true] {
        // 400,000 CU * 1 micro-lamport rounds to one, not one per hop.
        let quote = quote_pair(false, exact_out, 1).await;
        assert_eq!(quote["feeAdjustedAmount"]["feeAtoms"], "5001");
        assert_eq!(quote["costs"]["networkFeeNative"], "5001");
    }
}

#[tokio::test]
async fn concentrated_priority_fee_matches_independent_sbf_debit() {
    // Both fixtures spend existing WSOL and receive into funded SPL accounts.
    // Place those accounts at the canonical addresses used by the candidate.
    for mut bank in [Bank::orca(4), Bank::rayclmm(0)] {
        let mut req = bank.request();
        req["verification"] = "VERIFIED".into();
        let data = Arc::make_mut(&mut bank.data);
        for (token, owner, account) in [
            ("sellToken", "caller", "sourceTokenAccount"),
            ("buyToken", "recipient", "destinationTokenAccount"),
        ] {
            let key = ata(req[token].as_str().unwrap(), req[owner].as_str().unwrap()).unwrap();
            data["accounts"][key] = data["accounts"][data[account].as_str().unwrap()].clone();
        }
        let (api, _, rpc, owner) = same_bank(&mut bank, None, 7).await;
        let quote = call(&api, "/v1/quote-exact-out", req).await;
        assert_eq!(quote["verification"]["level"], "VERIFIED");
        let id = quote["quoteId"].as_str().unwrap();
        let prepared = call(&api, &format!("/v1/quotes/{id}/prepare"), json!({})).await;
        assert_eq!(prepared["ready"], true);
        assert_eq!(prepared["computeUnitLimit"], 1_400_000);
        assert_eq!(prepared["computeUnitPriceMicroLamports"], "7");
        // 1.4 million * 7 micro-lamports = 9.8 lamports.
        assert_eq!(prepared["priorityFeeLamports"], "10");
        assert_eq!(prepared["feeLamports"], "5010");
        let hash = prepared["preparationHash"].as_str().unwrap();
        let path = format!("/v1/quotes/{id}/preparations/{hash}/simulate-independent");
        let evidence = call(&api, &path, Value::Null).await;
        assert_eq!(evidence["actualInput"], bank.data["requiredInput"]);
        assert_eq!(evidence["actualOutput"], bank.data["actualOutput"]);
        assert_eq!(evidence["feeLamports"], "5010");
        assert_eq!(evidence["payerLamportDelta"], "-5010");
        assert_eq!(
            evidence["costs"]["networkFeeNative"],
            quote["costs"]["networkFeeNative"]
        );
        for task in [rpc, owner] {
            task.abort();
            let _ = task.await;
        }
    }
}

// Reconcile independent SBF outcomes, without relying on the optimizer score
// or adjusting fees on retained evidence. Each price builds new messages.
fn gross_pair(quote: &Value, exact_out: bool, price: u64) -> (u64, u64) {
    let ranking = &quote["quality"]["costRanking"];
    let mut singles = Vec::new();
    let mut splits = Vec::new();
    for candidate in ranking["candidateExecutions"].as_object().unwrap().values() {
        assert_eq!(candidate["snapshotRef"], quote["snapshotRef"]);
        let split = candidate.get("routeLegs").is_some();
        let units = if split { 400_000 } else { 200_000 };
        let expected = 5_000 + (units * price).div_ceil(1_000_000);
        assert_eq!(number(candidate, "feeAtoms"), expected);
        assert_eq!(
            number(&candidate["feeBank"], "networkFeeLamports"),
            expected
        );
        let gross = number(
            candidate,
            if exact_out {
                "actualInput"
            } else {
                "actualOutput"
            },
        );
        if split {
            assert_eq!(candidate["routePathEnds"], json!([1, 2]));
            splits.push(gross);
        } else {
            singles.push(gross);
        }
    }
    assert_eq!(singles.len(), 2);
    assert_eq!(singles[0], singles[1]);
    let best_split = if exact_out {
        splits.iter().min()
    } else {
        splits.iter().max()
    };
    (singles[0], *best_split.unwrap())
}

#[tokio::test]
async fn priority_fee_flips_split_ranking_at_one_lamport_in_both_modes() {
    for exact_out in [false, true] {
        let baseline = quote_pair(true, exact_out, 0).await;
        let (single, split) = gross_pair(&baseline, exact_out, 0);
        let edge = if exact_out {
            single - split
        } else {
            split - single
        };
        assert!(edge > 1);
        for (premium, choose_split) in [(edge - 1, true), (edge + 1, false)] {
            // One extra 200,000 CU leg costs exactly price / 5 lamports.
            let price = 5 * premium;
            let quote = quote_pair(true, exact_out, price).await;
            assert_eq!(quote["snapshotRef"], baseline["snapshotRef"]);
            assert_eq!(gross_pair(&quote, exact_out, price), (single, split));
            let selected = &quote["quality"]["costRanking"]["selectedExecution"];
            assert_eq!(selected.get("routeLegs").is_some(), choose_split);
            let gross = if choose_split { split } else { single };
            let fee = 5_000 + if choose_split { 2 * premium } else { premium };
            let net = if exact_out { gross + fee } else { gross - fee };
            assert_eq!(number(&quote["feeAdjustedAmount"], "baseAtoms"), gross);
            assert_eq!(number(&quote["feeAdjustedAmount"], "feeAtoms"), fee);
            assert_eq!(
                number(&quote["feeAdjustedAmount"], "signedAmountAtoms"),
                net
            );
            eprintln!("exact_out={exact_out} single={single} split={split} premium={premium} selected_split={choose_split} fee={fee} objective={net}");
        }
    }
}
