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
    estimate_base_v3_split, estimate_signed_base_v3_split, observe_base_v3_split,
    simulate_base_v3_split, BaseSplitFees, BaseSplitObservation,
};

const TOKEN: &str = "0x4200000000000000000000000000000000000006";
const OWNER: &str = "0x1111111111111111111111111111111111111111";
const TARGET: &str = "0x2222222222222222222222222222222222222222";
const SLIP: &str = "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59";
const UNI: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";

fn calldata(fault: &str) -> String {
    if fault.starts_with("single") {
        format!("0xba7d4b8a{}", "00".repeat(7 * 32))
    } else {
        format!("0x16b28920{}", "00".repeat(9 * 32))
    }
}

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
        3 | 10..=24 if q["method"] == "eth_getBlockByNumber" => {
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
            if fault.starts_with("signed") {
                head["transactions"] = json!([DEPOSIT]);
                if changed && fault == "signed_header" {
                    head["transactions"][0] = json!(block(88));
                }
            }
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
                json!({"from":OWNER,"to":TARGET,"data":calldata(fault),"gas":"0x4c4b40","value":"0x0"})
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
                (12, "below_intrinsic") => json!("0x56c7"),
                (12, "intrinsic") => json!("0x56c8"),
                (12, "high") => json!("0x4c4b41"),
                (12, _) => json!("0x10000"),
                _ => unreachable!(),
            }
        }
        _ => unreachable!(),
    };
    json!({"id":id,"jsonrpc":"2.0","result":result})
}

// Independently encoded by ethers.utils.serializeTransaction, type 2 with
// the empty access list, nonce 9, priority cap 5, gas price cap 7.
fn unsigned_wire() -> String {
    format!(
        "0x02f90148822105090507830186a094222222222222222222222222222222222222222280b90124{}c0",
        &calldata("")[2..]
    )
}

// Independently encoded with ethers using domain 1 and the OP deposit RLP.
const DEPOSIT: &str = "0x723e3479f3f98e61665606e7504d5825af234b650f10548e26a9a0727af269d4";
const ATTRIBUTES: &str = "0x3db6be2b000f42400000000100000000000000000000000000000001000000000000000100000000000000000000000000000000000000000000000000000000000003e80000000000000000000000000000000000000000000000000000000000000001111111111111111111111111111111111111111111111111111111111111111100000000000000000000000000000000000000000000000000000000000000000000000100000000000000110001";

fn fee_reply(q: Value, fault: &str) -> Value {
    let id = q["id"].as_u64().unwrap();
    if id == 22 && fault.starts_with("signed") {
        assert_eq!(q["method"], "eth_getTransactionByBlockHashAndIndex");
        assert_eq!(q["params"], json!([block(42), "0x0"]));
        let mut deposit = json!({
            "blockHash":block(42), "blockNumber":"0x2a", "hash":DEPOSIT,
            "sourceHash":"0x9c53a2c26ce018b188ff047117ee61b8d0763372b32fc0586e3b59fa819fe7bc",
            "from":"0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001", "to":"0x4200000000000000000000000000000000000015",
            "gas":"0xf4240", "type":"0x7e", "transactionIndex":"0x0", "value":"0x0", "input":ATTRIBUTES
        });
        match fault {
            "signed_source" => deposit["sourceHash"] = json!(block(1)),
            "signed_other_block" => deposit["blockHash"] = json!(block(7)),
            "signed_position" => deposit["transactionIndex"] = json!("0x1"),
            "signed_mint" => deposit["mint"] = json!("0x1"),
            "signed_system" => deposit["isSystemTx"] = json!(true),
            "signed_hash" => deposit["hash"] = json!(block(7)),
            "signed_input" => {
                deposit["input"] = json!(ATTRIBUTES.replacen("000f4240", "000f4241", 1))
            }
            "signed_selector" => {
                deposit["input"] = json!(ATTRIBUTES.replacen("3db6be2b", "098999be", 1))
            }
            _ => {}
        }
        return json!({"id":id,"jsonrpc":"2.0","result":deposit});
    }
    if !(10..=21).contains(&id) {
        return reply(q, fault, true);
    }
    let p = &q["params"];
    let negative = matches!(id, 10 | 12 | 15 | 16 | 18 | 20);
    assert_eq!(p[1]["requireCanonical"], true);
    assert_eq!(p[1]["blockHash"] != block(42), negative);
    match id {
        10 | 11 | 16 | 17 => {
            assert_eq!(
                q["method"],
                if id < 16 {
                    "eth_getTransactionCount"
                } else {
                    "eth_getBalance"
                }
            );
            assert_eq!(p[0], OWNER);
        }
        12..=15 => {
            assert_eq!(
                q["method"],
                if id <= 13 {
                    "eth_call"
                } else {
                    "eth_estimateGas"
                }
            );
            assert_eq!(
                p[0],
                json!({"type":"0x2","chainId":"0x2105","nonce":"0x9","gas":"0x186a0",
                "maxFeePerGas":"0x7","maxPriorityFeePerGas":"0x5", "from":OWNER,"to":TARGET,
                "value":"0x0","data":calldata(fault),"accessList":[]})
            );
        }
        _ => {
            assert_eq!(q["method"], "eth_call");
            let data = if id <= 19 {
                format!(
                    "0x49948e0e{:064x}{:064x}{:0<704}",
                    32,
                    332,
                    &unsigned_wire()[2..]
                )
            } else {
                format!("0x275aedd2{:064x}", 65536)
            };
            assert_eq!(
                p[0],
                json!({"from":OWNER,"to":"0x420000000000000000000000000000000000000f","data":data})
            );
        }
    }
    if negative
        && !matches!(
            (id, fault),
            (10, "nonce_ignored")
                | (16, "balance_ignored")
                | (18, "l1_ignored")
                | (20, "operator_ignored")
        )
    {
        return json!({"id":id,"jsonrpc":"2.0","error":{"code":-32000,"message":"unknown block"}});
    }
    let result = match (id, fault) {
        (11, "exhausted") => json!("0xffffffffffffffff"),
        (11, _) => json!("0x9"),
        (13, _) => json!(format!("0x{:064x}{:064x}", 10, 2)),
        (14, "over_limit") => json!("0x186a1"),
        (14, _) => json!("0x10000"),
        (17, "short_balance") => json!("0x70099"),
        (17, _) => json!("0x7009a"),
        (19, "overflow") => json!(block(255)),
        (19, f) if f.starts_with("signed") && f != "signed_l1" => {
            json!(format!("0x{:064x}", 1_600_000))
        }
        (19, _) => json!(format!("0x{:064x}", 123)),
        (21, "malformed") => json!("0x1f"),
        (21, f) if f.starts_with("signed") && f != "signed_operator" => {
            json!(format!("0x{:064x}", 6_553_617))
        }
        (21, _) => json!(format!("0x{:064x}", 31)),
        _ => json!("0x0"),
    };
    json!({"id":id,"jsonrpc":"2.0","result":result})
}

async fn observe(fault: &'static str) -> Result<BaseSplitObservation> {
    request(fault, false).await
}

async fn request(fault: &'static str, simulate: bool) -> Result<BaseSplitObservation> {
    run(fault, simulate, None).await
}

async fn run(
    fault: &'static str,
    simulate: bool,
    fees: Option<BaseSplitFees>,
) -> Result<BaseSplitObservation> {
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
            data: calldata(fault),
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
        pool_state_hashes: [(SLIP.into(), hash(&SLIP)?)].into(),
        min_output: Amount(1u64.into()),
        max_input: Amount(10u64.into()),
        exact_out: fault == "exact_out",
        plan_hash: hash(&"plan")?,
        binding_hash: String::new(),
    };
    if !fault.starts_with("single") || fault == "single_extra_pool" {
        bound.pool_state_hashes.insert(UNI.into(), hash(&UNI)?);
    }
    let domain = if fault.starts_with("single") && fault != "single_wrong_domain" {
        "base-slipstream/1"
    } else {
        "base-v3-split/1"
    };
    bound.binding_hash = hash(&(domain, &bound))?;
    if fault == "binding" {
        bound.transaction.data.push_str("00");
    }
    let check_fees = fees.is_some();
    let app = Router::new().route(
        "/",
        post(move |Json(q): Json<Value>| async move {
            Json(if check_fees {
                fee_reply(q, fault)
            } else {
                reply(q, fault, simulate)
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let deadline = Instant::now() + Duration::from_secs(if fault == "expired" { 0 } else { 5 });
    let result = if fault.starts_with("signed") {
        // The HTTP layer verifies signatures. This synthetic compressed input
        // reaches the Fjord minimum and must never appear in any RPC request.
        let wire = [2u8; 106];
        estimate_signed_base_v3_split(
            &url,
            &block(1),
            &snapshot,
            &bound,
            &Amount(10u64.into()),
            &Amount(2u64.into()),
            &fees.unwrap(),
            &wire,
            deadline,
        )
        .await
    } else if let Some(fees) = fees {
        estimate_base_v3_split(
            &url,
            &block(1),
            &snapshot,
            &bound,
            &Amount(10u64.into()),
            &Amount(2u64.into()),
            &fees,
            deadline,
        )
        .await
    } else if simulate {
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

fn fee_input() -> Value {
    json!({"gasLimit":"100000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"})
}

#[test]
fn fee_caps_are_strict_decimal_strings() {
    for (key, value) in [
        ("gasLimit", json!("010")),
        ("maxFeePerGas", json!(1)),
        ("maxPriorityFeePerGas", json!("-1")),
        ("nonce", json!("9")),
    ] {
        let mut input = fee_input();
        input[key] = value;
        assert!(serde_json::from_value::<BaseSplitFees>(input).is_err());
    }
}

#[tokio::test]
async fn signed_cost_requires_the_same_deposit_and_oracle_inputs() {
    let input = || serde_json::from_value(fee_input()).unwrap();
    let result = run("signed", true, Some(input())).await.unwrap();
    let estimate = result.signed_fees.unwrap();
    assert_eq!(estimate.deposit_hash, DEPOSIT);
    assert!(!estimate.native_balance_covers_maximum);
    let cost = json!(estimate.cost);
    assert_eq!(cost["gross_charge"], "8612369");
    assert_eq!(cost["maximum_funding"], "12300017");
    for fault in [
        "signed_source",
        "signed_other_block",
        "signed_position",
        "signed_mint",
        "signed_system",
        "signed_hash",
        "signed_input",
        "signed_selector",
        "signed_l1",
        "signed_operator",
        "signed_header",
    ] {
        let expected = match fault {
            "signed_operator" | "signed_l1" => "BASE_V3_SPLIT_ORACLE_MISMATCH",
            "signed_selector" => "OP_PACKED_ATTRIBUTES_ABI",
            "signed_header" => "EVM_RPC_BLOCK_CHANGED",
            _ => "BASE_V3_SPLIT_DEPOSIT_MISMATCH",
        };
        assert_eq!(
            run(fault, true, Some(input())).await.unwrap_err().0,
            expected,
            "{fault}"
        );
    }
}

#[tokio::test]
async fn fees_are_bound_to_the_same_type_two_call_and_capped_tip() {
    for fault in ["", "short_balance"] {
        let input = serde_json::from_value(fee_input()).unwrap();
        let o = run(fault, true, Some(input)).await.unwrap();
        assert_eq!(
            serde_json::to_value(o.fees.unwrap()).unwrap(),
            json!({
                "unsignedTransaction":unsigned_wire(),"nonce":"9","gasLimit":"100000","maxFeePerGas":"7",
                "maxPriorityFeePerGas":"5","gasUnits":"65536","baseFeePerGas":"5","priorityFeePerGas":"2",
                "baseFee":"327680","priorityFee":"131072","l1DataFee":"123","operatorFee":"31",
                "totalFee":"458906","nativeBalance":if fault=="" {"458906"} else {"458905"},
                "nativeBalanceCoversEstimate":fault==""
            })
        );
    }
}

#[tokio::test]
async fn rejects_invalid_caps_and_unprovable_fees() {
    for (key, value) in [
        ("gasLimit", "21000"),
        ("gasLimit", "5000001"),
        ("maxFeePerGas", "4"),
        ("maxPriorityFeePerGas", "8"),
    ] {
        let mut input = fee_input();
        input[key] = json!(value);
        let fees = serde_json::from_value(input).unwrap();
        assert_eq!(
            run("", true, Some(fees)).await.unwrap_err().0,
            "BASE_V3_SPLIT_FEE_LIMIT"
        );
    }
    for (fault, expected) in [
        ("no_approval", "BASE_V3_SPLIT_FUNDING_REQUIRED"),
        ("exhausted", "BASE_V3_SPLIT_NONCE_EXHAUSTED"),
        ("over_limit", "BASE_V3_SPLIT_GAS_UNAVAILABLE"),
        ("nonce_ignored", "EVM_RPC_HASH_SELECTOR_IGNORED"),
        ("balance_ignored", "EVM_RPC_HASH_SELECTOR_IGNORED"),
        ("l1_ignored", "EVM_RPC_HASH_SELECTOR_IGNORED"),
        ("operator_ignored", "EVM_RPC_HASH_SELECTOR_IGNORED"),
        ("malformed", "EVM_RPC_DATA"),
        ("overflow", "AMOUNT_OVERFLOW"),
        ("reorg", "EVM_RPC_BLOCK_CHANGED"),
    ] {
        let input = serde_json::from_value(fee_input()).unwrap();
        assert_eq!(
            run(fault, true, Some(input)).await.unwrap_err().0,
            expected,
            "{fault}"
        );
    }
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
    for fault in ["", "advanced", "exact_out", "single"] {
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
    // The split selector contains four nonzero bytes followed by nine zero words.
    for fault in ["empty_data_cost", "below_intrinsic", "intrinsic"] {
        let observation = request(fault, true).await.unwrap();
        assert!(observation.simulation.is_some());
        assert_eq!(
            observation.gas_estimate.map(|estimate| estimate.gas_units),
            (fault == "intrinsic").then_some(21_000 + 4 * 16 + 9 * 32 * 4),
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
        ("single_wrong_domain", "BASE_V3_SPLIT_BINDING_MISMATCH"),
        ("single_extra_pool", "BASE_V3_SPLIT_BINDING_MISMATCH"),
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
