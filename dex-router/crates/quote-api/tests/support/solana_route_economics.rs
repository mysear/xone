//! Controlled two-pool bank. The second pool and its accounts are synthetic;
//! both swaps execute the original CPMM and SPL Token programs.
use super::{call, number, same_bank, Bank};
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

async fn check(split: bool, exact_out: bool) {
    let (mut bank, second, mut req) = make_pair(split, exact_out);
    if !split {
        req["verification"] = "VERIFIED".into();
    }
    let (api, snapshot, rpc, owner) = same_bank(&mut bank, Some(second)).await;
    let path = if exact_out {
        "/v1/quote-exact-out"
    } else {
        "/v1/quote"
    };
    let quote = call(&api, path, req).await;
    let ranking = &quote["quality"]["costRanking"];
    let selected = &ranking["selectedExecution"];
    assert_eq!(ranking["costAdjustmentApplied"], true, "{ranking}");
    assert_eq!(selected["planHash"], quote["planHash"]);
    assert_eq!(selected["snapshotRef"], json!(snapshot.reference));
    assert_eq!(selected["actualInput"], quote["consumedIn"]);
    assert_eq!(selected["actualOutput"], quote["grossBuyAmount"]);
    assert_eq!(
        selected["routeIntermediateBalancesReconciled"], true,
        "{ranking}"
    );
    assert_eq!(selected["retainedRentNative"], "0");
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
        assert_eq!(prepared["routeAtaCreations"], json!([]));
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
    for task in [rpc, owner] {
        task.abort();
        let _ = task.await;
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
