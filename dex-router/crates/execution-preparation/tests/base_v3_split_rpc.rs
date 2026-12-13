use axum::{routing::post, Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use xone_domain::{hash, Amount, BlockRef, Result, SnapshotRef};
use xone_execution_plan::{
    base_v3_split::{Allowance, BoundSwap, Executor},
    Transaction,
};
use xone_execution_preparation::evm_rpc::{
    observe_base_v3_split, simulate_base_v3_split, BaseSplitObservation,
};

const TOKEN: &str = "0x4200000000000000000000000000000000000006";
const OWNER: &str = "0x1111111111111111111111111111111111111111";
const TARGET: &str = "0x2222222222222222222222222222222222222222";

fn block(byte: u8) -> String {
    format!("0x{}", hex::encode([byte; 32]))
}

fn reply(q: Value, fault: &str, simulate: bool) -> Value {
    let id = q["id"].as_u64().unwrap();
    let p = &q["params"];
    if (4..=9).contains(&id) {
        assert_eq!(p[1]["requireCanonical"], true);
        assert_eq!(p[1]["blockHash"] == block(42), id >= 6);
    }
    if matches!(id, 4 | 6 | 7) {
        assert_eq!(q["method"], "eth_getCode");
        assert_eq!(p[0], if id == 7 { OWNER } else { TARGET });
    }
    if matches!(id, 5 | 8 | 9) {
        assert_eq!(q["method"], "eth_call");
        let data = if id == 9 {
            format!("0x70a08231{:0>64}", &OWNER[2..])
        } else {
            format!("0xdd62ed3e{:0>64}{:0>64}", &OWNER[2..], &TARGET[2..])
        };
        assert_eq!(p[0], json!({"from":OWNER,"to":TOKEN,"data":data}));
    }
    let result = match id {
        1 => {
            assert_eq!(q["method"], "eth_chainId");
            json!(if fault == "chain" { "0x1" } else { "0x2105" })
        }
        2 => {
            assert_eq!(q["method"], "eth_getBlockByNumber");
            assert_eq!(p, &json!(["0x0", false]));
            json!({"number":"0x0","hash":block(if fault=="genesis" {2} else {1})})
        }
        3 | 10..=15 if q["method"] == "eth_getBlockByNumber" => {
            assert_eq!(q["method"], "eth_getBlockByNumber");
            let latest = p[0] == "latest";
            let changed = !latest && id > 3;
            if latest {
                assert!(simulate);
                assert_eq!(p, &json!(["latest", false]));
            } else {
                assert_eq!(p, &json!(["0x2a", false]));
            }
            let mut head = json!({"number":"0x2a","timestamp":"0x1","baseFeePerGas":"0x5","parentHash":block(41),
                "gasLimit":"0x1c9c380","stateRoot":block(if changed && fault=="root" {8} else {9}),
                "hash":block(if changed && fault=="reorg" {43} else {42})});
            if latest {
                match fault {
                    "advanced" | "fork" => {
                        head["number"] = json!("0x2b");
                        head["hash"] = json!(block(43));
                        head["parentHash"] = json!(block(if fault == "fork" { 40 } else { 42 }));
                    }
                    "behind" => head["number"] = json!("0x29"),
                    "replaced" => head["hash"] = json!(block(40)),
                    "latest_root" => head["stateRoot"] = json!(block(7)),
                    _ => {}
                }
            }
            head
        }
        4 if fault == "ignore_code" => json!("0x6000"),
        5 if fault == "ignore_call" => json!(block(0)),
        4 | 5 => {
            let (code, message) = match (id, fault) {
                (4, "limited") => (-32000, "rate limited"),
                (5, "internal") => (-32603, "internal error"),
                (4, "wrong_code") => (-32005, "unknown block"),
                (5, "ambiguous") => (-32000, "unknown block selector"),
                (4, _) => (-32000, "unknown block"),
                _ => (-32001, "header not found"),
            };
            return json!({"id":id,"jsonrpc":"2.0","error":{"code":code,"message":message}});
        }
        6 => json!(if fault == "code" { "0x6001" } else { "0x6000" }),
        7 => json!(if fault == "caller" { "0x00" } else { "0x" }),
        8 if simulate && fault != "no_approval" => json!(format!("0x{:064x}", 10)),
        8 => json!(block(0)),
        9 if simulate && fault != "no_balance" => json!(format!("0x{:064x}", 10)),
        9 if fault == "short" => json!("0x01"),
        9 => json!(format!("0x{:064x}", 7)),
        10..=13 => {
            assert!(simulate);
            assert_eq!(
                q["method"],
                if id <= 11 {
                    "eth_call"
                } else {
                    "eth_estimateGas"
                }
            );
            assert_eq!(
                p[0],
                json!({"from":OWNER,"to":TARGET,"data":"0x12345678","gas":"0x4c4b40","value":"0x0"})
            );
            assert_eq!(p[1]["requireCanonical"], true);
            assert_eq!(p[1]["blockHash"] == block(42), matches!(id, 11 | 12));
            match (id, fault) {
                (10, "ignore_swap") => json!("0x"),
                (13, "ignore_estimate") => json!("0x10000"),
                (13, "estimate_busy")
                | (10, "swap_busy")
                | (11, "revert")
                | (12, "unsupported") => {
                    return json!({"id":id,"jsonrpc":"2.0","error":{"code":-32000,"message":"method failed"}})
                }
                (10 | 13, _) => {
                    return json!({"id":id,"jsonrpc":"2.0","error":{"code":-32000,"message":"unknown block"}})
                }
                (11, "truncated") => json!(block(1)),
                (11, _) => {
                    let spent = if matches!(fault, "spent" | "exact_out") {
                        9
                    } else {
                        10
                    };
                    let received = if matches!(fault, "received" | "exact_out") {
                        1
                    } else {
                        2
                    };
                    json!(format!("0x{spent:064x}{received:064x}"))
                }
                (12, "low") => json!("0x1"),
                (12, "empty_data_cost") => json!("0x5208"),
                (12, "below_intrinsic") => json!("0x5247"),
                (12, "intrinsic") => json!("0x5248"),
                (12, "high") => json!("0x4c4b41"),
                (12, _) => json!("0x10000"),
                _ => unreachable!(),
            }
        }
        _ => unreachable!(),
    };
    json!({"id":id,"jsonrpc":"2.0","result":result})
}

async fn observe(fault: &'static str) -> Result<BaseSplitObservation> {
    request(fault, false).await
}

async fn request(fault: &'static str, simulate: bool) -> Result<BaseSplitObservation> {
    let snapshot = SnapshotRef {
        block: BlockRef {
            chain_key: "evm:8453".into(),
            number_or_slot: 42,
            hash: block(42),
            parent_hash: block(41),
            timestamp_ms: 1000,
        },
        canonical_epoch: 1,
        journal_seq: 1,
        schema_version: 1,
        adapter_set_hash: hash(&"adapters")?,
        online_generation: 1,
        scope_hash: hash(&"scope")?,
        writer_epoch: 1,
        owner_service: "chain-parser-go".into(),
        owner_assignment_version: 1,
    };
    let mut bound = BoundSwap {
        transaction: Transaction {
            chain_key: snapshot.block.chain_key.clone(),
            from: OWNER.into(),
            to: TARGET.into(),
            value: Amount::zero(),
            data: "0x12345678".into(),
        },
        executor: Executor {
            target: TARGET.into(),
            code_sha256: hex::encode(Sha256::digest([0x60, 0])),
        },
        allowance: Allowance {
            owner: OWNER.into(),
            spender: TARGET.into(),
            token: TOKEN.into(),
            amount: Amount(10u64.into()),
        },
        pool_state_hashes: Default::default(),
        min_output: Amount(1u64.into()),
        max_input: Amount(10u64.into()),
        exact_out: fault == "exact_out",
        plan_hash: hash(&"plan")?,
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&("base-v3-split/1", &bound))?;
    if fault == "binding" {
        bound.transaction.data.push_str("00");
    }
    let app = Router::new().route(
        "/",
        post(move |Json(q): Json<Value>| async move { Json(reply(q, fault, simulate)) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let deadline = Instant::now() + Duration::from_secs(if fault == "expired" { 0 } else { 5 });
    let result = if simulate {
        let (spent, received) = match fault {
            "exact_out" => (9u64, 1u64),
            "over_budget" => (11, 2),
            "below_limit" => (10, 0),
            _ => (10, 2),
        };
        simulate_base_v3_split(
            &url,
            &block(1),
            &snapshot,
            &bound,
            &Amount(spent.into()),
            &Amount(received.into()),
            deadline,
        )
        .await
    } else {
        observe_base_v3_split(&url, &block(1), &snapshot, &bound, deadline).await
    };
    server.abort();
    result
}

#[tokio::test]
async fn observes_even_insufficient_funds_at_the_canonical_block() {
    let observation = observe("").await.unwrap();
    assert_eq!(observation.allowance, Amount::zero());
    assert_eq!(observation.balance, Amount(7u64.into()));
    assert!(observation.latest.is_none() && observation.simulation.is_none());
}

#[tokio::test]
async fn simulates_pinned_swap_with_bounded_l2_base_fee_and_checks_latest() {
    for fault in ["", "advanced", "exact_out"] {
        let observation = request(fault, true).await.unwrap();
        let sim = observation.simulation.unwrap();
        assert_eq!(
            sim.spent.to_string(),
            if fault == "exact_out" { "9" } else { "10" }
        );
        assert_eq!(
            sim.received.to_string(),
            if fault == "exact_out" { "1" } else { "2" }
        );
        let estimate = observation.gas_estimate.unwrap();
        assert_eq!(estimate.gas_units, 65536);
        assert_eq!(estimate.block_hash, block(42));
        assert_eq!(estimate.base_fee_per_gas.to_string(), "5");
        assert_eq!(estimate.estimated_base_fee.to_string(), "327680");
        let latest = observation.latest.unwrap();
        assert_eq!(latest.is_snapshot, fault != "advanced");
        assert_eq!(latest.number, if fault == "advanced" { 43 } else { 42 });
    }
}

#[tokio::test]
async fn gas_estimate_must_cover_calldata_cost() {
    // The fixed calldata 0x12345678 contains four nonzero bytes.
    for fault in ["empty_data_cost", "below_intrinsic", "intrinsic"] {
        let observation = request(fault, true).await.unwrap();
        assert!(observation.simulation.is_some());
        assert_eq!(
            observation.gas_estimate.map(|estimate| estimate.gas_units),
            (fault == "intrinsic").then_some(21_000 + 4 * 16),
            "{fault}"
        );
    }
}

#[tokio::test]
async fn insufficient_funding_skips_simulation_and_unproven_gas_stays_unknown() {
    for fault in [
        "no_approval",
        "no_balance",
        "unsupported",
        "ignore_estimate",
        "estimate_busy",
        "low",
        "high",
    ] {
        let observation = request(fault, true).await.unwrap();
        assert_eq!(
            observation.simulation.is_none(),
            matches!(fault, "no_approval" | "no_balance"),
            "{fault}"
        );
        assert!(observation.gas_estimate.is_none(), "{fault}");
        assert!(observation.latest.unwrap().is_snapshot);
    }
}

#[tokio::test]
async fn rejects_wrong_swap_results_forks_and_ignored_selector() {
    let mismatch = "BASE_V3_SPLIT_SIMULATION_AMOUNT_MISMATCH";
    for (fault, expected) in [
        ("over_budget", mismatch),
        ("below_limit", mismatch),
        ("spent", mismatch),
        ("received", mismatch),
        ("ignore_swap", "EVM_RPC_HASH_SELECTOR_IGNORED"),
        ("swap_busy", "EVM_RPC_METHOD_FAILED"),
        ("revert", "EVM_RPC_METHOD_FAILED"),
        ("truncated", "EVM_RPC_DATA"),
        ("reorg", "EVM_RPC_BLOCK_CHANGED"),
        ("root", "EVM_RPC_BLOCK_CHANGED"),
        ("fork", "EVM_RPC_BLOCK_CHANGED"),
        ("behind", "EVM_RPC_BLOCK_CHANGED"),
        ("replaced", "EVM_RPC_BLOCK_CHANGED"),
        ("latest_root", "EVM_RPC_BLOCK_CHANGED"),
    ] {
        assert_eq!(
            request(fault, true).await.unwrap_err().0,
            expected,
            "{fault}"
        );
    }
}

#[tokio::test]
async fn refuses_invalid_bindings_or_inconsistent_rpc_observations() {
    for (fault, expected) in [
        ("expired", "EVM_RPC_TIMEOUT"),
        ("binding", "BASE_V3_SPLIT_BINDING_MISMATCH"),
        ("chain", "EVM_RPC_WRONG_CHAIN"),
        ("genesis", "EVM_RPC_WRONG_GENESIS"),
        ("ignore_code", "EVM_RPC_HASH_SELECTOR_IGNORED"),
        ("ignore_call", "EVM_RPC_HASH_SELECTOR_IGNORED"),
        ("limited", "EVM_RPC_METHOD_FAILED"),
        ("internal", "EVM_RPC_METHOD_FAILED"),
        ("wrong_code", "EVM_RPC_METHOD_FAILED"),
        ("ambiguous", "EVM_RPC_METHOD_FAILED"),
        ("code", "EVM_RPC_CODE_CHANGED"),
        ("caller", "EVM_RPC_CONTRACT_CALLER_UNSUPPORTED"),
        ("short", "EVM_RPC_DATA"),
        ("reorg", "EVM_RPC_BLOCK_CHANGED"),
        ("root", "EVM_RPC_BLOCK_CHANGED"),
    ] {
        assert_eq!(observe(fault).await.unwrap_err().0, expected, "{fault}");
    }
}
